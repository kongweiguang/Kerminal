//! Verify the ownership of resources involved in the final release of the SSH lease, channel cloning, and retryable service shutdowns.
//!
//! @author kongweiguang

mod support;

use std::{sync::Arc, time::Duration};

use kerminal_application::connections::{
    ConnectionIntent, OpenSftpRequest, RemoteConnectionService,
};
use kerminal_domain::{
    connections::{
        ChannelLane, CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol,
        RemoteShellDialect, SshAuthentication, SshRoute,
    },
    identity::HostId,
};
use tokio_util::sync::CancellationToken;

use support::ssh_harness::{
    SshServerFixture, SshServerOptions, TestCredentialResolver, TestKnownHostsRepository,
    connection_service,
};

/// This mechanism creates a password authentication profile that points to a loopback fixture. The host key associated with this fixture is pre-confirmed in a separate memory repository.
fn test_service(
    server: &SshServerFixture,
) -> (
    Arc<kerminal_infrastructure::connections::RusshRemoteConnectionService>,
    HostId,
) {
    let host_id = HostId::new();
    let endpoint = HostEndpoint {
        host: server.address.ip().to_string(),
        port: server.address.port(),
        username: "kerminal".to_owned(),
    };
    let profile = HostConnectionProfile {
        host_id: host_id.clone(),
        protocol: RemoteProtocol::Ssh,
        endpoint: endpoint.clone(),
        authentication: Some(SshAuthentication::Password {
            secret: CredentialRef::new("cleanup-test:password").expect("fixed ref is valid"),
        }),
        rdp_password: None,
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Posix,
        connect_timeout_ms: 2_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    };
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password("cleanup-test:password", "test-password");
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    known_hosts.trust_fingerprint(&endpoint, "ecdsa-sha2-nistp256", &server.fingerprint_sha256);
    (
        connection_service(profile, credentials, known_hosts),
        host_id,
    )
}

/// After the final lease is deleted, the Russh handle must remain within the service owner until the actual joining process is complete.
#[tokio::test]
async fn final_lease_drop_is_drained_by_service_shutdown() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback SSH fixture starts");
    let (service, host_id) = test_service(&server);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await;
    let lease = lease.expect("fixture host connects");
    drop(lease);

    let status = service.cleanup_status();
    assert_eq!(status.active_peer_owners, 0);
    assert_eq!(status.reserved_route_owners, 1);
    assert_eq!(status.pending_sessions, 1);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("service joins the last dropped lease");
    assert_eq!(service.cleanup_status().pending_sessions, 0);
    assert_eq!(service.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// After the parent lease value is discarded, the channel clone still retains ownership of the shared peer’s lifecycle.
#[tokio::test]
async fn sftp_channel_clone_delays_last_drop_cleanup_until_channel_release() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback SSH fixture starts");
    let (service, host_id) = test_service(&server);
    let lease = service
        .connect(host_id, ConnectionIntent::Sftp, CancellationToken::new())
        .await
        .expect("fixture host connects");
    let channel = lease
        .open_sftp(
            OpenSftpRequest {
                lane: ChannelLane::Bulk,
            },
            CancellationToken::new(),
        )
        .await
        .expect("fixture accepts an SFTP subsystem channel");
    drop(lease);
    assert_eq!(service.cleanup_status().active_peer_owners, 1);
    assert_eq!(service.cleanup_status().pending_sessions, 0);

    drop(channel);
    assert_eq!(service.cleanup_status().active_peer_owners, 0);
    assert_eq!(service.cleanup_status().reserved_route_owners, 1);
    assert_eq!(service.cleanup_status().pending_sessions, 1);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("dropping the final channel transfers the route to cleanup");
    assert_eq!(service.cleanup_status().pending_sessions, 0);
    assert_eq!(service.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// Connections that have been explicitly joined will no longer be listed under the “Pending Cleanup” category when leases are terminated.
#[tokio::test]
async fn explicit_close_does_not_register_completed_session_on_drop() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback SSH fixture starts");
    let (service, host_id) = test_service(&server);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("fixture host connects");
    lease
        .close_until(
            tokio::time::Instant::now() + Duration::from_secs(3),
            "cleanup lifecycle test completed",
        )
        .await
        .expect("explicit close joins its russh handle");
    assert_eq!(service.cleanup_status().active_peer_owners, 0);
    assert_eq!(service.cleanup_status().reserved_route_owners, 0);
    drop(lease);
    assert_eq!(service.cleanup_status().pending_sessions, 0);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("closed service drains without pending resources");
    server.shutdown().await;
}

/// Even after the shutdown period expires, if a service still has pending owners, it can continue to join the service during a later shutdown.
#[tokio::test]
async fn expired_shutdown_keeps_cleanup_owner_for_retry() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback SSH fixture starts");
    let (service, host_id) = test_service(&server);
    let lease = service
        .connect(
            host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("fixture host connects");
    drop(lease);

    assert!(
        service
            .shutdown_until(tokio::time::Instant::now())
            .await
            .is_err()
    );
    assert!(!service.cleanup_status().accepting_connections);
    assert_eq!(service.cleanup_status().pending_sessions, 1);
    assert_eq!(service.cleanup_status().reserved_route_owners, 1);
    assert!(
        service
            .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
            .await
            .is_err()
    );
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("later shutdown retries the retained Russh handle");
    assert_eq!(service.cleanup_status().pending_sessions, 0);
    assert_eq!(service.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// The SSH handshake that is in the cancel state must be reclaimed in a timely manner during operation. The pending handshakes cannot continue to accumulate, otherwise the 256 routing quota will be exhausted.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_handshakes_are_reaped_during_runtime_without_leaking_route_owners() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stalled loopback listener binds");
    let address = listener.local_addr().expect("listener address");
    let accept_task = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            sockets.push(socket);
        }
    });

    let host_id = HostId::new();
    let endpoint = HostEndpoint {
        host: address.ip().to_string(),
        port: address.port(),
        username: "kerminal".to_owned(),
    };
    let profile = HostConnectionProfile {
        host_id: host_id.clone(),
        protocol: RemoteProtocol::Ssh,
        endpoint,
        authentication: Some(SshAuthentication::Password {
            secret: CredentialRef::new("cleanup-cancel:password").expect("fixed ref is valid"),
        }),
        rdp_password: None,
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Posix,
        connect_timeout_ms: 5_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    };
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password("cleanup-cancel:password", "test-password");
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    let service = connection_service(profile, credentials, known_hosts);

    for _ in 0..8 {
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancel_trigger.cancel();
        });
        let result = service
            .connect(host_id.clone(), ConnectionIntent::Sftp, cancel)
            .await;
        assert!(result.is_err(), "stalled handshake should be cancelled");
    }

    let status = service.cleanup_status();
    assert_eq!(
        status.pending_handshakes, 0,
        "cancelled handshakes must be reaped during runtime instead of leaking until shutdown"
    );
    assert_eq!(
        status.reserved_route_owners, 0,
        "cancelled handshakes must release route admission permits during runtime"
    );

    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("service shuts down cleanly");
    accept_task.abort();
}

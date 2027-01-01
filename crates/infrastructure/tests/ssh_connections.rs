//! Verification of the integration of SSH shared lease, channel isolation, and fail-closed behavior in loopback scenarios.
//!
//! @author kongweiguang

mod support;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use kerminal_application::{
    AppError, AppResult, AuthenticationFailureReason, PublicErrorCode,
    connections::{
        CommandEvent, CommandStreamHandle, ConnectionIntent, CredentialResolver, ExecRequest,
        HostKeyIdentity, HostKeyStatus, KnownHostsRepository, OpenSftpRequest,
        RemoteConnectionHandle, RemoteConnectionLease, RemoteConnectionService,
        RemoteForwardHandle, RemoteForwardRequest, RemoteShellKind, ResolvedCredential,
        SftpChannelHandle, ShellScriptRequest, TerminalOpenRequest, TunnelChannelHandle,
        TunnelRequest,
    },
    sessions::{
        CreateSessionRequest, SessionService, SessionTransport, SessionTransportFactory,
        UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
    },
};
use kerminal_domain::{
    connections::{
        ChannelLane, ConnectionCapabilities, CredentialRef, HostConnectionProfile, HostEndpoint,
        ProxyProfile, ProxyProtocol, RemoteProtocol, RemoteShellDialect, SshAuthentication,
        SshJumpHost, SshRoute, TunnelEndpoint,
        credentials::{CredentialKind, CredentialMaterial, CredentialReference, CredentialScope},
    },
    identity::{HostId, PaneId, TabId},
    sessions::{
        SessionExitStatus, SessionLifecycle, SessionOwner, SessionTarget, SshInitialCommand,
        SshSessionTarget, TerminalSize,
    },
};
#[allow(
    dead_code,
    reason = "测试通过 path import 复用产品模块，但只覆盖其中一部分能力"
)]
#[path = "../src/connections/exec.rs"]
mod exec;
use exec::encode_exec_command;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use support::ssh_harness::{
    SshServerFixture, SshServerOptions, TestCredentialResolver, TestKnownHostsRepository,
    connection_service,
};

use kerminal_infrastructure::{
    connections::SshSessionTransportFactory,
    sessions::{SessionManager, SessionRuntimeConfig},
};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyEvent,
};

/// Use the loopback fixture address to create SSH profiles that do not reference the user’s home/config files.
fn profile_for(
    server: &SshServerFixture,
    protocol: RemoteProtocol,
    authentication: SshAuthentication,
) -> HostConnectionProfile {
    HostConnectionProfile {
        host_id: HostId::new(),
        protocol,
        endpoint: HostEndpoint {
            host: server.address.ip().to_string(),
            port: server.address.port(),
            username: "kerminal".to_owned(),
        },
        authentication: Some(authentication),
        rdp_password: None,
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Posix,
        connect_timeout_ms: 2_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    }
}

/// Inject precise fingerprints into use cases that require a known state. For regular connections, the automatic trust path is still used.
fn trusted_known_hosts(
    server: &SshServerFixture,
    endpoint: &HostEndpoint,
) -> Arc<TestKnownHostsRepository> {
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    known_hosts.trust_fingerprint(endpoint, "ecdsa-sha2-nistp256", &server.fingerprint_sha256);
    known_hosts
}

/// The memory fixture is only classified by fingerprint. By constructing an identity that does not contain the public key text, the state after automatic trust can be asserted.
fn observed_identity(server: &SshServerFixture) -> HostKeyIdentity {
    HostKeyIdentity {
        algorithm: "ecdsa-sha2-nistp256".to_owned(),
        fingerprint_sha256: server.fingerprint_sha256.clone(),
        public_key_openssh: String::new(),
    }
}

/// Simulating the known_hosts file with writable=false: Reading operations proceed as normal, but writing operations fail explicitly. This mechanism is used to implement fail-open functionality at the connection layer.
struct ReadOnlyKnownHostsRepository {
    entries: TestKnownHostsRepository,
    trust_attempts: AtomicUsize,
}

impl ReadOnlyKnownHostsRepository {
    /// The empty trust set simulates the first connection process. Explicit injection of old fingerprints is only necessary when there are any changes or updates to the known fingerprints.
    fn new() -> Self {
        Self {
            entries: TestKnownHostsRepository::default(),
            trust_attempts: AtomicUsize::new(0),
        }
    }

    /// The fingerprint classification for the reuse testing fixture is performed, and only the writing capability is reduced to a read-only error state.
    fn seed_fingerprint(&self, endpoint: &HostEndpoint, fingerprint: &str) {
        self.entries
            .trust_fingerprint(endpoint, "ecdsa-sha2-nistp256", fingerprint);
    }
}

#[async_trait::async_trait]
impl KnownHostsRepository for ReadOnlyKnownHostsRepository {
    /// Read-only storage still allows access to already saved records, ensuring that the decision regarding whether a record is “Known” occurs before any write operations are performed.
    async fn inspect(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        self.entries.inspect(endpoint, identity).await
    }

    /// Record the number of calls made, and return a read-only error message. Ensure that the caller is only given a warning status, rather than having their connection interrupted.
    async fn record(&self, _endpoint: &HostEndpoint, _identity: &HostKeyIdentity) -> AppResult<()> {
        self.trust_attempts.fetch_add(1, Ordering::Relaxed);
        Err(AppError::unsupported("test known_hosts is read-only"))
    }
}

/// Construct a password-based authentication profile for testing purposes, along with a isolated credential resolver.
fn password_setup(
    server: &SshServerFixture,
) -> (HostConnectionProfile, Arc<TestCredentialResolver>) {
    let credential_ref = CredentialRef::new("test:password").expect("static ref is valid");
    let profile = profile_for(
        server,
        RemoteProtocol::Ssh,
        SshAuthentication::Password {
            secret: credential_ref,
        },
    );
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password("test:password", "test-password");
    (profile, credentials)
}

/// Create a standard SSH PTY connection using a unique host ID. This connection does not rely on the current UI or default targets.
///
/// @author kongweiguang
fn ssh_session_target(host_id: HostId) -> SessionTarget {
    SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: None,
        command: None,
    })
}

/// Wait for the loopback server to detect a specified number of resource events, thereby avoiding premature assumptions about completion of cleanup based on fixed sleep periods.
///
/// @author kongweiguang
async fn wait_for_counter(counter: &AtomicUsize, expected: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while counter.load(Ordering::Relaxed) < expected {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("SSH fixture reaches the expected lifecycle event");
}

/// Create a trusted SSH lease that is used only for remote forwarding. This lease will not read any external configurations or user credentials during testing.
///
/// @author kongweiguang
async fn open_tunnel_lease(server: &SshServerFixture) -> RemoteConnectionLease {
    let (profile, credentials) = password_setup(server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(server, &profile.endpoint);
    connection_service(profile, credentials, known_hosts)
        .connect(host_id, ConnectionIntent::Tunnel, CancellationToken::new())
        .await
        .expect("loopback tunnel lease opens with an explicitly trusted host key")
}

/// Wait for all accepted TCP sessions to be cleaned up, to prevent observing the end of the use case only after the first closed connection is detected.
///
/// @author kongweiguang
async fn wait_for_all_fixture_connections_closed(server: &SshServerFixture) {
    let accepted = server.accepted_connections.load(Ordering::Relaxed);
    assert!(accepted > 0, "fixture accepted at least one SSH connection");
    wait_for_counter(&server.closed_connections, accepted).await;
}

/// Fixed-port requests must use the requested port as the effective endpoint, and the listener should be removed using the same port.
///
/// @author kongweiguang
#[tokio::test]
async fn fixed_remote_forward_uses_requested_port_and_cancels_same_port() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_remote_forward: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let lease = open_tunnel_lease(&server).await;
    let requested_port = 30_471;
    let mut listener = lease
        .request_remote_forward(
            RemoteForwardRequest {
                bind_host: "127.0.0.1".to_owned(),
                bind_port: requested_port,
            },
            CancellationToken::new(),
        )
        .await
        .expect("fixed remote-forward accepts russh's empty success reply");

    assert_eq!(listener.bind_endpoint(), ("127.0.0.1", requested_port));
    listener
        .close()
        .await
        .expect("remote listener is explicitly cancelled");
    assert_eq!(
        *server
            .remote_forward_cancellations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()),
        vec![("127.0.0.1".to_owned(), u32::from(requested_port))]
    );
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "fixed remote-forward test complete",
        )
        .await
        .expect("SSH lease closes after its listener");
    server.shutdown().await;
}

/// The dynamic port only accepts non-zero valid port numbers returned by the server. These numbers are then used for closing the listener.
///
/// @author kongweiguang
#[tokio::test]
async fn dynamic_remote_forward_uses_server_assigned_port() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_remote_forward: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let lease = open_tunnel_lease(&server).await;
    let assigned_port = 41_321;
    let mut listener = lease
        .request_remote_forward(
            RemoteForwardRequest {
                bind_host: "127.0.0.1".to_owned(),
                bind_port: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("server assigns a dynamic remote-forward port");

    assert_eq!(
        listener.bind_endpoint(),
        ("127.0.0.1", assigned_port as u16)
    );
    listener
        .close()
        .await
        .expect("assigned listener is cancelled");
    assert_eq!(
        *server
            .remote_forward_cancellations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()),
        vec![("127.0.0.1".to_owned(), assigned_port)]
    );
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "dynamic remote-forward test complete",
        )
        .await
        .expect("SSH lease closes after its listener");
    server.shutdown().await;
}

/// The dependency combines the rejection and distortion responses into a single acknowledgment. For
/// fixed requests, the ACK must be revoked before retrying. For dynamic requests, the old peer must
/// be disconnected. Four actual server requests are retained, and it is ensured that dynamic
/// retries with the same peer do not result in network failures. This prevents unknown listeners
/// from being assigned to new pending requests.
///
/// @author kongweiguang
#[tokio::test]
async fn rejected_remote_forward_requires_cancel_ack_or_peer_reconnect() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let lease = open_tunnel_lease(&server).await;
    let fixed = RemoteForwardRequest {
        bind_host: "127.0.0.1".to_owned(),
        bind_port: 30_472,
    };
    let dynamic = RemoteForwardRequest {
        bind_host: "127.0.0.1".to_owned(),
        bind_port: 0,
    };

    let mut failure_codes = Vec::new();
    for request in [fixed.clone(), fixed.clone(), dynamic.clone()] {
        let error = lease
            .request_remote_forward(request, CancellationToken::new())
            .await
            .err()
            .expect("rejected request must not publish a listener");
        failure_codes.push(error.public_code());
    }
    let blocked_error = lease
        .request_remote_forward(dynamic.clone(), CancellationToken::new())
        .await
        .err()
        .expect("ambiguous dynamic rejection must block a new pending slot");
    let requests_before_reconnect = server.remote_forward_request_count.load(Ordering::Relaxed);
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "rejected remote-forward test complete",
        )
        .await
        .expect("unknown setup owner closes before reconnect");
    wait_for_all_fixture_connections_closed(&server).await;

    let reconnected_lease = open_tunnel_lease(&server).await;
    let error = reconnected_lease
        .request_remote_forward(dynamic, CancellationToken::new())
        .await
        .err()
        .expect("a new peer reaches the server instead of inheriting blocked pending");
    failure_codes.push(error.public_code());
    reconnected_lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "rejected remote-forward reconnect test complete",
        )
        .await
        .expect("reconnected setup lease closes");
    wait_for_all_fixture_connections_closed(&server).await;
    let request_count = server.remote_forward_request_count.load(Ordering::Relaxed);
    let cancellations = server
        .remote_forward_cancellations
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    server.shutdown().await;

    assert_eq!(
        failure_codes,
        vec![kerminal_application::PublicErrorCode::Infrastructure; 4]
    );
    assert_eq!(
        blocked_error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    assert_eq!(
        blocked_error.public_message(),
        "此前动态转发建立结果未知，请关闭此连接并重新连接后重试"
    );
    assert_eq!(requests_before_reconnect, 3);
    assert_eq!(
        request_count, 4,
        "only reconnect permits another dynamic request"
    );
    assert_eq!(
        cancellations,
        vec![
            ("127.0.0.1".to_owned(), u32::from(fixed.bind_port)),
            ("127.0.0.1".to_owned(), u32::from(fixed.bind_port)),
        ]
    );
}

/// The result of the dynamic port after cancellation is unknown. The same peer cannot re-establish the pending reception of the old channel. The setup lease is ultimately reclaimed.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_dynamic_remote_forward_closes_setup_lease() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_remote_forward: true,
        remote_forward_first_request_delay: std::time::Duration::from_millis(150),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let lease = open_tunnel_lease(&server).await;
    let cancel = CancellationToken::new();
    let request_lease = lease.clone();
    let request_cancel = cancel.clone();
    let request_task = tokio::spawn(async move {
        request_lease
            .request_remote_forward(
                RemoteForwardRequest {
                    bind_host: "127.0.0.1".to_owned(),
                    bind_port: 0,
                },
                request_cancel,
            )
            .await
    });
    wait_for_counter(&server.remote_forward_request_count, 1).await;
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), request_task)
        .await
        .expect("cancelled request returns promptly")
        .expect("request task does not panic");
    let error = result
        .err()
        .expect("cancelled request is not published as a listener");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    let retry_error = lease
        .request_remote_forward(
            RemoteForwardRequest {
                bind_host: "127.0.0.1".to_owned(),
                bind_port: 0,
            },
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("unknown dynamic result blocks a new pending slot on this peer");
    assert_eq!(
        retry_error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    assert_eq!(
        retry_error.public_message(),
        "此前动态转发建立结果未知，请关闭此连接并重新连接后重试"
    );
    assert_eq!(
        server.remote_forward_request_count.load(Ordering::Relaxed),
        1,
        "blocked retry must not create another remote listener"
    );

    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "cancelled dynamic remote-forward setup complete",
        )
        .await
        .expect("failed setup closes its dedicated SSH lease");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// After a fixed application is canceled, only the ACK for cancellation is retained to allow port
/// reuse. Even if the cleanup is successful, the original cancelation must be returned instead of
/// releasing the listener. Requests and cancellations are driven within the same scope to avoid
/// leaving unresolved request tasks after the test watchdog discards the JoinHandle.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_fixed_remote_forward_reuses_port_only_after_cancel_ack() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_remote_forward: true,
        remote_forward_first_request_delay: std::time::Duration::from_millis(500),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let lease = open_tunnel_lease(&server).await;
    let request = RemoteForwardRequest {
        bind_host: "127.0.0.1".to_owned(),
        bind_port: 30_473,
    };
    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(
        lease.request_remote_forward(request.clone(), cancel.clone()),
        async {
            wait_for_counter(&server.remote_forward_request_count, 1).await;
            cancel.cancel();
        }
    );
    let error = result
        .err()
        .expect("cancelled setup never publishes a listener");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    let mut listener = lease
        .request_remote_forward(request.clone(), CancellationToken::new())
        .await
        .expect("confirmed cancellation releases the fixed port for retry");
    listener.close().await.expect("retried listener cancels");
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "cancelled fixed remote-forward retry complete",
        )
        .await
        .expect("both setup and retry share a fully joined SSH owner");
    wait_for_all_fixture_connections_closed(&server).await;
    let request_count = server.remote_forward_request_count.load(Ordering::Relaxed);
    let cancellations = server
        .remote_forward_cancellations
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    server.shutdown().await;
    assert_eq!(request_count, 2);
    assert_eq!(
        cancellations,
        vec![
            ("127.0.0.1".to_owned(), u32::from(request.bind_port)),
            ("127.0.0.1".to_owned(), u32::from(request.bind_port)),
        ]
    );
}

/// Waiting for the second PTY input marker to arrive, ensuring that the channel is still available after the sibling lease is terminated.
///
/// @author kongweiguang
async fn wait_for_terminal_marker(server: &SshServerFixture, marker: &[u8]) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let captured = server
                .terminal_input
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            if captured
                .windows(marker.len())
                .any(|window| window == marker)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("terminal marker reaches the SSH fixture");
}

/// The randomly generated nonce after authentication distinguishes between Bash, Zsh, Fish, and PowerShell. It cannot infer the shell type based on Posix conventions.
#[tokio::test]
async fn authenticated_probe_distinguishes_supported_shells() {
    let cases = [
        (RemoteShellKind::Bash, RemoteShellDialect::Posix),
        (RemoteShellKind::Zsh, RemoteShellDialect::Posix),
        (RemoteShellKind::Fish, RemoteShellDialect::Fish),
        (RemoteShellKind::PowerShell, RemoteShellDialect::PowerShell),
    ];
    for (expected_kind, expected_dialect) in cases {
        let server = SshServerFixture::spawn(SshServerOptions {
            shell_probe_kind: expected_kind,
            ..SshServerOptions::default()
        })
        .await
        .expect("loopback server starts");
        let (mut profile, credentials) = password_setup(&server);
        profile.shell_dialect = RemoteShellDialect::Unknown;
        let host_id = profile.host_id.clone();
        let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
        let service = connection_service(profile, credentials, known_hosts);
        let lease = service
            .connect(
                host_id,
                ConnectionIntent::Terminal,
                CancellationToken::new(),
            )
            .await
            .expect("trusted SSH connection and bounded probe succeed");

        assert_eq!(lease.shell_kind(), expected_kind);
        assert_eq!(lease.shell_dialect(), expected_dialect);
        lease
            .close_until(
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
                "shell probe test complete",
            )
            .await
            .expect("all ssh tasks close within one deadline");
        server.shutdown().await;
    }
}

/// When the POSIX probe takes more than 1 second under public network connections or reconnect jitter conditions, Bash should still be recognized. It cannot be downgraded to a non-integrated shell due to a timeout.
///
/// @author kongweiguang
#[tokio::test]
async fn shell_probe_tolerates_wan_latency_beyond_one_second() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        shell_probe_delay: std::time::Duration::from_millis(1_200),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");

    assert_eq!(lease.shell_kind(), RemoteShellKind::Bash);
    assert_eq!(lease.shell_dialect(), RemoteShellDialect::Posix);
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "slow shell probe test complete",
        )
        .await
        .expect("all ssh tasks close within one deadline");
    server.shutdown().await;
}

/// When the output of the non-interactive shell startup script exceeds 512 bytes, but remains within the bounded limit, the nonce marker on the individual lines should still be extracted correctly.
///
/// @author kongweiguang
#[tokio::test]
async fn shell_probe_tolerates_startup_chatter_beyond_512_bytes() {
    let mut stdout_prefix = vec![b'B'; 600];
    stdout_prefix.push(b'\n');
    let stderr_prefix = vec![b'E'; 600];
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        shell_probe_stdout_prefix: stdout_prefix,
        shell_probe_stderr_prefix: stderr_prefix,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");

    assert_eq!(lease.shell_kind(), RemoteShellKind::Bash);
    assert_eq!(lease.shell_dialect(), RemoteShellDialect::Posix);
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "verbose shell probe test complete",
        )
        .await
        .expect("all ssh tasks close within one deadline");
    server.shutdown().await;
}

/// When the server sends Success, Marker, ExitStatus(0), and EOF, but fails to send Close in time, the client should take proactive action to complete the cleanup and identify the shell.
///
/// @author kongweiguang
#[tokio::test]
async fn shell_probe_completes_on_exit_and_eof_without_waiting_for_remote_close() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        shell_probe_omit_close: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");

    assert_eq!(lease.shell_kind(), RemoteShellKind::Bash);
    assert_eq!(lease.shell_dialect(), RemoteShellDialect::Posix);
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "eof-without-close shell probe test complete",
        )
        .await
        .expect("all ssh tasks close within one deadline");
    server.shutdown().await;
}

/// Even when malicious or abnormal remote devices produce amounts of data that exceed the upper limit of the buffer capacity during the detection phase, the detection process must be terminated immediately, and the security level must be lowered accordingly. Infinite buffering is not allowed.
///
/// @author kongweiguang
#[tokio::test]
async fn shell_probe_still_enforces_bounded_output_limit() {
    let mut stdout_prefix = vec![b'X'; 20 * 1024];
    stdout_prefix.push(b'\n');
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        shell_probe_stdout_prefix: stdout_prefix,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection still falls back safely");

    assert_eq!(lease.shell_kind(), RemoteShellKind::Unknown);
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "bounded shell probe test complete",
        )
        .await
        .expect("all ssh tasks close within one deadline");
    server.shutdown().await;
}

/// The proxy-UUID scope generated by the application storage tool must be verified through the production SSH route, and must also reach the same vault resolver.
#[tokio::test]
async fn generated_proxy_scope_reaches_runtime_credential_resolver() {
    let host_id = HostId::new();
    let scope = format!("proxy-{}", uuid::Uuid::new_v4().simple());
    let reference = CredentialReference::new(
        CredentialKind::parse("proxy-host").expect("proxy kind is valid"),
        host_id.clone(),
        CredentialScope::parse(&scope).expect("generated transaction scope is valid"),
        CredentialMaterial::Password,
    )
    .expect("application-compatible typed proxy ref is valid")
    .reference()
    .clone();
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password(reference.as_str(), "test proxy secret");

    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback ephemeral port is available");
    let proxy_port = proxy_listener
        .local_addr()
        .expect("loopback endpoint is readable")
        .port();
    let proxy_accept = tokio::spawn(async move {
        let (stream, _) = proxy_listener
            .accept()
            .await
            .expect("test proxy accepts the resolved connection");
        drop(stream);
    });

    let mut profile = HostConnectionProfile {
        host_id: host_id.clone(),
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "target.example".to_owned(),
            port: 22,
            username: "target-user".to_owned(),
        },
        authentication: Some(SshAuthentication::Agent),
        rdp_password: None,
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Unknown,
        connect_timeout_ms: 1_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    };
    profile.route.proxy = Some(ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: "127.0.0.1".to_owned(),
            port: proxy_port,
            username: "proxy-user".to_owned(),
        },
        password: Some(reference),
    });
    let service = connection_service(
        profile,
        credentials.clone(),
        Arc::new(TestKnownHostsRepository::default()),
    );

    let error = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("test proxy rejects the route after credential resolution");
    proxy_accept
        .await
        .expect("loopback proxy accept task completes");
    assert_eq!(
        credentials.resolve_count.load(Ordering::Relaxed),
        1,
        "the route validator accepts the generated scope and invokes the shared resolver"
    );
    assert!(matches!(error, AppError::Infrastructure { .. }));
}

/// The cancelation of the expired closure period will first cancel the underlying transport. The next attempt must be successful; it is not allowed to ignore a cleanup error and then confirm it later.
#[tokio::test]
async fn expired_lease_close_cancels_transport_and_later_call_joins() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("trusted SSH connection succeeds");

    let error = lease
        .close_until(tokio::time::Instant::now(), "expired close test")
        .await
        .expect_err("an already expired deadline is reported");
    assert!(matches!(error, AppError::Timeout { .. }));
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "retry join after expired close",
        )
        .await
        .expect("the first retry joins the retained locally cancelled transport");
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "confirm joined close",
        )
        .await
        .expect("closed state is set only after Handle completion");
    server.shutdown().await;
}

/// The exec command can only be used once to initiate the hook for those shells that have been confirmed. PTYs do not carry any initialization scripts. Even after the connection expires, the join owner remains intact.
///
/// @author kongweiguang
#[tokio::test]
async fn detected_zsh_fish_and_powershell_receive_their_shell_hook() {
    let cases = [
        (
            RemoteShellKind::Zsh,
            RemoteShellDialect::Posix,
            b"zsh -l -i".as_slice(),
        ),
        (
            RemoteShellKind::Fish,
            RemoteShellDialect::Fish,
            b"fish --login --interactive --init-command".as_slice(),
        ),
        (
            RemoteShellKind::PowerShell,
            RemoteShellDialect::PowerShell,
            b"$__kerminal_args = @('-NoLogo', '-NoExit', '-Command', $__kerminal_child_command)"
                .as_slice(),
        ),
    ];
    for (shell_kind, dialect, expected_startup) in cases {
        let server = SshServerFixture::spawn(SshServerOptions {
            shell_probe_kind: shell_kind,
            ..SshServerOptions::default()
        })
        .await
        .expect("loopback server starts");
        let (mut profile, credentials) = password_setup(&server);
        profile.shell_dialect = RemoteShellDialect::Unknown;
        let host_id = profile.host_id.clone();
        let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
        let service = connection_service(profile, credentials, known_hosts);
        let lease = service
            .connect(
                host_id,
                ConnectionIntent::Terminal,
                CancellationToken::new(),
            )
            .await
            .expect("trusted SSH connection succeeds");
        let terminal = lease
            .open_terminal(
                TerminalOpenRequest {
                    term: "xterm-256color".to_owned(),
                    size: TerminalSize::default(),
                    environment: BTreeMap::new(),
                    command: None,
                    program: None,
                    args: Vec::new(),
                    working_directory: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("PTY and interactive shell exec are acknowledged");
        assert_eq!(terminal.shell_dialect, dialect);
        assert!(terminal.shell_integration_enabled);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                terminal.control.wait_exit(),
            )
            .await
            .is_err()
        );
        let matching_exec_count = server
            .exec_commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .filter(|command| {
                command
                    .windows(expected_startup.len())
                    .any(|window| window == expected_startup)
            })
            .count();
        assert_eq!(
            matching_exec_count, 1,
            "shell startup uses exactly one exec"
        );
        assert!(
            server
                .terminal_input
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "shell hook initialization must not enter PTY stdin"
        );
        let expired = terminal
            .control
            .close_until(tokio::time::Instant::now())
            .await
            .expect_err("expired PTY deadline cancels the read pump but retains its join owner");
        assert!(matches!(expired, AppError::Timeout { .. }));
        terminal
            .control
            .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
            .await
            .expect("retry sends channel close and joins the retained reader task");
        drop(terminal);
        lease
            .close_until(
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
                "shell hook test complete",
            )
            .await
            .expect("parent SSH task joins");
        server.shutdown().await;
    }
}

/// Structured commands use a fixed payload. The test only verifies the transport events, without relying on the server-side shell.
fn exec_request() -> ExecRequest {
    ExecRequest {
        program: "fixture-command".to_owned(),
        args: vec!["argument with spaces".to_owned()],
        environment: BTreeMap::new(),
        working_directory: None,
    }
}

/// It has been confirmed through the independent SFTP channel that ExtendedData data does not get mixed up with the bytes read via the SFTP protocol.
#[tokio::test]
async fn sftp_subsystem_discards_stderr_and_preserves_initial_protocol_bytes() {
    let server = SshServerFixture::spawn(SshServerOptions {
        sftp_setup_stdout: b"sftp-protocol-packet".to_vec(),
        sftp_setup_stderr: b"diagnostic-only".to_vec(),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Sftp, CancellationToken::new())
        .await
        .expect("trusted SSH connection succeeds");
    let mut channel = lease
        .open_sftp(
            OpenSftpRequest {
                lane: ChannelLane::Bulk,
            },
            CancellationToken::new(),
        )
        .await
        .expect("SFTP subsystem accepted");
    let mut actual = vec![0; b"sftp-protocol-packet".len()];
    channel
        .read_exact(&mut actual)
        .await
        .expect("protocol preface is readable");
    assert_eq!(actual, b"sftp-protocol-packet");
    drop(channel);
    lease.close("test complete").await.expect("lease closes");
    server.shutdown().await;
}

/// The unknown host no longer blocks the connection: The host is automatically trusted during the handshake process, and the information is written to known_hosts. Authentication is performed only once.
#[tokio::test]
async fn unknown_host_key_is_auto_trusted_and_connection_continues() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let endpoint = profile.endpoint.clone();
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    let service = connection_service(profile, credentials.clone(), known_hosts.clone());

    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("unknown host key is trusted automatically");

    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "credentials are resolved once, after the automatic trust decision"
    );
    assert_eq!(
        known_hosts
            .inspect(&endpoint, &observed_identity(&server))
            .await
            .expect("inspect automatically recorded key"),
        HostKeyStatus::Known,
        "the observed host key is recorded before authentication"
    );
    lease.close("unknown host key test complete").await.ok();
    server.shutdown().await;
}

/// When the fingerprint changes, the system will automatically replace the old key and continue the connection. No longer will interruptions occur due to changes in the host key.
#[tokio::test]
async fn changed_host_key_is_replaced_and_connection_continues() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let endpoint = profile.endpoint.clone();
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    known_hosts.trust_fingerprint(&endpoint, "ecdsa-sha2-nistp256", "SHA256:previous-host-key");
    let service = connection_service(profile, credentials.clone(), known_hosts.clone());

    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("changed host key is replaced instead of blocking");

    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "credentials are resolved once after the replacement decision"
    );
    assert_eq!(
        known_hosts
            .inspect(&endpoint, &observed_identity(&server))
            .await
            .expect("inspect replaced key"),
        HostKeyStatus::Known
    );
    let stale_identity = HostKeyIdentity {
        algorithm: "ecdsa-sha2-nistp256".to_owned(),
        fingerprint_sha256: "SHA256:previous-host-key".to_owned(),
        public_key_openssh: String::new(),
    };
    assert!(
        matches!(
            known_hosts
                .inspect(&endpoint, &stale_identity)
                .await
                .expect("inspect previous key"),
            HostKeyStatus::Changed { .. }
        ),
        "the previous fingerprint must be replaced, not retained as known"
    );
    lease.close("changed host key test complete").await.ok();
    server.shutdown().await;
}

/// Keys stored in the read-only `known_hosts` file are allowed to pass directly, without any attempt to write them down.
#[tokio::test]
async fn read_only_known_hosts_allows_a_known_key() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let endpoint = profile.endpoint.clone();
    let known_hosts = Arc::new(ReadOnlyKnownHostsRepository::new());
    known_hosts.seed_fingerprint(&endpoint, &server.fingerprint_sha256);
    let service = connection_service(profile, credentials.clone(), known_hosts.clone());

    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("known key connects without write access");

    assert_eq!(known_hosts.trust_attempts.load(Ordering::Relaxed), 0);
    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    lease.close("read-only known host test complete").await.ok();
    server.shutdown().await;
}

/// If the write operation fails, only the log will be recorded. For hosts that are unknown, the handshake and authentication processes still proceed as normal.
#[tokio::test]
async fn read_only_known_hosts_unknown_key_is_fail_open() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let endpoint = profile.endpoint.clone();
    let known_hosts = Arc::new(ReadOnlyKnownHostsRepository::new());
    let service = connection_service(profile, credentials.clone(), known_hosts.clone());

    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("unknown key still connects when the recording write fails");

    assert_eq!(
        known_hosts.trust_attempts.load(Ordering::Relaxed),
        1,
        "the failed best-effort write is attempted exactly once per handshake"
    );
    assert_eq!(
        known_hosts
            .inspect(&endpoint, &observed_identity(&server))
            .await
            .expect("inspect unchanged read-only fixture"),
        HostKeyStatus::Unknown,
        "a failed write must not fabricate a trust record"
    );
    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    lease
        .close("read-only unknown host test complete")
        .await
        .ok();
    server.shutdown().await;
}

/// If the write operation fails, only the log will be recorded. The host still completes the handshake and authentication processes.
#[tokio::test]
async fn read_only_known_hosts_changed_key_is_fail_open() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let endpoint = profile.endpoint.clone();
    let known_hosts = Arc::new(ReadOnlyKnownHostsRepository::new());
    known_hosts.seed_fingerprint(&endpoint, "SHA256:previous-host-key");
    let service = connection_service(profile, credentials.clone(), known_hosts.clone());

    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("changed key still connects when the recording write fails");

    assert_eq!(known_hosts.trust_attempts.load(Ordering::Relaxed), 1);
    assert!(
        matches!(
            known_hosts
                .inspect(&endpoint, &observed_identity(&server))
                .await
                .expect("inspect unchanged read-only fixture"),
            HostKeyStatus::Changed { .. }
        ),
        "the read-only fixture must retain the previous fingerprint"
    );
    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    lease
        .close("read-only changed host test complete")
        .await
        .ok();
    server.shutdown().await;
}

/// If the network disconnects before the key exchange is completed, a common SSH error should be reported instead of being disguised as a host_key_*.
#[tokio::test]
async fn network_failure_is_not_classified_as_host_key_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("raw listener binds");
    let address = listener.local_addr().expect("raw listener address");
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept test client");
        drop(stream);
    });
    let credential_ref = CredentialRef::new("test:password").expect("static ref is valid");
    let profile = HostConnectionProfile {
        host_id: HostId::new(),
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: address.ip().to_string(),
            port: address.port(),
            username: "kerminal".to_owned(),
        },
        authentication: Some(SshAuthentication::Password {
            secret: credential_ref,
        }),
        rdp_password: None,
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Posix,
        connect_timeout_ms: 2_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    };
    let host_id = profile.host_id.clone();
    let credentials = Arc::new(TestCredentialResolver::default());
    let service = connection_service(
        profile,
        credentials.clone(),
        Arc::new(TestKnownHostsRepository::default()),
    );

    let error = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("closed listener fails the handshake");

    assert_eq!(
        error.public_code(),
        PublicErrorCode::Infrastructure,
        "a network KEX failure must keep its generic SSH classification"
    );
    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "a failed handshake must not reach credential resolution"
    );
    accept.await.expect("listener task completes");
}

/// If cancellation is required before the connection begins, the attempt to establish the connection must be terminated before obtaining the password and performing network-related operations.
#[tokio::test]
async fn cancelled_connection_does_not_resolve_credentials() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials.clone(), known_hosts);
    let cancel = CancellationToken::new();
    cancel.cancel();

    let result = service
        .connect(host_id, ConnectionIntent::Exec, cancel)
        .await;

    assert!(matches!(result, Err(AppError::Cancelled { .. })));
    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    server.shutdown().await;
}

/// After the connection is established, both password verification and public key authentication can be performed using the runtime credentials adapter.
#[tokio::test]
async fn password_and_private_key_authentication_complete_over_russh() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");

    let (password_profile, password_credentials) = password_setup(&server);
    let password_host_id = password_profile.host_id.clone();
    let password_known_hosts = trusted_known_hosts(&server, &password_profile.endpoint);
    let password_service =
        connection_service(password_profile, password_credentials, password_known_hosts);
    let password_lease = password_service
        .connect(
            password_host_id,
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("password authentication succeeds");
    password_lease
        .close("password test complete")
        .await
        .expect("password lease closes");

    let credential_ref = CredentialRef::new("test:private-key").expect("static ref is valid");
    let key_profile = profile_for(
        &server,
        RemoteProtocol::Ssh,
        SshAuthentication::PrivateKey {
            path: None,
            secret: Some(credential_ref),
            passphrase: None,
        },
    );
    let key_host_id = key_profile.host_id.clone();
    let key_credentials = Arc::new(TestCredentialResolver::default());
    key_credentials.insert_private_key(
        "test:private-key",
        &support::ssh_harness::test_client_private_key(),
    );
    let key_known_hosts = trusted_known_hosts(&server, &key_profile.endpoint);
    let key_service = connection_service(key_profile, key_credentials, key_known_hosts);
    let key_lease = key_service
        .connect(
            key_host_id,
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("private-key authentication succeeds");
    key_lease
        .close("private key test complete")
        .await
        .expect("key lease closes");
    server.shutdown().await;
}

/// The fixture covers both RSA private key sources, namely Vault and files. Authentication is
/// performed only on peers that support rsa-sha2-512. This fixture can verify signatures using both
/// SHA-1 and SHA-2. Therefore, this use case merely demonstrates that the key loading and
/// authentication processes are functional after combining the two sources. Whether the actual
/// signature algorithm is used is determined by the unit tests of the agent protocol assertion.
///
/// @author kongweiguang
#[tokio::test]
async fn rsa_private_key_sources_authenticate_against_sha2_advertising_server() {
    let server = SshServerFixture::spawn(SshServerOptions {
        preferred_key_algorithms: Some(vec![
            russh::keys::Algorithm::Ecdsa {
                curve: russh::keys::EcdsaCurve::NistP256,
            },
            russh::keys::Algorithm::Rsa {
                hash: Some(russh::keys::HashAlg::Sha512),
            },
        ]),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");

    let rsa_key = support::ssh_test_keys::test_rsa_private_key();

    let vault_ref = CredentialRef::new("test:rsa-vault-key").expect("static ref is valid");
    let vault_profile = profile_for(
        &server,
        RemoteProtocol::Ssh,
        SshAuthentication::PrivateKey {
            path: None,
            secret: Some(vault_ref),
            passphrase: None,
        },
    );
    let vault_host_id = vault_profile.host_id.clone();
    let vault_credentials = Arc::new(TestCredentialResolver::default());
    vault_credentials.insert_private_key("test:rsa-vault-key", &rsa_key);
    let vault_known_hosts = trusted_known_hosts(&server, &vault_profile.endpoint);
    let vault_service = connection_service(vault_profile, vault_credentials, vault_known_hosts);
    let vault_lease = vault_service
        .connect(
            vault_host_id,
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("RSA Vault private-key authentication succeeds");
    vault_lease
        .close("RSA vault key test complete")
        .await
        .expect("vault key lease closes");

    let directory = tempfile::tempdir().expect("create isolated key directory");
    let key_path = directory.path().join("id_rsa");
    std::fs::write(&key_path, &rsa_key).expect("write RSA fixture key");
    let file_profile = profile_for(
        &server,
        RemoteProtocol::Ssh,
        SshAuthentication::PrivateKey {
            path: Some(key_path),
            secret: None,
            passphrase: None,
        },
    );
    let file_host_id = file_profile.host_id.clone();
    let file_known_hosts = trusted_known_hosts(&server, &file_profile.endpoint);
    let file_service = connection_service(
        file_profile,
        Arc::new(TestCredentialResolver::default()),
        file_known_hosts,
    );
    let file_lease = file_service
        .connect(
            file_host_id,
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("RSA file private-key authentication succeeds");
    file_lease
        .close("RSA file key test complete")
        .await
        .expect("file key lease closes");
    server.shutdown().await;
}

/// Load the Ed25519 and ECDSA P-256 private keys in OpenSSH format as files, and verify that common
/// client algorithms can complete the entire handshake and public-key authentication. The existing
/// use cases only cover RSA-based vault/file sources. These two types of keys use different
/// signature algorithms, so they must be regressed on actual Russh peers separately.
///
/// @author kongweiguang
#[tokio::test]
async fn common_openssh_private_key_algorithms_authenticate_over_russh() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let cases = [
        (
            "ed25519",
            support::ssh_test_keys::test_ed25519_private_key(),
        ),
        (
            "ecdsa-p256",
            support::ssh_test_keys::test_ecdsa_p256_private_key(),
        ),
    ];
    for (name, key_bytes) in cases {
        let directory = tempfile::tempdir().expect("create isolated key directory");
        let key_path = directory.path().join(format!("id_{name}"));
        std::fs::write(&key_path, &key_bytes).expect("write OpenSSH fixture key");
        let profile = profile_for(
            &server,
            RemoteProtocol::Ssh,
            SshAuthentication::PrivateKey {
                path: Some(key_path),
                secret: None,
                passphrase: None,
            },
        );
        let host_id = profile.host_id.clone();
        let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
        let service = connection_service(
            profile,
            Arc::new(TestCredentialResolver::default()),
            known_hosts,
        );
        let lease = service
            .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
            .await
            .unwrap_or_else(|error| {
                panic!("{name} private-key authentication must succeed: {error:?}")
            });
        lease
            .close_until(
                tokio::time::Instant::now() + std::time::Duration::from_secs(2),
                "common key algorithm test complete",
            )
            .await
            .expect("common key lease closes");
    }
    server.shutdown().await;
}

/// Isolated resolver that covers the password and OpenSSH private key: The “key” and “passphrase”
/// are separated into separate entries, similar to the resolution granularity used in product
/// vaults. This allows for retrying the process after a user corrects the password, without
/// requiring any changes to the profile settings.
struct PassphraseCredentialResolver {
    key: Vec<u8>,
    passphrase: StdMutex<String>,
    resolve_count: AtomicUsize,
}

impl PassphraseCredentialResolver {
    /// First, hold an incorrect password in mind, so that the first connection attempt from the same service will fail to proceed to the actual decryption step.
    ///
    /// @author kongweiguang
    fn new(key: Vec<u8>, passphrase: &str) -> Arc<Self> {
        Arc::new(Self {
            key,
            passphrase: StdMutex::new(passphrase.to_owned()),
            resolve_count: AtomicUsize::new(0),
        })
    }

    /// Simulates a user correcting the password in the secret store. Only the running state secret is modified, without affecting any profile or cryptographic parameters.
    ///
    /// @author kongweiguang
    fn set_passphrase(&self, passphrase: &str) {
        *self
            .passphrase
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = passphrase.to_owned();
    }
}

#[async_trait::async_trait]
impl CredentialResolver for PassphraseCredentialResolver {
    /// Each authentication process requires re-parsing of the key and passphrase. This ensures that retries do not use the same credentials that failed in previous attempts.
    ///
    /// @author kongweiguang
    async fn resolve(
        &self,
        reference: &kerminal_domain::connections::CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        self.resolve_count.fetch_add(1, Ordering::Relaxed);
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("test credential resolution cancelled"));
        }
        match reference.as_str() {
            "test:encrypted-private-key" => Ok(ResolvedCredential::PrivateKey(Zeroizing::new(
                self.key.clone(),
            ))),
            "test:key-passphrase" => Ok(ResolvedCredential::KeyPassphrase(Zeroizing::new(
                self.passphrase
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone(),
            ))),
            _ => Err(AppError::not_found("unexpected test credential reference")),
        }
    }
}

/// The password and private key must be decrypted through the product `KeyPassphrase` branch first.
/// An incorrect password will only cause this authentication to fail. After the user corrects the
/// password, reconnection to the same service must be successful. This proves that any failed
/// attempts have been fully reclaimed, and the secret key is re-obtained for each authentication.
///
/// @author kongweiguang
#[tokio::test]
async fn passphrase_private_key_retries_after_wrong_passphrase() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let key_ref = CredentialRef::new("test:encrypted-private-key").expect("static ref is valid");
    let passphrase_ref = CredentialRef::new("test:key-passphrase").expect("static ref is valid");
    let profile = profile_for(
        &server,
        RemoteProtocol::Ssh,
        SshAuthentication::PrivateKey {
            path: None,
            secret: Some(key_ref),
            passphrase: Some(passphrase_ref),
        },
    );
    let host_id = profile.host_id.clone();
    let credentials = PassphraseCredentialResolver::new(
        support::ssh_test_keys::test_passphrase_private_key(),
        "wrong-passphrase",
    );
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials.clone(), known_hosts);

    let error = service
        .connect(
            host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("a wrong key passphrase must fail the authentication attempt");
    assert!(
        matches!(error, AppError::Infrastructure { .. }),
        "a key that cannot be decrypted is a local credential failure, not an auth rejection"
    );
    assert_eq!(
        credentials.resolve_count.load(Ordering::Relaxed),
        2,
        "the failed attempt resolves the key and passphrase exactly once"
    );
    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        1,
        "the failed attempt still completes a real handshake before decryption"
    );

    credentials.set_passphrase(support::ssh_test_keys::TEST_KEY_PASSPHRASE);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("the same service connects after the passphrase is corrected");
    assert_eq!(
        credentials.resolve_count.load(Ordering::Relaxed),
        4,
        "the retry resolves a fresh key and passphrase instead of reusing the failure"
    );
    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        2,
        "the retry opens a new peer after the failed attempt is cleaned up"
    );
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "passphrase retry test complete",
        )
        .await
        .expect("passphrase-protected lease closes");
    server.shutdown().await;
}

/// Single-hop routing must go through the authenticated gateway via a direct-tcpip channel to reach the target. The target host key is automatically trusted, and any records made during the process are retained without any separate blocking measures taken.
#[tokio::test]
async fn jump_host_routes_exec_over_authenticated_direct_tcpip_channel() {
    let jump_server = SshServerFixture::spawn(SshServerOptions {
        allow_direct_tcpip: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("jump server starts");
    let target_server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("target server starts");
    let (mut profile, credentials) = password_setup(&target_server);
    let jump_secret = CredentialRef::new("test:jump-password").expect("static ref is valid");
    credentials.insert_password("test:jump-password", "test-password");
    profile.route.jump_hosts.push(SshJumpHost {
        endpoint: HostEndpoint {
            host: "127.0.0.1".to_owned(),
            port: jump_server.address.port(),
            username: "kerminal".to_owned(),
        },
        authentication: SshAuthentication::Password {
            secret: jump_secret,
        },
    });
    let host_id = profile.host_id.clone();
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    known_hosts.trust_fingerprint(
        &HostEndpoint {
            host: "127.0.0.1".to_owned(),
            port: jump_server.address.port(),
            username: "kerminal".to_owned(),
        },
        "ecdsa-sha2-nistp256",
        &jump_server.fingerprint_sha256,
    );
    known_hosts.trust_fingerprint(
        &profile.endpoint,
        "ecdsa-sha2-nistp256",
        &target_server.fingerprint_sha256,
    );
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("jump route connects to target");
    let mut command = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("target exec channel opens");
    let mut events = Vec::new();
    while let Some(event) = command
        .next_event()
        .await
        .expect("target event read succeeds")
    {
        events.push(event);
    }
    assert!(events.contains(&CommandEvent::Stdout(b"fixture-stdout".to_vec())));
    assert!(events.contains(&CommandEvent::Exited {
        code: Some(7),
        signal: None,
    }));
    command.close().await.expect("target channel closes");
    lease.close("jump route test complete").await.ok();
    target_server.shutdown().await;
    jump_server.shutdown().await;
}

/// The exec stream returns independent stdout/stderr/exit status. Explicitly closing the PTY does not trigger reconnection, and the shared lease remains available.
///
/// @author kongweiguang
#[tokio::test]
async fn exec_reports_streams_and_exit_without_closing_parent_lease() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");

    let terminal = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("PTY and shell requests are accepted");
    assert_eq!(terminal.shell_dialect, RemoteShellDialect::Posix);
    assert!(terminal.shell_integration_enabled);
    let captured_startup = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let startup = server
                .exec_commands
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .iter()
                .find(|command| {
                    command
                        .windows(b"bash --posix --login -i".len())
                        .any(|window| window == b"bash --posix --login -i")
                })
                .cloned();
            if let Some(startup) = startup {
                break startup;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("login shell startup is sent on the exec channel");
    assert!(
        captured_startup
            .windows(b"ENV=\"$__kerminal_dir/bash-env\" bash --posix --login -i".len())
            .any(|window| window == b"ENV=\"$__kerminal_dir/bash-env\" bash --posix --login -i")
    );
    assert!(
        server
            .terminal_input
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty(),
        "startup scripts must never be written to PTY stdin"
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            terminal.control.wait_exit(),
        )
        .await
        .is_err(),
        "an active interactive shell must not receive a fabricated timeout exit"
    );
    terminal
        .control
        .close()
        .await
        .expect("only the PTY channel closes");
    let terminal_exit = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.control.wait_exit(),
    )
    .await
    .expect("explicit channel close resolves wait_exit")
    .expect("confirmed local close returns an unknown process exit");
    assert_eq!(
        terminal_exit,
        SessionExitStatus {
            code: None,
            signal: None,
            success: false,
        }
    );
    drop(terminal);

    let mut command = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("new exec channel opens after PTY close");
    let mut events = Vec::new();
    while let Some(event) = command.next_event().await.expect("event read succeeds") {
        events.push(event);
    }
    assert!(events.contains(&CommandEvent::Stdout(b"fixture-stdout".to_vec())));
    assert!(events.contains(&CommandEvent::Stderr(b"fixture-stderr".to_vec())));
    assert!(events.contains(&CommandEvent::Exited {
        code: Some(7),
        signal: None,
    }));
    command.close().await.expect("exec channel closes");
    lease
        .close("exec test complete")
        .await
        .expect("lease closes");
    server.shutdown().await;
}

/// In cases where there is no ExitStatus/ExitSignal, a remote channel close must be categorized as
/// a “typed disconnect”. After receiving confirmation from the actual channel endpoint, the writer
/// can safely shut down and close the channel. However, it is still necessary to rejoin the reader
/// and release the exclusive lease.
///
/// @author kongweiguang
#[tokio::test]
async fn unexpected_remote_pty_close_without_exit_status_is_retryable() {
    let server = SshServerFixture::spawn(SshServerOptions {
        close_shell_without_exit_status: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");
    let mut terminal = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("PTY and shell requests are accepted before the server closes it");

    let error = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.control.wait_exit(),
    )
    .await
    .expect("remote channel close is observed")
    .expect_err("remote close without exit status is an error");
    assert!(error.is_retryable_remote_disconnect());
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Infrastructure,
        "retryability stays internal and does not change the MCP error code"
    );
    assert!(std::error::Error::source(&error).is_some());

    let mut drained_output = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.reader.read_to_end(&mut drained_output),
    )
    .await
    .expect("reader consumes the actual remote channel close")
    .expect("reader drain completes");
    terminal
        .writer
        .shutdown()
        .await
        .expect("typed channel end makes only writer shutdown idempotent");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    terminal
        .control
        .close_until(deadline)
        .await
        .expect("confirmed remote disconnect skips dead-channel Close and joins its reader");
    lease
        .close_until(deadline, "unexpected PTY close test complete")
        .await
        .expect("the SSH lease is released");
    server.shutdown().await;
}

/// The real ExitStatus continues to maintain the normal exit classification. Only after encountering the channel end can we skip over those situations where the writer fails to shut down properly, or when the Close operation is performed multiple times.
///
/// @author kongweiguang
#[tokio::test]
async fn remote_exit_status_is_preserved_without_retryable_disconnect() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");
    let mut terminal = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: Some("fixture normal command".to_owned()),
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("PTY exec request is accepted");

    let status = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.control.wait_exit(),
    )
    .await
    .expect("fixture sends an exit status")
    .expect("actual remote exit status is not converted into a disconnect error");
    assert_eq!(status.code, Some(7));
    assert!(!status.success);
    let mut drained_output = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.reader.read_to_end(&mut drained_output),
    )
    .await
    .expect("normal exit eventually closes the remote PTY channel")
    .expect("normal exit output drains");
    terminal
        .writer
        .shutdown()
        .await
        .expect("confirmed normal channel end makes writer shutdown idempotent");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    terminal
        .control
        .close_until(deadline)
        .await
        .expect("normal exit skips a second Close and joins the reader");
    lease
        .close_until(deadline, "remote exit status test complete")
        .await
        .expect("the SSH lease is released");
    server.shutdown().await;
}

/// The real ExitSignal continues to maintain the normal exit process. Only after reading the channel’s end can we skip over those dead writers and repeated closes.
///
/// @author kongweiguang
#[tokio::test]
async fn remote_exit_signal_is_preserved_without_retryable_disconnect() {
    let server = SshServerFixture::spawn(SshServerOptions {
        send_shell_exit_signal: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");
    let mut terminal = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("PTY and shell requests are accepted");

    let status = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.control.wait_exit(),
    )
    .await
    .expect("fixture sends an exit signal")
    .expect("actual remote exit signal is not converted into a disconnect error");
    assert_eq!(status.code, None);
    assert!(status.signal.is_some());
    assert!(!status.success);
    let mut drained_output = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        terminal.reader.read_to_end(&mut drained_output),
    )
    .await
    .expect("ExitSignal is followed by actual remote channel close")
    .expect("exit-signal output drains");
    terminal
        .writer
        .shutdown()
        .await
        .expect("confirmed ExitSignal channel end makes writer shutdown idempotent");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    terminal
        .control
        .close_until(deadline)
        .await
        .expect("ExitSignal close ACK joins its reader without a second Close");
    lease
        .close_until(deadline, "remote exit signal test complete")
        .await
        .expect("the SSH lease is released");
    server.shutdown().await;
}

/// When the entire accepted TCP connection is terminated, the connection is only truly closed after a successful attempt at joining using the Russh Handle. Immediately thereafter, the first new connection will be allowed to proceed.
///
/// @author kongweiguang
#[tokio::test]
async fn hard_tcp_disconnect_joins_parent_before_close_ack_and_reconnect() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id.clone(),
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("trusted SSH connection succeeds");
    let mut terminal = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("fixture accepts PTY and interactive shell");

    let marker = b"r34-single-input";
    terminal
        .writer
        .as_mut()
        .write_all(marker)
        .await
        .expect("single test input reaches the active SSH channel");
    wait_for_terminal_marker(&server, marker).await;
    server
        .hard_disconnect_accepted_connections()
        .await
        .expect("fixture drops the accepted TCP task and observes its release");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    lease
        .close_until(deadline, "hard TCP disconnect test")
        .await
        .expect("joined remote transport termination is a close ACK on the first attempt");
    let closed = service.cleanup_status();
    assert_eq!(closed.active_peer_owners, 0);
    assert_eq!(closed.reserved_route_owners, 0);
    assert_eq!(closed.pending_sessions, 0);
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "hard TCP disconnect retry",
        )
        .await
        .expect("the same lease close remains idempotent without sending again");

    drop(terminal);
    let replacement = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("the first reconnect attempt can create a new SSH route");
    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 2);
    let captured = server
        .terminal_input
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(
        captured,
        marker.to_vec(),
        "close and reconnect do not replay input"
    );
    replacement
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            "replacement SSH route test complete",
        )
        .await
        .expect("replacement route closes normally");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// Let the repeated Tab keystrokes trigger a real PTY response. Then, forcibly terminate the TCP connection. This will ensure that the same keystrokes are used in subsequent operations, and any old keystrokes will be rejected.
///
/// @author kongweiguang
#[tokio::test]
async fn repeated_tab_stays_on_its_ssh_generation_across_automatic_reconnect() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let target = ssh_session_target(profile.host_id.clone());
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let manager = SessionManager::new(
        Arc::new(SshSessionTransportFactory::new(service.clone())),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    );
    manager.set_auto_reconnect_enabled(true).await.unwrap();
    let created = manager
        .create(CreateSessionRequest {
            target,
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id: PaneId::new(),
            },
            size: TerminalSize::default(),
            initial_palette: None,
        })
        .await
        .expect("the first interactive SSH session opens");
    let context = manager
        .terminal_command_context(created.session_id.clone())
        .await
        .unwrap();
    let mut input = UiTerminalInputRequest {
        binding: UiSessionBinding {
            session_id: created.session_id.clone(),
            owner: created.owner.clone(),
            session_generation: context.session_generation,
        },
        expected_context: None,
        projection: UiInputProjection::Invalidates,
        event: TerminalInputEvent::Key(TerminalKeyEvent {
            key: TerminalKey::Tab,
            phase: KeyPhase::Repeat,
            modifiers: InputModifiers::default(),
        }),
    };
    let repeated_tabs = [b'\t'; 32];
    for _ in repeated_tabs {
        manager.write_ui_input(input.clone()).await.unwrap();
    }
    wait_for_terminal_marker(&server, &repeated_tabs).await;
    assert_eq!(
        manager.list(Default::default()).await.unwrap()[0].lifecycle,
        SessionLifecycle::Running
    );
    server.hard_disconnect_accepted_connections().await.unwrap();

    let replacement = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let sessions = manager.list(Default::default()).await.unwrap();
            let context = manager
                .terminal_command_context(created.session_id.clone())
                .await
                .unwrap();
            if sessions[0].lifecycle == SessionLifecycle::Running
                && context.session_generation > input.binding.session_generation
            {
                break context;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("automatic recovery reopens the original SSH session");
    assert_eq!(replacement.owner, created.owner);
    assert_eq!(
        manager
            .write_ui_input(input.clone())
            .await
            .unwrap_err()
            .public_code(),
        PublicErrorCode::Conflict
    );
    input.binding.session_generation = replacement.session_generation;
    input.event = TerminalInputEvent::Text("new-generation-input".to_owned());
    manager.write_ui_input(input).await.unwrap();
    wait_for_terminal_marker(&server, b"new-generation-input").await;
    {
        let captured = server.terminal_input.lock().unwrap();
        let expected = [repeated_tabs.as_slice(), b"new-generation-input"].concat();
        assert_eq!(
            captured.concat(),
            expected,
            "recovery must not replay old keys"
        );
    }
    manager
        .close_all_until(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
        .await
        .unwrap();
    wait_for_all_fixture_connections_closed(&server).await;
    assert_eq!(service.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// For raw scripts without any additional environments, they should be executed through SSH exec as
/// is. Even if the target dialect is unknown, no argv interpretation should be forged. The capture
/// lock only overrides the original payload assertion; after the lexical scope ends, it waits for
/// the channel and connection to close.
///
/// @author kongweiguang
#[tokio::test]
async fn raw_shell_script_reaches_ssh_exec_without_dialect_reinterpretation() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("trusted SSH connection succeeds");
    let script = "printf '%s\\n' 'caller script'";
    let mut stream = lease
        .exec_shell(
            ShellScriptRequest {
                script: script.to_owned(),
                environment: BTreeMap::new(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("raw script is sent as SSH exec payload");
    while stream
        .next_event()
        .await
        .expect("exec stream reads successfully")
        .is_some()
    {}
    {
        let recorded = server
            .exec_commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert_eq!(recorded.last().map(Vec::as_slice), Some(script.as_bytes()));
    }
    stream.close().await.expect("exec channel closes");
    lease.close("raw script test complete").await.ok();
    server.shutdown().await;
}

/// The SFTP-only profile disables the ability to execute or access terminals before any calls to the credential resolver occur.
#[tokio::test]
async fn sftp_only_profile_rejects_terminal_before_secret_lookup() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.protocol = RemoteProtocol::Sftp;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials.clone(), known_hosts);
    let error = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("SFTP-only host has no terminal capability");
    assert!(matches!(error, AppError::CapabilityNotSupported { .. }));
    assert_eq!(
        credentials
            .resolve_count
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    server.shutdown().await;
}

/// When the server refuses to accept PTY, shell, or exec requests, the creation process returns an error. No fake sessions are created.
#[tokio::test]
async fn server_channel_request_rejections_are_reported() {
    let pty_server = SshServerFixture::spawn(SshServerOptions {
        reject_pty: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("PTY rejection fixture starts");
    let (profile, credentials) = password_setup(&pty_server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&pty_server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("SSH authentication succeeds");
    let result = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        result.is_err(),
        "server PTY rejection must reach the caller"
    );
    lease.close("PTY rejection test complete").await.ok();
    pty_server.shutdown().await;

    let shell_server = SshServerFixture::spawn(SshServerOptions {
        reject_shell: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("shell rejection fixture starts");
    let (profile, credentials) = password_setup(&shell_server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&shell_server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("SSH authentication succeeds");
    let result = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        result.is_err(),
        "server shell rejection must reach the caller"
    );
    lease.close("shell rejection test complete").await.ok();
    shell_server.shutdown().await;

    let exec_server = SshServerFixture::spawn(SshServerOptions {
        reject_exec: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("exec rejection fixture starts");
    let (profile, credentials) = password_setup(&exec_server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&exec_server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("SSH authentication succeeds");
    let result = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await;
    assert!(
        result.is_err(),
        "server exec rejection must reach the caller"
    );
    lease.close("exec rejection test complete").await.ok();
    exec_server.shutdown().await;
}

/// When the command output queue is full, `close` must cancel the `reader send` and join within a bounded time frame.
#[tokio::test]
async fn close_cancels_reader_blocked_on_bounded_output_queue() {
    let server = SshServerFixture::spawn(SshServerOptions {
        exec_burst_chunks: 64,
        ..SshServerOptions::default()
    })
    .await
    .expect("burst fixture starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("trusted SSH connection succeeds");
    let mut command = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("exec channel opens");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    command
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
        .await
        .expect("cancelled reader joins cleanly before the shared deadline");
    lease.close("backpressure test complete").await.ok();
    server.shutdown().await;
}

/// If the initial deadline is exceeded, this channel will be canceled. However, the stream owner can still be reused to facilitate joining later.
#[tokio::test]
async fn expired_command_stream_close_can_be_retried() {
    let server = SshServerFixture::spawn(SshServerOptions {
        exec_burst_chunks: 64,
        ..SshServerOptions::default()
    })
    .await
    .expect("burst fixture starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("trusted SSH connection succeeds");
    let mut command = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("exec channel opens");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let expired = command
        .close_until(tokio::time::Instant::now())
        .await
        .expect_err("expired close must report timeout and retain cleanup owner");
    assert_eq!(
        expired.public_code(),
        kerminal_application::PublicErrorCode::Timeout
    );
    command
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(2))
        .await
        .expect("retained reader task and channel close can be joined on retry");
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            "expired command stream close retry complete",
        )
        .await
        .expect("parent lease closes");
    server.shutdown().await;
}

/// After the verification is canceled, events queued for processing can be emptied until EOF. Additionally, even after closing the exec channel, commands for the same lease can still be executed.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_exec_channel_does_not_close_parent_lease() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("trusted SSH connection succeeds");

    let cancellation = CancellationToken::new();
    let mut cancelled = lease
        .exec_shell(
            ShellScriptRequest {
                script: "sleep 30".to_owned(),
                environment: BTreeMap::new(),
            },
            cancellation.clone(),
        )
        .await
        .expect("long running command channel opens");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    cancellation.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while cancelled
            .next_event()
            .await
            .expect("cancelled command reader must return a valid application result")
            .is_some()
        {}
    })
    .await
    .expect("cancel must drain buffered events and close the command reader");
    cancelled
        .close()
        .await
        .expect("cancelled command reader joins");

    let mut next = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("parent lease remains usable after command cancellation");
    let mut saw_stdout = false;
    while let Some(event) = next
        .next_event()
        .await
        .expect("subsequent command event read succeeds")
    {
        if matches!(&event, CommandEvent::Stdout(bytes) if bytes.as_slice() == b"fixture-stdout") {
            saw_stdout = true;
        }
        if matches!(event, CommandEvent::Exited { .. }) {
            break;
        }
    }
    next.close()
        .await
        .expect("subsequent command channel closes");
    assert!(
        saw_stdout,
        "the parent lease must still carry command output"
    );
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            "command cancellation test complete",
        )
        .await
        .expect("parent lease closes");
    server.shutdown().await;
}

/// The structured SSH initial command maintains the argv boundary and is encoded in a secure way
/// using the trusted POSIX dialect to create a secure exec payload. The payload remains within the
/// same critical area; only after leaving the lexical scope can the channel and exclusive lease be
/// reclaimed asynchronously.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_initial_process_is_encoded_from_structured_arguments() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let request = ExecRequest {
        program: "printf".to_owned(),
        args: vec![
            "arg with spaces".to_owned(),
            "quote' dollar$; $(false)".to_owned(),
        ],
        environment: BTreeMap::new(),
        working_directory: None,
    };
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: None,
        command: Some(SshInitialCommand::Process {
            program: request.program.clone(),
            args: request.args.clone(),
        }),
    });

    let transport = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("structured SSH initial process opens");
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        transport.control.wait_exit(),
    )
    .await
    .expect("fixture completes the initial process")
    .expect("fixture exit status is preserved");
    assert_eq!(status.code, Some(7));

    let expected_payload = encode_exec_command(&request, RemoteShellDialect::Posix)
        .expect("POSIX encoder accepts the structured arguments");
    {
        let recorded = server
            .exec_commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert_eq!(
            recorded.last().map(Vec::as_slice),
            Some(expected_payload.as_bytes()),
            "the SSH adapter must preserve argument data and use the shared encoder"
        );
    }

    transport
        .control
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
        .await
        .expect("initial process channel and its exclusive lease close");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// The initial commands of Shell retain the original script semantics, and are not redefined due to
/// unknown target dialects. The lexical boundaries define the lifetime of locks, ensuring that the
/// original assertions remain intact and preventing any processes from waiting for synchronization
/// locks after they are closed.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_initial_shell_command_preserves_raw_payload() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let script = "printf '%s\\n' 'caller supplied shell text'";
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: None,
        command: Some(SshInitialCommand::Shell(script.to_owned())),
    });

    let transport = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("raw shell command remains available for unknown dialect");
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        transport.control.wait_exit(),
    )
    .await
    .expect("fixture completes the raw shell command")
    .expect("fixture exit status is preserved");
    assert_eq!(status.code, Some(7));

    {
        let recorded = server
            .exec_commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert_eq!(recorded.last().map(Vec::as_slice), Some(script.as_bytes()));
    }
    transport
        .control
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
        .await
        .expect("raw shell command channel and its exclusive lease close");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// When the structured process fails due to unknown dialects, it will reclaim any previously established PTY and SSH leases.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_initial_process_rejects_unknown_shell_dialect() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.shell_dialect = RemoteShellDialect::Unknown;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: None,
        command: Some(SshInitialCommand::Process {
            program: "printf".to_owned(),
            args: vec!["literal argument".to_owned()],
        }),
    });

    let error = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .err()
        .expect("structured argv cannot be encoded without a trusted shell dialect");
    let (primary_error, cleanup_owner) = error.into_parts();
    assert_eq!(
        primary_error.public_code(),
        kerminal_application::PublicErrorCode::Unsupported
    );
    assert!(
        cleanup_owner.is_none(),
        "successful rollback releases the lease"
    );
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// Empty programs are explicitly rejected at the structured command boundaries. They cannot be converted into shell strings for execution.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_initial_process_rejects_empty_program() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: None,
        command: Some(SshInitialCommand::Process {
            program: String::new(),
            args: Vec::new(),
        }),
    });

    let error = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .err()
        .expect("an empty structured program is invalid");
    let (primary_error, cleanup_owner) = error.into_parts();
    assert_eq!(
        primary_error.public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
    assert!(
        cleanup_owner.is_none(),
        "successful rollback releases the lease"
    );
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// For a regular SSH session, when the Transport is closed, both the channel and the dedicated peer lease should also be terminated.
///
/// @author kongweiguang
#[tokio::test]
async fn ordinary_ssh_factory_close_releases_its_lease() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = ssh_session_target(host_id);
    let transport = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("ordinary SSH PTY opens");

    wait_for_counter(&server.pty_requests, 1).await;
    transport
        .control
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
        .await
        .expect("channel and its exclusive SSH lease close");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// The cancel operation occurs after the server has received a PTY request, and the factory still needs to clean up the unpublished channels and leases.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_ordinary_ssh_open_releases_its_lease() {
    let server = SshServerFixture::spawn(SshServerOptions {
        pty_request_delay: std::time::Duration::from_millis(250),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = ssh_session_target(host_id);
    let cancel = CancellationToken::new();
    let open_cancel = cancel.clone();
    let open_task = tokio::spawn(async move {
        factory
            .open(&target, TerminalSize::default(), open_cancel)
            .await
    });

    wait_for_counter(&server.pty_requests, 1).await;
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(4), open_task)
        .await
        .expect("cancelled factory open finishes after bounded cleanup")
        .expect("factory open task does not panic");
    let error = result
        .err()
        .expect("cancelled PTY open must not publish a transport");
    let (primary_error, cleanup_owner) = error.into_parts();
    assert_eq!(
        primary_error.public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    assert!(
        !primary_error.is_retryable_remote_disconnect(),
        "an explicitly cancelled open is never a reconnect signal"
    );
    assert!(
        cleanup_owner.is_none(),
        "successful rollback needs no owner"
    );
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// The closed period that has expired will cancel the current resources, but the owner will be retained. Subsequent deadlines can be used to complete the reclaim of channels and leases.
///
/// @author kongweiguang
#[tokio::test]
async fn expired_ordinary_ssh_close_retains_owner_for_retry() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = ssh_session_target(host_id);
    let transport = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("ordinary SSH PTY opens");

    let expired = transport
        .control
        .close_until(tokio::time::Instant::now())
        .await
        .expect_err("expired deadline reports timeout and starts cancellation");
    assert_eq!(
        expired.public_code(),
        kerminal_application::PublicErrorCode::Timeout
    );
    transport
        .control
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
        .await
        .expect("the same control retains both owners for a later join");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// Closing the SSH lease for one ordinary panel does not affect the PTY status of another panel on the same host.
///
/// @author kongweiguang
#[tokio::test]
async fn closing_one_ordinary_ssh_pane_keeps_sibling_pty_usable() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = ssh_session_target(host_id);
    let first = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("first ordinary SSH PTY opens");
    let mut sibling = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("sibling ordinary SSH PTY opens on an independent lease");
    wait_for_counter(&server.pty_requests, 2).await;

    first
        .control
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
        .await
        .expect("first pane closes only its channel and lease");
    wait_for_counter(&server.closed_connections, 1).await;
    let marker = b"sibling-pty-still-usable";
    sibling
        .writer
        .write_all(marker)
        .await
        .expect("sibling writer remains connected");
    sibling
        .writer
        .flush()
        .await
        .expect("sibling input reaches the SSH transport");
    wait_for_terminal_marker(&server, marker).await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            sibling.control.wait_exit()
        )
        .await
        .is_err()
    );

    sibling
        .control
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(3))
        .await
        .expect("sibling pane closes independently");
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// The rejection of PTY must trigger the reclaim of unpublished connections, and leases cannot be left in the background.
///
/// @author kongweiguang
#[tokio::test]
async fn rejected_ordinary_ssh_pty_releases_its_lease() {
    let server = SshServerFixture::spawn(SshServerOptions {
        reject_pty: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("PTY rejection fixture starts");
    let (profile, credentials) = password_setup(&server);
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let factory = SshSessionTransportFactory::new(service);
    let target = ssh_session_target(host_id);

    let error = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .err()
        .expect("server PTY rejection must not publish a transport");
    let (primary_error, cleanup_owner) = error.into_parts();
    assert_eq!(
        primary_error.public_code(),
        kerminal_application::PublicErrorCode::Unsupported
    );
    assert!(
        cleanup_owner.is_none(),
        "successful rollback needs no owner"
    );
    wait_for_all_fixture_connections_closed(&server).await;
    server.shutdown().await;
}

/// Explicit authentication-free mode allows for the establishment of tunnels for terminals, exec, SFTP, and direct-tcpip connections, without the need to parse or retrieve any credentials.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_accepts_terminal_exec_sftp_and_tunnel() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: true,
        allow_direct_tcpip: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("no-auth loopback server starts");
    let credentials = Arc::new(TestCredentialResolver::default());

    let terminal_profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let terminal_host_id = terminal_profile.host_id.clone();
    let terminal_service = connection_service(
        terminal_profile.clone(),
        credentials.clone(),
        trusted_known_hosts(&server, &terminal_profile.endpoint),
    );
    let terminal_lease = terminal_service
        .connect(
            terminal_host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("no-auth terminal connection succeeds");
    let terminal = terminal_lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("no-auth terminal PTY and shell open");
    terminal
        .control
        .close()
        .await
        .expect("no-auth terminal closes cleanly");
    drop(terminal);
    terminal_lease
        .close("no-auth terminal test complete")
        .await
        .expect("terminal lease closes");

    let exec_profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let exec_host_id = exec_profile.host_id.clone();
    let exec_service = connection_service(
        exec_profile.clone(),
        credentials.clone(),
        trusted_known_hosts(&server, &exec_profile.endpoint),
    );
    let exec_lease = exec_service
        .connect(
            exec_host_id,
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("no-auth exec connection succeeds");
    let mut command = exec_lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("no-auth exec channel opens");
    let mut events = Vec::new();
    while let Some(event) = command.next_event().await.expect("exec event read") {
        events.push(event);
    }
    assert!(events.contains(&CommandEvent::Stdout(b"fixture-stdout".to_vec())));
    command.close().await.expect("exec channel closes");
    exec_lease
        .close("no-auth exec test complete")
        .await
        .expect("exec lease closes");

    let sftp_profile = profile_for(&server, RemoteProtocol::Sftp, SshAuthentication::NoAuth);
    let sftp_host_id = sftp_profile.host_id.clone();
    let sftp_service = connection_service(
        sftp_profile.clone(),
        credentials.clone(),
        trusted_known_hosts(&server, &sftp_profile.endpoint),
    );
    let sftp_lease = sftp_service
        .connect(
            sftp_host_id,
            ConnectionIntent::Sftp,
            CancellationToken::new(),
        )
        .await
        .expect("no-auth SFTP connection succeeds");
    let sftp = sftp_lease
        .open_sftp(
            OpenSftpRequest {
                lane: ChannelLane::Bulk,
            },
            CancellationToken::new(),
        )
        .await
        .expect("no-auth SFTP subsystem opens");
    drop(sftp);
    sftp_lease
        .close("no-auth SFTP test complete")
        .await
        .expect("SFTP lease closes");

    let echo = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("echo listener binds");
    let echo_address = echo.local_addr().expect("echo address");
    let echo_task = tokio::spawn(async move {
        let (mut socket, _) = echo.accept().await.expect("echo accepts tunnel");
        socket.write_all(b"tunnel-ok").await.expect("echo writes");
    });
    let tunnel_profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let tunnel_host_id = tunnel_profile.host_id.clone();
    let tunnel_service = connection_service(
        tunnel_profile.clone(),
        credentials.clone(),
        trusted_known_hosts(&server, &tunnel_profile.endpoint),
    );
    let tunnel_lease = tunnel_service
        .connect(
            tunnel_host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("no-auth tunnel connection succeeds");
    let mut tunnel = tunnel_lease
        .open_tunnel(
            TunnelRequest {
                destination: TunnelEndpoint {
                    host: "127.0.0.1".to_owned(),
                    port: echo_address.port(),
                },
            },
            CancellationToken::new(),
        )
        .await
        .expect("no-auth direct-tcpip tunnel opens");
    let mut payload = [0u8; 9];
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tunnel.read_exact(&mut payload),
    )
    .await
    .expect("tunnel payload arrives in time")
    .expect("tunnel payload reads");
    assert_eq!(&payload, b"tunnel-ok");
    drop(tunnel);
    echo_task.await.expect("echo task completes");
    tunnel_lease
        .close("no-auth tunnel test complete")
        .await
        .expect("tunnel lease closes");

    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 4);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 0);
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 0);
    server.shutdown().await;
}

/// If authentication fails, and the server provides the password, only an empty password will be attempted once. After that, the actual connection will be established.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_rejection_with_password_offer_falls_back_to_empty_password_once() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        accept_empty_password: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("password-fallback fixture starts");
    let profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&server, &profile.endpoint),
    );
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("empty-password fallback authenticates the session");
    lease
        .close("empty-password fallback complete")
        .await
        .expect("fallback lease closes");
    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 1);
    server.shutdown().await;
}

/// When the server only exposes the PublicKey, it must not send an empty password. Additionally, methods for masking the remaining information should be utilized for diagnostic purposes.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_rejection_without_password_offer_does_not_send_empty_password() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::PublicKey]),
        accept_empty_password: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("publickey-only rejection fixture starts");
    let profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&server, &profile.endpoint),
    );
    let error = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("publickey-only server rejects no-auth");
    assert_eq!(error.public_code(), PublicErrorCode::AuthenticationFailed);
    let detail = error
        .authentication_failure_detail()
        .expect("server methods remain in safe diagnostic");
    assert_eq!(detail.reason, AuthenticationFailureReason::NoAuthRejected);
    assert_eq!(detail.remaining_methods, vec!["publickey".to_owned()]);
    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 0);
    server.shutdown().await;
}

/// "Partial-success" indicates that the server still requires additional authentication. It is necessary to stop immediately without allowing the password to remain empty.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_partial_success_stops_without_fallback() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_partial_success: true,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        accept_empty_password: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("partial-success fixture starts");
    let profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&server, &profile.endpoint),
    );
    let error = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("partial_success must fail closed");
    let detail = error
        .authentication_failure_detail()
        .expect("partial_success detail is retained");
    assert_eq!(
        detail.reason,
        AuthenticationFailureReason::AdditionalAuthenticationRequired
    );
    assert_eq!(detail.remaining_methods, vec!["password".to_owned()]);
    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 0);
    server.shutdown().await;
}

/// None. If the request is rejected and the password is disclosed, the cancelation will occur immediately. For empty passwords, no credential requests should be sent.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_cancelled_password_offer_does_not_send_empty_password() {
    let cancel = CancellationToken::new();
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        accept_empty_password: true,
        cancel_after_none_password_offer: Some(cancel.clone()),
        ..SshServerOptions::default()
    })
    .await
    .expect("cancelled password-offer fixture starts");
    let profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&server, &profile.endpoint),
    );
    let error = service
        .connect(host_id, ConnectionIntent::Exec, cancel)
        .await
        .err()
        .expect("cancelled password offer must fail closed");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 0);
    server.shutdown().await;
}

/// When most of the budget is exhausted, the empty password fallback still adheres to the same absolute deadline, and a new budget cannot be reset.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_empty_password_fallback_shares_absolute_deadline() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        accept_empty_password: true,
        auth_delay: std::time::Duration::from_millis(350),
        ..SshServerOptions::default()
    })
    .await
    .expect("shared-deadline fixture starts");
    let mut profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    profile.connect_timeout_ms = 550;
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&server, &profile.endpoint),
    );
    let started = tokio::time::Instant::now();
    let error = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("empty-password fallback must time out on the shared deadline");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 1);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1_200),
        "fallback must not receive a fresh timeout budget"
    );
    server.shutdown().await;
}

/// When the empty password phase returns a PartialSuccess result, additional authentication should be performed immediately. No further attempts with an empty password are allowed.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_empty_password_partial_success_does_not_retry() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        empty_password_partial_success: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("empty-password partial-success fixture starts");
    let profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&server, &profile.endpoint),
    );
    let error = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("empty-password partial_success must fail closed");
    let detail = error
        .authentication_failure_detail()
        .expect("empty-password partial_success detail is retained");
    assert_eq!(
        detail.reason,
        AuthenticationFailureReason::AdditionalAuthenticationRequired
    );
    assert_eq!(detail.remaining_methods, vec!["password".to_owned()]);
    assert_eq!(server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(server.empty_password_attempts.load(Ordering::Relaxed), 1);
    server.shutdown().await;
}

/// The lock waiting for the same lease channel must be cancelable. It cannot cause an infinite blockage when other channels request to occupy the handle.
/// @author kongweiguang
#[tokio::test]
async fn channel_lock_wait_is_cancellable_while_peer_busy() {
    let server = SshServerFixture::spawn(SshServerOptions {
        accept_remote_forward: true,
        remote_forward_first_request_delay: std::time::Duration::from_millis(1_000),
        ..SshServerOptions::default()
    })
    .await
    .expect("busy-peer fixture starts");
    let (mut profile, credentials) = password_setup(&server);
    profile.connect_timeout_ms = 5_000;
    let host_id = profile.host_id.clone();
    let known_hosts = trusted_known_hosts(&server, &profile.endpoint);
    let service = connection_service(profile, credentials, known_hosts);
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("busy-peer lease connects");
    let request_lease = lease.clone();
    let forward_task = tokio::spawn(async move {
        request_lease
            .request_remote_forward(
                RemoteForwardRequest {
                    bind_host: "127.0.0.1".to_owned(),
                    bind_port: 30_481,
                },
                CancellationToken::new(),
            )
            .await
    });
    wait_for_counter(&server.remote_forward_request_count, 1).await;

    let cancel = CancellationToken::new();
    let exec_cancel = cancel.clone();
    let exec_lease = lease.clone();
    let exec_task =
        tokio::spawn(async move { exec_lease.exec_stream(exec_request(), exec_cancel).await });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let started = tokio::time::Instant::now();
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_millis(300), exec_task)
        .await
        .expect("cancelled channel lock wait returns promptly")
        .expect("channel task does not panic");
    let error = result.err().expect("cancelled channel lock wait must fail");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert!(started.elapsed() < std::time::Duration::from_millis(250));

    forward_task.abort();
    let _ = forward_task.await;
    lease
        .close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
            "channel lock cancellation test complete",
        )
        .await
        .expect("busy lease closes after cancellation");
    server
        .hard_disconnect_accepted_connections()
        .await
        .expect("busy server connection cleans up");
    server.shutdown().await;
}

/// If the authentication credentials or private key source is missing, the process must fail before any network connections can be established. This prevents the system from silently downgrading to an unauthenticated state or using an insecure version of the Agent.
/// @author kongweiguang
#[tokio::test]
async fn missing_or_incomplete_authentication_is_rejected_before_network() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    for authentication in [
        None,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: None,
            passphrase: None,
        }),
    ] {
        let mut profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
        profile.authentication = authentication;
        let host_id = profile.host_id.clone();
        let service = connection_service(
            profile,
            Arc::new(TestCredentialResolver::default()),
            Arc::new(TestKnownHostsRepository::default()),
        );
        let error = service
            .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
            .await
            .err()
            .expect("incomplete authentication must fail");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }
    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 0);
    server.shutdown().await;
}

/// Private key paths that contain blanks or control characters must be rejected before they can be used, especially when there is no Vault private key available.
#[tokio::test]
async fn invalid_private_key_path_is_rejected_before_network() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("loopback server starts");
    for path in ["   ", "/tmp/id_\nkey", "/tmp/id_\u{0007}key"] {
        let mut profile = profile_for(&server, RemoteProtocol::Ssh, SshAuthentication::NoAuth);
        profile.authentication = Some(SshAuthentication::PrivateKey {
            path: Some(PathBuf::from(path)),
            secret: None,
            passphrase: None,
        });
        let host_id = profile.host_id.clone();
        let service = connection_service(
            profile,
            Arc::new(TestCredentialResolver::default()),
            Arc::new(TestKnownHostsRepository::default()),
        );
        let error = service
            .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
            .await
            .err()
            .expect("invalid private key path must fail");
        assert_eq!(
            error.public_code(),
            PublicErrorCode::Invalid,
            "private key path {path:?}"
        );
    }
    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 0);
    server.shutdown().await;
}

/// Both unauthorized requests and cancellations must comply with the budget constraints, and handshake resources should be reclaimed accordingly.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_timeout_and_cancel_are_bounded() {
    let timeout_server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        auth_delay: std::time::Duration::from_millis(400),
        ..SshServerOptions::default()
    })
    .await
    .expect("timeout fixture starts");
    let mut timeout_profile = profile_for(
        &timeout_server,
        RemoteProtocol::Ssh,
        SshAuthentication::NoAuth,
    );
    timeout_profile.connect_timeout_ms = 120;
    let timeout_host_id = timeout_profile.host_id.clone();
    let timeout_service = connection_service(
        timeout_profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&timeout_server, &timeout_profile.endpoint),
    );
    let error = timeout_service
        .connect(
            timeout_host_id,
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("delayed auth must hit the absolute deadline");
    assert_eq!(error.public_code(), PublicErrorCode::Timeout);
    timeout_server.shutdown().await;

    let cancel_server = SshServerFixture::spawn(SshServerOptions {
        accept_none: false,
        none_rejection_methods: Some(vec![russh::MethodKind::Password]),
        auth_delay: std::time::Duration::from_millis(500),
        ..SshServerOptions::default()
    })
    .await
    .expect("cancel fixture starts");
    let mut cancel_profile = profile_for(
        &cancel_server,
        RemoteProtocol::Ssh,
        SshAuthentication::NoAuth,
    );
    cancel_profile.connect_timeout_ms = 5_000;
    let cancel_host_id = cancel_profile.host_id.clone();
    let cancel_service = connection_service(
        cancel_profile.clone(),
        Arc::new(TestCredentialResolver::default()),
        trusted_known_hosts(&cancel_server, &cancel_profile.endpoint),
    );
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        cancel_service
            .connect(cancel_host_id, ConnectionIntent::Exec, task_cancel)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while cancel_server.auth_none_attempts.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("server receives auth_none before cancellation");
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), task)
        .await
        .expect("cancelled auth returns promptly")
        .expect("connect task does not panic");
    let error = result.err().expect("cancelled auth must fail");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    cancel_server.shutdown().await;
}

/// The jump strap also supports explicit, unauthenticated connections. It continues to use the direct-tcpip protocol for reaching the target through already authenticated jump points.
/// @author kongweiguang
#[tokio::test]
async fn auth_none_jump_chain_routes_exec_over_direct_tcpip() {
    let jump_server = SshServerFixture::spawn(SshServerOptions {
        accept_none: true,
        allow_direct_tcpip: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("jump server starts");
    let target_server = SshServerFixture::spawn(SshServerOptions {
        accept_none: true,
        ..SshServerOptions::default()
    })
    .await
    .expect("target server starts");
    let mut profile = profile_for(
        &target_server,
        RemoteProtocol::Ssh,
        SshAuthentication::NoAuth,
    );
    profile.route.jump_hosts.push(SshJumpHost {
        endpoint: HostEndpoint {
            host: "127.0.0.1".to_owned(),
            port: jump_server.address.port(),
            username: "kerminal".to_owned(),
        },
        authentication: SshAuthentication::NoAuth,
    });
    let host_id = profile.host_id.clone();
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    known_hosts.trust_fingerprint(
        &profile.route.jump_hosts[0].endpoint,
        "ecdsa-sha2-nistp256",
        &jump_server.fingerprint_sha256,
    );
    known_hosts.trust_fingerprint(
        &profile.endpoint,
        "ecdsa-sha2-nistp256",
        &target_server.fingerprint_sha256,
    );
    let service = connection_service(
        profile,
        Arc::new(TestCredentialResolver::default()),
        known_hosts,
    );
    let lease = service
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .expect("no-auth jump chain connects to target");
    let mut command = lease
        .exec_stream(exec_request(), CancellationToken::new())
        .await
        .expect("target exec opens through no-auth jump");
    let mut events = Vec::new();
    while let Some(event) = command.next_event().await.expect("event read") {
        events.push(event);
    }
    assert!(events.contains(&CommandEvent::Stdout(b"fixture-stdout".to_vec())));
    command.close().await.expect("target channel closes");
    lease
        .close("no-auth jump chain complete")
        .await
        .expect("jump chain lease closes");
    assert_eq!(jump_server.auth_none_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(target_server.auth_none_attempts.load(Ordering::Relaxed), 1);
    target_server.shutdown().await;
    jump_server.shutdown().await;
}

struct RetryableOpenFailureConnections {
    handle: Arc<RetryableOpenFailureHandle>,
}

struct RetryableOpenFailureHandle {
    host_id: HostId,
    close_attempts: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl RemoteConnectionService for RetryableOpenFailureConnections {
    /// Return an isolated lease for failed use cases, preventing tests from connecting to any actual hosts.
    /// @author kongweiguang
    async fn connect(
        &self,
        host_id: HostId,
        _intent: ConnectionIntent,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        if host_id != self.handle.host_id {
            return Err(AppError::not_found("test host not found"));
        }
        let inner: Arc<dyn RemoteConnectionHandle> = self.handle.clone();
        Ok(RemoteConnectionLease::new(inner))
    }
}

#[async_trait::async_trait]
impl RemoteConnectionHandle for RetryableOpenFailureHandle {
    /// Returns the host ID that is uniquely allowed to access during the current test.
    /// @author kongweiguang
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// Only those terminal capabilities necessary for this test are enabled.
    /// @author kongweiguang
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities {
            terminal: true,
            exec: false,
            sftp: false,
            tunnel: false,
            launch_rdp: false,
        }
    }

    /// The dialect does not participate in the setup process of this test. There is an error related to this issue.
    /// @author kongweiguang
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Unknown
    }

    /// A major error has occurred during the PTY setup process, causing the factory to enter the lease rollback branch.
    /// @author kongweiguang
    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported("injected PTY setup rejection"))
    }

    /// Command capabilities are not part of this test. Any attempts to invoke them will be explicitly rejected.
    /// @author kongweiguang
    async fn exec_stream(
        &self,
        _request: ExecRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("test exec stream is unused"))
    }

    /// The ability to execute raw shell commands is not included in this test. Such requests are explicitly rejected.
    /// @author kongweiguang
    async fn exec_shell(
        &self,
        _request: ShellScriptRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("test shell command is unused"))
    }

    /// SFTP capabilities are not included in this test. Any attempts to use SFTP will be explicitly rejected.
    /// @author kongweiguang
    async fn open_sftp(
        &self,
        _request: OpenSftpRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        Err(AppError::unsupported("test SFTP channel is unused"))
    }

    /// Forwarding capability is not part of this test. Any attempts to use it will be explicitly rejected.
    /// @author kongweiguang
    async fn open_tunnel(
        &self,
        _request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("test tunnel channel is unused"))
    }

    /// The remote listener functionality is not part of this test. Any attempts to use it will be explicitly rejected.
    /// @author kongweiguang
    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("test remote forward is unused"))
    }

    /// The first cleanup of the simulation can be recovered after a timeout. The owner's successful retry proves that the lease can continue to be managed.
    /// @author kongweiguang
    async fn close_until(&self, _deadline: tokio::time::Instant, _reason: &str) -> AppResult<()> {
        if self.close_attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            Err(AppError::timeout("injected first lease cleanup timeout"))
        } else {
            Ok(())
        }
    }
}

/// If the first attempt at rolling back fails, the factory will assign the role of “lease-only cleanup owner” to the manager, allowing for a retry.
///
/// @author kongweiguang
#[tokio::test]
async fn failed_ordinary_ssh_open_returns_retryable_lease_owner() {
    let host_id = HostId::new();
    let close_attempts = Arc::new(AtomicUsize::new(0));
    let handle = Arc::new(RetryableOpenFailureHandle {
        host_id: host_id.clone(),
        close_attempts: Arc::clone(&close_attempts),
    });
    let service: Arc<dyn RemoteConnectionService> =
        Arc::new(RetryableOpenFailureConnections { handle });
    let factory = SshSessionTransportFactory::new(service);
    let target = ssh_session_target(host_id);

    let error = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .err()
        .expect("injected PTY setup failure must not publish a transport");
    let (primary_error, cleanup_owner) = error.into_parts();
    assert_eq!(
        primary_error.public_code(),
        kerminal_application::PublicErrorCode::Unsupported
    );
    let cleanup_owner = cleanup_owner.expect("failed rollback retains its lease owner");
    assert_eq!(close_attempts.load(Ordering::Relaxed), 1);

    cleanup_owner
        .close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
        .await
        .expect("the manager-held owner can retry lease close");
    assert_eq!(close_attempts.load(Ordering::Relaxed), 2);
}

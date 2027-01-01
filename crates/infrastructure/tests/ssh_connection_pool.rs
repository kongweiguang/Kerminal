//! Verify the end-to-end reuse of single hosts in the auxiliary SSH connection pool, the single-flight anti-cancel storm mechanism, isolation of channels, self-healing after disconnection, and the reclaim end-to-end process.
//!
//! @author kongweiguang

mod support;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, atomic::Ordering},
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        ChannelLane, CommandEvent, ConnectionIntent, ExecRequest, HostConnectionRepository,
        OpenSftpRequest, RemoteConnectionService, RemoteShellKind, TerminalOpenRequest,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshRoute,
    },
    identity::HostId,
    sessions::TerminalSize,
};
use kerminal_infrastructure::connections::{
    PooledRemoteConnectionConfig, PooledRemoteConnectionService, RusshRemoteConnectionDependencies,
    RusshRemoteConnectionService,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use support::ssh_harness::{
    SshServerFixture, SshServerOptions, TestCredentialResolver, TestKnownHostsRepository,
};

/// It supports dynamic replacement of host configurations during the running period. This feature allows us to verify that the connection pool automatically removes old connections after configuration changes are made.
///
/// @author kongweiguang
#[derive(Default)]
struct MutableHostRepository {
    profiles: StdMutex<HashMap<HostId, HostConnectionProfile>>,
}

impl MutableHostRepository {
    /// Writes or overwrites the connection settings for the specified host.
    ///
    /// @author kongweiguang
    fn upsert(&self, profile: HostConnectionProfile) {
        self.profiles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(profile.host_id.clone(), profile);
    }
}

#[async_trait]
impl HostConnectionRepository for MutableHostRepository {
    /// Read the latest host configuration snapshot based on HostId.
    ///
    /// @author kongweiguang
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        self.profiles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(host_id)
            .cloned()
            .ok_or_else(|| AppError::not_found("test host profile"))
    }
}

/// Construct the underlying services, connection pools, and variable-host storage necessary for creating a local loopback SSH environment.
///
/// @author kongweiguang
fn build_pooled_harness(
    server: &SshServerFixture,
    config: PooledRemoteConnectionConfig,
) -> (
    Arc<RusshRemoteConnectionService>,
    Arc<PooledRemoteConnectionService>,
    Arc<MutableHostRepository>,
    HostConnectionProfile,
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
            secret: CredentialRef::new("pool-test:password").expect("fixed ref is valid"),
        }),
        rdp_password: None,
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Posix,
        connect_timeout_ms: 4_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    };
    let hosts = Arc::new(MutableHostRepository::default());
    hosts.upsert(profile.clone());
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password("pool-test:password", "test-password");
    let known_hosts = Arc::new(TestKnownHostsRepository::default());
    known_hosts.trust_fingerprint(&endpoint, "ecdsa-sha2-nistp256", &server.fingerprint_sha256);
    let backend = Arc::new(RusshRemoteConnectionService::new(
        RusshRemoteConnectionDependencies {
            hosts: hosts.clone(),
            credentials,
            known_hosts,
        },
    ));
    let pool = Arc::new(PooledRemoteConnectionService::with_config(
        backend.clone(),
        hosts.clone(),
        config,
    ));
    (backend, pool, hosts, profile)
}

/// All the alternating Exec and SFTP requests should be redirected to the same authenticated SSH connection. This ensures that no false alarms are generated for active routes during idle times.
#[tokio::test]
async fn exec_and_sftp_requests_reuse_single_ssh_connection() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, _hosts, profile) =
        build_pooled_harness(&server, PooledRemoteConnectionConfig::default());

    for index in 0..6 {
        let intent = if index % 2 == 0 {
            ConnectionIntent::Exec
        } else {
            ConnectionIntent::Sftp
        };
        let lease = pool
            .connect(profile.host_id.clone(), intent, CancellationToken::new())
            .await
            .expect("pooled lease acquires");
        if intent == ConnectionIntent::Exec {
            let mut stream = lease
                .exec_stream(
                    ExecRequest {
                        program: "echo".to_owned(),
                        args: vec![format!("ok-{index}")],
                        environment: Default::default(),
                        working_directory: None,
                    },
                    CancellationToken::new(),
                )
                .await
                .expect("pooled exec channel opens");
            assert_eq!(pool.activity().expect("activity").routes, 1);
            while let Some(event) = stream.next_event().await.expect("event") {
                if matches!(event, CommandEvent::Exited { .. }) {
                    break;
                }
            }
            stream.close().await.expect("exec stream closes");
        } else {
            let channel = lease
                .open_sftp(
                    OpenSftpRequest {
                        lane: ChannelLane::Interactive,
                    },
                    CancellationToken::new(),
                )
                .await
                .expect("pooled sftp channel opens");
            assert_eq!(pool.activity().expect("activity").routes, 1);
            drop(channel);
        }
        lease
            .close("caller done")
            .await
            .expect("pooled lease releases");
    }

    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        1,
        "多次 Exec 与 SFTP 必须共享唯一一条底层 SSH TCP 连接"
    );
    assert_eq!(pool.pooled_host_count(), 1);
    assert_eq!(
        pool.activity().expect("idle activity").routes,
        0,
        "纯空闲池化热连接不得触发活跃路由计数"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down cleanly");
    backend_res.expect("backend shuts down cleanly");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// Consecutive key presses that trigger concurrent requests must be combined into a single connection, to avoid premature disconnection and preventing burst storms.
#[tokio::test]
async fn concurrent_and_cancelled_callers_coalesce_onto_single_flight_dial() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Zsh,
        shell_probe_delay: Duration::from_millis(250),
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, hosts, mut profile) =
        build_pooled_harness(&server, PooledRemoteConnectionConfig::default());
    // The default storage host is set to "Unknown". When creating a pool for the first time, a real read-only shell probe will be triggered, and a connection window will remain open during the process.
    profile.shell_dialect = RemoteShellDialect::Unknown;
    hosts.upsert(profile.clone());

    let mut cancelled_tasks = Vec::new();
    for _ in 0..4 {
        let pool = pool.clone();
        let host_id = profile.host_id.clone();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            pool.connect(host_id, ConnectionIntent::Sftp, task_cancel)
                .await
        });
        cancelled_tasks.push((cancel, handle));
    }

    let survivor_pool = pool.clone();
    let survivor_host = profile.host_id.clone();
    let survivor = tokio::spawn(async move {
        survivor_pool
            .connect(
                survivor_host,
                ConnectionIntent::Exec,
                CancellationToken::new(),
            )
            .await
    });

    // After the connection is established and enters the handshake/probe phase, cancel the first 4 simulated button calls in batches.
    tokio::time::sleep(Duration::from_millis(40)).await;
    for (cancel, handle) in cancelled_tasks {
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("cancelled caller returns immediately")
            .expect("task joins");
        assert_eq!(
            result.err().expect("cancelled").public_code(),
            PublicErrorCode::Cancelled
        );
    }

    let lease = survivor
        .await
        .expect("survivor joins")
        .expect("shared single-flight dial completes cleanly");
    lease.close("done").await.expect("release");

    // The subsequent requests directly reuse the pre-heated connections within the pool.
    let warm_lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Sftp,
            CancellationToken::new(),
        )
        .await
        .expect("warm pool hit");
    warm_lease.close("done").await.expect("release");

    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        1,
        "并发与中途取消的调用方只应产生唯一 1 次 TCP+SSH 建连"
    );
    assert_eq!(backend.cleanup_status().pending_handshakes, 0);

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down");
    backend_res.expect("backend shuts down");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// The Terminal should use exclusive SSH connections to communicate with the pool, and the active count should be kept track of during the activity() method.
#[tokio::test]
async fn terminal_intent_bypasses_pool_with_dedicated_connection() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, _hosts, profile) =
        build_pooled_harness(&server, PooledRemoteConnectionConfig::default());

    let aux_lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("aux pooled connect");
    aux_lease.close("aux done").await.expect("release");
    assert_eq!(pool.activity().expect("idle").routes, 0);

    let term_lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await
        .expect("dedicated terminal connect");
    let transport = term_lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: Default::default(),
                command: None,
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("dedicated terminal opens");

    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 2);
    assert_eq!(
        pool.activity().expect("active terminal").routes,
        1,
        "独占终端连接应计为 1 条活跃路由，空闲池化连接不叠加"
    );

    drop(transport);
    term_lease.close("terminal closed").await.expect("close");

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down");
    backend_res.expect("backend shuts down");
    server.shutdown().await;
}

/// After the host configuration changes, it is necessary to terminate the old pooled connections and establish new connections according to the new configuration.
#[tokio::test]
async fn profile_change_evicts_stale_pooled_connection() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, hosts, mut profile) =
        build_pooled_harness(&server, PooledRemoteConnectionConfig::default());

    let lease1 = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("first connect");
    lease1.close("done").await.expect("release");
    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 1);

    profile.connect_timeout_ms = 5_500;
    hosts.upsert(profile.clone());

    let lease2 = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("reconnect with updated profile");
    lease2.close("done").await.expect("release");

    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        2,
        "配置变更后不得继续复用旧配置建立的池化连接"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down");
    backend_res.expect("backend shuts down");
    server.shutdown().await;
}

/// After a connection to the idle pool is forcibly terminated on the server side, any `reused=true`
/// leases that have been borrowed will automatically be freed. The `open_sftp` function must be
/// used to eliminate stale connections, and new connections should be re-established seamlessly
/// after successful retries.
#[tokio::test]
async fn server_hard_disconnect_is_evicted_and_open_sftp_transparently_recovers() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, _hosts, profile) =
        build_pooled_harness(&server, PooledRemoteConnectionConfig::default());

    // For the first time, a pool is created, and then a lease with `reused=true` is borrowed to enable transparent self-healing of the branch in place.
    let initial_lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Sftp,
            CancellationToken::new(),
        )
        .await
        .expect("initial connect");
    initial_lease.close("initial done").await.expect("release");
    let stale_reused_lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Sftp,
            CancellationToken::new(),
        )
        .await
        .expect("reused connect");
    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 1);

    // Simulates the server-side firewall/timeout to silently disconnect any established idle TCP connections.
    server
        .hard_disconnect_accepted_connections()
        .await
        .expect("server disconnects client");
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Call `open_sftp` directly on the `reused=true` lease that was borrowed before the connection was severed. This will override the default mechanism for eliminating nodes and attempting to rebuild the network from scratch.
    let channel = stale_reused_lease
        .open_sftp(
            OpenSftpRequest {
                lane: ChannelLane::Interactive,
            },
            CancellationToken::new(),
        )
        .await
        .expect("SFTP channel recovers transparently on fresh connection");
    drop(channel);
    stale_reused_lease.close("done").await.expect("release");

    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        2,
        "断线后应淘汰旧连接并重建 1 条新连接"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down");
    backend_res.expect("backend shuts down");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// If the Future that opens a channel is discarded by the outer `select!`/`timeout`, the RAII guard
/// must return `active_channels` to prevent idle reclaim from failing or `activity()` from
/// permanently retaining active routes.
#[tokio::test]
async fn dropped_channel_open_future_does_not_leak_active_channels() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, _hosts, profile) = build_pooled_harness(
        &server,
        PooledRemoteConnectionConfig {
            idle_ttl: Duration::from_millis(80),
            max_hosts: 4,
            max_channels_per_host: 2,
        },
    );

    let lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("connect");

    // Start a future that opens the exec channel and immediately discard it within a very short timeout, simulating the timeout discard path of `run_bounded`.
    let _ = tokio::time::timeout(
        Duration::ZERO,
        lease.exec_stream(
            ExecRequest {
                program: "echo".to_owned(),
                args: vec!["hi".to_owned()],
                environment: Default::default(),
                working_directory: None,
            },
            CancellationToken::new(),
        ),
    )
    .await;
    lease.close("done").await.expect("release");

    assert_eq!(
        pool.activity()
            .expect("activity after dropped future")
            .routes,
        0,
        "丢弃通道打开 Future 后 active_channels 必须归零"
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        while pool.pooled_host_count() > 0 || server.closed_connections.load(Ordering::Relaxed) < 1
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("idle reaper still closes connection without leaked active_channels");

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down");
    backend_res.expect("backend shuts down");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// When the number of idle connections exceeds `idle_ttl` and there are no new requests, the coroutines should be actively disconnected and the entries in the pool should be cleared as needed.
#[tokio::test]
async fn idle_reaper_closes_expired_pooled_connection_without_new_requests() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, _hosts, profile) = build_pooled_harness(
        &server,
        PooledRemoteConnectionConfig {
            idle_ttl: Duration::from_millis(80),
            max_hosts: 4,
            max_channels_per_host: 4,
        },
    );

    let lease = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    lease.close("done").await.expect("release");
    assert_eq!(pool.pooled_host_count(), 1);

    tokio::time::timeout(Duration::from_secs(2), async {
        while pool.pooled_host_count() > 0 || server.closed_connections.load(Ordering::Relaxed) < 1
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("idle reaper closes expired pooled connection automatically");

    let deadline = Instant::now() + Duration::from_secs(3);
    let (pool_res, backend_res) = tokio::join!(
        pool.shutdown_until(deadline),
        backend.shutdown_until(deadline)
    );
    pool_res.expect("pool shuts down");
    backend_res.expect("backend shuts down");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// Survivors `PooledLeaseHandle` that have been borrowed but no channels have been opened should
/// not be evicted from the LRU or idle TTL queue. When the pool is full and all hosts have active
/// leases, new hosts should be smoothly reverted to independent connections to avoid destroying
/// existing leases.
///
/// @author kongweiguang
#[tokio::test]
async fn active_borrowed_lease_is_protected_from_lru_and_idle_eviction() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, hosts, profile_a) = build_pooled_harness(
        &server,
        PooledRemoteConnectionConfig {
            idle_ttl: Duration::from_millis(60),
            max_hosts: 1,
            max_channels_per_host: 4,
        },
    );
    let mut profile_b = profile_a.clone();
    profile_b.host_id = HostId::new();
    hosts.upsert(profile_b.clone());

    // Lend the lease of host A, but do not open the channel yet. Wait until the idle_ttl period expires, and then concurrently access host B to trigger a full LRU situation.
    let lease_a = pool
        .connect(
            profile_a.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("host A connects");
    tokio::time::sleep(Duration::from_millis(90)).await;

    let lease_b = pool
        .connect(
            profile_b.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .expect("host B falls back to unpooled while host A lease is active");

    // The lease of host A that was previously borrowed must remain active and functional. It cannot result in a “Conflict(SSH connection lease is closed)” error.
    let mut stream_a = lease_a
        .exec_stream(
            ExecRequest {
                program: "echo".to_owned(),
                args: vec!["still-alive".to_owned()],
                environment: Default::default(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("host A lease remains open and usable");
    while let Some(event) = stream_a.next_event().await.expect("event") {
        if matches!(event, CommandEvent::Exited { .. }) {
            break;
        }
    }
    stream_a.close().await.expect("stream A closes");
    lease_b.close("host B done").await.expect("lease B closes");
    lease_a.close("host A done").await.expect("lease A closes");

    // After Host A returns the lease, the idle resources should be properly reclaimed.
    tokio::time::timeout(Duration::from_secs(2), async {
        while pool.pooled_host_count() > 0 {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("host A entry reaps after lease is returned");

    let deadline = Instant::now() + Duration::from_secs(3);
    pool.shutdown_until(deadline)
        .await
        .expect("pool shuts down");
    backend
        .shutdown_until(deadline)
        .await
        .expect("backend shuts down");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

/// The SFTP-only host must be able to reuse the SFTP channel in the connection pool, and it should be fail-closed before networking to prevent any attempts to execute commands.
///
/// @author kongweiguang
#[tokio::test]
async fn sftp_only_host_pools_sftp_and_rejects_exec_before_dial() {
    let server = SshServerFixture::spawn(SshServerOptions {
        shell_probe_kind: RemoteShellKind::Bash,
        ..SshServerOptions::default()
    })
    .await
    .expect("loopback SSH fixture starts");
    let (backend, pool, hosts, mut profile) =
        build_pooled_harness(&server, PooledRemoteConnectionConfig::default());
    profile.protocol = RemoteProtocol::Sftp;
    hosts.upsert(profile.clone());

    let exec_err = pool
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Exec,
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("SFTP-only host must reject Exec");
    assert_eq!(
        exec_err.public_code(),
        PublicErrorCode::CapabilityNotSupported
    );
    assert_eq!(
        server.accepted_connections.load(Ordering::Relaxed),
        0,
        "能力不匹配必须在建连前拦截"
    );

    for _ in 0..3 {
        let lease = pool
            .connect(
                profile.host_id.clone(),
                ConnectionIntent::Sftp,
                CancellationToken::new(),
            )
            .await
            .expect("SFTP-only host connects");
        let channel = lease
            .open_sftp(
                OpenSftpRequest {
                    lane: ChannelLane::Interactive,
                },
                CancellationToken::new(),
            )
            .await
            .expect("SFTP channel opens");
        drop(channel);
        lease.close("done").await.expect("release");
    }
    assert_eq!(server.accepted_connections.load(Ordering::Relaxed), 1);

    let deadline = Instant::now() + Duration::from_secs(3);
    pool.shutdown_until(deadline)
        .await
        .expect("pool shuts down");
    backend
        .shutdown_until(deadline)
        .await
        .expect("backend shuts down");
    assert_eq!(backend.cleanup_status().reserved_route_owners, 0);
    server.shutdown().await;
}

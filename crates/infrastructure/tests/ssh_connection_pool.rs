//! 验证辅助 SSH 连接池的单主机复用、single-flight 抗取消风暴、隔离通道、断线自愈与回收闭环。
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

/// 支持运行期动态替换主机配置的内存仓储，用于验证配置变更后连接池自动淘汰旧连接。
///
/// @author kongweiguang
#[derive(Default)]
struct MutableHostRepository {
    profiles: StdMutex<HashMap<HostId, HostConnectionProfile>>,
}

impl MutableHostRepository {
    /// 写入或覆盖指定主机的连接配置。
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
    /// 按 HostId 读取最新主机配置快照。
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

/// 构造指向本地 loopback SSH fixture 的底层服务、连接池与可变主机仓储。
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

/// 多次交替的 Exec 与 SFTP 请求应全部复用到同一条已认证 SSH 连接，且空闲时 activity 不误报活跃路由。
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

/// 连续按键引发的并发请求与中途取消必须合并到同一 single-flight 建连，避免半途断开引发防爆破风暴。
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
    // 默认保存主机为 Unknown 方言，首次建池会触发真实只读 shell 探针并保持在途建连窗口。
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

    // 等建连进入握手/探测阶段后批量取消前 4 个模拟按键调用方。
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

    // 紧接着的后续请求直接复用已预热的池内连接。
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

/// Terminal 意图必须旁路连接池走独占 SSH 连接，且在 activity() 中保留活跃计数。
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

/// 主机配置变化后必须淘汰旧的池化连接并按新配置重新建连。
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

/// 服务端硬断开空闲池化连接后，已借出的 `reused=true` 租约上直接调用 `open_sftp`
/// 必须自动淘汰坏连接并在新连接上透明重建重试成功。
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

    // 首次建池，随后再借出一条 `reused=true` 的租约用于验证原地透明自愈分支。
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

    // 模拟服务端防火墙/超时静默断开已建立的空闲 TCP 连接。
    server
        .hard_disconnect_accepted_connections()
        .await
        .expect("server disconnects client");
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 直接在断线前借出的 `reused=true` 租约上调用 `open_sftp`，覆盖原地淘汰 + 单飞重建重试路径。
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

/// 打开通道的 Future 若被外层 `select!`/`timeout` 提前丢弃，RAII 守卫必须归还 `active_channels`，
/// 不得导致空闲回收失效或 `activity()` 永久残留活跃路由。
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

    // 启动打开 exec 通道的 future 并立刻在极短超时内丢弃它，模拟 `run_bounded` 超时丢弃路径。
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

/// 空闲连接超过 `idle_ttl` 且无新请求时，按需后台回收协程应主动断开并清空池内条目。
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

/// 已借出但尚未打开任何通道的存活 `PooledLeaseHandle` 不得被 LRU 或空闲 TTL 提前关闸淘汰；
/// 池满且全部主机均有存活租约时，新主机应平滑回退为独立连接而不误杀已有租约。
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

    // 借出主机 A 的租约但暂不打开通道，等待超过 idle_ttl 后再并发访问主机 B 触发满容 LRU。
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

    // 此前借出的主机 A 租约仍必须健康可用，绝不能返回 Conflict("SSH connection lease is closed")。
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

    // 主机 A 归还租约后，空闲回收应正常清理该条目。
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

/// SFTP-only 主机必须能在连接池内复用 SFTP 通道，且在联网前 fail-closed 拒绝 Exec 意图。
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

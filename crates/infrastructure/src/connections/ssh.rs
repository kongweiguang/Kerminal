//! Russh SSH service：连接策略集中在此处，各业务能力只创建独立 SSH channel。
//!
//! @author kongweiguang

use std::{
    io,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        AsyncDuplex, ChangedHostKey, CommandStreamHandle, ConnectionIntent, CredentialResolver,
        HostConnectionRepository, HostKeyIdentity, HostKeyStatus, KnownHostsRepository,
        OpenSftpRequest, RemoteConnectionHandle, RemoteConnectionLease, RemoteConnectionService,
        RemoteForwardHandle, RemoteForwardListener, RemoteShellDialect, RemoteShellKind,
        SftpChannelHandle, ShellScriptRequest, TerminalOpenRequest, TunnelChannelHandle,
        TunnelRequest, UnknownHostKey,
    },
    sessions::SessionTransport,
};
use kerminal_domain::{
    connections::{
        ConnectionCapabilities, HostConnectionProfile, HostEndpoint, SshAuthentication,
        SshHostKeyPolicy, is_valid_private_key_path,
    },
    identity::HostId,
};
use russh::client::{self, Handle, Msg};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use super::{
    exec::{encode_exec_command, encode_shell_script},
    proxy::connect_via_proxy,
    terminal::{SshTerminalOwner, make_ssh_terminal_transport},
};

mod agent_forward;
pub(super) use agent_forward::AgentGrant;
mod auth;
use auth::authenticate_peer;
#[cfg(test)]
use auth::{acquire_auth_handle, authenticate_agent_identities_until, unavailable_ssh_agent};
mod channel_replies;
use channel_replies::{
    await_agent_forward_reply, await_session_request_reply, await_subsystem_reply,
    close_channel_best_effort,
};
mod command_stream;
mod disconnect;
use disconnect::{disconnect_one_session_until, disconnect_sessions};
#[cfg(test)]
use disconnect::{
    is_confirmed_remote_transport_end, is_expected_local_disconnect, session_cleanup_result,
};
mod forward_router;
use forward_router::{
    ForwardRouter, RemoteForwardRequestFailure, effective_remote_forward_port,
    is_definitive_remote_forward_request_failure,
};
mod shell_probe;
use shell_probe::{ShellProbeOutcome, probe_remote_shell};
#[path = "ssh_cleanup.rs"]
mod ssh_cleanup;
pub use ssh_cleanup::RusshConnectionCleanupStatus;
use ssh_cleanup::{
    HandshakeRegistrationGuard, PendingHandshakeCleanup, PendingRusshCleanup,
    RusshCleanupReservation, RusshPeerLifetimeOwner, SessionSetGuard,
};
mod streams;
#[cfg(test)]
use streams::local_ssh_transport_cancelled_error;
use streams::{CancellablePeerStream, OwnedPeerStream, PrefixedPeerStream};
mod validation;
use validation::{
    connect_timeout, exec_encoding_error, require_capability, require_ssh_protocol,
    validate_endpoint, validate_profile, validate_tunnel_endpoint, validate_tunnel_target,
};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const RUNTIME_CLEANUP_REAP_BUDGET: Duration = Duration::from_millis(250);
const CANCELLED_HANDSHAKE_JOIN_GRACE: Duration = Duration::from_millis(150);
const DEFAULT_SSH_KEEPALIVE_MAX: usize = 3;
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const MAX_JUMP_HOSTS: usize = 8;
const MAX_SUBSYSTEM_SETUP_BYTES: usize = 1024 * 1024;
const MAX_PRIVATE_KEY_BYTES: usize = 1024 * 1024;
const SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// 将持久配置、凭据库和 known_hosts 注入 SSH adapter，避免基础设施自行决定存储位置。
pub struct RusshRemoteConnectionDependencies {
    pub hosts: Arc<dyn HostConnectionRepository>,
    pub credentials: Arc<dyn CredentialResolver>,
    pub known_hosts: Arc<dyn KnownHostsRepository>,
}

/// 通过真实 russh SSH 会话实现应用层共享连接端口。
pub struct RusshRemoteConnectionService {
    dependencies: Arc<RusshRemoteConnectionDependencies>,
    pending_cleanup: Arc<PendingRusshCleanup>,
    accepting_connections: AtomicBool,
    intake_gate: RwLock<()>,
}

impl RusshRemoteConnectionService {
    /// 只接收应用端口；不持有 UI、MCP 或文件系统的全局状态。
    pub fn new(dependencies: RusshRemoteConnectionDependencies) -> Self {
        Self {
            dependencies: Arc::new(dependencies),
            pending_cleanup: PendingRusshCleanup::new(),
            accepting_connections: AtomicBool::new(true),
            intake_gate: RwLock::new(()),
        }
    }

    /// 返回活跃路由、待回收资源及有界准入配额的快照，供桌面退出协调使用。
    pub fn cleanup_status(&self) -> RusshConnectionCleanupStatus {
        self.pending_cleanup
            .status(self.accepting_connections.load(Ordering::Acquire))
    }

    /// 停止新 SSH 请求；调用方须先关闭消费者 lease/channel，再用同一 deadline 重试 drain。
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.accepting_connections.store(false, Ordering::Release);
        let _gate = tokio::time::timeout_at(deadline, self.intake_gate.write())
            .await
            .map_err(|_| AppError::timeout("SSH service intake shutdown"))?;
        drop(_gate);
        self.pending_cleanup.drain_until(deadline).await
    }

    /// Serialize shutdown against in-flight connection setup while allowing independent operations.
    async fn enter(&self) -> AppResult<tokio::sync::RwLockReadGuard<'_, ()>> {
        let guard = self.intake_gate.read().await;
        if !self.accepting_connections.load(Ordering::Acquire) {
            return Err(AppError::cancelled("SSH service is shutting down"));
        }
        Ok(guard)
    }
}

#[async_trait]
impl RemoteConnectionService for RusshRemoteConnectionService {
    /// 使用路由配额覆盖建立中、活动和待回收连接，避免遗漏独立 SFTP/exec。
    fn activity(&self) -> AppResult<kerminal_application::connections::RemoteConnectionActivity> {
        let status = self.cleanup_status();
        Ok(
            kerminal_application::connections::RemoteConnectionActivity {
                routes: status.reserved_route_owners,
                generation: status.route_generation,
            },
        )
    }
    /// 先读 profile 并校验协议能力，再解密凭据和联网；SFTP-only 主机不会触发 SSH shell 请求。
    async fn connect(
        &self,
        host_id: HostId,
        intent: ConnectionIntent,
        cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        let _intake = self.enter().await?;
        let profile = self.dependencies.hosts.load(&host_id).await?;
        let capabilities = ConnectionCapabilities::for_protocol(profile.protocol);
        require_capability(capabilities, intent)?;
        require_ssh_protocol(&profile)?;
        validate_profile(&profile)?;
        // 每次建连前只做零等待快速收割（已断开 session 与已结束握手），避免单台黑洞主机拖慢健康主机；
        // 仅在 256 路由配额真的耗尽时才做一次有界并发回收并重试准入。
        if self.pending_cleanup.has_pending() {
            self.pending_cleanup.reap_finished_now().await;
        }
        let reservation = match self.pending_cleanup.reserve() {
            Ok(reservation) => reservation,
            Err(error) if self.pending_cleanup.has_pending() => {
                let reap_deadline = tokio::time::Instant::now() + RUNTIME_CLEANUP_REAP_BUDGET;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::cancelled("SSH 连接已取消")),
                    _ = self.pending_cleanup.reap_pending_until(reap_deadline) => {}
                }
                self.pending_cleanup.reserve().map_err(|_| error)?
            }
            Err(error) => return Err(error),
        };
        let forward_router = Arc::new(ForwardRouter {
            host_key_policy: profile.host_key_policy,
            agent: profile
                .forward_agent
                .then(|| agent_forward::AgentForward::new(true)),
            ..Default::default()
        });
        let sessions = connect_route(
            &profile,
            &self.dependencies,
            Arc::clone(&forward_router),
            Arc::clone(&self.pending_cleanup),
            Arc::clone(&reservation),
            &cancel,
        )
        .await?;
        let Some(target) = sessions.last().cloned() else {
            let _ = disconnect_sessions(
                &sessions,
                &self.pending_cleanup,
                &reservation,
                "Kerminal SSH route created no target",
            )
            .await;
            reservation.finish_route();
            return Err(AppError::infrastructure(
                "SSH route did not create a target connection",
            ));
        };
        let closed = Arc::new(AtomicBool::new(false));
        let lifetime_owner = RusshPeerLifetimeOwner::new(
            Arc::clone(&self.pending_cleanup),
            Arc::clone(&reservation),
            sessions.clone(),
            Arc::clone(&closed),
        );
        let operation_timeout = connect_timeout(profile.connect_timeout_ms);
        let probe_shell = intent == ConnectionIntent::Terminal
            || (intent == ConnectionIntent::Exec
                && profile.shell_dialect == RemoteShellDialect::Unknown);
        let (shell_kind, shell_dialect) = if probe_shell {
            let probe_timeout = SHELL_PROBE_TIMEOUT.min(operation_timeout);
            match probe_remote_shell(&target, profile.shell_dialect, probe_timeout, &cancel).await {
                Ok(ShellProbeOutcome::Detected(detected)) => (detected.kind, detected.dialect),
                Ok(ShellProbeOutcome::Unrecognized(reason)) => {
                    tracing::warn!(
                        host_id = %profile.host_id,
                        reason,
                        "SSH shell probe did not identify a managed shell; falling back to default shell"
                    );
                    (RemoteShellKind::Unknown, profile.shell_dialect)
                }
                Err(_) if cancel.is_cancelled() => {
                    let _ = disconnect_sessions(
                        &sessions,
                        &self.pending_cleanup,
                        &reservation,
                        "Kerminal shell probe cancelled",
                    )
                    .await;
                    return Err(AppError::cancelled("SSH shell capability probe cancelled"));
                }
                Err(error) => {
                    tracing::warn!(
                        host_id = %profile.host_id,
                        error_code = error.public_code().as_str(),
                        "SSH shell probe failed; falling back to default shell"
                    );
                    (RemoteShellKind::Unknown, profile.shell_dialect)
                }
            }
        } else {
            (RemoteShellKind::Unknown, profile.shell_dialect)
        };
        let peer = Arc::new(RusshPeer {
            host_id: profile.host_id.clone(),
            capabilities,
            shell_dialect,
            shell_kind,
            operation_timeout,
            target,
            sessions,
            forward_router,
            closing: Arc::new(AtomicBool::new(false)),
            closed,
            close_lock: Arc::new(Mutex::new(())),
            shutdown: CancellationToken::new(),
            lifetime_owner,
        });
        Ok(RemoteConnectionLease::new(peer))
    }
}

/// 保持一条到 target 的完整 jump chain；Russh 的 handler 会把服务端端口转发 channel 路由到本连接。
pub(super) struct RusshPeer {
    pub(super) host_id: HostId,
    pub(super) capabilities: ConnectionCapabilities,
    pub(super) shell_dialect: RemoteShellDialect,
    shell_kind: RemoteShellKind,
    operation_timeout: Duration,
    target: Arc<RusshPeerSession>,
    sessions: Vec<Arc<RusshPeerSession>>,
    forward_router: Arc<ForwardRouter>,
    closing: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    close_lock: Arc<Mutex<()>>,
    shutdown: CancellationToken,
    lifetime_owner: Arc<RusshPeerLifetimeOwner>,
}

pub(super) struct RusshPeerSession {
    pub(super) handle: Mutex<Handle<RusshHandler>>,
    pub(super) endpoint: HostEndpoint,
    pub(super) disconnected: AtomicBool,
    /// disconnect 已入队后跨 close 重试保留，避免再次发送或误判稍后到达的完成 sentinel。
    pub(super) disconnect_requested: AtomicBool,
    pub(super) transport_cancel: CancellationToken,
    /// 握手成功后安装目标 peer 的 Agent owner，确保清理和 session 使用相同 deadline。
    agent: StdMutex<Option<Arc<agent_forward::AgentForward>>>,
}

#[async_trait]
impl RemoteConnectionHandle for RusshPeer {
    /// 该连接只绑定创建时解析出的主机 ID，不允许调用方在 lease 内切换目标。
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// 能力来自已验证的目标协议，连接完成后不再根据调用方请求放宽。
    fn capabilities(&self) -> ConnectionCapabilities {
        self.capabilities
    }

    /// 使用 host profile 中可信的 shell dialect 编码结构化命令。
    fn shell_dialect(&self) -> RemoteShellDialect {
        self.shell_dialect
    }

    /// 只返回本连接认证后精确 nonce 应答的 shell 类型，不将 Posix 方言猜成 Bash。
    fn shell_kind(&self) -> RemoteShellKind {
        self.shell_kind
    }

    /// 结合关闭标记与底层 russh Handle 状态判断连接是否仍存活，供连接池借出前快速淘汰死连接。
    ///
    /// @author kongweiguang
    fn is_alive(&self) -> bool {
        if self.closing.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
            return false;
        }
        self.sessions.iter().all(|session| {
            !session.disconnected.load(Ordering::Acquire)
                && !session.transport_cancel.is_cancelled()
                && session
                    .handle
                    .try_lock()
                    .map_or(true, |handle| !handle.is_closed())
        })
    }

    /// 建立独立 PTY；只有显式启用时先确认 Agent 转发，terminal pump 仍持有 peer Arc。
    async fn open_terminal(
        &self,
        request: TerminalOpenRequest,
        cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        self.ensure_open()?;
        let mut channel = self.open_session_channel(&cancel).await?;
        let agent = self
            .target
            .agent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let grant = if let Some(agent) = agent {
            let sent = tokio::select! {
                _ = self.shutdown.cancelled() => Err(AppError::cancelled("SSH lease is closing")),
                _ = cancel.cancelled() => Err(AppError::cancelled("SSH Agent 转发请求已取消")),
                result = tokio::time::timeout(self.operation_timeout, channel.agent_forward(true)) => match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(russh_error("SSH Agent 转发请求发送失败", error)),
                    Err(_) => Err(AppError::timeout("SSH Agent 转发请求")),
                },
            };
            if let Err(error) = sent {
                close_channel_best_effort(&mut channel).await;
                return Err(error);
            }
            await_agent_forward_reply(
                &mut channel,
                &cancel,
                &self.shutdown,
                self.operation_timeout,
            )
            .await?;
            match agent.arm() {
                Some(grant) => Some(grant),
                None => {
                    close_channel_best_effort(&mut channel).await;
                    return Err(AppError::cancelled("SSH Agent 转发正在关闭"));
                }
            }
        } else {
            None
        };
        let result = make_ssh_terminal_transport(
            channel,
            request,
            self.shell_dialect,
            self.shell_kind,
            self.operation_timeout,
            SshTerminalOwner {
                peer: Arc::new(self.clone_for_channel()),
                agent_grant: grant.clone(),
            },
            cancel,
        )
        .await;
        match result {
            Ok(transport) => Ok(transport),
            Err(error) => {
                if let Some(grant) = grant {
                    let deadline = tokio::time::Instant::now() + CLOSE_OPERATION_TIMEOUT;
                    if let Err(cleanup) = grant.close_until(deadline).await {
                        return Err(error.with_source(cleanup));
                    }
                }
                Err(error)
            }
        }
    }

    /// 建立独立 exec channel，并通过有界事件队列分发 stdout、stderr 和真实退出状态。
    async fn exec_stream(
        &self,
        request: kerminal_application::connections::ExecRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        let command =
            encode_exec_command(&request, self.shell_dialect).map_err(exec_encoding_error)?;
        self.open_exec_stream(command, cancel).await
    }

    /// 原始脚本仅用于明确选择 shell 语义的请求，环境变量仍由可信 profile 方言安全编码。
    async fn exec_shell(
        &self,
        request: ShellScriptRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        let command =
            encode_shell_script(&request, self.shell_dialect).map_err(exec_encoding_error)?;
        self.open_exec_stream(command, cancel).await
    }

    /// 打开独立 SFTP subsystem channel；传输 stream 拥有该 channel，不关闭 lease 的其它 channel。
    async fn open_sftp(
        &self,
        _request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        let mut channel = self.open_session_channel(&cancel).await?;
        tokio::select! {
            _ = cancel.cancelled() => { close_channel_best_effort(&mut channel).await; return Err(AppError::cancelled("SSH SFTP 请求已取消")); }
            result = tokio::time::timeout(self.operation_timeout, channel.request_subsystem(true, "sftp")) => match result {
                Ok(Ok(())) => {},
                Ok(Err(error)) => { close_channel_best_effort(&mut channel).await; return Err(russh_error("SSH SFTP subsystem 请求发送失败", error)); },
                Err(_) => { close_channel_best_effort(&mut channel).await; return Err(AppError::timeout("SSH SFTP subsystem request send")); },
            },
        }
        let (channel, initial_data) =
            await_subsystem_reply(channel, &cancel, self.operation_timeout).await?;
        let stream = PrefixedPeerStream::new(
            Box::new(channel.into_stream()),
            initial_data,
            Arc::new(self.clone_for_channel()),
        );
        Ok(SftpChannelHandle::new(Box::new(stream)))
    }

    /// 打开一个独立 direct-tcpip channel 连接 SSH server 可达的目标 TCP endpoint。
    async fn open_tunnel(
        &self,
        request: TunnelRequest,
        cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        validate_tunnel_endpoint(&request.destination)?;
        let deadline = tokio::time::Instant::now() + self.operation_timeout;
        let channel = {
            let handle = tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => return Err(AppError::cancelled("SSH lease is closing")),
                _ = cancel.cancelled() => return Err(AppError::cancelled("SSH tunnel 请求已取消")),
                result = tokio::time::timeout_at(deadline, self.target.handle.lock()) => match result {
                    Ok(handle) => handle,
                    Err(_) => return Err(AppError::timeout("SSH tunnel channel")),
                },
            };
            self.ensure_open()?;
            if tokio::time::Instant::now() >= deadline {
                return Err(AppError::timeout("SSH tunnel channel"));
            }
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => return Err(AppError::cancelled("SSH lease is closing")),
                _ = cancel.cancelled() => return Err(AppError::cancelled("SSH tunnel 请求已取消")),
                result = tokio::time::timeout_at(deadline, handle.channel_open_direct_tcpip(request.destination.host.clone(), u32::from(request.destination.port), "127.0.0.1", 0)) => match result {
                    Ok(Ok(channel)) => channel,
                    Ok(Err(error)) => return Err(russh_error("SSH direct-tcpip channel 打开失败", error)),
                    Err(_) => return Err(AppError::timeout("SSH tunnel channel")),
                },
            }
        };
        let stream = OwnedPeerStream::new(
            Box::new(channel.into_stream()),
            Arc::new(self.clone_for_channel()),
        );
        Ok(TunnelChannelHandle::new(Box::new(stream)))
    }

    /// 只有明确受理才发布 listener；请求结果未知时隔离旧端口或动态入口，不能让重试接收旧 channel。
    ///
    /// @author kongweiguang
    async fn request_remote_forward(
        &self,
        request: kerminal_application::connections::RemoteForwardRequest,
        cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        if request.bind_host.trim().is_empty() || request.bind_host.chars().any(char::is_control) {
            return Err(AppError::invalid(
                "SSH remote-forward bind address is invalid",
            ));
        }
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("SSH remote-forward 请求已取消"));
        }
        self.ensure_open()?;
        let (sender, receiver) = mpsc::channel(16);
        if request.bind_port == 0 {
            self.forward_router.register_pending(sender.clone())?;
        } else {
            self.forward_router
                .register(u32::from(request.bind_port), sender.clone())?;
        }
        let deadline = tokio::time::Instant::now() + self.operation_timeout;
        let port = {
            let handle = tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    self.forward_router.remove_request(request.bind_port);
                    return Err(AppError::cancelled("SSH lease is closing"));
                }
                _ = cancel.cancelled() => {
                    self.forward_router.remove_request(request.bind_port);
                    return Err(AppError::cancelled("SSH remote-forward 请求已取消"));
                }
                result = tokio::time::timeout_at(deadline, self.target.handle.lock()) => match result {
                    Ok(handle) => handle,
                    Err(_) => {
                        self.forward_router.remove_request(request.bind_port);
                        return Err(AppError::timeout("SSH remote-forward"));
                    }
                },
            };
            if let Err(error) = self.ensure_open() {
                self.forward_router.remove_request(request.bind_port);
                return Err(error);
            }
            if tokio::time::Instant::now() >= deadline {
                self.forward_router.remove_request(request.bind_port);
                return Err(AppError::timeout("SSH remote-forward"));
            }
            let result = tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => Err(RemoteForwardRequestFailure::Unknown(AppError::cancelled("SSH lease is closing"))),
                _ = cancel.cancelled() => Err(RemoteForwardRequestFailure::Unknown(AppError::cancelled("SSH remote-forward 请求已取消"))),
                result = tokio::time::timeout_at(deadline, handle.tcpip_forward(request.bind_host.clone(), u32::from(request.bind_port))) => match result {
                    Ok(Ok(port)) => Ok(port),
                    Ok(Err(error)) => {
                        let definitive = is_definitive_remote_forward_request_failure(&error);
                        let error = russh_error("SSH remote-forward 请求失败", error);
                        Err(if definitive {
                            RemoteForwardRequestFailure::Definitive(error)
                        } else {
                            RemoteForwardRequestFailure::Unknown(error)
                        })
                    },
                    Err(_) => Err(RemoteForwardRequestFailure::Unknown(AppError::timeout("SSH remote-forward"))),
                },
            };
            match result {
                Ok(port) => port,
                Err(RemoteForwardRequestFailure::Definitive(error)) => {
                    self.forward_router.remove_request(request.bind_port);
                    return Err(error);
                }
                Err(RemoteForwardRequestFailure::Unknown(error)) => {
                    drop(handle);
                    self.isolate_unknown_remote_forward_setup(
                        &request.bind_host,
                        request.bind_port,
                    )
                    .await;
                    return Err(error);
                }
            }
        };
        let bind_port = match effective_remote_forward_port(request.bind_port, port) {
            Ok(bind_port) => bind_port,
            Err(error) => {
                self.isolate_unknown_remote_forward_setup(&request.bind_host, request.bind_port)
                    .await;
                return Err(error);
            }
        };
        if request.bind_port == 0
            && let Err(error) = self
                .forward_router
                .promote_pending(u32::from(bind_port), sender)
        {
            self.cancel_remote_forward_best_effort(request.bind_host.clone(), u32::from(bind_port))
                .await;
            return Err(error);
        }
        Ok(RemoteForwardHandle::new(Box::new(
            RusshRemoteForwardListener {
                session: Arc::clone(&self.target),
                router: Arc::clone(&self.forward_router),
                receiver,
                bind_host: request.bind_host,
                bind_port,
                closed: false,
                peer: Arc::new(self.clone_for_channel()),
                operation_timeout: self.operation_timeout,
            },
        )))
    }

    /// 只在 lease owner 显式关闭时断开所有 jump hop 与 target 连接。
    async fn close_until(&self, deadline: tokio::time::Instant, reason: &str) -> AppResult<()> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.closing.store(true, Ordering::Release);
        self.shutdown.cancel();
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            self.cancel_session_transports();
            return Err(AppError::timeout("SSH lease close deadline"));
        }
        let force_close_budget = (remaining / 2).min(Duration::from_millis(500));
        let graceful_deadline = deadline - force_close_budget;
        let _close_guard =
            match tokio::time::timeout_at(graceful_deadline, self.close_lock.lock()).await {
                Ok(guard) => guard,
                Err(_) => {
                    self.cancel_session_transports();
                    return Err(AppError::timeout("SSH lease close lock"));
                }
            };
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.forward_router.clear();
        let mut first_error = None;
        for session in self.sessions.iter().rev() {
            if session.disconnected.load(Ordering::Acquire) {
                continue;
            }
            if let Err(error) =
                disconnect_one_session_until(session, reason, graceful_deadline, deadline).await
            {
                first_error.get_or_insert(error);
            }
        }
        if self
            .sessions
            .iter()
            .all(|session| session.disconnected.load(Ordering::Acquire))
        {
            self.closed.store(true, Ordering::Release);
            self.lifetime_owner.mark_closed();
        }
        if !self.closed.load(Ordering::Acquire) && tokio::time::Instant::now() >= deadline {
            self.cancel_session_transports();
        }
        if let Some(error) = first_error {
            Err(error)
        } else if self.closed.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(AppError::timeout("SSH lease task shutdown"))
        }
    }
}

impl RusshPeer {
    /// 关闭期限耗尽时同步取消所有底层 transport token，但保留 Handle 供后续 close_until join。
    fn cancel_session_transports(&self) {
        for session in &self.sessions {
            session.transport_cancel.cancel();
            if let Some(agent) = session
                .agent
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
            {
                agent.cancel();
            }
        }
    }

    /// 克隆句柄时共享 sessions 与转发路由，使 channel 不依赖调用栈中的借用寿命。
    fn clone_for_channel(&self) -> Self {
        Self {
            host_id: self.host_id.clone(),
            capabilities: self.capabilities,
            shell_dialect: self.shell_dialect,
            shell_kind: self.shell_kind,
            operation_timeout: self.operation_timeout,
            target: Arc::clone(&self.target),
            sessions: self.sessions.clone(),
            forward_router: Arc::clone(&self.forward_router),
            closing: Arc::clone(&self.closing),
            closed: Arc::clone(&self.closed),
            close_lock: Arc::clone(&self.close_lock),
            shutdown: self.shutdown.clone(),
            lifetime_owner: Arc::clone(&self.lifetime_owner),
        }
    }

    /// 打开并确认一次独立 exec channel，再把双方向事件桥接到有界应用流。
    async fn open_exec_stream(
        &self,
        command: String,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        validate_tunnel_target(&self.target.endpoint)?;
        let mut channel = self.open_session_channel(&cancel).await?;
        tokio::select! {
            _ = cancel.cancelled() => { close_channel_best_effort(&mut channel).await; return Err(AppError::cancelled("SSH exec 请求已取消")); }
            result = tokio::time::timeout(self.operation_timeout, channel.exec(true, command.into_bytes())) => match result {
                Ok(Ok(())) => {},
                Ok(Err(error)) => { close_channel_best_effort(&mut channel).await; return Err(russh_error("SSH exec 请求发送失败", error)); },
                Err(_) => { close_channel_best_effort(&mut channel).await; return Err(AppError::timeout("SSH exec request send")); },
            },
        }
        let (channel, initial_events) =
            await_session_request_reply(channel, &cancel, self.operation_timeout).await?;
        let (reader, writer) = channel.split();
        // 子模块只接收准入成功的 channel 半部；child token 让调用方取消能关闭本 channel。
        let pump_cancel = cancel.child_token();
        Ok(command_stream::from_channel(
            reader,
            writer,
            Arc::new(self.clone_for_channel()),
            pump_cancel,
            initial_events,
        ))
    }

    /// 为每项功能创建独立 session channel，串行化的只是短暂 channel-open 请求。
    async fn open_session_channel(
        &self,
        cancel: &CancellationToken,
    ) -> AppResult<russh::Channel<Msg>> {
        let deadline = tokio::time::Instant::now() + self.operation_timeout;
        let handle = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(AppError::cancelled("SSH lease is closing")),
            _ = cancel.cancelled() => return Err(AppError::cancelled("SSH session channel 请求已取消")),
            result = tokio::time::timeout_at(deadline, self.target.handle.lock()) => match result {
                Ok(handle) => handle,
                Err(_) => return Err(AppError::timeout("SSH session channel")),
            },
        };
        self.ensure_open()?;
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::timeout("SSH session channel"));
        }
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => Err(AppError::cancelled("SSH lease is closing")),
            _ = cancel.cancelled() => Err(AppError::cancelled("SSH session channel 请求已取消")),
            result = tokio::time::timeout_at(deadline, handle.channel_open_session()) => match result {
                Ok(Ok(channel)) => Ok(channel),
                Ok(Err(error)) => Err(russh_error("SSH session channel 打开失败", error)),
                Err(_) => Err(AppError::timeout("SSH session channel")),
            },
        }
    }

    /// 拒绝在 lease 已显式关闭后创建新 channel，避免对失效 session 做隐式重连。
    fn ensure_open(&self) -> AppResult<()> {
        if self.closing.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
            Err(AppError::conflict("SSH connection lease is closed"))
        } else {
            Ok(())
        }
    }

    /// 结果未知时继续由当前 peer 持有回收责任，只撤销可信的固定请求端口，不使用异常回执猜测端口。
    ///
    /// @author kongweiguang
    async fn isolate_unknown_remote_forward_setup(&self, address: &str, requested_port: u16) {
        self.forward_router.retain_unknown_request(requested_port);
        if requested_port != 0
            && self
                .cancel_remote_forward_best_effort(address.to_owned(), u32::from(requested_port))
                .await
        {
            self.forward_router.confirm_cancel(requested_port);
        }
    }

    /// 撤销尝试有界，只有真实成功 ACK 返回 true；调用方始终保留原始失败，不把清理当启动成功。
    ///
    /// @author kongweiguang
    async fn cancel_remote_forward_best_effort(&self, address: String, port: u32) -> bool {
        let result = tokio::time::timeout(CLOSE_OPERATION_TIMEOUT, async {
            self.target
                .handle
                .lock()
                .await
                .cancel_tcpip_forward(address, port)
                .await
        })
        .await;
        matches!(result, Ok(Ok(())))
    }
}

/// Russh handler 按连接策略判断主机密钥，并管理服务端发起的转发通道。
pub(super) struct RusshHandler {
    endpoint: HostEndpoint,
    known_hosts: Arc<dyn KnownHostsRepository>,
    decision_error: Arc<StdMutex<Option<AppError>>>,
    forward_router: Arc<ForwardRouter>,
}

impl client::Handler for RusshHandler {
    type Error = russh::Error;

    /// 自动模式保持原有尽力记录；严格模式对未知、变化和存储错误均拒绝握手。
    ///
    /// @author kongweiguang
    async fn check_server_key(
        &mut self,
        server_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_key.public_key();
        let fingerprint = key.fingerprint(russh::keys::HashAlg::Sha256).to_string();
        let algorithm = key.algorithm().to_string();
        let public_key_openssh = match key.to_openssh() {
            Ok(public_key) => public_key,
            Err(error) => {
                *self
                    .decision_error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) =
                    Some(AppError::infrastructure_with_source(
                        "SSH host key serialization failed",
                        error,
                    ));
                return Ok(false);
            }
        };
        let identity = HostKeyIdentity {
            algorithm,
            fingerprint_sha256: fingerprint,
            public_key_openssh,
        };
        if self.forward_router.host_key_policy == SshHostKeyPolicy::Strict {
            let error = match self
                .known_hosts
                .inspect_strict(&self.endpoint, &identity)
                .await
            {
                Ok(HostKeyStatus::Known) => return Ok(true),
                Ok(HostKeyStatus::Unknown) => AppError::infrastructure_with_source(
                    "SSH 主机密钥未知，请核对指纹后确认信任",
                    UnknownHostKey {
                        endpoint: self.endpoint.clone(),
                        identity,
                    },
                ),
                Ok(HostKeyStatus::Changed {
                    previous_fingerprint_sha256,
                }) => AppError::infrastructure_with_source(
                    "SSH 主机密钥已变化，连接已拒绝，请核查服务端身份",
                    ChangedHostKey {
                        endpoint: self.endpoint.clone(),
                        identity,
                        previous_fingerprint_sha256,
                    },
                ),
                Err(error) => AppError::infrastructure_with_source(
                    "SSH known_hosts 读取失败，严格校验已拒绝连接",
                    error,
                ),
            };
            *self
                .decision_error
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(error);
            return Ok(false);
        }
        match self.known_hosts.inspect(&self.endpoint, &identity).await {
            Ok(status) => {
                if status != HostKeyStatus::Known {
                    // 自动信任后写入只是后台记录；失败不能改变握手结果，也不能留下
                    // decision_error 把后续 KEX/认证错误误分类成主机密钥错误。
                    if let Err(error) = self.known_hosts.record(&self.endpoint, &identity).await {
                        tracing::warn!(
                            error = %error,
                            "SSH known_hosts 自动记录主机密钥失败；连接继续"
                        );
                    }
                }
                Ok(true)
            }
            Err(error) => {
                // 读取失败同样只是记录能力降级；普通连接必须照常完成握手。
                tracing::warn!(
                    error = %error,
                    "SSH known_hosts 读取主机密钥状态失败；连接继续"
                );
                Ok(true)
            }
        }
    }

    /// 入站 Agent channel 还须通过本 peer 的显式配置和 PTY 准入，绝不转发到其它跳板。
    ///
    /// @author kongweiguang
    async fn server_channel_open_agent_forward(
        &mut self,
        channel: russh::Channel<Msg>,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if let Some(agent) = &self.forward_router.agent {
            agent.accept(channel, reply);
        } else {
            // russh 的 reply 在 Drop 时发送 AdministrativelyProhibited；避免在会话回调里等待自身队列。
            drop(reply);
        }
        Ok(())
    }

    /// 接收精确路由或动态回执窗口的 channel；退休端口、非法端口与满队列均显式拒绝。
    ///
    /// @author kongweiguang
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        if let Some(sender) = self.forward_router.sender(connected_port) {
            match sender.try_reserve() {
                Ok(permit) => {
                    reply.accept().await;
                    permit.send(channel);
                }
                Err(_) => {
                    reply
                        .reject(russh::ChannelOpenFailure::ResourceShortage)
                        .await;
                }
            }
        } else {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
        }
        Ok(())
    }
}

impl Drop for RusshHandler {
    /// 远端异常断线也取消 Agent I/O；显式关闭另由 session owner 等待任务回收。
    fn drop(&mut self) {
        if let Some(agent) = &self.forward_router.agent {
            agent.cancel();
        }
    }
}

/// 每个 route hop 记录 endpoint 和认证材料。
#[derive(Clone)]
struct PeerSpec {
    endpoint: HostEndpoint,
    authentication: Option<SshAuthentication>,
}

/// 同一 peer handshake 共享的转发路由器与清理所有者；保留 Arc 身份以确保关闭仍落到原 owner。
///
/// @author kongweiguang
struct PeerConnectionContext {
    forward_router: Arc<ForwardRouter>,
    pending_cleanup: Arc<PendingRusshCleanup>,
    reservation: Arc<RusshCleanupReservation>,
}

/// 按 proxy → jump hosts → target 顺序建立完整认证链；跳板单独应用密钥策略且不能代理本机 Agent。
///
/// @author kongweiguang
async fn connect_route(
    profile: &HostConnectionProfile,
    dependencies: &RusshRemoteConnectionDependencies,
    forward_router: Arc<ForwardRouter>,
    pending_cleanup: Arc<PendingRusshCleanup>,
    reservation: Arc<RusshCleanupReservation>,
    cancel: &CancellationToken,
) -> AppResult<Vec<Arc<RusshPeerSession>>> {
    let route = peer_specs(profile)?;
    let first = route
        .first()
        .ok_or_else(|| AppError::invalid("SSH route has no peers"))?;
    let stream: Box<dyn AsyncDuplex> = if let Some(proxy) = &profile.route.proxy {
        tokio::select! {
            _ = cancel.cancelled() => return Err(AppError::cancelled("SSH proxy route cancelled")),
            result = tokio::time::timeout(connect_timeout(profile.connect_timeout_ms), connect_via_proxy(proxy, &first.endpoint, dependencies.credentials.as_ref(), cancel)) => match result {
                Ok(Ok(stream)) => stream,
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err(AppError::timeout("SSH proxy handshake")),
            }
        }
    } else {
        connect_tcp(&first.endpoint, profile.connect_timeout_ms, cancel).await?
    };
    let mut sessions = SessionSetGuard::new(Arc::clone(&pending_cleanup), Arc::clone(&reservation));
    let mut next_stream = Some(stream);
    let peer_count = route.len();
    for (index, spec) in route.into_iter().enumerate() {
        if cancel.is_cancelled() {
            let _ = disconnect_sessions(
                sessions.sessions(),
                &pending_cleanup,
                &reservation,
                "Kerminal SSH route cancelled",
            )
            .await;
            return Err(AppError::cancelled("SSH connection route cancelled"));
        }
        let stream = next_stream
            .take()
            .ok_or_else(|| AppError::infrastructure("SSH route stream was not initialized"))?;
        let authentication = spec.authentication.clone();
        let session = match connect_peer(
            profile,
            dependencies,
            spec,
            stream,
            PeerConnectionContext {
                forward_router: if index + 1 == peer_count {
                    Arc::clone(&forward_router)
                } else {
                    Arc::new(ForwardRouter {
                        host_key_policy: profile.host_key_policy,
                        ..Default::default()
                    })
                },
                pending_cleanup: Arc::clone(&pending_cleanup),
                reservation: Arc::clone(&reservation),
            },
            cancel,
        )
        .await
        {
            Ok(session) => session,
            Err(error) => {
                let _ = disconnect_sessions(
                    sessions.sessions(),
                    &pending_cleanup,
                    &reservation,
                    "Kerminal SSH route setup failed",
                )
                .await;
                return Err(error);
            }
        };
        sessions.push(Arc::clone(&session));
        let Some(authentication) = authentication.as_ref() else {
            let _ = disconnect_sessions(
                sessions.sessions(),
                &pending_cleanup,
                &reservation,
                "Kerminal SSH peer has no authentication",
            )
            .await;
            return Err(AppError::invalid("SSH peer has no authentication method"));
        };
        if let Err(error) = authenticate_peer(
            &session,
            authentication,
            dependencies.credentials.as_ref(),
            cancel,
            profile.connect_timeout_ms,
        )
        .await
        {
            let _ = disconnect_sessions(
                sessions.sessions(),
                &pending_cleanup,
                &reservation,
                "Kerminal SSH peer authentication failed",
            )
            .await;
            return Err(error);
        }
        if index + 1 < peer_count {
            let next = peer_specs(profile)?
                .get(index + 1)
                .cloned()
                .ok_or_else(|| AppError::infrastructure("SSH route hop is missing"))?;
            // 跳板 direct-tcpip 的锁等待与 channel 打开共享同一次有界预算，避免排队时无限挂起。
            let jump_deadline =
                tokio::time::Instant::now() + connect_timeout(profile.connect_timeout_ms);
            let handle = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = disconnect_sessions(
                        sessions.sessions(),
                        &pending_cleanup,
                        &reservation,
                        "Kerminal SSH jump setup cancelled",
                    )
                    .await;
                    return Err(AppError::cancelled("SSH jump connection cancelled"));
                }
                result = tokio::time::timeout_at(jump_deadline, session.handle.lock()) => match result {
                    Ok(handle) => handle,
                    Err(_) => {
                        let _ = disconnect_sessions(
                            sessions.sessions(),
                            &pending_cleanup,
                            &reservation,
                            "Kerminal SSH jump lock timed out",
                        )
                        .await;
                        return Err(AppError::timeout("SSH jump channel"));
                    }
                },
            };
            let open_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(AppError::cancelled("SSH jump connection cancelled")),
                result = tokio::time::timeout_at(jump_deadline, handle.channel_open_direct_tcpip(next.endpoint.host.clone(), u32::from(next.endpoint.port), "127.0.0.1", 0)) => match result {
                    Ok(Ok(channel)) => Ok(channel),
                    Ok(Err(error)) => Err(russh_error("SSH jump channel open failed", error)),
                    Err(_) => Err(AppError::timeout("SSH jump channel")),
                }
            };
            drop(handle);
            let channel = match open_result {
                Ok(channel) => channel,
                Err(error) => {
                    let _ = disconnect_sessions(
                        sessions.sessions(),
                        &pending_cleanup,
                        &reservation,
                        "Kerminal SSH jump channel failed",
                    )
                    .await;
                    return Err(error);
                }
            };
            next_stream = Some(Box::new(channel.into_stream()));
        }
    }
    Ok(sessions.into_sessions())
}

/// 完成一个 SSH peer 的加密 handshake；密钥策略由 handler 执行，认证在路由层追加。
/// 将同一 handshake 的清理资源打包，避免丢失任何回收 owner。
///
/// @author kongweiguang
async fn connect_peer(
    profile: &HostConnectionProfile,
    dependencies: &RusshRemoteConnectionDependencies,
    spec: PeerSpec,
    stream: Box<dyn AsyncDuplex>,
    context: PeerConnectionContext,
    cancel: &CancellationToken,
) -> AppResult<Arc<RusshPeerSession>> {
    let PeerConnectionContext {
        forward_router,
        pending_cleanup,
        reservation,
    } = context;
    let transport_cancel = CancellationToken::new();
    let stream: Box<dyn AsyncDuplex> =
        Box::new(CancellablePeerStream::new(stream, transport_cancel.clone()));
    let decision_error = Arc::new(StdMutex::new(None));
    let agent = forward_router.agent.clone();
    let handler = RusshHandler {
        endpoint: spec.endpoint.clone(),
        known_hosts: Arc::clone(&dependencies.known_hosts),
        decision_error: Arc::clone(&decision_error),
        forward_router,
    };
    let config = russh::client::Config {
        nodelay: true,
        // `Some(0)` 在 russh 内会退化为 0ms 立即超时断线循环，入口防御性按关闭保活处理。
        keepalive_interval: profile
            .keepalive_interval_ms
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis),
        keepalive_max: DEFAULT_SSH_KEEPALIVE_MAX,
        ..Default::default()
    };
    let timeout = connect_timeout(profile.connect_timeout_ms);
    let task = tokio::spawn(client::connect_stream(Arc::new(config), stream, handler));
    let handshake = PendingHandshakeCleanup::new(
        Arc::clone(&reservation),
        spec.endpoint.clone(),
        Arc::clone(&decision_error),
        transport_cancel.clone(),
        task,
    );
    let mut registration =
        HandshakeRegistrationGuard::new(Arc::clone(&pending_cleanup), Arc::clone(&handshake));
    let handshake_deadline = tokio::time::Instant::now() + timeout;
    let connected = tokio::select! {
        _ = cancel.cancelled() => {
            handshake.cancel();
            let reap_deadline = tokio::time::Instant::now() + CANCELLED_HANDSHAKE_JOIN_GRACE;
            if handshake.close_until(reap_deadline).await.is_ok() && handshake.is_complete() {
                registration.disarm();
            } else {
                registration.retain();
            }
            return Err(AppError::cancelled("SSH handshake cancelled"));
        }
        result = handshake.session_until(handshake_deadline) => result,
    };
    let session = match connected {
        Ok(Some(session)) => {
            registration.disarm();
            session
        }
        Ok(None) => {
            registration.disarm();
            return Err(AppError::infrastructure(
                "SSH handshake completed without a session",
            ));
        }
        Err(error) => {
            if handshake.is_complete() {
                registration.disarm();
            } else {
                handshake.cancel();
                let reap_deadline = tokio::time::Instant::now() + CANCELLED_HANDSHAKE_JOIN_GRACE;
                if handshake.close_until(reap_deadline).await.is_ok() && handshake.is_complete() {
                    registration.disarm();
                } else {
                    registration.retain();
                }
            }
            return Err(error);
        }
    };
    *session
        .agent
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = agent;
    Ok(session)
}

/// 统一创建 handle owner；目标 Agent owner 在握手交接成功后安装，取消握手不会产生转发任务。
fn make_peer_session(
    handle: Handle<RusshHandler>,
    endpoint: &HostEndpoint,
    transport_cancel: CancellationToken,
) -> Arc<RusshPeerSession> {
    Arc::new(RusshPeerSession {
        handle: Mutex::new(handle),
        endpoint: endpoint.clone(),
        disconnected: AtomicBool::new(false),
        disconnect_requested: AtomicBool::new(false),
        transport_cancel,
        agent: StdMutex::new(None),
    })
}

/// 为单次认证步骤统一附加取消与绝对截止时间，防止锁等待或服务器无响应绕过预算。
/// 为直连与代理 SSH TCP socket 统一开启 TCP_NODELAY 与 OS 级 TCP Keepalive。
///
/// 即使主机显式关闭 SSH 应用层心跳或经过严苛 NAT/VPN 网关，OS 层保活仍可稳定连接映射
/// 并在半开故障时更快回收；若少数平台或受限 socket 不支持 keepalive，仅记录调试日志不阻断建连。
///
/// @author kongweiguang
pub(super) fn configure_ssh_tcp_socket(stream: &tokio::net::TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_IDLE)
        .with_interval(TCP_KEEPALIVE_INTERVAL);
    if let Err(error) = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        tracing::debug!(error = %error, "SSH TCP keepalive setup skipped on this socket");
    }
    Ok(())
}

/// 使用 Tokio TCP stream 连接最外层 endpoint，超时与用户取消均可中止网络拨号。
async fn connect_tcp(
    endpoint: &HostEndpoint,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> AppResult<Box<dyn AsyncDuplex>> {
    validate_endpoint(endpoint)?;
    let stream = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("SSH TCP connection cancelled")),
        result = tokio::time::timeout(connect_timeout(timeout_ms), tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port))) => match result {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return Err(AppError::infrastructure_with_source("SSH TCP connection failed", error)),
            Err(_) => return Err(AppError::timeout("SSH TCP connection")),
        }
    };
    configure_ssh_tcp_socket(&stream).map_err(|error| {
        AppError::infrastructure_with_source("SSH TCP socket setup failed", error)
    })?;
    Ok(Box::new(stream))
}

/// 解析 route 中每个 SSH peer 的身份和认证引用，跳板序号沿用 profile 中的稳定顺序。
fn peer_specs(profile: &HostConnectionProfile) -> AppResult<Vec<PeerSpec>> {
    if profile.route.jump_hosts.len() > MAX_JUMP_HOSTS {
        return Err(AppError::invalid("SSH route exceeds the jump-host limit"));
    }
    let mut peers = profile
        .route
        .jump_hosts
        .iter()
        .map(|jump| PeerSpec {
            endpoint: jump.endpoint.clone(),
            authentication: Some(jump.authentication.clone()),
        })
        .collect::<Vec<_>>();
    peers.push(PeerSpec {
        endpoint: profile.endpoint.clone(),
        authentication: profile.authentication.clone(),
    });
    for peer in &peers {
        validate_endpoint(&peer.endpoint)?;
        // 联网前完成整条路由的认证结构校验；Vault 引用解析仍留到主机密钥可信之后。
        match peer.authentication.as_ref() {
            None => return Err(AppError::invalid("SSH peer has no authentication method")),
            Some(SshAuthentication::PrivateKey { path, secret, .. }) => {
                // 无效路径即使带有 Vault 私钥也属于损坏引用，不能把联网拒绝推迟到读文件阶段。
                if path
                    .as_deref()
                    .is_some_and(|path| !is_valid_private_key_path(path))
                {
                    return Err(AppError::invalid("SSH private-key path is invalid"));
                }
                if path.is_none() && secret.is_none() {
                    return Err(AppError::invalid("SSH private-key source is missing"));
                }
            }
            Some(
                SshAuthentication::Password { .. }
                | SshAuthentication::Agent
                | SshAuthentication::NoAuth,
            ) => {}
        }
    }
    Ok(peers)
}

#[cfg(test)]
#[path = "../../tests/unit/ssh_disconnect.rs"]
mod disconnect_tests;

#[cfg(test)]
#[path = "../../tests/unit/ssh_agent_error.rs"]
mod agent_error_tests;

// 单元测试需要 RSA 夹具；夹具只有常量，避免把集成测试的 app 适配层编进 lib。
#[cfg(test)]
#[path = "../../tests/support/ssh_test_keys.rs"]
#[allow(dead_code, reason = "单元测试只需 RSA，其余密钥由集成测试使用")]
mod ssh_test_keys;

#[cfg(test)]
#[path = "../../tests/unit/ssh_rsa_negotiation.rs"]
mod rsa_negotiation_tests;

#[cfg(test)]
#[path = "../../tests/unit/ssh_proxy_reference.rs"]
mod proxy_reference_tests;

#[cfg(test)]
#[path = "../../tests/unit/ssh_remote_forward.rs"]
mod remote_forward_tests;

/// 每个 forwarded-tcpip channel 由转发用例逐条接收，并独立管理其流生命周期。
struct RusshRemoteForwardListener {
    session: Arc<RusshPeerSession>,
    router: Arc<ForwardRouter>,
    receiver: mpsc::Receiver<russh::Channel<Msg>>,
    bind_host: String,
    bind_port: u16,
    closed: bool,
    peer: Arc<RusshPeer>,
    operation_timeout: Duration,
}

#[async_trait]
impl RemoteForwardListener for RusshRemoteForwardListener {
    /// 等待下一条已授权端口的 channel 或显式取消，不轮询网络 socket。
    async fn accept(
        &mut self,
        cancel: CancellationToken,
    ) -> AppResult<Option<TunnelChannelHandle>> {
        let channel = tokio::select! {
            _ = cancel.cancelled() => return Ok(None),
            channel = self.receiver.recv() => channel,
        };
        Ok(channel.map(|channel| {
            TunnelChannelHandle::new(Box::new(OwnedPeerStream::new(
                Box::new(channel.into_stream()),
                Arc::clone(&self.peer),
            )))
        }))
    }

    /// cancel 入队前隔离该端口，仅成功 ACK 释放隔离；失败保留本 listener owner 供显式重试。
    ///
    /// @author kongweiguang
    async fn close(&mut self) -> AppResult<()> {
        if self.closed {
            return Ok(());
        }
        self.router.retire(u32::from(self.bind_port))?;
        let result = tokio::time::timeout(self.operation_timeout, async {
            self.session
                .handle
                .lock()
                .await
                .cancel_tcpip_forward(self.bind_host.clone(), u32::from(self.bind_port))
                .await
        })
        .await;
        match result {
            Ok(Ok(())) => {
                self.router.confirm_cancel(self.bind_port);
                self.closed = true;
                Ok(())
            }
            Ok(Err(error)) => Err(russh_error("SSH remote-forward cancel failed", error)),
            Err(_) => Err(AppError::timeout("SSH remote-forward cancel")),
        }
    }

    /// 返回 server 选择的实际端口，动态请求的零端口已经被替换为分配值。
    fn bind_endpoint(&self) -> (&str, u16) {
        (&self.bind_host, self.bind_port)
    }
}

/// 错误只保留固定上下文和 source；不把底层协议文本拼入用户可见详情。
pub(super) fn russh_error(
    context: &'static str,
    error: impl std::error::Error + Send + Sync + 'static,
) -> AppError {
    AppError::infrastructure_with_source(context, error)
}

//! 复用连接池的租约视图与通道 RAII 守卫：维护 `active_leases` / `active_channels` 计数，
//! 保护存活租约不被空闲/LRU 提前摘除，并提供统一的断线感知与幂等安全单次重建。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        CommandStreamHandle, ConnectionIntent, ExecRequest, OpenSftpRequest,
        RemoteConnectionHandle, RemoteConnectionLease, RemoteForwardHandle, RemoteForwardRequest,
        RemoteShellKind, SftpChannelHandle, ShellScriptRequest, TerminalOpenRequest,
        TunnelChannelHandle, TunnelRequest,
    },
    sessions::SessionTransport,
};
use kerminal_domain::{
    connections::{ConnectionCapabilities, RemoteShellDialect},
    identity::HostId,
};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{
    AcquireOutcome, PoolInner, PooledHostEntry,
    channels::{
        PooledCommandStream, PooledSftpChannel, UnpooledCommandStream, UnpooledSftpChannel,
    },
};

/// 借出阶段持有的 `active_leases` RAII 守卫；若外层在构造 `PooledLeaseHandle` 前提前退出或取消，
/// Drop 自动归还计数，防止泄漏导致条目永远无法空闲回收。
///
/// @author kongweiguang
pub(super) struct LeaseSlotGuard {
    entry: Arc<PooledHostEntry>,
    active: bool,
}

impl LeaseSlotGuard {
    /// 在持有 `PoolState` 锁期间调用，将租约计数与借出动作绑定为同一原子临界区。
    ///
    /// @author kongweiguang
    pub(super) fn acquire(entry: Arc<PooledHostEntry>) -> Self {
        entry.active_leases.fetch_add(1, Ordering::AcqRel);
        entry.touch();
        Self {
            entry,
            active: true,
        }
    }

    /// 交接给 `PooledLeaseHandle` 管理，避免守卫 Drop 重复递减；通过布尔所有权标记消除 `Option::expect`。
    ///
    /// @author kongweiguang
    pub(super) fn into_entry(mut self) -> Arc<PooledHostEntry> {
        self.active = false;
        Arc::clone(&self.entry)
    }
}

impl Drop for LeaseSlotGuard {
    fn drop(&mut self) {
        if self.active {
            self.entry.active_leases.fetch_sub(1, Ordering::AcqRel);
            self.entry.touch();
        }
    }
}

/// 通道级 RAII 守卫：在打开通道 `.await` 之前即持有信号量槽位并递增 `active_channels`，
/// 无论正常结束、返回错误还是外层 `select!`/`timeout` 丢弃 Future，Drop 均保证精确归还计数。
///
/// @author kongweiguang
pub(super) struct ActiveChannelGuard {
    _permit: OwnedSemaphorePermit,
    entry: Arc<PooledHostEntry>,
    pool: Arc<PoolInner>,
}

impl ActiveChannelGuard {
    /// 登记一条正在打开或已打开的复用通道。
    ///
    /// @author kongweiguang
    pub(super) fn new(
        permit: OwnedSemaphorePermit,
        entry: Arc<PooledHostEntry>,
        pool: Arc<PoolInner>,
    ) -> Self {
        entry.active_channels.fetch_add(1, Ordering::AcqRel);
        entry.touch();
        Self {
            _permit: permit,
            entry,
            pool,
        }
    }

    /// 返回当前通道绑定的复用条目引用。
    ///
    /// @author kongweiguang
    pub(super) fn entry(&self) -> &Arc<PooledHostEntry> {
        &self.entry
    }
}

impl Drop for ActiveChannelGuard {
    /// 自动归还通道活跃计数与并发配额，并在传输异常或底层会话关闭时同步摘除坏连接条目。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.entry.active_channels.fetch_sub(1, Ordering::AcqRel);
        self.entry.touch();
        if self.entry.broken.load(Ordering::Acquire) || !self.entry.lease.is_alive() {
            self.pool.evict_entry_sync(&self.entry);
        }
    }
}

/// 面向单次业务调用的复用租约视图；关闭或 Drop 时归还 `active_leases` 计数而不拆毁健康的共享底层连接。
///
/// @author kongweiguang
pub(super) struct PooledLeaseHandle {
    pool: Arc<PoolInner>,
    host_id: HostId,
    intent: ConnectionIntent,
    entry: StdMutex<Arc<PooledHostEntry>>,
    reused: AtomicBool,
    released: AtomicBool,
}

impl PooledLeaseHandle {
    /// 接管 `LeaseSlotGuard` 并构建面向调用方的复用租约句柄。
    ///
    /// @author kongweiguang
    pub(super) fn new(
        pool: Arc<PoolInner>,
        intent: ConnectionIntent,
        lease_guard: LeaseSlotGuard,
        reused: bool,
    ) -> Self {
        let entry = lease_guard.into_entry();
        let host_id = entry.host_id.clone();
        Self {
            pool,
            host_id,
            intent,
            entry: StdMutex::new(entry),
            reused: AtomicBool::new(reused),
            released: AtomicBool::new(false),
        }
    }

    /// 读取当前绑定的复用条目快照。
    ///
    /// @author kongweiguang
    fn current_entry(&self) -> Arc<PooledHostEntry> {
        Arc::clone(
            &self
                .entry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// 将当前租约原子切换到重建后的新条目，并精确转移 `active_leases` 计数。
    ///
    /// @author kongweiguang
    fn replace_entry(&self, fresh_guard: LeaseSlotGuard) -> Arc<PooledHostEntry> {
        if self.released.load(Ordering::Acquire) {
            // 若并发 `close_until` 已释放本句柄，直接丢弃 `fresh_guard` 归还新条目计数。
            let entry = fresh_guard.into_entry();
            entry.active_leases.fetch_sub(1, Ordering::AcqRel);
            entry.touch();
            return entry;
        }
        let fresh_entry = fresh_guard.into_entry();
        let old_entry = {
            let mut slot = self
                .entry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *slot, Arc::clone(&fresh_entry))
        };
        old_entry.active_leases.fetch_sub(1, Ordering::AcqRel);
        old_entry.touch();
        fresh_entry
    }

    /// 精确且幂等地归还本句柄持有的 `active_leases` 计数。
    ///
    /// @author kongweiguang
    fn release_lease_slot(&self) -> Option<Arc<PooledHostEntry>> {
        if self.released.swap(true, Ordering::AcqRel) {
            return None;
        }
        let entry = self.current_entry();
        entry.active_leases.fetch_sub(1, Ordering::AcqRel);
        entry.touch();
        Some(entry)
    }

    /// 禁止在显式 close 后继续借用底层通道。
    ///
    /// @author kongweiguang
    fn ensure_open(&self) -> AppResult<()> {
        if self.released.load(Ordering::Acquire) {
            Err(AppError::conflict("SSH connection lease is closed"))
        } else {
            Ok(())
        }
    }

    /// 在单连接通道配额内申请一个通道许可，响应调用方取消和连接池关闭。
    ///
    /// @author kongweiguang
    async fn acquire_channel_permit(
        &self,
        entry: &Arc<PooledHostEntry>,
        cancel: &CancellationToken,
    ) -> AppResult<OwnedSemaphorePermit> {
        let slots = Arc::clone(&entry.channel_slots);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(AppError::cancelled("SSH 复用通道请求已取消")),
            _ = self.pool.shutdown.cancelled() => Err(AppError::cancelled("SSH 连接池正在关闭")),
            permit = slots.acquire_owned() => permit
                .map_err(|_| AppError::conflict("SSH connection lease is closed")),
        }
    }

    /// 在指定条目上打开一条受 RAII 通道守卫保护的 SFTP 子系统通道。
    ///
    /// @author kongweiguang
    async fn open_sftp_on(
        &self,
        entry: &Arc<PooledHostEntry>,
        request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        let permit = self.acquire_channel_permit(entry, &cancel).await?;
        let guard = ActiveChannelGuard::new(permit, Arc::clone(entry), Arc::clone(&self.pool));
        let channel = entry.lease.open_sftp(request, cancel).await?;
        Ok(SftpChannelHandle::new(Box::new(PooledSftpChannel {
            inner: channel,
            guard,
        })))
    }

    /// 统一承接 `exec_stream` 与 `exec_shell` 的通道借用、发包前失效自愈与坏连接淘汰。
    ///
    /// 仅在尚未向远端发送任何命令字节前（条目已失效或信号量已关闭）透明重建一次，
    /// 避免重复执行外部 MCP 等非幂等命令；发包后若底层传输断裂，仍准确淘汰坏条目供后续调用重建。
    ///
    /// @author kongweiguang
    async fn open_command_channel<F, Fut>(
        &self,
        cancel: CancellationToken,
        open: F,
    ) -> AppResult<CommandStreamHandle>
    where
        F: Fn(RemoteConnectionLease, CancellationToken) -> Fut,
        Fut: std::future::Future<Output = AppResult<CommandStreamHandle>>,
    {
        self.ensure_open()?;
        let entry = self.current_entry();
        let permit = if entry.is_unhealthy() {
            Err(AppError::conflict("SSH connection lease is closed"))
        } else {
            self.acquire_channel_permit(&entry, &cancel).await
        };

        let (active_entry, permit) = match permit {
            Ok(permit) => (entry, permit),
            Err(error)
                if error.public_code() == PublicErrorCode::Conflict
                    && !cancel.is_cancelled()
                    && !self.pool.is_shutting_down() =>
            {
                let evicted_generation = entry.generation;
                self.pool.evict_entry(&entry).await;
                if !self.reused.swap(false, Ordering::AcqRel) {
                    return Err(error);
                }
                match self
                    .pool
                    .acquire_entry(
                        self.host_id.clone(),
                        self.intent,
                        cancel.clone(),
                        evicted_generation,
                    )
                    .await?
                {
                    AcquireOutcome::Pooled { lease_guard, .. } => {
                        let fresh_entry = self.replace_entry(lease_guard);
                        let fresh_permit =
                            self.acquire_channel_permit(&fresh_entry, &cancel).await?;
                        (fresh_entry, fresh_permit)
                    }
                    AcquireOutcome::Unpooled(fresh_lease) => {
                        let stream = open(fresh_lease.clone(), cancel).await?;
                        return Ok(CommandStreamHandle::new(Box::new(
                            UnpooledCommandStream::new(stream, fresh_lease),
                        )));
                    }
                }
            }
            Err(error) => return Err(error),
        };

        let guard =
            ActiveChannelGuard::new(permit, Arc::clone(&active_entry), Arc::clone(&self.pool));
        match open(active_entry.lease.clone(), cancel).await {
            Ok(stream) => Ok(CommandStreamHandle::new(Box::new(PooledCommandStream {
                inner: stream,
                guard: Some(guard),
            }))),
            Err(error) => {
                drop(guard);
                if should_evict_entry(&active_entry, &error) {
                    self.pool.evict_entry(&active_entry).await;
                }
                Err(error)
            }
        }
    }
}

impl Drop for PooledLeaseHandle {
    /// 即便调用方直接丢弃租约而未调用 `close_until`，也确保立即归还 `active_leases` 计数。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(entry) = self.release_lease_slot()
            && (entry.broken.load(Ordering::Acquire) || !entry.lease.is_alive())
        {
            self.pool.evict_entry_sync(&entry);
        }
    }
}

#[async_trait]
impl RemoteConnectionHandle for PooledLeaseHandle {
    /// 返回目标主机身份。
    ///
    /// @author kongweiguang
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// 始终读取当前底层条目的能力投影，透明重建后不会陈旧。
    ///
    /// @author kongweiguang
    fn capabilities(&self) -> ConnectionCapabilities {
        self.current_entry().lease.capabilities()
    }

    /// 始终读取当前底层条目的 shell 方言投影。
    ///
    /// @author kongweiguang
    fn shell_dialect(&self) -> RemoteShellDialect {
        self.current_entry().lease.shell_dialect()
    }

    /// 始终读取当前底层条目的精确 shell 类型。
    ///
    /// @author kongweiguang
    fn shell_kind(&self) -> RemoteShellKind {
        self.current_entry().lease.shell_kind()
    }

    /// 结合本地释放状态与底层条目健康度反馈是否仍存活。
    ///
    /// @author kongweiguang
    fn is_alive(&self) -> bool {
        if self.released.load(Ordering::Acquire) {
            return false;
        }
        !self.current_entry().is_unhealthy()
    }

    /// 复用连接池不承载交互式 PTY；终端始终通过 `Terminal` 意图走独占连接。
    ///
    /// @author kongweiguang
    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported("SSH 复用连接池不承载交互式终端"))
    }

    /// 在复用连接上打开独立 exec 通道；RAII 守卫覆盖取消丢弃 Future，底层失效时立即淘汰旧条目。
    ///
    /// @author kongweiguang
    async fn exec_stream(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        self.open_command_channel(cancel, move |lease, cancel| {
            let request = request.clone();
            async move { lease.exec_stream(request, cancel).await }
        })
        .await
    }

    /// 在复用连接上打开独立 shell script 通道；底层传输失效时立刻淘汰旧条目。
    ///
    /// @author kongweiguang
    async fn exec_shell(
        &self,
        request: ShellScriptRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        self.open_command_channel(cancel, move |lease, cancel| {
            let request = request.clone();
            async move { lease.exec_shell(request, cancel).await }
        })
        .await
    }

    /// 在复用连接上打开独立 SFTP 子系统通道；命中旧连接且通道打开因传输失效失败时，
    /// 自动淘汰坏连接并基于代际合并到单次新建连重试一次（打开子系统本身完全幂等）；
    /// 池满回退为 `Unpooled` 时直接复用该健康连接而不丢弃，二次失败同样淘汰坏条目。
    ///
    /// @author kongweiguang
    async fn open_sftp(
        &self,
        request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        self.ensure_open()?;
        let entry = self.current_entry();
        match self.open_sftp_on(&entry, request, cancel.clone()).await {
            Ok(channel) => Ok(channel),
            Err(error) => {
                if should_evict_entry(&entry, &error) {
                    let evicted_generation = entry.generation;
                    self.pool.evict_entry(&entry).await;
                    if self.reused.swap(false, Ordering::AcqRel)
                        && !cancel.is_cancelled()
                        && !self.pool.is_shutting_down()
                    {
                        match self
                            .pool
                            .acquire_entry(
                                self.host_id.clone(),
                                self.intent,
                                cancel.clone(),
                                evicted_generation,
                            )
                            .await
                        {
                            Ok(AcquireOutcome::Pooled { lease_guard, .. }) => {
                                let fresh_entry = self.replace_entry(lease_guard);
                                match self.open_sftp_on(&fresh_entry, request, cancel).await {
                                    Ok(channel) => return Ok(channel),
                                    Err(retry_error) => {
                                        if should_evict_entry(&fresh_entry, &retry_error) {
                                            self.pool.evict_entry(&fresh_entry).await;
                                        }
                                        return Err(retry_error);
                                    }
                                }
                            }
                            Ok(AcquireOutcome::Unpooled(fresh_lease)) => {
                                let channel = fresh_lease.open_sftp(request, cancel).await?;
                                return Ok(SftpChannelHandle::new(Box::new(
                                    UnpooledSftpChannel::new(channel, fresh_lease),
                                )));
                            }
                            Err(retry_error) => return Err(retry_error),
                        }
                    }
                }
                Err(error)
            }
        }
    }

    /// 复用连接池不承载长生命周期端口转发。
    ///
    /// @author kongweiguang
    async fn open_tunnel(
        &self,
        _request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("SSH 复用连接池不承载端口转发"))
    }

    /// 复用连接池不承载远端监听转发。
    ///
    /// @author kongweiguang
    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("SSH 复用连接池不承载远端端口转发"))
    }

    /// 归还本次借用；健康连接留在池内供后续请求复用，已损坏或底层已关闭且无在途通道的连接立刻摘除并关闭。
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: Instant, reason: &str) -> AppResult<()> {
        let Some(entry) = self.release_lease_slot() else {
            return Ok(());
        };
        let unhealthy = entry.broken.load(Ordering::Acquire) || !entry.lease.is_alive();
        if unhealthy {
            self.pool.evict_entry_sync(&entry);
            if !entry.closed.load(Ordering::Acquire) && entry.try_seal_idle() {
                let result = entry
                    .close_underlying_until(&self.pool.close_epoch, deadline, reason)
                    .await;
                if result.is_ok() {
                    self.pool
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retired
                        .retain(|item| !item.closed.load(Ordering::Acquire));
                }
                return result;
            }
        }
        Ok(())
    }
}

/// 仅当底层连接确实已断开（`!is_alive()`）、已关闭（`Conflict`）或出现传输级错误（`Infrastructure`）时
/// 才淘汰共享连接；单个慢命令在健康连接上发生的 `Timeout` 不误杀同连接上的其他活跃通道。
///
/// @author kongweiguang
pub(super) fn should_evict_entry(entry: &PooledHostEntry, error: &AppError) -> bool {
    if !entry.lease.is_alive() {
        return true;
    }
    matches!(
        error.public_code(),
        PublicErrorCode::Infrastructure | PublicErrorCode::Conflict
    )
}

//! The lease view of the reuse connection pool and the channel RAII guard: maintains counts for
//! `active_leases` / `active_channels`, prevents idle/LRU from prematurely removing active leases,
//! and provides unified awareness of disconnection and idempotent security for
//! single-reconstruction operations.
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

/// During the lending phase, there is a `active_leases` RAII guard in place. If the outer layer
/// exits or cancels before `PooledLeaseHandle` is constructed, the Drop will automatically reclaim
/// the count, preventing leaks from causing the item to never be reclaimed.
///
/// @author kongweiguang
pub(super) struct LeaseSlotGuard {
    entry: Arc<PooledHostEntry>,
    active: bool,
}

impl LeaseSlotGuard {
    /// Called during the period when holding the `PoolState` lock. This ensures that the lease count is treated as part of the same atomic critical section as the borrowing operation.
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

    /// Handled by `PooledLeaseHandle` for management, to avoid repeated reductions in the guard value. The `Option::expect` is eliminated using a boolean ownership flag.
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

/// Channel-level RAII guardian: Holds a semaphore slot and increments `active_channels` before
/// opening the channel `.await`. Whether it ends successfully, encounters an error, or the outer
/// `select!`/`timeout` discards the Future, the Drop operation ensures that the count is accurately
/// returned.
///
/// @author kongweiguang
pub(super) struct ActiveChannelGuard {
    _permit: OwnedSemaphorePermit,
    entry: Arc<PooledHostEntry>,
    pool: Arc<PoolInner>,
}

impl ActiveChannelGuard {
    /// Register a multiplexed channel that is currently open or has already been opened.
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

    /// Returns the reference to the multiplexed entries bound to the current channel.
    ///
    /// @author kongweiguang
    pub(super) fn entry(&self) -> &Arc<PooledHostEntry> {
        &self.entry
    }
}

impl Drop for ActiveChannelGuard {
    /// Automatically restore the active count of channels and concurrency quotas, and remove bad connection entries when there are transmission errors or underlying sessions are closed.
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

/// It provides a reusable lease view for individual business calls. When the lease is terminated or dropped, the `active_leases` counter will still be retained, rather than the healthy shared underlying connections being destroyed.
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
    /// Take over `LeaseSlotGuard` and construct a reusable lease handle for the caller.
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

    /// Read the snapshot of the currently bound reuse entry.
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

    /// Switch the current lease entry to the newly created entry, and accurately transfer the `active_leases` count.
    ///
    /// @author kongweiguang
    fn replace_entry(&self, fresh_guard: LeaseSlotGuard) -> Arc<PooledHostEntry> {
        if self.released.load(Ordering::Acquire) {
            // If the handle of `close_until` has been released concurrently, discard `fresh_guard` and return the new entry count.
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

    /// Return the `active_leases` count held by this handle precisely and idempotently.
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

    /// It is prohibited to continue borrowing the underlying channel after an explicit close.
    ///
    /// @author kongweiguang
    fn ensure_open(&self) -> AppResult<()> {
        if self.released.load(Ordering::Acquire) {
            Err(AppError::conflict("SSH connection lease is closed"))
        } else {
            Ok(())
        }
    }

    /// Apply for a channel permission within the single-channel quota, and respond to the caller’s cancellation and connection pool closure.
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

    /// Open an SFTP subsystem channel protected by the RAII channel guard on the specified entry.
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

    /// Unify the handling of channel borrows for `exec_stream` and `exec_shell`, self-repair before packet sending, and elimination of faulty connections.
    ///
    /// It is transparently reconstructed only once, before any command bytes are sent to the remote
    /// side (when the entry becomes invalid or the semaphore is closed). This prevents the repeated
    /// execution of non-idempotent commands such as external MCP commands. If the underlying
    /// transmission fails after sending the packet, it still accurately eliminates invalid entries
    /// so that they can be recreated during subsequent calls.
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
    /// Even if the caller simply discards the lease without calling `close_until`, ensure that the `active_leases` counter is still returned immediately.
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
    /// Return to the identity of the target host.
    ///
    /// @author kongweiguang
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// It always retrieves the projection of the current underlying entries. After transparent reconstruction, these entries will not become outdated.
    ///
    /// @author kongweiguang
    fn capabilities(&self) -> ConnectionCapabilities {
        self.current_entry().lease.capabilities()
    }

    /// Always retrieve the shell dialect representation of the current underlying entry.
    ///
    /// @author kongweiguang
    fn shell_dialect(&self) -> RemoteShellDialect {
        self.current_entry().lease.shell_dialect()
    }

    /// Always retrieve the exact shell type of the current underlying entry.
    ///
    /// @author kongweiguang
    fn shell_kind(&self) -> RemoteShellKind {
        self.current_entry().lease.shell_kind()
    }

    /// Determine whether the local release status matches the health status of the underlying entries, indicating that the entity is still alive.
    ///
    /// @author kongweiguang
    fn is_alive(&self) -> bool {
        if self.released.load(Ordering::Acquire) {
            return false;
        }
        !self.current_entry().is_unhealthy()
    }

    /// The reuse connection pool does not support interactive PTY connections; terminals always use exclusive connections via `Terminal`.
    ///
    /// @author kongweiguang
    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported("SSH 复用连接池不承载交互式终端"))
    }

    /// Open a separate exec channel on the multiplexed connection; the RAII guard will cover the cancellation and discard of Future, and immediately eliminate old entries when the underlying mechanism fails.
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

    /// Open a separate shell script channel on the multiplexed connection; immediately eliminate old entries when underlying transmission fails.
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

    /// Open an independent SFTP subsystem channel on the reused connection. If the old connection
    /// is hit and the channel fails due to transmission issues, the faulty connection will be
    /// automatically eliminated and merged with a new connection for one more attempt (the
    /// subsystem itself is completely idempotent). When the pool is full and fallback to
    /// `Unpooled`, the healthy connection will be reused without being discarded. If there is
    /// another failure, the faulty connection will still be eliminated.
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

    /// The reuse connection pool does not support port forwarding with long lifecycle.
    ///
    /// @author kongweiguang
    async fn open_tunnel(
        &self,
        _request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("SSH 复用连接池不承载端口转发"))
    }

    /// The reuse connection pool does not handle remote listening and forwarding operations.
    ///
    /// @author kongweiguang
    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("SSH 复用连接池不承载远端端口转发"))
    }

    /// Return the borrowed resource; healthy connections should remain in the pool for reuse by subsequent requests. Connections that are damaged or have no active channels will be immediately removed and closed.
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

/// A shared connection will only be eliminated when the underlying connection is indeed
/// disconnected (`!is_alive()`), closed (`Conflict`), or encounters a transmission-level error
/// (`Infrastructure`). In cases where a slow command occurs on a healthy connection (`Timeout`),
/// other active channels on the same connection will not be mistakenly terminated.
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

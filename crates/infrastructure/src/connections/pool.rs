//! 辅助 SSH 操作的按主机复用连接池；将命令建议、SFTP 交互浏览、监控与短命令复用到单条已认证连接。
//!
//! 交互终端 PTY、端口转发与批量传输仍保持独占连接，避免面板关闭或大文件传输干扰前台终端输入。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant as StdInstant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        CommandEvent, CommandInputHandle, CommandStreamHandle, ConnectionIntent, ExecRequest,
        HostConnectionRepository, OpenSftpRequest, RemoteCommandStream, RemoteConnectionActivity,
        RemoteConnectionHandle, RemoteConnectionLease, RemoteConnectionService,
        RemoteForwardHandle, RemoteForwardRequest, RemoteShellKind, SftpChannelHandle,
        ShellScriptRequest, TerminalOpenRequest, TunnelChannelHandle, TunnelRequest,
    },
    sessions::SessionTransport,
};
use kerminal_domain::{
    connections::{
        ConnectionCapabilities, HostConnectionProfile, RemoteProtocol, RemoteShellDialect,
    },
    identity::HostId,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, TryAcquireError, watch},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(120);
const DEFAULT_MAX_POOLED_HOSTS: usize = 16;
// OpenSSH 默认 MaxSessions=10；池内单连接并发通道上限收敛到 6，为协议开销与快速回收留足余量。
const DEFAULT_MAX_CHANNELS_PER_HOST: usize = 6;
const POOL_EVICT_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const MIN_REAPER_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_REAPER_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// 辅助 SSH 连接池的容量与空闲策略配置。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PooledRemoteConnectionConfig {
    /// 空闲连接最长驻留时间，超时后在下次访问或后台回收时关闭。
    pub idle_ttl: Duration,
    /// 池内最多同时缓存的主机连接数，超出时按 LRU 淘汰最久未用的空闲连接。
    pub max_hosts: usize,
    /// 单条复用 SSH 连接允许同时打开的 exec/SFTP 通道上限，防止踩中远端 MaxSessions。
    pub max_channels_per_host: usize,
}

impl Default for PooledRemoteConnectionConfig {
    /// 采用默认 120s 空闲超时、最多 16 台主机与单连接 6 路并发通道预算。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            idle_ttl: DEFAULT_IDLE_TTL,
            max_hosts: DEFAULT_MAX_POOLED_HOSTS,
            max_channels_per_host: DEFAULT_MAX_CHANNELS_PER_HOST,
        }
    }
}

/// 包装底层 `RemoteConnectionService` 的按主机复用池；仅复用 `Exec`/`Sftp`，透传 `Terminal`/`Tunnel`。
///
/// 同主机并发首连或断线恢复合并到同一 single-flight 建连任务：调用方因连续按键取消时只退出自身等待，
/// 共享建连继续收尾入池，从根源消除快速输入导致的半途握手中断与服务端防爆破封禁。
///
/// @author kongweiguang
#[derive(Clone)]
pub struct PooledRemoteConnectionService {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    backend: Arc<dyn RemoteConnectionService>,
    hosts: Arc<dyn HostConnectionRepository>,
    config: PooledRemoteConnectionConfig,
    state: StdMutex<PoolState>,
    shutting_down: AtomicBool,
    shutdown: CancellationToken,
}

struct PoolState {
    entries: HashMap<HostId, Arc<PooledHostEntry>>,
    connecting: HashMap<HostId, Arc<InFlightConnect>>,
    retired_connecting: Vec<Arc<InFlightConnect>>,
    /// 仅当 `entry.closed == true` 时才从 `retired` 摘除，保证 `shutdown_until` 绝不漏掉正在关闭的条目。
    retired: Vec<Arc<PooledHostEntry>>,
    reaper_running: bool,
    next_generation: u64,
}

struct PooledHostEntry {
    host_id: HostId,
    generation: u64,
    profile: HostConnectionProfile,
    lease: RemoteConnectionLease,
    max_channels: u32,
    channel_slots: Arc<Semaphore>,
    active_channels: AtomicUsize,
    broken: AtomicBool,
    closed: AtomicBool,
    close_lock: AsyncMutex<()>,
    last_used_at: StdMutex<StdInstant>,
}

struct InFlightConnect {
    generation: u64,
    profile: HostConnectionProfile,
    cancel: CancellationToken,
    result_rx: watch::Receiver<Option<Result<Arc<PooledHostEntry>, AppError>>>,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl PooledHostEntry {
    /// 记录一次新建立并已通过能力校验的复用连接及其并发通道配额。
    ///
    /// @author kongweiguang
    fn new(
        host_id: HostId,
        generation: u64,
        profile: HostConnectionProfile,
        lease: RemoteConnectionLease,
        max_channels_per_host: usize,
    ) -> Self {
        let max_channels = max_channels_per_host.clamp(1, u32::MAX as usize) as u32;
        Self {
            host_id,
            generation,
            profile,
            lease,
            max_channels,
            channel_slots: Arc::new(Semaphore::new(max_channels as usize)),
            active_channels: AtomicUsize::new(0),
            broken: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_lock: AsyncMutex::new(()),
            last_used_at: StdMutex::new(StdInstant::now()),
        }
    }

    /// 刷新最近使用时间，用于 LRU 淘汰与空闲 TTL 判定。
    ///
    /// @author kongweiguang
    fn touch(&self) {
        *self
            .last_used_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = StdInstant::now();
    }

    /// 读取最近活跃时刻。
    ///
    /// @author kongweiguang
    fn last_used_at(&self) -> StdInstant {
        *self
            .last_used_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 判断连接是否超过空闲 TTL 且当前没有活动通道。
    ///
    /// @author kongweiguang
    fn is_idle_expired(&self, now: StdInstant, idle_ttl: Duration) -> bool {
        self.active_channels.load(Ordering::Acquire) == 0
            && now.saturating_duration_since(self.last_used_at()) > idle_ttl
    }

    /// 标记底层传输已异常，禁止后续借出并允许尽快关闭底层租约。
    ///
    /// @author kongweiguang
    fn mark_broken(&self) {
        self.broken.store(true, Ordering::Release);
    }

    /// 判断复用连接当前是否仍可安全借出。
    ///
    /// @author kongweiguang
    fn is_reusable(&self, profile: &HostConnectionProfile, intent: ConnectionIntent) -> bool {
        if self.broken.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
            || self.channel_slots.is_closed()
            || !self.lease.is_alive()
            || &self.profile != profile
        {
            return false;
        }
        let capabilities = self.lease.capabilities();
        match intent {
            ConnectionIntent::Exec => capabilities.exec,
            ConnectionIntent::Sftp => capabilities.sftp,
            ConnectionIntent::Terminal => capabilities.terminal,
            ConnectionIntent::Tunnel => capabilities.tunnel,
        }
    }

    /// 原子尝试独占全部通道槽位并关闭信号量，确保打开通道与空闲关闭彻底互斥；
    /// 若仍有通道在途或正在打开则返回 `false`，由后续周期或关闭流程继续收尾。
    ///
    /// @author kongweiguang
    fn try_seal_idle(&self) -> bool {
        match self.channel_slots.try_acquire_many(self.max_channels) {
            Ok(all_permits) => {
                self.channel_slots.close();
                drop(all_permits);
                self.active_channels.load(Ordering::Acquire) == 0
            }
            Err(TryAcquireError::Closed) => self.active_channels.load(Ordering::Acquire) == 0,
            Err(TryAcquireError::NoPermits) => false,
        }
    }

    /// 串行且幂等地关闭底层租约，避免多个淘汰路径并发重复关闭同一连接。
    ///
    /// @author kongweiguang
    async fn close_underlying_until(&self, deadline: Instant, reason: &str) -> AppResult<()> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = match tokio::time::timeout_at(deadline, self.close_lock.lock()).await {
            Ok(guard) => guard,
            Err(_) => return Err(AppError::timeout("SSH pooled lease close lock")),
        };
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let result = self.lease.close_until(deadline, reason).await;
        if result.is_ok() {
            self.closed.store(true, Ordering::Release);
        }
        result
    }
}

impl PooledRemoteConnectionService {
    /// 使用默认策略包装底层连接服务与主机配置仓储。
    ///
    /// @author kongweiguang
    pub fn new(
        backend: Arc<dyn RemoteConnectionService>,
        hosts: Arc<dyn HostConnectionRepository>,
    ) -> Self {
        Self::with_config(backend, hosts, PooledRemoteConnectionConfig::default())
    }

    /// 允许测试与调用方显式指定空闲 TTL、主机容量和单连接并发通道上限。
    ///
    /// @author kongweiguang
    pub fn with_config(
        backend: Arc<dyn RemoteConnectionService>,
        hosts: Arc<dyn HostConnectionRepository>,
        config: PooledRemoteConnectionConfig,
    ) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                backend,
                hosts,
                config: PooledRemoteConnectionConfig {
                    idle_ttl: config.idle_ttl,
                    max_hosts: config.max_hosts.max(1),
                    max_channels_per_host: config.max_channels_per_host.max(1),
                },
                state: StdMutex::new(PoolState {
                    entries: HashMap::new(),
                    connecting: HashMap::new(),
                    retired_connecting: Vec::new(),
                    retired: Vec::new(),
                    reaper_running: false,
                    next_generation: 0,
                }),
                shutting_down: AtomicBool::new(false),
                shutdown: CancellationToken::new(),
            }),
        }
    }

    /// 返回当前池中处于活跃（非退役）状态的主机连接数量，供测试与诊断验证复用效果。
    ///
    /// @author kongweiguang
    pub fn pooled_host_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }

    /// 停止新池化建连、取消在途 single-flight 建连任务并在同一绝对截止时间内关闭全部池内连接。
    /// 未能在期限内关闭的连接继续保留在退役队列，供后续重试退出而不静默丢失清理责任。
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.inner.shutdown_until(deadline).await
    }
}

#[async_trait]
impl RemoteConnectionService for PooledRemoteConnectionService {
    /// 扣除纯空闲池化连接数，避免后台热缓存导致扩展重启误报“存在活跃 SSH 连接”；
    /// 只要池内连接上存在在途通道、或存在终端/转发/传输连接，仍按真实活跃路由上报。
    ///
    /// @author kongweiguang
    fn activity(&self) -> AppResult<RemoteConnectionActivity> {
        let activity = self.inner.backend.activity()?;
        let idle_pooled = {
            let state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let active_table_idle = state
                .entries
                .values()
                .filter(|entry| {
                    entry.active_channels.load(Ordering::Acquire) == 0
                        && !entry.closed.load(Ordering::Acquire)
                })
                .count();
            let retired_idle = state
                .retired
                .iter()
                .filter(|entry| {
                    entry.active_channels.load(Ordering::Acquire) == 0
                        && !entry.closed.load(Ordering::Acquire)
                })
                .count();
            active_table_idle + retired_idle
        };
        Ok(RemoteConnectionActivity {
            routes: activity.routes.saturating_sub(idle_pooled),
            generation: activity.generation,
        })
    }

    /// `Terminal` 与 `Tunnel` 直接透传为独占连接；`Exec` 与 `Sftp` 经按主机复用池返回共享租约。
    ///
    /// @author kongweiguang
    async fn connect(
        &self,
        host_id: HostId,
        intent: ConnectionIntent,
        cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        if !matches!(intent, ConnectionIntent::Exec | ConnectionIntent::Sftp) {
            return self.inner.backend.connect(host_id, intent, cancel).await;
        }
        match self.inner.acquire_entry(host_id, intent, cancel, 0).await? {
            AcquireOutcome::Unpooled(lease) => Ok(lease),
            AcquireOutcome::Pooled { entry, reused } => {
                Ok(RemoteConnectionLease::new(Arc::new(PooledLeaseHandle {
                    pool: Arc::clone(&self.inner),
                    host_id: entry.host_id.clone(),
                    capabilities: entry.lease.capabilities(),
                    shell_dialect: entry.lease.shell_dialect(),
                    shell_kind: entry.lease.shell_kind(),
                    intent,
                    entry: StdMutex::new(entry),
                    reused: AtomicBool::new(reused),
                    released: AtomicBool::new(false),
                })))
            }
        }
    }
}

impl PoolInner {
    /// 检查连接池是否已进入关闭阶段。
    ///
    /// @author kongweiguang
    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire) || self.shutdown.is_cancelled()
    }

    /// 按统一绝对截止时间收回全部在途 single-flight 任务与池内/退役租约；
    /// `state.retired` 在真正关闭完成前始终保留未关闭条目，因此即使后台正在回收也不会漏关。
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        let (connecting, entries, retired) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // 在持锁期间置位 shutting_down，与 acquire_entry 锁内复核构成严格互斥，消除 TOCTOU。
            self.shutting_down.store(true, Ordering::Release);
            self.shutdown.cancel();

            let mut connecting = state
                .connecting
                .drain()
                .map(|(_, item)| item)
                .collect::<Vec<_>>();
            connecting.append(&mut state.retired_connecting);
            for item in &connecting {
                item.cancel.cancel();
            }
            let entries = state
                .entries
                .drain()
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>();
            state
                .retired
                .retain(|entry| !entry.closed.load(Ordering::Acquire));
            let retired = state.retired.clone();
            (connecting, entries, retired)
        };

        let mut first_error = None;
        let mut remaining_connecting = Vec::new();
        for pending in connecting {
            let timed_out = {
                let mut task_slot =
                    match tokio::time::timeout_at(deadline, pending.task.lock()).await {
                        Ok(slot) => slot,
                        Err(_) => {
                            first_error.get_or_insert_with(|| {
                                AppError::timeout("SSH pooled connect task shutdown lock")
                            });
                            remaining_connecting.push(Arc::clone(&pending));
                            continue;
                        }
                    };
                if let Some(task) = task_slot.as_mut() {
                    match tokio::time::timeout_at(deadline, task).await {
                        Ok(Ok(())) => {
                            task_slot.take();
                            false
                        }
                        Ok(Err(error)) => {
                            task_slot.take();
                            first_error.get_or_insert_with(|| {
                                AppError::infrastructure_with_source(
                                    "SSH pooled connect task failed during shutdown",
                                    error,
                                )
                            });
                            false
                        }
                        Err(_) => {
                            first_error.get_or_insert_with(|| {
                                AppError::timeout("SSH pooled connect task shutdown")
                            });
                            true
                        }
                    }
                } else {
                    false
                }
            };
            if timed_out {
                remaining_connecting.push(pending);
            }
        }

        // single-flight 建连任务退出期间可能向 retired 写回，重新收拢并按 generation 去重。
        let (late_entries, late_retired) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.retired_connecting.extend(remaining_connecting);
            state
                .retired
                .retain(|entry| !entry.closed.load(Ordering::Acquire));
            (
                state
                    .entries
                    .drain()
                    .map(|(_, entry)| entry)
                    .collect::<Vec<_>>(),
                state.retired.clone(),
            )
        };

        let mut all_entries = Vec::new();
        for entry in entries
            .into_iter()
            .chain(retired)
            .chain(late_entries)
            .chain(late_retired)
        {
            push_retired_unique(&mut all_entries, entry);
        }

        let mut unclosed = Vec::new();
        for entry in all_entries {
            entry.channel_slots.close();
            if entry.closed.load(Ordering::Acquire) {
                continue;
            }
            if Instant::now() >= deadline {
                first_error
                    .get_or_insert_with(|| AppError::timeout("SSH connection pool shutdown"));
                unclosed.push(entry);
                continue;
            }
            if let Err(error) = entry
                .close_underlying_until(deadline, "SSH connection pool shutdown")
                .await
            {
                first_error.get_or_insert(error);
                if !entry.closed.load(Ordering::Acquire) {
                    unclosed.push(entry);
                }
            }
        }

        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .retired
                .retain(|entry| !entry.closed.load(Ordering::Acquire));
            for entry in unclosed {
                if !entry.closed.load(Ordering::Acquire) {
                    push_retired_unique(&mut state.retired, entry);
                }
            }
        }

        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }

    /// 获取或建立目标主机的复用条目；`after_generation` 用于断线重试时避免再次命中刚淘汰的旧代际，
    /// 同时允许同一时刻恢复中的并发调用方合并到同一条新建连任务上。
    ///
    /// @author kongweiguang
    async fn acquire_entry(
        self: &Arc<Self>,
        host_id: HostId,
        intent: ConnectionIntent,
        cancel: CancellationToken,
        after_generation: u64,
    ) -> AppResult<AcquireOutcome> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("SSH 连接已取消"));
        }
        if self.is_shutting_down() {
            return Err(AppError::cancelled("SSH 连接池正在关闭"));
        }

        let profile = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::cancelled("SSH 连接已取消")),
            _ = self.shutdown.cancelled() => return Err(AppError::cancelled("SSH 连接池正在关闭")),
            profile = self.hosts.load(&host_id) => profile?,
        };
        let capabilities = ConnectionCapabilities::for_protocol(profile.protocol);
        require_pool_capability(capabilities, intent)?;
        // SSH 主机统一用 Exec 意图建池，单条连接同时承载 Exec 与 SFTP 并只探测一次 shell；
        // SFTP-only 主机继续用 Sftp 意图建池，不触发 shell 探测。
        let dial_intent = match profile.protocol {
            RemoteProtocol::Ssh => ConnectionIntent::Exec,
            RemoteProtocol::Sftp => ConnectionIntent::Sftp,
            _ => intent,
        };

        let (decision, to_reap, spawn_reaper) = {
            let now = StdInstant::now();
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // 锁内复核关闭状态，防止 shutdown_until 返回后仍派生新的后台 single-flight 任务。
            if self.is_shutting_down() {
                return Err(AppError::cancelled("SSH 连接池正在关闭"));
            }

            // 顺手清理已完成或已退出的旧建连句柄及空闲超时/损坏的连接条目。
            state.retired_connecting.retain(|item| {
                item.task.try_lock().map_or(true, |slot| {
                    slot.as_ref().is_some_and(|handle| !handle.is_finished())
                })
            });
            let expired_ids: Vec<HostId> = state
                .entries
                .iter()
                .filter(|(_, entry)| {
                    entry.broken.load(Ordering::Acquire)
                        || entry.closed.load(Ordering::Acquire)
                        || entry.channel_slots.is_closed()
                        || !entry.lease.is_alive()
                        || entry.is_idle_expired(now, self.config.idle_ttl)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for expired_id in expired_ids {
                if let Some(entry) = state.entries.remove(&expired_id) {
                    push_retired_unique(&mut state.retired, entry);
                }
            }

            let mut need_reaper = false;
            let decision = if let Some(existing) = state.entries.get(&host_id)
                && existing.generation > after_generation
                && existing.is_reusable(&profile, intent)
            {
                existing.touch();
                AcquireDecision::Reuse(Arc::clone(existing))
            } else {
                if let Some(old_entry) = state.entries.remove(&host_id) {
                    old_entry.mark_broken();
                    push_retired_unique(&mut state.retired, old_entry);
                }
                if let Some(in_flight) = state.connecting.get(&host_id)
                    && in_flight.generation > after_generation
                    && in_flight.profile == profile
                {
                    AcquireDecision::Wait(in_flight.result_rx.clone())
                } else {
                    if let Some(superseded) = state.connecting.remove(&host_id) {
                        // 配置变更取代旧建连时立即取消旧建连，避免其继续占用后端路由配额。
                        superseded.cancel.cancel();
                        state.retired_connecting.push(superseded);
                    }
                    // 池容量满时优先淘汰最久未用的空闲主机；若全部主机均有在途通道，则回退为独立连接避免死锁。
                    let mut bypass_pool = false;
                    while state.entries.len() + state.connecting.len() >= self.config.max_hosts {
                        let oldest_idle = state
                            .entries
                            .iter()
                            .filter(|(_, entry)| entry.active_channels.load(Ordering::Acquire) == 0)
                            .min_by_key(|(_, entry)| entry.last_used_at())
                            .map(|(id, _)| id.clone());
                        if let Some(evict_id) = oldest_idle {
                            if let Some(evicted) = state.entries.remove(&evict_id) {
                                push_retired_unique(&mut state.retired, evicted);
                            }
                        } else {
                            bypass_pool = true;
                            break;
                        }
                    }

                    if bypass_pool {
                        AcquireDecision::Unpooled
                    } else {
                        state.next_generation = state.next_generation.wrapping_add(1).max(1);
                        let generation = state.next_generation;
                        let (result_tx, result_rx) = watch::channel(None);
                        let pool = Arc::clone(self);
                        let task_host_id = host_id.clone();
                        let task_profile = profile.clone();
                        let dial_cancel = self.shutdown.child_token();
                        let task_dial_cancel = dial_cancel.clone();
                        let handle = tokio::spawn(async move {
                            let dial_result = pool
                                .backend
                                .connect(task_host_id.clone(), dial_intent, task_dial_cancel)
                                .await;
                            match dial_result {
                                Ok(lease) => {
                                    let entry = Arc::new(PooledHostEntry::new(
                                        task_host_id.clone(),
                                        generation,
                                        task_profile,
                                        lease,
                                        pool.config.max_channels_per_host,
                                    ));
                                    let (outcome, replaced, spawn_reaper) = {
                                        let mut state = pool
                                            .state
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        let is_current = state
                                            .connecting
                                            .get(&task_host_id)
                                            .is_some_and(|item| item.generation == generation);
                                        if is_current {
                                            state.connecting.remove(&task_host_id);
                                        }
                                        if pool.is_shutting_down() {
                                            // 关闭阶段直接交给 state.retired，由 shutdown_until 按统一 deadline 回收。
                                            push_retired_unique(&mut state.retired, entry);
                                            (SingleFlightInsert::ShuttingDown, None, false)
                                        } else if !is_current {
                                            push_retired_unique(
                                                &mut state.retired,
                                                Arc::clone(&entry),
                                            );
                                            (SingleFlightInsert::Superseded(entry), None, false)
                                        } else {
                                            let replaced = state
                                                .entries
                                                .insert(task_host_id, Arc::clone(&entry));
                                            if let Some(old) = replaced.as_ref() {
                                                push_retired_unique(
                                                    &mut state.retired,
                                                    Arc::clone(old),
                                                );
                                            }
                                            let spawn_reaper = !state.reaper_running;
                                            if spawn_reaper {
                                                state.reaper_running = true;
                                            }
                                            (
                                                SingleFlightInsert::Active(entry),
                                                replaced,
                                                spawn_reaper,
                                            )
                                        }
                                    };
                                    match outcome {
                                        SingleFlightInsert::ShuttingDown => {
                                            let _ = result_tx.send(Some(Err(AppError::cancelled(
                                                "SSH 连接池正在关闭",
                                            ))));
                                        }
                                        SingleFlightInsert::Superseded(stale) => {
                                            pool.close_retired_best_effort(vec![stale]).await;
                                            let _ = result_tx.send(Some(Err(AppError::cancelled(
                                                "SSH 连接配置已更新，过时建连已取消",
                                            ))));
                                        }
                                        SingleFlightInsert::Active(active) => {
                                            if let Some(old) = replaced {
                                                pool.close_retired_best_effort(vec![old]).await;
                                            }
                                            if spawn_reaper {
                                                pool.spawn_idle_reaper_loop();
                                            }
                                            let _ = result_tx.send(Some(Ok(active)));
                                        }
                                    }
                                }
                                Err(error) => {
                                    {
                                        let mut state = pool
                                            .state
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        if state
                                            .connecting
                                            .get(&task_host_id)
                                            .is_some_and(|item| item.generation == generation)
                                        {
                                            state.connecting.remove(&task_host_id);
                                        }
                                    }
                                    let _ = result_tx.send(Some(Err(error)));
                                }
                            }
                        });
                        let in_flight = Arc::new(InFlightConnect {
                            generation,
                            profile,
                            cancel: dial_cancel,
                            result_rx: result_rx.clone(),
                            task: AsyncMutex::new(Some(handle)),
                        });
                        state.connecting.insert(host_id.clone(), in_flight);
                        AcquireDecision::Wait(result_rx)
                    }
                }
            };
            if (!state.entries.is_empty() || !state.retired.is_empty()) && !state.reaper_running {
                state.reaper_running = true;
                need_reaper = true;
            }
            let to_reap = snapshot_idle_retired(&mut state);
            (decision, to_reap, need_reaper)
        };

        if spawn_reaper {
            self.spawn_idle_reaper_loop();
        }
        if !to_reap.is_empty() {
            self.close_retired_best_effort(to_reap).await;
        }

        match decision {
            AcquireDecision::Reuse(entry) => Ok(AcquireOutcome::Pooled {
                entry,
                reused: true,
            }),
            AcquireDecision::Unpooled => {
                let lease = self.backend.connect(host_id, intent, cancel).await?;
                Ok(AcquireOutcome::Unpooled(lease))
            }
            AcquireDecision::Wait(mut rx) => loop {
                if cancel.is_cancelled() {
                    return Err(AppError::cancelled("SSH 连接已取消"));
                }
                if self.is_shutting_down() {
                    return Err(AppError::cancelled("SSH 连接池正在关闭"));
                }
                if let Some(outcome) = rx.borrow().clone() {
                    return outcome.map(|entry| AcquireOutcome::Pooled {
                        entry,
                        reused: false,
                    });
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::cancelled("SSH 连接已取消")),
                    _ = self.shutdown.cancelled() => return Err(AppError::cancelled("SSH 连接池正在关闭")),
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return Err(AppError::infrastructure("SSH 连接池建连任务提前结束"));
                        }
                    }
                }
            },
        }
    }

    /// 将指定条目从活跃表移入退役队列并尝试在短预算内关闭；关闭完成前始终留在 `state.retired`，
    /// 确保并行 `shutdown_until` 总能接力回收。
    ///
    /// @author kongweiguang
    async fn evict_entry(&self, entry: &Arc<PooledHostEntry>) {
        entry.mark_broken();
        let should_close = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .entries
                .get(&entry.host_id)
                .is_some_and(|current| current.generation == entry.generation)
            {
                state.entries.remove(&entry.host_id);
            }
            if !entry.closed.load(Ordering::Acquire) {
                push_retired_unique(&mut state.retired, Arc::clone(entry));
                entry.active_channels.load(Ordering::Acquire) == 0
            } else {
                false
            }
        };
        if should_close {
            self.close_retired_best_effort(vec![Arc::clone(entry)])
                .await;
        }
    }

    /// 供通道 Drop 等同步路径登记已损坏条目，避免阻塞 Drop 线程；已关闭条目不再重复写入退役表。
    ///
    /// @author kongweiguang
    fn evict_entry_sync(&self, entry: &Arc<PooledHostEntry>) {
        entry.mark_broken();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .entries
            .get(&entry.host_id)
            .is_some_and(|current| current.generation == entry.generation)
        {
            state.entries.remove(&entry.host_id);
        }
        if !entry.closed.load(Ordering::Acquire) {
            push_retired_unique(&mut state.retired, Arc::clone(entry));
        }
    }

    /// 唯一后台回收协程循环（调用前已在 `PoolState` 锁内将 `reaper_running` 置为 `true`）；
    /// 仅持有弱引用，在池彻底清空或进入关闭态时在锁内清零标志并退出，消除弱内存序竞态。
    ///
    /// @author kongweiguang
    fn spawn_idle_reaper_loop(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let interval =
            (self.config.idle_ttl / 2).clamp(MIN_REAPER_POLL_INTERVAL, MAX_REAPER_POLL_INTERVAL);
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
                let Some(pool) = weak.upgrade() else {
                    break;
                };
                if pool.is_shutting_down() {
                    break;
                }
                let to_reap = {
                    let now = StdInstant::now();
                    let mut state = pool
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let expired_ids: Vec<HostId> = state
                        .entries
                        .iter()
                        .filter(|(_, entry)| {
                            entry.broken.load(Ordering::Acquire)
                                || entry.closed.load(Ordering::Acquire)
                                || entry.channel_slots.is_closed()
                                || !entry.lease.is_alive()
                                || entry.is_idle_expired(now, pool.config.idle_ttl)
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    for expired_id in expired_ids {
                        if let Some(entry) = state.entries.remove(&expired_id) {
                            push_retired_unique(&mut state.retired, entry);
                        }
                    }
                    snapshot_idle_retired(&mut state)
                };
                if !to_reap.is_empty() {
                    pool.close_retired_best_effort(to_reap).await;
                }
                let mut state = pool
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state
                    .retired
                    .retain(|entry| !entry.closed.load(Ordering::Acquire));
                let has_work = !state.entries.is_empty()
                    || !state.retired.is_empty()
                    || !state.connecting.is_empty();
                if !has_work {
                    state.reaper_running = false;
                    return;
                }
            }
            if let Some(pool) = weak.upgrade() {
                pool.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reaper_running = false;
            }
        });
    }

    /// 在短预算内尽力关闭已空闲的退役连接：先通过 `try_seal_idle()` 原子关闸确保零在途通道，
    /// 再调用底层关闭；仅当真正关闭完成后才从 `state.retired` 摘除。
    ///
    /// @author kongweiguang
    async fn close_retired_best_effort(&self, entries: Vec<Arc<PooledHostEntry>>) {
        let deadline = Instant::now() + POOL_EVICT_CLOSE_TIMEOUT;
        let mut closed_any = false;
        for entry in entries {
            if entry.closed.load(Ordering::Acquire) {
                closed_any = true;
                continue;
            }
            if Instant::now() >= deadline {
                break;
            }
            if !entry.try_seal_idle() {
                continue;
            }
            if entry
                .close_underlying_until(deadline, "SSH pooled connection retired")
                .await
                .is_ok()
            {
                closed_any = true;
            }
        }
        if closed_any {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retired
                .retain(|entry| !entry.closed.load(Ordering::Acquire));
        }
    }
}

enum SingleFlightInsert {
    ShuttingDown,
    Superseded(Arc<PooledHostEntry>),
    Active(Arc<PooledHostEntry>),
}

enum AcquireDecision {
    Reuse(Arc<PooledHostEntry>),
    Wait(watch::Receiver<Option<Result<Arc<PooledHostEntry>, AppError>>>),
    Unpooled,
}

enum AcquireOutcome {
    Pooled {
        entry: Arc<PooledHostEntry>,
        reused: bool,
    },
    Unpooled(RemoteConnectionLease),
}

/// 通道级 RAII 守卫：在打开通道 `.await` 之前即持有信号量槽位并递增 `active_channels`，
/// 无论正常结束、返回错误还是外层 `select!`/`timeout` 丢弃 Future，Drop 均保证精确归还计数。
///
/// @author kongweiguang
struct ActiveChannelGuard {
    _permit: OwnedSemaphorePermit,
    entry: Arc<PooledHostEntry>,
    pool: Arc<PoolInner>,
}

impl ActiveChannelGuard {
    /// 登记一条正在打开或已打开的复用通道。
    ///
    /// @author kongweiguang
    fn new(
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

/// 面向单次业务调用的复用租约视图；关闭时只归还借用而不拆毁健康的共享底层连接。
///
/// @author kongweiguang
struct PooledLeaseHandle {
    pool: Arc<PoolInner>,
    host_id: HostId,
    capabilities: ConnectionCapabilities,
    shell_dialect: RemoteShellDialect,
    shell_kind: RemoteShellKind,
    intent: ConnectionIntent,
    entry: StdMutex<Arc<PooledHostEntry>>,
    reused: AtomicBool,
    released: AtomicBool,
}

impl PooledLeaseHandle {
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
}

#[async_trait]
impl RemoteConnectionHandle for PooledLeaseHandle {
    /// 返回目标主机身份。
    ///
    /// @author kongweiguang
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// 返回建连时已校验的目标协议能力。
    ///
    /// @author kongweiguang
    fn capabilities(&self) -> ConnectionCapabilities {
        self.capabilities
    }

    /// 返回主机 profile 或探测确认的 shell 方言。
    ///
    /// @author kongweiguang
    fn shell_dialect(&self) -> RemoteShellDialect {
        self.shell_dialect
    }

    /// 返回建池探测确认的精确 shell 类型。
    ///
    /// @author kongweiguang
    fn shell_kind(&self) -> RemoteShellKind {
        self.shell_kind
    }

    /// 结合本地释放状态与底层条目健康度反馈是否仍存活。
    ///
    /// @author kongweiguang
    fn is_alive(&self) -> bool {
        if self.released.load(Ordering::Acquire) {
            return false;
        }
        let entry = self.current_entry();
        !entry.broken.load(Ordering::Acquire)
            && !entry.closed.load(Ordering::Acquire)
            && !entry.channel_slots.is_closed()
            && entry.lease.is_alive()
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
        self.ensure_open()?;
        let entry = self.current_entry();
        let permit = self.acquire_channel_permit(&entry, &cancel).await?;
        let guard = ActiveChannelGuard::new(permit, Arc::clone(&entry), Arc::clone(&self.pool));
        match entry.lease.exec_stream(request, cancel).await {
            Ok(stream) => Ok(CommandStreamHandle::new(Box::new(PooledCommandStream {
                inner: stream,
                guard,
            }))),
            Err(error) => {
                drop(guard);
                if is_pooled_transport_error(&error) {
                    self.pool.evict_entry(&entry).await;
                }
                Err(error)
            }
        }
    }

    /// 在复用连接上打开独立 shell script 通道；底层传输失效时立刻淘汰旧条目。
    ///
    /// @author kongweiguang
    async fn exec_shell(
        &self,
        request: ShellScriptRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        self.ensure_open()?;
        let entry = self.current_entry();
        let permit = self.acquire_channel_permit(&entry, &cancel).await?;
        let guard = ActiveChannelGuard::new(permit, Arc::clone(&entry), Arc::clone(&self.pool));
        match entry.lease.exec_shell(request, cancel).await {
            Ok(stream) => Ok(CommandStreamHandle::new(Box::new(PooledCommandStream {
                inner: stream,
                guard,
            }))),
            Err(error) => {
                drop(guard);
                if is_pooled_transport_error(&error) {
                    self.pool.evict_entry(&entry).await;
                }
                Err(error)
            }
        }
    }

    /// 在复用连接上打开独立 SFTP 子系统通道；命中旧连接且通道打开因传输失效失败时，
    /// 自动淘汰坏连接并基于代际合并到单次新建连重试一次（打开子系统本身完全幂等），
    /// 重连阶段产生的取消或认证错误如实返回不吞错。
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
                if is_pooled_transport_error(&error) {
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
                            Ok(AcquireOutcome::Pooled {
                                entry: fresh_entry, ..
                            }) => {
                                *self
                                    .entry
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Arc::clone(&fresh_entry);
                                return self.open_sftp_on(&fresh_entry, request, cancel).await;
                            }
                            Ok(AcquireOutcome::Unpooled(fresh_lease)) => {
                                let close_deadline = Instant::now() + POOL_EVICT_CLOSE_TIMEOUT;
                                let _ = fresh_lease
                                    .close_until(
                                        close_deadline,
                                        "SSH pooled SFTP retry cannot attach unpooled lease",
                                    )
                                    .await;
                                return Err(error);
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
        self.released.store(true, Ordering::Release);
        let entry = self.current_entry();
        entry.touch();
        let unhealthy = entry.broken.load(Ordering::Acquire) || !entry.lease.is_alive();
        if unhealthy {
            self.pool.evict_entry_sync(&entry);
            if !entry.closed.load(Ordering::Acquire) && entry.try_seal_idle() {
                let result = entry.close_underlying_until(deadline, reason).await;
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

/// 持有通道 RAII 守卫的 SFTP 流包装器；流结束或 Drop 时自动释放通道槽位并上报断线故障。
///
/// @author kongweiguang
struct PooledSftpChannel {
    inner: SftpChannelHandle,
    guard: ActiveChannelGuard,
}

impl PooledSftpChannel {
    /// 识别底层 socket/channel 断裂类 I/O 错误，及时把坏连接从池中摘除。
    ///
    /// @author kongweiguang
    fn observe_io_error(&self, error: &io::Error) {
        if matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof
        ) {
            self.guard.entry.mark_broken();
        }
    }
}

impl AsyncRead for PooledSftpChannel {
    /// 透传 SFTP 读流并在遇到底层传输断裂时标记复用连接失效。
    ///
    /// @author kongweiguang
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }
}

impl AsyncWrite for PooledSftpChannel {
    /// 透传 SFTP 写流并在遇到底层传输断裂时标记复用连接失效。
    ///
    /// @author kongweiguang
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }

    /// 透传 flush 并观测传输断裂。
    ///
    /// @author kongweiguang
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }

    /// 透传 SFTP 子通道半关闭，不影响同一底层 SSH 连接上的其他通道。
    ///
    /// @author kongweiguang
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 持有通道 RAII 守卫的 exec 命令流包装器；Drop 时自动归还槽位并在传输故障时摘除坏连接。
///
/// @author kongweiguang
struct PooledCommandStream {
    inner: CommandStreamHandle,
    guard: ActiveChannelGuard,
}

#[async_trait]
impl RemoteCommandStream for PooledCommandStream {
    /// 读取命令事件；遇到传输级错误时标记底层连接损坏以便后续请求自动重建。
    ///
    /// @author kongweiguang
    async fn next_event(&mut self) -> AppResult<Option<CommandEvent>> {
        let result = self.inner.next_event().await;
        if let Err(ref error) = result
            && is_pooled_transport_error(error)
        {
            self.guard.entry.mark_broken();
        }
        result
    }

    /// 返回底层命令流的 stdin 句柄。
    ///
    /// @author kongweiguang
    fn input_handle(&self) -> CommandInputHandle {
        self.inner.input_handle()
    }

    /// 仅关闭当前 exec 通道，不关闭共享的底层 SSH 连接。
    ///
    /// @author kongweiguang
    async fn close_until(&mut self, deadline: Instant) -> AppResult<()> {
        let result = self.inner.close_until(deadline).await;
        if let Err(ref error) = result
            && is_pooled_transport_error(error)
        {
            self.guard.entry.mark_broken();
        }
        result
    }
}

/// 在联网与查池之前先按目标协议执行 fail-closed 能力校验，确保 SFTP-only 目标不会请求 Exec。
///
/// @author kongweiguang
fn require_pool_capability(
    capabilities: ConnectionCapabilities,
    intent: ConnectionIntent,
) -> AppResult<()> {
    let (allowed, name) = match intent {
        ConnectionIntent::Terminal => (capabilities.terminal, "terminal"),
        ConnectionIntent::Exec => (capabilities.exec, "exec"),
        ConnectionIntent::Sftp => (capabilities.sftp, "sftp"),
        ConnectionIntent::Tunnel => (capabilities.tunnel, "tunnel"),
    };
    if allowed {
        Ok(())
    } else {
        Err(AppError::capability_not_supported(name))
    }
}

/// 仅把传输断开、超时或底层租约已关闭视为复用连接损坏；业务取消、不支持与参数错误不误杀健康连接。
///
/// @author kongweiguang
fn is_pooled_transport_error(error: &AppError) -> bool {
    matches!(
        error.public_code(),
        PublicErrorCode::Infrastructure | PublicErrorCode::Timeout | PublicErrorCode::Conflict
    )
}

/// 清理已关闭退役项并返回仍待关闭的空闲条目快照；未关闭条目留在 `state.retired`，
/// 确保并行 `shutdown_until` 绝不会遗漏正在后台关闭中的连接。
///
/// @author kongweiguang
fn snapshot_idle_retired(state: &mut PoolState) -> Vec<Arc<PooledHostEntry>> {
    state
        .retired
        .retain(|entry| !entry.closed.load(Ordering::Acquire));
    state
        .retired
        .iter()
        .filter(|entry| entry.active_channels.load(Ordering::Acquire) == 0)
        .cloned()
        .collect()
}

/// 按 generation 去重写入退役列表，避免多通道同时报错时重复登记同一连接。
///
/// @author kongweiguang
fn push_retired_unique(retired: &mut Vec<Arc<PooledHostEntry>>, entry: Arc<PooledHostEntry>) {
    if !retired
        .iter()
        .any(|existing| existing.generation == entry.generation)
    {
        retired.push(entry);
    }
}

//! 辅助 SSH 操作的按主机复用连接池；将命令建议、SFTP 交互浏览、监控与短命令复用到单条已认证连接。
//!
//! 交互终端 PTY、端口转发与批量传输仍保持独占连接，避免面板关闭或大文件传输干扰前台终端输入。
//!
//! @author kongweiguang

mod channels;
mod lease;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, HostConnectionRepository, RemoteConnectionActivity,
        RemoteConnectionLease, RemoteConnectionService,
    },
};
use kerminal_domain::{
    connections::{ConnectionCapabilities, HostConnectionProfile, RemoteProtocol},
    identity::HostId,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore, TryAcquireError, watch},
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use lease::{LeaseSlotGuard, PooledLeaseHandle};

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
    /// 每次有池条目进入底层 `lease.close_until` 前递增，供 `activity()` 检测并避免跨锁扣减竞态。
    close_epoch: AtomicU64,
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
    active_leases: AtomicUsize,
    active_channels: AtomicUsize,
    broken: AtomicBool,
    closing_started: AtomicBool,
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
            active_leases: AtomicUsize::new(0),
            active_channels: AtomicUsize::new(0),
            broken: AtomicBool::new(false),
            closing_started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_lock: AsyncMutex::new(()),
            last_used_at: StdMutex::new(StdInstant::now()),
        }
    }

    /// 刷新最近使用时间，用于 LRU 淘汰与空闲 TTL 判定。
    ///
    /// @author kongweiguang
    pub(super) fn touch(&self) {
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

    /// 判断连接是否既无在途通道也无存活租约句柄。
    ///
    /// @author kongweiguang
    fn is_idle(&self) -> bool {
        self.active_channels.load(Ordering::Acquire) == 0
            && self.active_leases.load(Ordering::Acquire) == 0
    }

    /// 判断连接是否超过空闲 TTL 且当前没有活动通道或存活租约。
    ///
    /// @author kongweiguang
    fn is_idle_expired(&self, now: StdInstant, idle_ttl: Duration) -> bool {
        self.is_idle() && now.saturating_duration_since(self.last_used_at()) > idle_ttl
    }

    /// 判断底层条目是否已损坏、已关闭或已封闸。
    ///
    /// @author kongweiguang
    pub(super) fn is_unhealthy(&self) -> bool {
        self.broken.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
            || self.channel_slots.is_closed()
            || !self.lease.is_alive()
    }

    /// 标记底层传输已异常，禁止后续借出并允许尽快关闭底层租约。
    ///
    /// @author kongweiguang
    pub(super) fn mark_broken(&self) {
        self.broken.store(true, Ordering::Release);
    }

    /// 判断复用连接当前是否仍可安全借出。
    ///
    /// @author kongweiguang
    fn is_reusable(&self, profile: &HostConnectionProfile, intent: ConnectionIntent) -> bool {
        if self.is_unhealthy() || &self.profile != profile {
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
    /// 对仍健康且存在存活 `PooledLeaseHandle` 的条目拒绝关闸，避免提前抽走调用方刚借出的租约。
    ///
    /// @author kongweiguang
    pub(super) fn try_seal_idle(&self) -> bool {
        if !self.broken.load(Ordering::Acquire)
            && self.lease.is_alive()
            && self.active_leases.load(Ordering::Acquire) > 0
        {
            return false;
        }
        match self.channel_slots.try_acquire_many(self.max_channels) {
            Ok(all_permits) => {
                if !self.broken.load(Ordering::Acquire)
                    && self.lease.is_alive()
                    && self.active_leases.load(Ordering::Acquire) > 0
                {
                    drop(all_permits);
                    return false;
                }
                self.channel_slots.close();
                drop(all_permits);
                self.active_channels.load(Ordering::Acquire) == 0
            }
            Err(TryAcquireError::Closed) => self.active_channels.load(Ordering::Acquire) == 0,
            Err(TryAcquireError::NoPermits) => false,
        }
    }

    /// 串行且幂等地关闭底层租约，在真正调用底层 `close_until` 之前即标记 `closing_started`
    /// 并推进 `close_epoch`，保证 `activity()` 绝不会把已释放的池连接误扣到活跃交互终端上。
    ///
    /// @author kongweiguang
    pub(super) async fn close_underlying_until(
        &self,
        close_epoch: &AtomicU64,
        deadline: Instant,
        reason: &str,
    ) -> AppResult<()> {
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
        self.closing_started.store(true, Ordering::Release);
        close_epoch.fetch_add(1, Ordering::AcqRel);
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
                close_epoch: AtomicU64::new(0),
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

    /// 停止新池化建连、并发取消在途 single-flight 任务并在同一绝对截止时间内并发关闭全部池内连接。
    /// 未能在期限内关闭的连接继续保留在退役队列，供后续重试退出而不静默丢失清理责任。
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.inner.shutdown_until(deadline).await
    }
}

#[async_trait]
impl RemoteConnectionService for PooledRemoteConnectionService {
    /// 扣除确已持证且全程未进入关闭流程的纯空闲池化连接数，避免后台热缓存导致扩展重启误报；
    /// 通过 `close_epoch` 前后夹逼与 `min(idle_before, idle_after)` 保证只扣减在 `backend.activity()`
    /// 采样瞬间必然仍占着底层 route permit 的空闲条目，宁可保守多报，绝不漏报活跃交互终端。
    ///
    /// @author kongweiguang
    fn activity(&self) -> AppResult<RemoteConnectionActivity> {
        for _ in 0..3 {
            let epoch_before = self.inner.close_epoch.load(Ordering::Acquire);
            let idle_before = self.inner.idle_pooled_count();
            let activity = self.inner.backend.activity()?;
            let idle_after = self.inner.idle_pooled_count();
            let epoch_after = self.inner.close_epoch.load(Ordering::Acquire);
            if epoch_before == epoch_after {
                let idle_pooled = idle_before.min(idle_after);
                return Ok(RemoteConnectionActivity {
                    routes: activity.routes.saturating_sub(idle_pooled),
                    generation: activity.generation,
                });
            }
        }
        // 极端高频并发关闭风暴下保守回退为后端真实计数，绝不隐藏活跃终端。
        self.inner.backend.activity()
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
            AcquireOutcome::Pooled {
                lease_guard,
                reused,
            } => Ok(RemoteConnectionLease::new(Arc::new(
                PooledLeaseHandle::new(Arc::clone(&self.inner), intent, lease_guard, reused),
            ))),
        }
    }
}

impl PoolInner {
    /// 检查连接池是否已进入关闭阶段。
    ///
    /// @author kongweiguang
    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire) || self.shutdown.is_cancelled()
    }

    /// 统计当前池中既未进入关闭流程、也无活跃通道的空闲连接数，供 `activity()` 夹逼计算。
    ///
    /// @author kongweiguang
    fn idle_pooled_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let is_counted_idle = |entry: &Arc<PooledHostEntry>| {
            !entry.closing_started.load(Ordering::Acquire)
                && !entry.closed.load(Ordering::Acquire)
                && entry.active_channels.load(Ordering::Acquire) == 0
        };
        let active_table_idle = state
            .entries
            .values()
            .filter(|e| is_counted_idle(e))
            .count();
        let retired_idle = state.retired.iter().filter(|e| is_counted_idle(e)).count();
        active_table_idle + retired_idle
    }

    /// 按统一绝对截止时间并发收回全部在途 single-flight 任务与池内/退役租约，
    /// 避免单台断网黑洞主机串行耗尽整个应用的关闭时间预算。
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
        let mut connect_joins = JoinSet::new();
        for pending in connecting {
            connect_joins.spawn(async move {
                let (timed_out, error) =
                    match tokio::time::timeout_at(deadline, pending.task.lock()).await {
                        Ok(mut task_slot) => {
                            if let Some(task) = task_slot.as_mut() {
                                match tokio::time::timeout_at(deadline, task).await {
                                    Ok(Ok(())) => {
                                        task_slot.take();
                                        (false, None)
                                    }
                                    Ok(Err(error)) => {
                                        task_slot.take();
                                        (
                                            false,
                                            Some(AppError::infrastructure_with_source(
                                                "SSH pooled connect task failed during shutdown",
                                                error,
                                            )),
                                        )
                                    }
                                    Err(_) => (
                                        true,
                                        Some(AppError::timeout("SSH pooled connect task shutdown")),
                                    ),
                                }
                            } else {
                                (false, None)
                            }
                        }
                        Err(_) => (
                            true,
                            Some(AppError::timeout("SSH pooled connect task shutdown lock")),
                        ),
                    };
                (timed_out.then_some(pending), error)
            });
        }
        while let Some(joined) = connect_joins.join_next().await {
            match joined {
                Ok((remaining, error)) => {
                    if let Some(pending) = remaining {
                        remaining_connecting.push(pending);
                    }
                    if let Some(error) = error {
                        first_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        AppError::infrastructure_with_source(
                            "SSH pooled connect shutdown coordinator failed",
                            error,
                        )
                    });
                }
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
        let mut close_joins = JoinSet::new();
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
            let entry_clone = Arc::clone(&entry);
            // 提前标记 closing_started 并推进 close_epoch，再并发关闭底层租约。
            entry_clone.closing_started.store(true, Ordering::Release);
            self.close_epoch.fetch_add(1, Ordering::AcqRel);
            close_joins.spawn(async move {
                let result = entry_clone
                    .close_underlying_until(
                        &AtomicU64::new(0),
                        deadline,
                        "SSH connection pool shutdown",
                    )
                    .await;
                (entry_clone, result)
            });
        }
        while let Some(joined) = close_joins.join_next().await {
            match joined {
                Ok((entry, Ok(()))) => {
                    if !entry.closed.load(Ordering::Acquire) {
                        unclosed.push(entry);
                    }
                }
                Ok((entry, Err(error))) => {
                    first_error.get_or_insert(error);
                    if !entry.closed.load(Ordering::Acquire) {
                        unclosed.push(entry);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        AppError::infrastructure_with_source(
                            "SSH pool close coordinator failed",
                            error,
                        )
                    });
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
    /// 命中热缓存时在锁内原子持有 `LeaseSlotGuard`，不阻塞等待无关退役条目关闭。
    ///
    /// @author kongweiguang
    pub(super) async fn acquire_entry(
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

        for _ in 0..2 {
            let (decision, spawn_reaper) = {
                let now = StdInstant::now();
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // 锁内复核关闭状态，防止 shutdown_until 返回后仍派生新的后台 single-flight 任务。
                if self.is_shutting_down() {
                    return Err(AppError::cancelled("SSH 连接池正在关闭"));
                }

                retire_stale_entries(&mut state, now, self.config.idle_ttl);

                let decision = if let Some(existing) = state.entries.get(&host_id)
                    && existing.generation > after_generation
                    && existing.is_reusable(&profile, intent)
                {
                    AcquireDecision::Reuse(LeaseSlotGuard::acquire(Arc::clone(existing)))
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
                        // 池容量满时优先淘汰最久未用且无活跃租约/通道的空闲主机；全忙则回退为独立连接避免死锁。
                        let mut bypass_pool = false;
                        while state.entries.len() + state.connecting.len() >= self.config.max_hosts
                        {
                            let oldest_idle = state
                                .entries
                                .iter()
                                .filter(|(_, entry)| entry.is_idle())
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
                            let result_rx = self.spawn_single_flight_dial(
                                &mut state,
                                host_id.clone(),
                                profile.clone(),
                                dial_intent,
                            );
                            AcquireDecision::Wait(result_rx)
                        }
                    }
                };
                let spawn_reaper = ensure_reaper_flag(&mut state);
                (decision, spawn_reaper)
            };

            if spawn_reaper {
                self.spawn_idle_reaper_loop();
            }

            match decision {
                AcquireDecision::Reuse(lease_guard) => {
                    return Ok(AcquireOutcome::Pooled {
                        lease_guard,
                        reused: true,
                    });
                }
                AcquireDecision::Unpooled => {
                    let lease = self.backend.connect(host_id, intent, cancel).await?;
                    return Ok(AcquireOutcome::Unpooled(lease));
                }
                AcquireDecision::Wait(mut rx) => {
                    let entry = loop {
                        if cancel.is_cancelled() {
                            return Err(AppError::cancelled("SSH 连接已取消"));
                        }
                        if self.is_shutting_down() {
                            return Err(AppError::cancelled("SSH 连接池正在关闭"));
                        }
                        if let Some(outcome) = rx.borrow().clone() {
                            break outcome?;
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
                    };
                    // 在持锁状态下原子绑定 `active_leases`，确保不会拿到已被并发回收封闸的条目。
                    let attached = {
                        let state = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if self.is_shutting_down() {
                            return Err(AppError::cancelled("SSH 连接池正在关闭"));
                        }
                        if state
                            .entries
                            .get(&host_id)
                            .is_some_and(|current| current.generation == entry.generation)
                            && !entry.is_unhealthy()
                        {
                            Some(LeaseSlotGuard::acquire(entry))
                        } else {
                            None
                        }
                    };
                    if let Some(lease_guard) = attached {
                        return Ok(AcquireOutcome::Pooled {
                            lease_guard,
                            reused: false,
                        });
                    }
                }
            }
        }

        let lease = self.backend.connect(host_id, intent, cancel).await?;
        Ok(AcquireOutcome::Unpooled(lease))
    }

    /// 派生按主机唯一 single-flight 建连任务；完成入池后立刻通过 `watch` 唤醒等待者，
    /// 不把等待者阻塞在旧退役连接的关闭上，淘汰与回收交由后台 reaper 并发推进。
    ///
    /// @author kongweiguang
    fn spawn_single_flight_dial(
        self: &Arc<Self>,
        state: &mut PoolState,
        host_id: HostId,
        profile: HostConnectionProfile,
        dial_intent: ConnectionIntent,
    ) -> watch::Receiver<Option<Result<Arc<PooledHostEntry>, AppError>>> {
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
                    let (outcome, spawn_reaper) = {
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
                            (SingleFlightInsert::ShuttingDown, false)
                        } else if !is_current {
                            push_retired_unique(&mut state.retired, Arc::clone(&entry));
                            let spawn_reaper = ensure_reaper_flag(&mut state);
                            (SingleFlightInsert::Superseded(entry), spawn_reaper)
                        } else {
                            if let Some(old) =
                                state.entries.insert(task_host_id, Arc::clone(&entry))
                            {
                                push_retired_unique(&mut state.retired, old);
                            }
                            let spawn_reaper = ensure_reaper_flag(&mut state);
                            (SingleFlightInsert::Active(entry), spawn_reaper)
                        }
                    };
                    if spawn_reaper {
                        pool.spawn_idle_reaper_loop();
                    }
                    match outcome {
                        SingleFlightInsert::ShuttingDown => {
                            let _ = result_tx
                                .send(Some(Err(AppError::cancelled("SSH 连接池正在关闭"))));
                        }
                        SingleFlightInsert::Superseded(stale) => {
                            let _ = result_tx.send(Some(Err(AppError::cancelled(
                                "SSH 连接配置已更新，过时建连已取消",
                            ))));
                            pool.close_retired_best_effort(vec![stale]).await;
                        }
                        SingleFlightInsert::Active(active) => {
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
        state.connecting.insert(host_id, in_flight);
        result_rx
    }

    /// 锁内摘除坏条目并移入退役队列；返回是否需要同步尝试关闭以及是否需要启动后台回收循环。
    ///
    /// @author kongweiguang
    fn evict_entry_locked(&self, entry: &Arc<PooledHostEntry>) -> (bool, bool) {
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
        let should_close = if !entry.closed.load(Ordering::Acquire) {
            push_retired_unique(&mut state.retired, Arc::clone(entry));
            entry.active_channels.load(Ordering::Acquire) == 0
        } else {
            false
        };
        let spawn_reaper = !self.is_shutting_down() && ensure_reaper_flag(&mut state);
        (should_close, spawn_reaper)
    }

    /// 将指定条目从活跃表移入退役队列并尝试在短预算内关闭；关闭完成前始终留在 `state.retired`。
    ///
    /// @author kongweiguang
    pub(super) async fn evict_entry(self: &Arc<Self>, entry: &Arc<PooledHostEntry>) {
        let (should_close, spawn_reaper) = self.evict_entry_locked(entry);
        if spawn_reaper {
            self.spawn_idle_reaper_loop();
        }
        if should_close {
            self.close_retired_best_effort(vec![Arc::clone(entry)])
                .await;
        }
    }

    /// 供通道与租约 Drop 等同步路径登记已损坏条目，避免阻塞 Drop 线程。
    ///
    /// @author kongweiguang
    pub(super) fn evict_entry_sync(self: &Arc<Self>, entry: &Arc<PooledHostEntry>) {
        let (_, spawn_reaper) = self.evict_entry_locked(entry);
        if spawn_reaper && tokio::runtime::Handle::try_current().is_ok() {
            self.spawn_idle_reaper_loop();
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
                    retire_stale_entries(&mut state, now, pool.config.idle_ttl);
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

    /// 在短预算内并发尽力关闭已空闲的退役连接：单台黑洞主机不会阻塞其他健康退役连接的关闭，
    /// 仅当真正关闭完成后才从 `state.retired` 摘除；若仍有未关闭条目则确保后台 reaper 持续接力。
    ///
    /// @author kongweiguang
    async fn close_retired_best_effort(self: &Arc<Self>, entries: Vec<Arc<PooledHostEntry>>) {
        let deadline = Instant::now() + POOL_EVICT_CLOSE_TIMEOUT;
        let mut joins = JoinSet::new();
        let mut closed_any = false;
        for entry in entries {
            if entry.closed.load(Ordering::Acquire) {
                closed_any = true;
                continue;
            }
            if !entry.try_seal_idle() {
                continue;
            }
            let pool = Arc::clone(self);
            joins.spawn(async move {
                entry
                    .close_underlying_until(
                        &pool.close_epoch,
                        deadline,
                        "SSH pooled connection retired",
                    )
                    .await
                    .is_ok()
            });
        }
        while let Some(joined) = joins.join_next().await {
            if matches!(joined, Ok(true)) {
                closed_any = true;
            }
        }
        let spawn_reaper = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if closed_any {
                state
                    .retired
                    .retain(|entry| !entry.closed.load(Ordering::Acquire));
            }
            !self.is_shutting_down() && ensure_reaper_flag(&mut state)
        };
        if spawn_reaper {
            self.spawn_idle_reaper_loop();
        }
    }
}

enum SingleFlightInsert {
    ShuttingDown,
    Superseded(Arc<PooledHostEntry>),
    Active(Arc<PooledHostEntry>),
}

enum AcquireDecision {
    Reuse(LeaseSlotGuard),
    Wait(watch::Receiver<Option<Result<Arc<PooledHostEntry>, AppError>>>),
    Unpooled,
}

enum AcquireOutcome {
    Pooled {
        lease_guard: LeaseSlotGuard,
        reused: bool,
    },
    Unpooled(RemoteConnectionLease),
}

/// 在持锁状态下统一清理已完成的旧建连句柄，并将损坏或空闲过期的条目移入退役队列。
///
/// @author kongweiguang
fn retire_stale_entries(state: &mut PoolState, now: StdInstant, idle_ttl: Duration) {
    state.retired_connecting.retain(|item| {
        item.task.try_lock().map_or(true, |slot| {
            slot.as_ref().is_some_and(|handle| !handle.is_finished())
        })
    });
    let expired_ids: Vec<HostId> = state
        .entries
        .iter()
        .filter(|(_, entry)| entry.is_unhealthy() || entry.is_idle_expired(now, idle_ttl))
        .map(|(id, _)| id.clone())
        .collect();
    for expired_id in expired_ids {
        if let Some(entry) = state.entries.remove(&expired_id) {
            push_retired_unique(&mut state.retired, entry);
        }
    }
}

/// 当池内存在任意活跃、退役或待清理条目且尚未运行回收循环时，在锁内占位并返回 `true`。
///
/// @author kongweiguang
fn ensure_reaper_flag(state: &mut PoolState) -> bool {
    if (!state.entries.is_empty() || !state.retired.is_empty()) && !state.reaper_running {
        state.reaper_running = true;
        true
    } else {
        false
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
        .filter(|entry| {
            entry.active_channels.load(Ordering::Acquire) == 0
                && (entry.is_unhealthy() || entry.active_leases.load(Ordering::Acquire) == 0)
        })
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

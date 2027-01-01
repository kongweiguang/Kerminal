//! An auxiliary SSH operation mechanism that utilizes host-based connection pools. It combines command suggestions, SFTP interactions, monitoring functions, and short commands into a single authenticated connection.
//!
//! Interactive terminals, port forwarding, and batch transfers still maintain exclusive connections. This ensures that the panel does not close or large file transfers do not interfere with user input in the foreground.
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
// By default, OpenSSH sets MaxSessions to 10. The maximum number of concurrent connections per pool is limited to 6, ensuring sufficient capacity for protocol overhead and quick reclaiming of resources.
const DEFAULT_MAX_CHANNELS_PER_HOST: usize = 6;
const POOL_EVICT_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const MIN_REAPER_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_REAPER_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Configures the capacity of the auxiliary SSH connection pool and the idle resource management policy.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PooledRemoteConnectionConfig {
    /// The maximum duration for idle connections. If the time limit is exceeded, the connection will be closed during the next access or by the system reclaiming it in the background.
    pub idle_ttl: Duration,
    /// The maximum number of host connections that can be cached simultaneously within the pool. When this limit is reached, the least recently used idle connections will be removed using the LRU mechanism.
    pub max_hosts: usize,
    /// The maximum number of exec/SFTP channels that can be opened simultaneously through a single SSH connection. This prevents exceeding the remote MaxSessions limit.
    pub max_channels_per_host: usize,
}

impl Default for PooledRemoteConnectionConfig {
    /// The default settings are a idle timeout of 120 seconds, with a maximum of 16 hosts and 6 concurrent channels per connection.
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

/// The packaging layer `RemoteConnectionService` is managed by the host reuse pool; only `Exec`/`Sftp` are reused, while `Terminal`/`Tunnel` are passed through directly.
///
/// Cancel the first connection or resume the connection after a disconnection on the same host and
/// merge it into the same single-flight connection task. When the caller cancels due to continuous
/// button presses, they only exit their own session and the shared connection continues to be
/// cleaned up and added to the pool. This eliminates the interruption of the handshake at
/// mid-process caused by rapid input, as well as the server-side anti-bursting bans.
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
    /// Every time a pool entry enters the underlying layer, it increments by one. This value is then used by `activity()` to detect and prevent race conditions caused by cross-lock reductions.
    close_epoch: AtomicU64,
    shutting_down: AtomicBool,
    shutdown: CancellationToken,
}

struct PoolState {
    entries: HashMap<HostId, Arc<PooledHostEntry>>,
    connecting: HashMap<HostId, Arc<InFlightConnect>>,
    retired_connecting: Vec<Arc<InFlightConnect>>,
    /// It is only removed from `retired` when `entry.closed == true` occurs. This ensures that `shutdown_until` never misses any entries that are being closed.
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
    /// Record the newly established multiplex connection that has passed the capability verification, along with its concurrent channel quota.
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

    /// Refresh the last used time, which is used for LRU elimination and idle TTL determination.
    ///
    /// @author kongweiguang
    pub(super) fn touch(&self) {
        *self
            .last_used_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = StdInstant::now();
    }

    /// Read the most recent active moment.
    ///
    /// @author kongweiguang
    fn last_used_at(&self) -> StdInstant {
        *self
            .last_used_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Determine whether the connection has neither active channels nor valid lease handles.
    ///
    /// @author kongweiguang
    fn is_idle(&self) -> bool {
        self.active_channels.load(Ordering::Acquire) == 0
            && self.active_leases.load(Ordering::Acquire) == 0
    }

    /// Determine whether the connection has exceeded the available TTL, and there are no active channels or lease agreements currently.
    ///
    /// @author kongweiguang
    fn is_idle_expired(&self, now: StdInstant, idle_ttl: Duration) -> bool {
        self.is_idle() && now.saturating_duration_since(self.last_used_at()) > idle_ttl
    }

    /// Determine whether the underlying entries are damaged, disabled, or locked.
    ///
    /// @author kongweiguang
    pub(super) fn is_unhealthy(&self) -> bool {
        self.broken.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
            || self.channel_slots.is_closed()
            || !self.lease.is_alive()
    }

    /// Indicated that the underlying transmission process encountered an error. Subsequent loans are prohibited. It is recommended to terminate the underlying lease contract as soon as possible.
    ///
    /// @author kongweiguang
    pub(super) fn mark_broken(&self) {
        self.broken.store(true, Ordering::Release);
    }

    /// Determine whether the reused connection is still safe for lending.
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

    /// The atom attempts to monopolize all channel slots and close the semaphore, ensuring that
    /// opening channels and closing them when they are idle are completely mutually exclusive.
    /// Entries that are still healthy and have a `PooledLeaseHandle` value will not be denied the
    /// opportunity to close, preventing the caller from prematurely taking away the leases that
    /// have just been borrowed.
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

    /// It idempotently closes the underlying lease, marking `closing_started` and advancing
    /// `close_epoch` before actually calling `close_until`. This ensures that `activity()` will
    /// never mistakenly reattach a released pool to an active interactive terminal.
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
    /// The underlying connection services and host configurations are packaged using the default policies.
    ///
    /// @author kongweiguang
    pub fn new(
        backend: Arc<dyn RemoteConnectionService>,
        hosts: Arc<dyn HostConnectionRepository>,
    ) -> Self {
        Self::with_config(backend, hosts, PooledRemoteConnectionConfig::default())
    }

    /// It allows the tester and the caller to explicitly specify the idle TTL, host capacity, and the maximum number of concurrent channels per connection.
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

    /// Returns the number of active (non-decommissioned) hosts in the pool, which is useful for testing and diagnosing the effectiveness of reuse mechanisms.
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

    /// Stop new pool creation and connection establishment. Cancel any ongoing single-flight tasks.
    /// Close all connections within the same absolute deadline. Connections that cannot be closed
    /// within the deadline will remain in the decommissioning queue, allowing for subsequent
    /// retries without risk of losing cleanup responsibilities.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        self.inner.shutdown_until(deadline).await
    }
}

#[async_trait]
impl RemoteConnectionService for PooledRemoteConnectionService {
    /// After deducting those idle connections that indeed have valid licenses and have not
    /// undergone any shutdown processes during the measurement period, we can avoid false positives
    /// due to background thermal caching mechanisms. By using `close_epoch` and
    /// `min(idle_before, idle_after)` to ensure that only those idle entries that are still
    /// occupied by underlying route permits at the moment of sampling are considered for deduction.
    /// We prefer to report more errors than missing any active interactive terminals.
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
        // Under extreme high-frequency concurrency scenarios, the conservative fallback mechanism ensures that the actual number of active terminals is displayed on the backend, without any attempts to hide this information.
        self.inner.backend.activity()
    }

    /// `Terminal` and `Tunnel` are passed through directly, forming an exclusive connection; `Exec` and `Sftp` are returned through the host reuse pool, resulting in a shared lease.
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
    /// Check whether the connection pool has entered the shutdown phase.
    ///
    /// @author kongweiguang
    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire) || self.shutdown.is_cancelled()
    }

    /// Count the number of idle connections in the current pool that have neither entered the shutdown process nor have active channels, for use in `activity()` calculation.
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

    /// All ongoing single-flight tasks as well as pool-related leases will be terminated according
    /// to a unified deadline. This prevents any single host from becoming overwhelmed, thereby
    /// avoiding the potential shutdown of the entire application due to insufficient resources.
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        let (connecting, entries, retired) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // During the period when the lock is held, the shutting_down flag is set. This combination with the acquire_entry lock ensures strict mutual exclusion, thereby eliminating potential race conditions due to shared resources.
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

        // During the exit process of single-flight connection tasks, data may be written back to the “retired” state. After exiting, the data will be reassembled and deduplicated based on the “generation” information.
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
            // Mark “closing_started” in advance, advance to “close_epoch”, and then simultaneously terminate the underlying leases.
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

    /// Obtain or create a duplicate entry for the target host. `after_generation` is used to
    /// prevent re-encountering recently evicted entries during retries. When hitting the hot cache,
    /// `LeaseSlotGuard` is atomically held within the lock, ensuring that no blocking occurs while
    /// waiting for unrelated, already-evicted entries to be closed.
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
        // SSH hosts are managed using the Exec method. Each connection can handle both Exec and
        // SFTP protocols, and shell detection is performed only once. SFTP-only hosts, on the other
        // hand, are managed using the Sftp method, with no shell detection performed at all.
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
                // The lock-level review function is disabled, to prevent new background tasks from being generated after the shutdown_until period has ended.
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
                            // When configuration changes replace the old connections, the old connections should be immediately canceled to prevent them from continuing to occupy the backend routing quota.
                            superseded.cancel.cancel();
                            state.retired_connecting.push(superseded);
                        }
                        // When the pool capacity is full, priority will be given to eliminating idle hosts that have not been used for a long time and have no active leases/channels. If the pool is completely busy, it will fall back to using independent connections to avoid deadlock.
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
                    // The atom is bound to `active_leases` in a locked state, ensuring that entries that have been reclaimed concurrently cannot be accessed.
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

    /// The task is initiated uniquely for each host, in a single-flight manner. Once it enters the
    /// pool, it immediately wakes up the waiters through `watch` without blocking the waiters due
    /// to the closure of old, retired connections. The elimination and reclaim processes are
    /// handled by the background reaper concurrently.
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
                            // During the shutdown phase, it is directly handed over to state.retired, and will be reclaimed by shutdown_until according to a unified deadline.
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

    /// Remove the faulty entries from the lock and move them to the retired queue. Determine whether synchronization attempts are needed to close the lock, and whether it is necessary to start the background reclaim cycle.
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

    /// The specified item will be moved from the active list to the retired queue. We will try to close it within a short period of time. The item will remain in the `state.retired` state until the closing process is completed.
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

    /// The synchronization paths for channels, leases, and Drop have been damaged. This prevents blocking of the Drop thread.
    ///
    /// @author kongweiguang
    pub(super) fn evict_entry_sync(self: &Arc<Self>, entry: &Arc<PooledHostEntry>) {
        let (_, spawn_reaper) = self.evict_entry_locked(entry);
        if spawn_reaper && tokio::runtime::Handle::try_current().is_ok() {
            self.spawn_idle_reaper_loop();
        }
    }

    /// The race condition is only triggered when the coroutine is reclaimed before calling
    /// `PoolState`; it holds a weak reference. When the pool is completely cleared or enters a
    /// closed state, the flag within the lock is cleared, and the coroutine exits, thereby
    /// eliminating race conditions due to weak memory ordering.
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

    /// With a limited budget, efforts should be made to shut down those idle, inactive connections.
    /// A single blackhole host will not block the shutdown of other active connections. Only after
    /// the connection is completely shut down can it be removed from `state.retired`. If there are
    /// still unshut-down connections, ensure that the background process continues to handle these
    /// connections accordingly.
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

/// In the locked state, all completed old connection handles are cleared, and any damaged or expired entries are moved to the retired queue.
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

/// When there are any active, retired, or pending to be cleaned entries in the pool, and the reclaim cycle has not yet been executed, the placeholder will remain in the lock and `true` will be returned.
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

/// Before connecting to the network and querying the pool, it is necessary to perform a fail-closure capability verification based on the target protocol. This ensures that SFTP-only targets will not attempt to execute any commands.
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

/// Clean up the closed and retired items, and return the snapshots of the remaining idle items that
/// still need to be closed. The unclosed items remain in `state.retired`, ensuring that parallel
/// `shutdown_until` never misses any connections that are being closed in the background.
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

/// Write the decommissioned items in the channel-based order to avoid duplicate registration of the same connection when multiple channels report errors simultaneously.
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

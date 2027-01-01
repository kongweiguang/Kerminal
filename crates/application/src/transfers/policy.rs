//! SFTP queue budget snapshot and shared admission gate; active tasks require permits, and updates only affect new task snapshots.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use kerminal_domain::identity::HostId;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult, preferences::SftpPerformanceSettings};

const MIN_GLOBAL_TRANSFERS: usize = 1;
const MAX_GLOBAL_TRANSFERS: usize = 16;
const MIN_HOST_TRANSFERS: usize = 1;
const MAX_HOST_TRANSFERS: usize = 8;
const MIN_PIPELINE_DEPTH: usize = 1;
const MAX_PIPELINE_DEPTH: usize = 256;
const MIN_PACKET_BYTES: u32 = 32 * 1024;
const MAX_PACKET_BYTES: u32 = 256 * 1024;
const MIN_IDLE_TIMEOUT_SECONDS: u16 = 30;
const MAX_IDLE_TIMEOUT_SECONDS: u16 = 3_600;

/// Immutable SFTP parameters copied during team membership acquisition; includes admission limits, and subsequent configuration updates do not affect existing tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SftpTransferPolicySnapshot {
    global_transfers: usize,
    host_transfers: usize,
    pipeline_depth: usize,
    packet_bytes: u32,
    idle_timeout_seconds: u16,
}

impl SftpTransferPolicySnapshot {
    /// Perform rigorous validation on persistent settings to prevent errors caused by silently accepting out-of-bounds configurations. This ensures that the actual choices made by users are not misinterpreted.
    pub fn from_settings(settings: SftpPerformanceSettings) -> AppResult<Self> {
        if !(MIN_GLOBAL_TRANSFERS..=MAX_GLOBAL_TRANSFERS).contains(&settings.global_transfers)
            || !(MIN_HOST_TRANSFERS..=MAX_HOST_TRANSFERS).contains(&settings.host_transfers)
            || settings.host_transfers > settings.global_transfers
            || !(MIN_PIPELINE_DEPTH..=MAX_PIPELINE_DEPTH).contains(&settings.pipeline_depth)
            || !(MIN_PACKET_BYTES..=MAX_PACKET_BYTES).contains(&settings.packet_bytes)
            || !(MIN_IDLE_TIMEOUT_SECONDS..=MAX_IDLE_TIMEOUT_SECONDS)
                .contains(&settings.idle_timeout_seconds)
        {
            return Err(AppError::invalid("SFTP 传输策略超出支持范围"));
        }

        Ok(Self {
            global_transfers: settings.global_transfers,
            host_transfers: settings.host_transfers,
            pipeline_depth: settings.pipeline_depth,
            packet_bytes: settings.packet_bytes,
            idle_timeout_seconds: settings.idle_timeout_seconds,
        })
    }

    /// Returns the global concurrency limit that was set when this task was enqueued.
    pub const fn global_transfers(self) -> usize {
        self.global_transfers
    }

    /// Returns the maximum concurrency per host that can be achieved when the task is enqueued. Transfers between hosts will utilize resources from both ends simultaneously.
    pub const fn host_transfers(self) -> usize {
        self.host_transfers
    }

    /// Returns the maximum number of requests allowed per SFTP write operation in the pipeline.
    pub const fn pipeline_depth(self) -> usize {
        self.pipeline_depth
    }

    /// Return the maximum number of protocol packets that can be sent/received. Actual read/write operations are still subject to limitations due to the remaining space in the file and the capabilities of the counterpart party.
    pub const fn packet_bytes(self) -> u32 {
        self.packet_bytes
    }

    /// Return the continuous confirmation-free threshold. Do not interpret this as the total duration of the entire task.
    pub const fn idle_timeout(self) -> Duration {
        Duration::from_secs(self.idle_timeout_seconds as u64)
    }

    /// Calculate the maximum ongoing window for single tasks. The input range must be such that multiplication operations will not result in overflows.
    pub const fn pipeline_window_bytes(self) -> u64 {
        self.pipeline_depth as u64 * self.packet_bytes as u64
    }
}

/// A shared variable policy entry for an application; snapshots can be frozen individually, but all SFTP tasks share the active count.
#[derive(Clone)]
pub struct SftpTransferPolicyStore {
    inner: Arc<PolicyStoreInner>,
}

struct PolicyStoreInner {
    state: Mutex<PolicyStoreState>,
    changed: Notify,
}

struct PolicyStoreState {
    snapshot: SftpTransferPolicySnapshot,
    active_transfers: usize,
    active_by_host: HashMap<HostId, usize>,
    closed: bool,
}

/// Efficiently manages the allocated RAII budget; the Drop operation only updates the internal counter within the process, without performing any asynchronous I/O operations.
pub struct SftpTransferPermit {
    inner: Arc<PolicyStoreInner>,
    hosts: Vec<HostId>,
}

impl SftpTransferPolicyStore {
    /// The initial settings are verified during the service creation process, thereby preventing any damaged or outdated configurations from being used in future versions.
    pub fn new(settings: SftpPerformanceSettings) -> AppResult<Self> {
        let snapshot = SftpTransferPolicySnapshot::from_settings(settings)?;
        Ok(Self {
            inner: Arc::new(PolicyStoreInner {
                state: Mutex::new(PolicyStoreState {
                    snapshot,
                    active_transfers: 0,
                    active_by_host: HashMap::new(),
                    closed: false,
                }),
                changed: Notify::new(),
            }),
        })
    }

    /// The atom reads the current parameters, allowing the caller to bind copies to new tasks that are added to the queue.
    pub fn snapshot(&self) -> SftpTransferPolicySnapshot {
        lock_state(&self.inner).snapshot
    }

    /// The default policy for replacing new tasks in one go; snapshots and permits of existing tasks are retained. Waiters need to recheck their respective thresholds when they are awakened.
    pub fn update(
        &self,
        settings: SftpPerformanceSettings,
    ) -> AppResult<SftpTransferPolicySnapshot> {
        let snapshot = SftpTransferPolicySnapshot::from_settings(settings)?;
        {
            let mut state = lock_state(&self.inner);
            if state.closed {
                return Err(AppError::cancelled("SFTP 传输策略服务已关闭"));
            }
            state.snapshot = snapshot;
        }
        self.inner.changed.notify_waiters();
        Ok(snapshot)
    }

    /// Use the current policy to wait for both global and host budgets to be available simultaneously, while retaining the store-level dynamic admission capability.
    pub async fn acquire(
        &self,
        hosts: impl IntoIterator<Item = HostId>,
        cancellation: &CancellationToken,
    ) -> AppResult<SftpTransferPermit> {
        self.acquire_with_host_limits(hosts.into_iter().map(|host| (host, None)), cancellation)
            .await
    }

    /// Use the current policy to atomically admit all hosts; the queue worker should use the snapshot version of its entry.
    pub async fn acquire_with_host_limits(
        &self,
        hosts: impl IntoIterator<Item = (HostId, Option<usize>)>,
        cancellation: &CancellationToken,
    ) -> AppResult<SftpTransferPermit> {
        self.acquire_with_host_limits_inner(hosts, None, cancellation)
            .await
    }

    /// The queuing tasks always use the enqueue snapshot to determine admission. The update only changes the limit for tasks that are enqueued later.
    ///
    /// @author kongweiguang
    pub(crate) async fn acquire_with_host_limits_at_snapshot(
        &self,
        hosts: impl IntoIterator<Item = (HostId, Option<usize>)>,
        snapshot: SftpTransferPolicySnapshot,
        cancellation: &CancellationToken,
    ) -> AppResult<SftpTransferPermit> {
        self.acquire_with_host_limits_inner(hosts, Some(snapshot), cancellation)
            .await
    }

    /// The synchronization mechanism always uses shared counts. Optional snapshots only change the threshold of this worker, preventing quota splitting based on the configured version.
    ///
    /// @author kongweiguang
    async fn acquire_with_host_limits_inner(
        &self,
        hosts: impl IntoIterator<Item = (HostId, Option<usize>)>,
        admission_snapshot: Option<SftpTransferPolicySnapshot>,
        cancellation: &CancellationToken,
    ) -> AppResult<SftpTransferPermit> {
        let mut limits = std::collections::BTreeMap::new();
        for (host, limit) in hosts {
            if limit.is_some_and(|value| !(1..=8).contains(&value)) {
                return Err(AppError::invalid("主机 SFTP 并发覆盖必须在 1 至 8 之间"));
            }
            limits
                .entry(host)
                .and_modify(|existing: &mut Option<usize>| {
                    *existing = match (*existing, limit) {
                        (Some(left), Some(right)) => Some(left.min(right)),
                        (Some(value), None) | (None, Some(value)) => Some(value),
                        (None, None) => None,
                    };
                })
                .or_insert(limit);
        }

        loop {
            let notified = self.inner.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut state = lock_state(&self.inner);
                if cancellation.is_cancelled() {
                    return Err(AppError::cancelled("等待 SFTP 传输预算时已取消"));
                }
                if state.closed {
                    return Err(AppError::cancelled("SFTP 传输策略服务已关闭"));
                }
                let snapshot = admission_snapshot.unwrap_or(state.snapshot);
                if state.active_transfers < snapshot.global_transfers
                    && limits.iter().all(|(host, limit)| {
                        state.active_by_host.get(host).copied().unwrap_or_default()
                            < limit
                                .unwrap_or(snapshot.host_transfers)
                                .min(snapshot.global_transfers)
                    })
                {
                    state.active_transfers += 1;
                    for host in limits.keys() {
                        *state.active_by_host.entry(host.clone()).or_default() += 1;
                    }
                    return Ok(SftpTransferPermit {
                        inner: self.inner.clone(),
                        hosts: limits.into_keys().collect(),
                    });
                }
            }

            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(AppError::cancelled("等待 SFTP 传输预算时已取消"));
                }
                _ = notified => {}
            }
        }
    }

    /// Stop any new transmissions and wake up all those waiting for their turn to be processed. Transmissions that have already begun will continue to be released by the respective owners of the resources.
    pub fn close(&self) {
        lock_state(&self.inner).closed = true;
        self.inner.changed.notify_waiters();
    }
}

impl SftpTransferPermit {
    /// Returns the set of deduplicated hosts that are occupied by this permit. This information is useful for diagnosis purposes, without exposing any secrets.
    pub fn hosts(&self) -> &[HostId] {
        &self.hosts
    }
}

impl Drop for SftpTransferPermit {
    /// Reclaim the global and host counts, and awaken the candidate tasks. The counts are reclaimed within the same lock to maintain quota consistency.
    fn drop(&mut self) {
        let mut state = lock_state(&self.inner);
        state.active_transfers = state.active_transfers.saturating_sub(1);
        for host in &self.hosts {
            let remove_host = if let Some(active) = state.active_by_host.get_mut(host) {
                *active = active.saturating_sub(1);
                *active == 0
            } else {
                false
            };
            if remove_host {
                state.active_by_host.remove(host);
            }
        }
        drop(state);
        self.inner.changed.notify_waiters();
    }
}

/// The synchronization critical section does not span across await operations; if Mutex poison occurs, the process will be closed, preventing damage to the counter and allowing new tasks to continue to be admitted.
fn lock_state(inner: &PolicyStoreInner) -> MutexGuard<'_, PolicyStoreState> {
    match inner.state.lock() {
        Ok(state) => state,
        Err(poisoned) => {
            let mut state = PoisonError::into_inner(poisoned);
            state.closed = true;
            inner.changed.notify_waiters();
            state
        }
    }
}

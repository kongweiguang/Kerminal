//! Resource sampling, memory caching, bounded monitoring, and SSH connection reuse pool.
//!
//! Centralized management of cross-frame CPU tick baselines, hardware negative probe TTL caches,
//! and monitoring slots with closed gates, to avoid redundant capacity elimination logic being
//! scattered throughout the sampler's main process.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use kerminal_application::connections::RemoteConnectionLease;
use kerminal_domain::{identity::HostId, operations::ServerInfoTarget};
use tokio::sync::Mutex as AsyncMutex;

use super::probes::{DeviceProbePlan, ParsedDeviceProbes};

/// Evict cache items that have exceeded the maximum capacity limit based on the oldest timestamp. This helps prevent historical data from occupying too much memory.
///
/// @author kongweiguang
fn evict_oldest<K, V>(
    entries: &mut HashMap<K, V>,
    max_entries: usize,
    timestamp: impl Fn(&V) -> Option<Instant>,
) where
    K: Clone + Eq + std::hash::Hash,
{
    while entries.len() > max_entries {
        let oldest = entries
            .iter()
            .min_by_key(|(_, entry)| timestamp(entry))
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            entries.remove(&oldest);
        } else {
            break;
        }
    }
}

/// Caches the last `/proc/stat` original tick count of a single host. Supports differential processing for non-first-frame scenarios, including zero sleep periods.
///
/// @author kongweiguang
#[derive(Clone)]
struct CpuStatBaseline {
    sampled_at: Instant,
    counters: Vec<Vec<u64>>,
}

/// Maintain a bounded `/proc/stat`-tick baseline table for each target. If the time limit is exceeded, the table will automatically become invalid.
///
/// @author kongweiguang
pub(super) struct CpuStatBaselineCache {
    entries: StdMutex<HashMap<ServerInfoTarget, CpuStatBaseline>>,
    ttl: Duration,
    max_entries: usize,
}

impl CpuStatBaselineCache {
    /// Create CPU-based cache instances with fixed capacity and expiration times, to prevent historical data from occupying excessive memory resources.
    ///
    /// @author kongweiguang
    pub(super) fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            ttl,
            max_entries,
        }
    }

    /// Read the last frame that is still within the valid period. If it has already expired, then clean up that frame accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn get_valid(&self, target: &ServerInfoTarget) -> Option<Vec<Vec<u64>>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        match entries.get(target) {
            Some(entry) if entry.sampled_at.elapsed() <= self.ttl => Some(entry.counters.clone()),
            Some(_) => {
                entries.remove(target);
                None
            }
            None => None,
        }
    }

    /// Write the latest frame to memory, and eliminate those oldest baselines that have exceeded the maximum capacity limit.
    ///
    /// @author kongweiguang
    pub(super) fn insert(&self, target: ServerInfoTarget, counters: Vec<Vec<u64>>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.insert(
            target,
            CpuStatBaseline {
                sampled_at: Instant::now(),
                counters,
            },
        );
        evict_oldest(&mut entries, self.max_entries, |entry| {
            Some(entry.sampled_at)
        });
    }

    /// When a tick backward event is detected (e.g., when the remote host restarts), any expired baselines will be immediately cleared.
    ///
    /// @author kongweiguang
    pub(super) fn remove(&self, target: &ServerInfoTarget) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(target);
    }
}

/// It was clearly observed that there are hardware command deficiencies on the target of this record sheet (NotFound / 127). The validity period of these deficiencies is…
///
/// @author kongweiguang
#[derive(Clone, Default)]
struct DeviceProbeCacheEntry {
    nvidia_not_found_until: Option<Instant>,
    lspci_not_found_until: Option<Instant>,
    npu_not_found_until: Option<Instant>,
    last_updated: Option<Instant>,
}

/// The cache does not contain negative probe results from GPU/NPU tool hosts, to avoid repeated failed detections every 15 seconds due to slow refresh.
///
/// @author kongweiguang
pub(super) struct DeviceProbeCache {
    entries: StdMutex<HashMap<ServerInfoTarget, DeviceProbeCacheEntry>>,
    negative_ttl: Duration,
    max_entries: usize,
}

impl DeviceProbeCache {
    /// Create a bounded negative probe cache, which is effective only for confirmed NotFound results. It does not affect permissions or timeout retries.
    ///
    /// @author kongweiguang
    pub(super) fn new(negative_ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            negative_ttl,
            max_entries,
        }
    }

    /// Calculate the hardware detection plan for the current target. Items that have not expired (i.e., those marked as “NotFound”) will be skipped directly.
    ///
    /// @author kongweiguang
    pub(super) fn plan_for(&self, target: &ServerInfoTarget) -> DeviceProbePlan {
        let now = Instant::now();
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = entries.get(target) else {
            return DeviceProbePlan::default();
        };
        DeviceProbePlan {
            probe_nvidia: !entry
                .nvidia_not_found_until
                .is_some_and(|until| until > now),
            probe_lspci: !entry.lspci_not_found_until.is_some_and(|until| until > now),
            probe_npu: !entry.npu_not_found_until.is_some_and(|until| until > now),
        }
    }

    /// Refresh or clear the negative cache based on the results of the hardware probe that has been executed in this process.
    ///
    /// @author kongweiguang
    pub(super) fn record(&self, target: &ServerInfoTarget, parsed: &ParsedDeviceProbes) {
        if parsed.nvidia_not_found.is_none()
            && parsed.lspci_not_found.is_none()
            && parsed.npu_not_found.is_none()
        {
            return;
        }
        let now = Instant::now();
        let until = now + self.negative_ttl;
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.entry(target.clone()).or_default();
        if let Some(not_found) = parsed.nvidia_not_found {
            entry.nvidia_not_found_until = not_found.then_some(until);
        }
        if let Some(not_found) = parsed.lspci_not_found {
            entry.lspci_not_found_until = not_found.then_some(until);
        }
        if let Some(not_found) = parsed.npu_not_found {
            entry.npu_not_found_until = not_found.then_some(until);
        }
        entry.last_updated = Some(now);
        evict_oldest(&mut entries, self.max_entries, |entry| entry.last_updated);
    }

    /// When explicitly refreshing a target, the hardware negative probe cache is cleared, ensuring that newly installed drivers or mounted devices take effect immediately.
    ///
    /// @author kongweiguang
    pub(super) fn remove(&self, target: &ServerInfoTarget) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(target);
    }
}

/// Each idle SSH monitoring lease stored in the pool, along with the last active time of that lease.
pub(super) struct CachedMonitorLease {
    pub(super) lease: RemoteConnectionLease,
    pub(super) last_used_at: Instant,
}

/// A single host occupies a reentrancy-friendly slot in the monitoring connection pool.
///
/// @author kongweiguang
pub(super) type MonitorLeaseSlot = Arc<AsyncMutex<Option<CachedMonitorLease>>>;

/// Exclusive lease slots organized by HostId allow multiple instances on the same host to share a single SSH handshake during initialization.
struct MonitorLeaseSlotEntry {
    slot: MonitorLeaseSlot,
    last_touched: Instant,
}

/// A dedicated bounded SSH connection keep-alive reuse pool for monitoring purposes, supporting idle timeout elimination, capacity LRU eviction, disabling the gate, and a unified deadline for graceful shutdown.
///
/// @author kongweiguang
pub(super) struct MonitorLeasePool {
    slots: StdMutex<HashMap<HostId, MonitorLeaseSlotEntry>>,
    shutting_down: AtomicBool,
    max_entries: usize,
    pub(super) idle_ttl: Duration,
}

impl MonitorLeasePool {
    /// Create a monitoring lease pool with a fixed upper limit and available TTLs.
    ///
    /// @author kongweiguang
    pub(super) fn new(max_entries: usize, idle_ttl: Duration) -> Self {
        Self {
            slots: StdMutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            max_entries,
            idle_ttl,
        }
    }

    /// After the gate is opened, it is no longer allowed to write back to the pool or create new slots. Ensure that ongoing sampling directly terminates the lease without causing any blocking during the exit process.
    ///
    /// @author kongweiguang
    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Acquire the desired host slot, and simultaneously release any expired or oversized idle leases. The released leases will be closed by the caller outside of the lock mechanism.
    ///
    /// If the pool is already in a closed state, or if all slots in the pool are occupied, return `None` so that the caller can use a temporary lease without exceeding the pool’s capacity.
    ///
    /// @author kongweiguang
    pub(super) fn slot_for(
        &self,
        host_id: &HostId,
    ) -> (Option<MonitorLeaseSlot>, Vec<RemoteConnectionLease>) {
        let now = Instant::now();
        let mut evicted = Vec::new();
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_shutting_down() || self.max_entries == 0 {
            return (None, evicted);
        }

        let expired_hosts: Vec<HostId> = slots
            .iter()
            .filter_map(|(candidate_id, entry)| {
                let Ok(mut guard) = entry.slot.try_lock() else {
                    return None;
                };
                if let Some(cached) = guard.as_ref() {
                    if cached.last_used_at.elapsed() > self.idle_ttl {
                        if let Some(stale) = guard.take() {
                            evicted.push(stale.lease);
                        }
                        return (Arc::strong_count(&entry.slot) == 1 && candidate_id != host_id)
                            .then(|| candidate_id.clone());
                    }
                    return None;
                }
                (Arc::strong_count(&entry.slot) == 1
                    && candidate_id != host_id
                    && now.saturating_duration_since(entry.last_touched) > self.idle_ttl)
                    .then(|| candidate_id.clone())
            })
            .collect();
        for expired in expired_hosts {
            slots.remove(&expired);
        }

        if let Some(entry) = slots.get_mut(host_id) {
            entry.last_touched = now;
            return (Some(Arc::clone(&entry.slot)), evicted);
        }

        while slots.len() >= self.max_entries {
            let victim = slots
                .iter()
                .filter(|(_, entry)| {
                    Arc::strong_count(&entry.slot) == 1 && entry.slot.try_lock().is_ok()
                })
                .min_by_key(|(_, entry)| entry.last_touched)
                .map(|(candidate_id, _)| candidate_id.clone());
            let Some(victim) = victim else {
                return (None, evicted);
            };
            if let Some(removed) = slots.remove(&victim)
                && let Ok(mut guard) = removed.slot.try_lock()
                && let Some(stale) = guard.take()
            {
                evicted.push(stale.lease);
            }
        }

        let slot = Arc::new(AsyncMutex::new(None));
        slots.insert(
            host_id.clone(),
            MonitorLeaseSlotEntry {
                slot: Arc::clone(&slot),
                last_touched: now,
            },
        );
        (Some(slot), evicted)
    }

    /// During the period when the lock is held, it is necessary to close the gate first before retrieving all cache slots. This prevents concurrent sampling from putting new leases back in place or creating new slots.
    ///
    /// @author kongweiguang
    pub(super) fn drain_slots(&self) -> Vec<MonitorLeaseSlot> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        self.shutting_down.store(true, Ordering::Release);
        slots.drain().map(|(_, entry)| entry.slot).collect()
    }

    /// In the Drop path, idle lease references are released synchronously, allowing the underlying RusshPeerLifetimeOwner to return the session to the cleanup queue.
    ///
    /// @author kongweiguang
    pub(super) fn clear_idle_sync(&self) {
        let drained = self.drain_slots();
        for slot in drained {
            if let Ok(mut guard) = slot.try_lock() {
                drop(guard.take());
            }
        }
    }
}

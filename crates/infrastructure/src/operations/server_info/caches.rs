//! 资源采样内存缓存与有界监控 SSH 连接复用池。
//!
//! 集中管理跨帧 CPU tick 基线、硬件负探针 TTL 缓存与带关闭门禁的监控连接槽位，
//! 避免重复的容量淘汰逻辑散落在采样器主流程中。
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

/// 按最旧时间戳淘汰超出容量上限的缓存项，避免历史目标无限驻留内存。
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

/// 缓存单主机上次 `/proc/stat` 原始 tick 计数，支持非首帧跨帧差分零 sleep。
///
/// @author kongweiguang
#[derive(Clone)]
struct CpuStatBaseline {
    sampled_at: Instant,
    counters: Vec<Vec<u64>>,
}

/// 按目标维护有界 `/proc/stat` tick 基线表，超过 TTL 自动失效。
///
/// @author kongweiguang
pub(super) struct CpuStatBaselineCache {
    entries: StdMutex<HashMap<ServerInfoTarget, CpuStatBaseline>>,
    ttl: Duration,
    max_entries: usize,
}

impl CpuStatBaselineCache {
    /// 创建带固定容量和有效期的 CPU 基线缓存，防止历史目标无限驻留内存。
    ///
    /// @author kongweiguang
    pub(super) fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            ttl,
            max_entries,
        }
    }

    /// 读取仍在有效期内的上一帧 CPU tick；若已过期则顺带清理。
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

    /// 写入最新帧 CPU tick 并淘汰超出容量上限的最旧基线。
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

    /// 检测到 tick 倒退（如远端主机重启）时立刻清除过期基线。
    ///
    /// @author kongweiguang
    pub(super) fn remove(&self, target: &ServerInfoTarget) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(target);
    }
}

/// 记录单目标上明确观测到的硬件命令缺失（NotFound / 127）有效期。
///
/// @author kongweiguang
#[derive(Clone, Default)]
struct DeviceProbeCacheEntry {
    nvidia_not_found_until: Option<Instant>,
    lspci_not_found_until: Option<Instant>,
    npu_not_found_until: Option<Instant>,
    last_updated: Option<Instant>,
}

/// 缓存无 GPU/NPU 工具主机的负探针结果，避免 Slow 刷新每 15s 重复失败探测。
///
/// @author kongweiguang
pub(super) struct DeviceProbeCache {
    entries: StdMutex<HashMap<ServerInfoTarget, DeviceProbeCacheEntry>>,
    negative_ttl: Duration,
    max_entries: usize,
}

impl DeviceProbeCache {
    /// 创建有界负探针缓存，仅对确定的 NotFound 结果生效，不影响权限或超时重试。
    ///
    /// @author kongweiguang
    pub(super) fn new(negative_ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            negative_ttl,
            max_entries,
        }
    }

    /// 计算当前目标的硬件探测计划，未过期的 NotFound 项直接跳过。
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

    /// 依据本次实际执行过的硬件探针结果刷新或清除负缓存。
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

    /// 显式刷新某目标时清除其硬件负探针缓存，使新安装驱动或挂载设备立即生效。
    ///
    /// @author kongweiguang
    pub(super) fn remove(&self, target: &ServerInfoTarget) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(target);
    }
}

/// 池中缓存的单条空闲 SSH 监控租约及其最后活跃时间。
pub(super) struct CachedMonitorLease {
    pub(super) lease: RemoteConnectionLease,
    pub(super) last_used_at: Instant,
}

/// 单个主机在监控连接池中的独占可重入槽位句柄。
///
/// @author kongweiguang
pub(super) type MonitorLeaseSlot = Arc<AsyncMutex<Option<CachedMonitorLease>>>;

/// 按 HostId 组织的独占租约槽位，使同主机首屏并发 Tier 共享单次 SSH 握手。
struct MonitorLeaseSlotEntry {
    slot: MonitorLeaseSlot,
    last_touched: Instant,
}

/// 监控专用有界 SSH 连接保活复用池，支持空闲超时淘汰、容量 LRU 驱逐、关闭门禁与统一 deadline 优雅关闭。
///
/// @author kongweiguang
pub(super) struct MonitorLeasePool {
    slots: StdMutex<HashMap<HostId, MonitorLeaseSlotEntry>>,
    shutting_down: AtomicBool,
    max_entries: usize,
    pub(super) idle_ttl: Duration,
}

impl MonitorLeasePool {
    /// 创建固定上限与空闲 TTL 的监控租约池。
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

    /// 退出门禁开启后禁止再向池中写回或创建新槽位，确保在途采样直接关闭 lease 而不阻塞退出。
    ///
    /// @author kongweiguang
    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// 获取目标主机槽位并顺带驱逐过期或超容量的空闲租约，驱逐出的 lease 由调用方在锁外关闭。
    ///
    /// 若已进入关闭态或池中所有槽位恰好都处于忙碌状态，返回 `None` 让调用方使用临时 lease 而不突破池上限。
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

    /// 在持锁期间先置关闭门禁再取出全部缓存槽位，防止并发采样把新租约放回或新建槽位。
    ///
    /// @author kongweiguang
    pub(super) fn drain_slots(&self) -> Vec<MonitorLeaseSlot> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        self.shutting_down.store(true, Ordering::Release);
        slots.drain().map(|(_, entry)| entry.slot).collect()
    }

    /// 在 Drop 路径中同步释放空闲租约引用，让底层 RusshPeerLifetimeOwner 将会话交回清理队列。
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

//! 远端建议结果的限时缓存与同键刷新门禁。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex as StdMutex, Weak},
    time::{Duration, Instant},
};

use tokio::sync::{Mutex, OwnedMutexGuard};

/// 单个缓存值的有效期和 LRU 访问时刻。
struct CacheEntry<V> {
    expires_at: Instant,
    last_access: Instant,
    value: Arc<V>,
}

/// 为缓存 miss 建立独立 gate，避免同一 host/path 的输入按键触发重复远端查询。
pub(super) struct BoundedAsyncCache<K, V> {
    capacity: usize,
    ttl: Duration,
    entries: Mutex<HashMap<K, CacheEntry<V>>>,
    failures: Mutex<HashMap<K, Instant>>,
    gates: StdMutex<HashMap<K, Weak<Mutex<()>>>>,
    overflow_gate: Arc<Mutex<()>>,
}

impl<K, V> BoundedAsyncCache<K, V>
where
    K: Clone + Eq + Hash,
{
    /// 按固定容量和 TTL 创建进程内缓存，禁止缓存对象无界增长或持久化远端快照。
    pub(super) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl,
            entries: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            gates: StdMutex::new(HashMap::new()),
            overflow_gate: Arc::new(Mutex::new(())),
        }
    }

    /// 返回尚未过期的缓存副本，并刷新 LRU 时刻，不持锁跨越网络或文件访问。
    pub(super) async fn get(&self, key: &K) -> Option<Arc<V>> {
        let now = Instant::now();
        let mut entries = self.entries.lock().await;
        entries.retain(|_, entry| entry.expires_at > now);
        entries.get_mut(key).map(|entry| {
            entry.last_access = now;
            Arc::clone(&entry.value)
        })
    }

    /// 清理空闲弱引用并限制 gate 表；超限的新键共用一个回退 gate 保持并发有界。
    pub(super) fn gate(&self, key: &K) -> Arc<Mutex<()>> {
        let mut gates = lock_recover(&self.gates);
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
            return gate;
        }
        if gates.len() >= self.capacity {
            return Arc::clone(&self.overflow_gate);
        }
        let gate = Arc::new(Mutex::new(()));
        gates.insert(key.clone(), Arc::downgrade(&gate));
        gate
    }

    /// 将成功发现的只读快照写入有界 LRU，替换相同键并及时释放最旧的内容。
    pub(super) async fn insert(&self, key: K, value: V) {
        let now = Instant::now();
        let mut entries = self.entries.lock().await;
        entries.retain(|_, entry| entry.expires_at > now);
        entries.insert(
            key.clone(),
            CacheEntry {
                expires_at: now + self.ttl,
                last_access: now,
                value: Arc::new(value),
            },
        );
        while entries.len() > self.capacity {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            } else {
                break;
            }
        }
        drop(entries);
        self.failures.lock().await.remove(&key);
    }

    /// 记录短暂失败退避，防止一个不可达主机在每次按键时都重新建连。
    pub(super) async fn mark_failure(&self, key: K, backoff: Duration) {
        let now = Instant::now();
        let mut failures = self.failures.lock().await;
        failures.retain(|_, expires_at| *expires_at > now);
        failures.insert(key, now + backoff);
        while failures.len() > self.capacity {
            let oldest = failures
                .iter()
                .min_by_key(|(_, expires_at)| **expires_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                failures.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// 判断指定键是否仍在失败退避期，过期记录会在读取时及时移除。
    pub(super) async fn is_backing_off(&self, key: &K) -> bool {
        let now = Instant::now();
        let mut failures = self.failures.lock().await;
        failures.retain(|_, expires_at| *expires_at > now);
        failures.contains_key(key)
    }
}

/// 单台主机的连续失败退避记录，避免故障或限流主机在每次按键时被反复建连撞击。
///
/// 冷却到期后仍短时保留 `consecutive_failures` 至 `retain_until`，避免下一次紧随而来的失败
/// 被误重置回第 1 次导致指数退避永远卡在 10s；成功后由 `clear` 立即归零。
///
/// @author kongweiguang
struct HostFailureEntry {
    consecutive_failures: u32,
    blocked_until: Instant,
    retain_until: Instant,
}

/// 按主机维度共享的指数失败退避表；任一通道建连/超时/认证失败都会统一冷却该主机的远端补全。
///
/// @author kongweiguang
pub(super) struct HostFailureBackoff {
    capacity: usize,
    initial_backoff: Duration,
    max_backoff: Duration,
    auth_backoff: Duration,
    entries: Mutex<HashMap<String, HostFailureEntry>>,
}

impl HostFailureBackoff {
    /// 以固定容量和退避上下界初始化主机级冷却表，不持久化远端状态。
    ///
    /// @author kongweiguang
    pub(super) fn new(
        capacity: usize,
        initial_backoff: Duration,
        max_backoff: Duration,
        auth_backoff: Duration,
    ) -> Self {
        Self {
            capacity: capacity.max(1),
            initial_backoff,
            max_backoff,
            auth_backoff,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// 检查目标主机当前是否处于冷却期；仅回收超过保留窗的陈旧记录，不提前抹掉连续失败计数。
    ///
    /// @author kongweiguang
    pub(super) async fn is_backing_off(&self, host_id: &str) -> bool {
        let now = Instant::now();
        let mut entries = self.entries.lock().await;
        entries.retain(|_, entry| entry.retain_until > now);
        entries
            .get(host_id)
            .is_some_and(|entry| entry.blocked_until > now)
    }

    /// 记录一次主机级失败并按连续失败次数指数拉长冷却期；认证失败直接拉满冷却上限。
    ///
    /// @author kongweiguang
    pub(super) async fn mark_failure(&self, host_id: &str, authentication_failed: bool) {
        let now = Instant::now();
        let mut entries = self.entries.lock().await;
        entries.retain(|_, entry| entry.retain_until > now);
        let next_failures = entries
            .get(host_id)
            .map_or(1, |entry| entry.consecutive_failures.saturating_add(1));
        let delay = if authentication_failed {
            self.auth_backoff
        } else {
            let shift = next_failures.saturating_sub(1).min(4);
            self.initial_backoff
                .saturating_mul(1_u32 << shift)
                .min(self.max_backoff)
        };
        let retention_grace = self.max_backoff.max(self.auth_backoff);
        entries.insert(
            host_id.to_owned(),
            HostFailureEntry {
                consecutive_failures: next_failures,
                blocked_until: now + delay,
                retain_until: now + delay + retention_grace,
            },
        );
        while entries.len() > self.capacity {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.blocked_until)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// 主机远端补全成功后立刻归零连续失败计数与冷却窗口。
    ///
    /// @author kongweiguang
    pub(super) async fn clear(&self, host_id: &str) {
        self.entries.lock().await.remove(host_id);
    }
}

#[cfg(test)]
mod host_failure_backoff_tests {
    use super::*;

    /// 冷却窗到期后立即再次失败必须沿用上一轮连续失败次数指数升级，不能在过期检查时被提前删除重置。
    ///
    /// @author kongweiguang
    #[tokio::test]
    async fn host_failure_backoff_escalates_across_expired_windows() {
        let backoff = HostFailureBackoff::new(
            8,
            Duration::from_millis(30),
            Duration::from_millis(200),
            Duration::from_millis(200),
        );
        backoff.mark_failure("host-a", false).await;
        assert!(backoff.is_backing_off("host-a").await);

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !backoff.is_backing_off("host-a").await,
            "首轮 30ms 冷却应已到期"
        );

        // 紧随到期后再次失败应升级到第 2 档 60ms，而不是重置回 30ms。
        backoff.mark_failure("host-a", false).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            backoff.is_backing_off("host-a").await,
            "第二次失败冷却必须指数升级至 60ms 档"
        );

        backoff.clear("host-a").await;
        assert!(!backoff.is_backing_off("host-a").await);
    }
}

/// 在 mutex 中毒时回收已有 gate；缓存元数据无领域状态，继续服务剩余请求更稳妥。
fn lock_recover<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 以取消优先的方式等待同键刷新 gate，避免等待者阻塞退出或切换 session。
pub(super) async fn lock_gate(
    gate: Arc<Mutex<()>>,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Option<OwnedMutexGuard<()>> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        guard = gate.lock_owned() => Some(guard),
    }
}

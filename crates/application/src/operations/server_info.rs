//! The snapshot of host resources is combined with the read-only cache based on target/sampling levels.
//!
//! High-cost sampling is performed through the collector port. Concurrent requests share the same target window, and the UI will not repeatedly launch the probe.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_domain::operations::{
    NetworkCounterSnapshot, NetworkRateSnapshot, ServerInfoSnapshot, ServerInfoTarget,
    server_info::derive_network_rate,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};

const MAX_CACHE_ENTRIES: usize = 24;
const MAX_NETWORK_RATE_BASELINES: usize = 24;
const MAX_NETWORK_RATE_SAMPLE_GAP: Duration = Duration::from_secs(120);

/// Query the sampling level; rapid refresh does not trigger slow probes for disks, processes, or GPUs/NPUs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ServerInfoTier {
    Fast,
    Slow,
    Static,
    Full,
}

/// Explicit target and required sampling range; if no target is specified, the current UI tab will be used implicitly.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ServerInfoQuery {
    pub target: ServerInfoTarget,
    pub tier: ServerInfoTier,
}

/// The infrastructure collector is responsible for parsing platform commands and protocols. The returned data still uses the domain snapshot contract.
#[async_trait]
pub trait ServerInfoCollector: Send + Sync + 'static {
    /// Collect the required levels; it is necessary to respond to cancellations and leave unavailable sensors empty instead of filling them with zeros.
    async fn collect(
        &self,
        target: ServerInfoTarget,
        tier: ServerInfoTier,
        cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot>;

    /// Reclaim the cache connections or backend resources held by the collector when the application exits, in accordance with the specified deadline.
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }

    /// When explicitly refreshing/failing a target, the collector will clean up the internal hardware probe cache to ensure that newly installed drivers or devices can be detected immediately.
    ///
    /// @author kongweiguang
    async fn invalidate_target(&self, _target: &ServerInfoTarget) {}
}

/// Cache values are managed separately based on TTL and sampling level. If one level of resources becomes invalid, it will not overwrite the values at other levels.
#[derive(Clone)]
struct CachedSnapshot {
    snapshot: ServerInfoSnapshot,
    expires_at: Instant,
}

/// It is necessary to distinguish between container-level statistics and interface-level `/proc/net/dev` statistics, afin to prevent the interference between fast and full modes of containers, which could disrupt the rate baseline.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum NetworkBaselineSource {
    AggregateContainerStats,
    InterfaceCounters,
}

/// Determine the source of network resources based on the target and count metrics. Maintain separate sharing mechanisms for SSH/local machines, while isolating the two sources related to containers.
///
/// @author kongweiguang
fn network_baseline_source(
    target: &ServerInfoTarget,
    counters: &[NetworkCounterSnapshot],
) -> NetworkBaselineSource {
    if matches!(target, ServerInfoTarget::Container { .. })
        && counters.len() == 1
        && counters[0].name == "container"
    {
        NetworkBaselineSource::AggregateContainerStats
    } else {
        NetworkBaselineSource::InterfaceCounters
    }
}

/// Save the last cumulative count of requests from the same source and target networks. Requests are sorted by timestamp to prevent slowdowns, ensuring that new baselines are not overwritten.
#[derive(Clone)]
struct NetworkCounterBaseline {
    sampled_at: Instant,
    fast_at_unix_ms: u64,
    counters: Vec<NetworkCounterSnapshot>,
}

/// Use case for read-only server information; both cache entries and single-flight locks have fixed limits.
#[derive(Clone)]
pub struct ServerInfoService {
    collector: Arc<dyn ServerInfoCollector>,
    cache: Arc<Mutex<HashMap<ServerInfoQuery, CachedSnapshot>>>,
    in_flight: Arc<Mutex<HashMap<ServerInfoQuery, Arc<Mutex<()>>>>>,
    network_baselines:
        Arc<Mutex<HashMap<(ServerInfoTarget, NetworkBaselineSource), NetworkCounterBaseline>>>,
}

impl ServerInfoService {
    /// Each instance only depends on one collection port, preventing the need for duplicate pollers in the UI and MCP systems.
    pub fn new(collector: Arc<dyn ServerInfoCollector>) -> Self {
        Self {
            collector,
            cache: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            network_baselines: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// If the cache is hit, the result is returned directly; if it is miss, the shared rate per key is calculated using the number of previous frames shared as a reference.
    ///
    /// @author kongweiguang
    pub async fn snapshot(
        &self,
        query: ServerInfoQuery,
        cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        validate_query(&query)?;
        if let Some(snapshot) = self.cached(&query).await {
            return Ok(snapshot);
        }
        let gate = self.gate_for(&query).await;
        let guard = gate.lock().await;
        if let Some(snapshot) = self.cached(&query).await {
            drop(guard);
            self.release_gate(&query, &gate).await;
            return Ok(snapshot);
        }
        let result = self
            .collector
            .collect(query.target.clone(), query.tier, cancel)
            .await;
        let mut snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                drop(guard);
                self.release_gate(&query, &gate).await;
                return Err(error);
            }
        };
        if snapshot.target != query.target {
            drop(guard);
            self.release_gate(&query, &gate).await;
            return Err(AppError::infrastructure("资源采样目标与请求不一致"));
        }
        self.derive_network_rates(&query.target, &mut snapshot, Instant::now())
            .await;
        self.insert_cache(query.clone(), snapshot.clone()).await;
        drop(guard);
        self.release_gate(&query, &gate).await;
        Ok(snapshot)
    }

    /// Remove the target cache to trigger a new sampling. Also, clean up the hardware negative probe cache. At the same time, retain the previous successful count for comparison with the new frame.
    pub async fn invalidate(&self, target: &ServerInfoTarget) {
        self.cache
            .lock()
            .await
            .retain(|query, _| &query.target != target);
        self.collector.invalidate_target(target).await;
    }

    /// Reclaim the cache SSH monitoring leases held by the underlying collectors within the deadline for application exit.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.collector.shutdown_until(deadline).await
    }

    /// The rate history is shared based on target and counting sources. This ensures that SSH/local
    /// Fast and Full sampling continue to follow the same baseline, while container stats and
    /// `/proc/net/dev` do not interfere with each other. Additionally, `fast_at_unix_ms`
    /// monotonicity is verified to prevent slow-backward trends from overwriting the newer Fast
    /// baseline.
    ///
    /// @author kongweiguang
    async fn derive_network_rates(
        &self,
        target: &ServerInfoTarget,
        snapshot: &mut ServerInfoSnapshot,
        sampled_at: Instant,
    ) {
        let Some(fast_at_unix_ms) = snapshot.sample_times.fast_at_unix_ms else {
            snapshot.network_rates.clear();
            return;
        };
        if snapshot.network_counters.is_empty() {
            snapshot.network_rates.clear();
            return;
        }
        let baseline_key = (
            target.clone(),
            network_baseline_source(target, &snapshot.network_counters),
        );
        let mut baselines = self.network_baselines.lock().await;
        let previous = baselines.get(&baseline_key);
        let is_older_than_previous =
            previous.is_some_and(|baseline| fast_at_unix_ms < baseline.fast_at_unix_ms);
        let has_usable_previous = !is_older_than_previous
            && previous.is_some_and(|baseline| {
                let elapsed = sampled_at.saturating_duration_since(baseline.sampled_at);
                !elapsed.is_zero() && elapsed <= MAX_NETWORK_RATE_SAMPLE_GAP
            });
        let collector_supplied_rates = snapshot.network_rates.len()
            == snapshot.network_counters.len()
            && snapshot.network_rates.iter().any(|rate| {
                rate.rx_bytes_per_second.is_some()
                    || rate.tx_bytes_per_second.is_some()
                    || rate.counter_reset
            });
        if has_usable_previous || (!is_older_than_previous && !collector_supplied_rates) {
            snapshot.network_rates =
                calculate_network_rates(previous, &snapshot.network_counters, sampled_at);
        } else if is_older_than_previous && !collector_supplied_rates {
            snapshot.network_rates =
                calculate_network_rates(None, &snapshot.network_counters, sampled_at);
        }
        if !is_older_than_previous {
            baselines.insert(
                baseline_key,
                NetworkCounterBaseline {
                    sampled_at,
                    fast_at_unix_ms,
                    counters: snapshot.network_counters.clone(),
                },
            );
        }
        while baselines.len() > MAX_NETWORK_RATE_BASELINES {
            let oldest = baselines
                .iter()
                .min_by_key(|(_, baseline)| baseline.sampled_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                baselines.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Read the non-expired snapshot and clear the expiration entries for that key.
    async fn cached(&self, query: &ServerInfoQuery) -> Option<ServerInfoSnapshot> {
        let mut cache = self.cache.lock().await;
        match cache.get(query) {
            Some(entry) if entry.expires_at > Instant::now() => Some(entry.snapshot.clone()),
            Some(_) => {
                cache.remove(query);
                None
            }
            None => None,
        }
    }

    /// Make sure that only one collector calls the same sampling key.
    async fn gate_for(&self, query: &ServerInfoQuery) -> Arc<Mutex<()>> {
        let mut gates = self.in_flight.lock().await;
        gates
            .entry(query.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// The cache should not exceed a fixed number of levels. Snapshots that have expired first will be evicted first.
    async fn insert_cache(&self, query: ServerInfoQuery, snapshot: ServerInfoSnapshot) {
        let mut cache = self.cache.lock().await;
        let expires_at = Instant::now() + cache_ttl(query.tier);
        cache.insert(
            query,
            CachedSnapshot {
                snapshot,
                expires_at,
            },
        );
        while cache.len() > MAX_CACHE_ENTRIES {
            let oldest = cache
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                cache.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// When there are no waiters present, the “gate” mechanism should be removed. This helps prevent the synchronization table from growing indefinitely due to historical host IDs.
    async fn release_gate(&self, query: &ServerInfoQuery, gate: &Arc<Mutex<()>>) {
        let mut gates = self.in_flight.lock().await;
        let can_remove = gates
            .get(query)
            .is_some_and(|current| Arc::ptr_eq(current, gate) && Arc::strong_count(gate) == 2);
        if can_remove {
            gates.remove(query);
        }
    }
}

/// The interval between two monotonic samples must be finite and should not exceed the size of the window. When adding a new network card, only its speed is unknown at that time.
fn calculate_network_rates(
    previous: Option<&NetworkCounterBaseline>,
    current: &[NetworkCounterSnapshot],
    sampled_at: Instant,
) -> Vec<NetworkRateSnapshot> {
    let previous = previous.filter(|baseline| {
        let elapsed = sampled_at.saturating_duration_since(baseline.sampled_at);
        !elapsed.is_zero() && elapsed <= MAX_NETWORK_RATE_SAMPLE_GAP
    });
    current
        .iter()
        .map(|counter| {
            previous
                .and_then(|baseline| {
                    baseline
                        .counters
                        .iter()
                        .find(|candidate| candidate.name == counter.name)
                        .map(|previous_counter| {
                            let elapsed = sampled_at
                                .saturating_duration_since(baseline.sampled_at)
                                .as_secs_f64();
                            derive_network_rate(previous_counter, counter, elapsed)
                        })
                })
                .unwrap_or_else(|| unknown_network_rate(counter))
        })
        .collect()
}

/// The new interface has no previous values to compare with. “None” indicates that no valid rate window has been established yet.
fn unknown_network_rate(counter: &NetworkCounterSnapshot) -> NetworkRateSnapshot {
    NetworkRateSnapshot {
        name: counter.name.clone(),
        rx_bytes_per_second: None,
        tx_bytes_per_second: None,
        counter_reset: false,
    }
}

/// Concentrate target verification at the use case level to prevent invalid container IDs from entering the platform collector.
fn validate_query(query: &ServerInfoQuery) -> AppResult<()> {
    if let ServerInfoTarget::Container { container_id, .. } = &query.target {
        let valid = !container_id.is_empty()
            && container_id.len() <= 128
            && container_id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
            });
        if !valid {
            return Err(AppError::invalid("资源采样容器标识无效"));
        }
    }
    Ok(())
}

/// For fast sampling and sharing of short windows, slow/stationary data uses the traditional refresh cycle of the old product.
fn cache_ttl(tier: ServerInfoTier) -> Duration {
    match tier {
        ServerInfoTier::Fast => Duration::from_millis(750),
        ServerInfoTier::Slow | ServerInfoTier::Full => Duration::from_secs(15),
        ServerInfoTier::Static => Duration::from_secs(300),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/server_info.rs"]
mod tests;

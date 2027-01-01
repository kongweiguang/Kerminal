//! Host network rates share a per-target baseline across Fast/Full; unknown windows never fabricate zero rates.
//!
//! @author kongweiguang

use super::*;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use kerminal_domain::operations::{
    CpuSnapshot, MemorySnapshot, NetworkCounterSnapshot, ServerInfoProbeStatus,
    ServerInfoSampleTimes,
};

/// First reads, new NICs, and out-of-range sampling intervals all have no comparable rate window.
#[test]
fn network_rate_is_unknown_without_a_valid_previous_counter() {
    let now = Instant::now();
    let baseline = NetworkCounterBaseline {
        sampled_at: now,
        fast_at_unix_ms: 1_000,
        counters: vec![counter("eth0", 100, 200)],
    };

    assert!(
        calculate_network_rates(None, &[counter("eth0", 110, 220)], now)
            .iter()
            .all(|rate| rate.rx_bytes_per_second.is_none())
    );
    assert!(
        calculate_network_rates(
            Some(&baseline),
            &[counter("wlan0", 110, 220)],
            now + Duration::from_secs(1),
        )[0]
        .rx_bytes_per_second
        .is_none()
    );
    assert!(
        calculate_network_rates(
            Some(&baseline),
            &[counter("eth0", 110, 220)],
            now + MAX_NETWORK_RATE_SAMPLE_GAP + Duration::from_millis(1),
        )[0]
        .rx_bytes_per_second
        .is_none()
    );
}

/// Monotonic counters are computed against real monotonic time; counter regressions only mark reset without returning negative rates.
#[test]
fn network_rate_uses_elapsed_time_and_marks_counter_reset() {
    let now = Instant::now();
    let baseline = NetworkCounterBaseline {
        sampled_at: now,
        fast_at_unix_ms: 1_000,
        counters: vec![counter("eth0", 100, 200)],
    };
    let rates = calculate_network_rates(
        Some(&baseline),
        &[counter("eth0", 130, 260)],
        now + Duration::from_secs(10),
    );
    assert_eq!(rates[0].rx_bytes_per_second, Some(3.0));
    assert_eq!(rates[0].tx_bytes_per_second, Some(6.0));
    assert!(!rates[0].counter_reset);

    let reset = calculate_network_rates(
        Some(&baseline),
        &[counter("eth0", 90, 210)],
        now + Duration::from_secs(10),
    );
    assert!(reset[0].counter_reset);
    assert!(reset[0].rx_bytes_per_second.is_none());
    assert!(reset[0].tx_bytes_per_second.is_none());
}

/// Under the same target, Fast auto-polling and Full manual refresh share one continuous baseline so manual refresh never falls back to mid-sampling;
/// Slow/Static or empty counter samples do not pollute the established baseline, and different targets stay strictly isolated.
///
/// @author kongweiguang
#[tokio::test]
async fn server_info_baselines_are_shared_across_tiers_per_target() {
    let collector = Arc::new(CounterCollector::new([
        TestSample::fast(vec![counter("eth0", 100, 100)]),
        TestSample::fast(vec![counter("eth0", 500, 700)]),
        TestSample::slow_without_fast(Vec::new()),
        TestSample::fast(Vec::new()),
        TestSample::fast(vec![counter("eth0", 900, 1_300)]),
        TestSample::fast(vec![counter("eth0", 1_000, 2_000)]),
    ]));
    let service = ServerInfoService::new(collector);
    let local = ServerInfoTarget::Local;
    let remote = ServerInfoTarget::Ssh {
        host_id: kerminal_domain::identity::HostId::new(),
    };
    let fast_local = ServerInfoQuery {
        target: local.clone(),
        tier: ServerInfoTier::Fast,
    };
    let full_local = ServerInfoQuery {
        target: local.clone(),
        tier: ServerInfoTier::Full,
    };
    let slow_local = ServerInfoQuery {
        target: local.clone(),
        tier: ServerInfoTier::Slow,
    };

    let first_fast = service
        .snapshot(fast_local.clone(), CancellationToken::new())
        .await
        .expect("first fast sample should be available");
    assert!(first_fast.network_rates[0].rx_bytes_per_second.is_none());

    service.invalidate(&local).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let manual_full = service
        .snapshot(full_local, CancellationToken::new())
        .await
        .expect("manual full refresh should reuse fast baseline");
    assert!(manual_full.network_rates[0].rx_bytes_per_second.is_some());
    assert!(manual_full.network_rates[0].tx_bytes_per_second.is_some());
    assert!(!manual_full.network_rates[0].counter_reset);

    // Neither Slow nor empty-NIC samples may overwrite an existing baseline.
    let slow = service
        .snapshot(slow_local, CancellationToken::new())
        .await
        .expect("slow sample should succeed");
    assert!(slow.network_rates.is_empty());

    service.invalidate(&local).await;
    let empty_fast = service
        .snapshot(fast_local.clone(), CancellationToken::new())
        .await
        .expect("empty counter sample should succeed");
    assert!(empty_fast.network_rates.is_empty());

    service.invalidate(&local).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let next_fast = service
        .snapshot(fast_local, CancellationToken::new())
        .await
        .expect("subsequent fast sample should continue from full baseline");
    assert!(next_fast.network_rates[0].rx_bytes_per_second.is_some());

    // First frames of different targets stay independent and never misuse the Local baseline.
    let first_remote = service
        .snapshot(
            ServerInfoQuery {
                target: remote,
                tier: ServerInfoTier::Fast,
            },
            CancellationToken::new(),
        )
        .await
        .expect("remote first sample should succeed");
    assert!(first_remote.network_rates[0].rx_bytes_per_second.is_none());
}

/// When the collector provides a valid in-frame rate on the first frame it is kept; later frames are still computed by the cross-frame monotonic window.
///
/// @author kongweiguang
#[tokio::test]
async fn server_info_preserves_first_frame_collector_rates_until_cross_frame_baseline_exists() {
    let collector = Arc::new(CounterCollector::new([
        TestSample::fast_with_rates(
            vec![counter("eth0", 200, 400)],
            vec![NetworkRateSnapshot {
                name: "eth0".to_owned(),
                rx_bytes_per_second: Some(512.0),
                tx_bytes_per_second: Some(1024.0),
                counter_reset: false,
            }],
        ),
        TestSample::fast(vec![counter("eth0", 1_200, 2_400)]),
    ]));
    let service = ServerInfoService::new(collector);
    let query = ServerInfoQuery {
        target: ServerInfoTarget::Local,
        tier: ServerInfoTier::Fast,
    };

    let first = service
        .snapshot(query.clone(), CancellationToken::new())
        .await
        .expect("first sample should preserve collector rate");
    assert_eq!(first.network_rates[0].rx_bytes_per_second, Some(512.0));
    assert_eq!(first.network_rates[0].tx_bytes_per_second, Some(1024.0));

    service.invalidate(&query.target).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let second = service
        .snapshot(query, CancellationToken::new())
        .await
        .expect("second sample should derive rate from shared baseline");
    assert!(second.network_rates[0].rx_bytes_per_second.is_some());
    assert!(second.network_rates[0].tx_bytes_per_second.is_some());
}

/// Test sample payload that can simulate Fast, Slow, and snapshot shapes with first-frame rates.
struct TestSample {
    has_fast_timestamp: bool,
    counters: Vec<NetworkCounterSnapshot>,
    rates: Vec<NetworkRateSnapshot>,
}

impl TestSample {
    fn fast(counters: Vec<NetworkCounterSnapshot>) -> Self {
        Self {
            has_fast_timestamp: true,
            counters,
            rates: Vec::new(),
        }
    }

    fn fast_with_rates(
        counters: Vec<NetworkCounterSnapshot>,
        rates: Vec<NetworkRateSnapshot>,
    ) -> Self {
        Self {
            has_fast_timestamp: true,
            counters,
            rates,
        }
    }

    fn slow_without_fast(counters: Vec<NetworkCounterSnapshot>) -> Self {
        Self {
            has_fast_timestamp: false,
            counters,
            rates: Vec::new(),
        }
    }
}

/// Keep only the NIC counters the current parser needs, avoiding repeated domain-data construction per test.
fn counter(name: &str, rx_bytes: u64, tx_bytes: u64) -> NetworkCounterSnapshot {
    NetworkCounterSnapshot {
        name: name.to_owned(),
        rx_bytes,
        tx_bytes,
    }
}

/// Let service tests supply explicit counter samples one at a time without touching host resources.
struct CounterCollector {
    samples: Mutex<VecDeque<TestSample>>,
}

impl CounterCollector {
    /// The test double accepts only a fixed sample sequence; exhaustion fails visibly instead of generating default counts.
    fn new(samples: impl IntoIterator<Item = TestSample>) -> Self {
        Self {
            samples: Mutex::new(samples.into_iter().collect()),
        }
    }
}

#[async_trait]
impl ServerInfoCollector for CounterCollector {
    /// Replay a single network counter snapshot, isolating the test from wall-clock sampling and system interfaces.
    ///
    /// @author kongweiguang
    async fn collect(
        &self,
        target: ServerInfoTarget,
        _tier: ServerInfoTier,
        _cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        let sample = self
            .samples
            .lock()
            .expect("sample mutex poisoned")
            .pop_front()
            .ok_or_else(|| AppError::infrastructure("no test network sample remains"))?;
        Ok(ServerInfoSnapshot {
            target,
            captured_at_unix_ms: 1,
            sample_times: ServerInfoSampleTimes {
                fast_at_unix_ms: sample.has_fast_timestamp.then_some(1),
                ..ServerInfoSampleTimes::default()
            },
            uptime_seconds: None,
            hostname: None,
            operating_system: None,
            architecture: None,
            kernel: None,
            cpu: CpuSnapshot::default(),
            memory: MemorySnapshot::default(),
            disks: Vec::new(),
            network_counters: sample.counters,
            network_rates: sample.rates,
            process_count: None,
            running_process_count: None,
            processes: Vec::new(),
            disk_probe_status: ServerInfoProbeStatus::NotSampled,
            network_probe_status: ServerInfoProbeStatus::Available,
            process_probe_status: ServerInfoProbeStatus::NotSampled,
            gpu_probe_status: ServerInfoProbeStatus::NotSampled,
            gpus: Vec::new(),
            npu_probe_status: ServerInfoProbeStatus::NotSampled,
            npus: Vec::new(),
        })
    }
}

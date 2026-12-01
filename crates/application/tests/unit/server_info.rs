//! 主机网络速率按目标跨 Fast/Full 共享基线，未知窗口不伪造零速率。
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

/// 首次读取、新网卡和采样间隔超限都没有可比较的速率窗口。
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

/// 单调计数按真实单调时间计算，计数回退时只标记 reset 而不返回负速率。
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

/// 同一目标下 Fast 自动轮询与 Full 手动刷新共享连续基线，避免手动刷新退回采样中；
/// Slow/Static 或空计数样本不污染已建立基线，且不同目标之间保持严格隔离。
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

    // Slow 与空网卡样本均不应覆盖既有基线。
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

    // 不同目标的首帧仍独立，不会误用 Local 的基线。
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

/// collector 在首帧提供了有效帧内速率时保留该速率，后续帧仍由跨帧单调窗口统一计算。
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

/// 测试样本载荷，可模拟 Fast、Slow 以及带首帧速率的不同快照形态。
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

/// 只保留当前解析器需要的网卡计数，避免每个测试重复构造领域数据。
fn counter(name: &str, rx_bytes: u64, tx_bytes: u64) -> NetworkCounterSnapshot {
    NetworkCounterSnapshot {
        name: name.to_owned(),
        rx_bytes,
        tx_bytes,
    }
}

/// 让 service 测试可以逐次提供明确计数样本，而不访问宿主机资源。
struct CounterCollector {
    samples: Mutex<VecDeque<TestSample>>,
}

impl CounterCollector {
    /// 测试替身只接受固定样本序列，耗尽时失败可见，不生成默认计数。
    fn new(samples: impl IntoIterator<Item = TestSample>) -> Self {
        Self {
            samples: Mutex::new(samples.into_iter().collect()),
        }
    }
}

#[async_trait]
impl ServerInfoCollector for CounterCollector {
    /// 仅回放一个网络计数快照，隔离对墙钟采样和系统接口的依赖。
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

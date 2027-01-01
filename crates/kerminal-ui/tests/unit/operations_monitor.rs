//! Testing the combination of operation and maintenance server sampling cycles with hierarchical snapshots and contracts.
//!
//! @author kongweiguang

use kerminal_domain::operations::{
    CpuSnapshot, DiskSnapshot, MemorySnapshot, ServerInfoProbeStatus, ServerInfoSampleTimes,
    ServerInfoSnapshot, ServerInfoTarget,
};

use super::super::ServerInfoRefreshInterval;
use super::{
    merge_server_info_snapshot, next_server_monitor_failure_count, plan_server_monitor_tiers,
    sampled_tier_expired, server_monitor_backoff_delay, server_monitor_paused_after_failures,
    server_sample_is_immediate,
};
use kerminal_application::operations::ServerInfoTier;
use tokio_util::sync::CancellationToken;

/// When hidden, sampling is no longer triggered. Users can retain their cycles for later restoration when the object is redisplayed. In manual mode, there are no such cycles at all.
///
/// @author kongweiguang
#[test]
fn hidden_panel_pauses_sampling_and_manual_disables_timer() {
    assert_eq!(
        ServerInfoRefreshInterval::OneSecond.period(true),
        Some(std::time::Duration::from_secs(1))
    );
    assert_eq!(ServerInfoRefreshInterval::OneSecond.period(false), None);
    assert_eq!(ServerInfoRefreshInterval::FiveMinutes.period(false), None);
    assert_eq!(
        ServerInfoRefreshInterval::FiveMinutes.period(true),
        Some(std::time::Duration::from_secs(300))
    );
    assert_eq!(ServerInfoRefreshInterval::Manual.period(true), None);
    assert_eq!(ServerInfoRefreshInterval::Manual.period(false), None);
}

/// The fixed refresh interval uses a compact and consistent unit system, both in Chinese and English, to avoid issues where values and menu text change depending on the locale setting.
///
/// @author kongweiguang
#[test]
fn refresh_interval_labels_use_compact_units() {
    let cases = [
        (ServerInfoRefreshInterval::Manual, ("手动", "Manual")),
        (ServerInfoRefreshInterval::OneSecond, ("1s", "1s")),
        (ServerInfoRefreshInterval::ThreeSeconds, ("3s", "3s")),
        (ServerInfoRefreshInterval::FiveSeconds, ("5s", "5s")),
        (ServerInfoRefreshInterval::TenSeconds, ("10s", "10s")),
        (ServerInfoRefreshInterval::ThirtySeconds, ("30s", "30s")),
        (ServerInfoRefreshInterval::SixtySeconds, ("60s", "60s")),
        (ServerInfoRefreshInterval::FiveMinutes, ("5min", "5min")),
    ];

    for (interval, expected) in cases {
        assert_eq!(interval.label(), expected);
    }
}

/// The expiration judgment remains recoverable for samples that are missing, belong to the future, or have exceeded their TTL duration.
#[test]
fn tier_expiry_handles_missing_future_and_elapsed_samples() {
    let ttl = std::time::Duration::from_secs(15);
    assert!(sampled_tier_expired(None, 20_000, ttl));
    assert!(sampled_tier_expired(Some(20_001), 20_000, ttl));
    assert!(!sampled_tier_expired(Some(10_000), 24_999, ttl));
    assert!(sampled_tier_expired(Some(10_000), 25_000, ttl));
}

/// The activated edge version requires sampling to continue immediately after the previous sampling process is completed, even when the driver is busy with old samples.
#[test]
fn reactivation_revision_forces_immediate_sample_after_missed_hide_edge() {
    let configuration = super::super::ServerMonitorConfiguration {
        revision: 8,
        server_generation: 3,
        immediate_revision: 5,
        manual_refresh_revision: 0,
        consecutive_failures: 0,
        panel_active: true,
        server_section_visible: true,
        interval: ServerInfoRefreshInterval::ThreeSeconds,
        wake: CancellationToken::new(),
    };

    assert!(server_sample_is_immediate(
        &configuration,
        Some(3),
        Some(4),
        true,
        true,
        Some(std::time::Instant::now()),
    ));
}

/// The configuration refresh cycle does not enforce the use of additional probes. Instead, the next sampling cycle will use a new interval.
#[test]
fn interval_revision_does_not_force_an_extra_sample() {
    let configuration = super::super::ServerMonitorConfiguration {
        revision: 9,
        server_generation: 3,
        immediate_revision: 5,
        manual_refresh_revision: 0,
        consecutive_failures: 0,
        panel_active: true,
        server_section_visible: true,
        interval: ServerInfoRefreshInterval::FiveSeconds,
        wake: CancellationToken::new(),
    };

    assert!(!server_sample_is_immediate(
        &configuration,
        Some(3),
        Some(5),
        true,
        true,
        Some(std::time::Instant::now()),
    ));
}

/// The first visible sample is still executed immediately in the Manual mode, to avoid misunderstanding “no periodicity” as meaning “never sampling”.
#[test]
fn missing_sample_requests_one_immediate_sample_in_manual_mode() {
    let configuration = super::super::ServerMonitorConfiguration {
        revision: 9,
        server_generation: 3,
        immediate_revision: 5,
        manual_refresh_revision: 0,
        consecutive_failures: 0,
        panel_active: true,
        server_section_visible: true,
        interval: ServerInfoRefreshInterval::Manual,
        wake: CancellationToken::new(),
    };

    assert!(server_sample_is_immediate(
        &configuration,
        Some(3),
        Some(5),
        true,
        true,
        None,
    ));
    assert_eq!(configuration.interval.period(true), None);
}

/// After sampling, the Manual mode does not involve any periodic updates, and the edge conditions remain unchanged. Therefore, the driver must enter a waiting state instead of re-sampling immediately.
#[test]
fn sampled_manual_configuration_does_not_request_another_sample() {
    let configuration = super::super::ServerMonitorConfiguration {
        revision: 9,
        server_generation: 3,
        immediate_revision: 5,
        manual_refresh_revision: 0,
        consecutive_failures: 0,
        panel_active: true,
        server_section_visible: true,
        interval: ServerInfoRefreshInterval::Manual,
        wake: CancellationToken::new(),
    };
    let last_sampled = Some(std::time::Instant::now());
    let immediate =
        server_sample_is_immediate(&configuration, Some(3), Some(5), true, true, last_sampled);
    let interval = configuration.interval.period(configuration.panel_active);
    let due = immediate
        || interval.is_some_and(|interval| {
            last_sampled.map_or(configuration.panel_active, |sampled| {
                sampled.elapsed() >= interval
            })
        });

    assert!(!immediate);
    assert_eq!(interval, None);
    assert!(!due);
}

/// For single-layer updates, only the sampled fields are replaced. The unexpired CPU/data records as well as the original sampling times remain unchanged.
#[test]
fn slow_sample_preserves_fast_and_static_snapshot_fields() {
    let mut previous = snapshot(100);
    previous.hostname = Some("host-a".to_owned());
    previous.uptime_seconds = Some(7_200);
    previous.cpu.model = Some("cpu-a".to_owned());
    previous.cpu.usage_percent = Some(42.0);
    previous.memory.used_bytes = Some(100);
    previous.sample_times = ServerInfoSampleTimes {
        static_info_at_unix_ms: Some(50),
        fast_at_unix_ms: Some(100),
        slow_at_unix_ms: Some(200),
        ..ServerInfoSampleTimes::default()
    };

    let mut slow = snapshot(500);
    slow.sample_times.slow_at_unix_ms = Some(500);
    slow.disks.push(DiskSnapshot {
        filesystem: "filesystem-b".to_owned(),
        mount: "/".to_owned(),
        total_bytes: Some(2_000),
        used_bytes: Some(1_000),
        available_bytes: Some(1_000),
    });
    slow.disk_probe_status = ServerInfoProbeStatus::Available;

    let merged = merge_server_info_snapshot(Some(previous), slow);

    assert_eq!(merged.hostname.as_deref(), Some("host-a"));
    assert_eq!(merged.cpu.model.as_deref(), Some("cpu-a"));
    assert_eq!(merged.cpu.usage_percent, Some(42.0));
    assert_eq!(merged.memory.used_bytes, Some(100));
    assert_eq!(merged.uptime_seconds, Some(7_200));
    assert_eq!(merged.sample_times.static_info_at_unix_ms, Some(50));
    assert_eq!(merged.sample_times.fast_at_unix_ms, Some(100));
    assert_eq!(merged.sample_times.slow_at_unix_ms, Some(500));
    assert_eq!(merged.disks.len(), 1);
    assert_eq!(merged.disks[0].filesystem, "filesystem-b");
}

/// The Fast sample has the right to receive updates regarding uptime metrics. Any new, unknown values will overwrite the old values, preventing temporary invalid readings from being reported as valid readings.
///
/// @author kongweiguang
#[test]
fn fast_sample_updates_and_clears_optional_uptime() {
    let mut previous = snapshot(100);
    previous.uptime_seconds = Some(900);
    previous.sample_times.fast_at_unix_ms = Some(100);

    let mut measured = snapshot(200);
    measured.sample_times.fast_at_unix_ms = Some(200);
    measured.uptime_seconds = Some(1_000);
    let merged = merge_server_info_snapshot(Some(previous), measured);
    assert_eq!(merged.uptime_seconds, Some(1_000));

    let mut unknown = snapshot(300);
    unknown.sample_times.fast_at_unix_ms = Some(300);
    let merged = merge_server_info_snapshot(Some(merged), unknown);
    assert_eq!(merged.uptime_seconds, None);
}

/// Canceling will immediately make the old tickets expire. To avoid re-labeling the loading process as “Loading” after cancellation, please proceed with caution.
#[test]
fn section_cancellation_invalidates_the_old_request_ticket() {
    use super::super::state::{SectionPhase, SectionState};

    let mut section = SectionState::<u8>::new();
    let ticket = section.begin(7);
    section.cancel_pending();

    assert_eq!(section.phase(), SectionPhase::Cancelled);
    assert!(!section.is_current(&ticket));
}

/// The first snapshot-free merge is a single full collection. When there are existing snapshots, only fast collections and expired slow/static collections are performed.
///
/// @author kongweiguang
#[test]
fn initial_server_monitor_uses_single_full_tier_and_incremental_tiers_thereafter() {
    assert_eq!(
        plan_server_monitor_tiers(None, 100_000),
        vec![ServerInfoTier::Full]
    );

    let mut fresh = snapshot(100_000);
    fresh.sample_times.fast_at_unix_ms = Some(100_000);
    fresh.sample_times.slow_at_unix_ms = Some(95_000);
    fresh.sample_times.static_info_at_unix_ms = Some(50_000);
    assert_eq!(
        plan_server_monitor_tiers(Some(&fresh), 100_000),
        vec![ServerInfoTier::Fast]
    );

    fresh.sample_times.slow_at_unix_ms = Some(80_000);
    assert_eq!(
        plan_server_monitor_tiers(Some(&fresh), 100_000),
        vec![ServerInfoTier::Fast, ServerInfoTier::Slow]
    );
}

/// If continuous sampling fails, the system will back off by intervals of 3 seconds, 6 seconds, 12 seconds, and 30 seconds. Once the circuit breaking threshold is reached, automatic polling will be paused, and once successful, the baseline interval will be restored.
///
/// @author kongweiguang
#[test]
fn server_monitor_backoff_escalates_and_resets_to_base_interval() {
    use std::time::Duration;

    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 0),
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 1),
        Some(Duration::from_secs(3))
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 2),
        Some(Duration::from_secs(6))
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 3),
        Some(Duration::from_secs(12))
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 4),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 5),
        None
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(1), 9),
        None
    );
    assert_eq!(
        server_monitor_backoff_delay(Duration::from_secs(60), 2),
        Some(Duration::from_secs(60))
    );
}

/// During the continuous failure and circuit breaker suspension period, attempting to simply fold
/// or rearrange the panel components, or switch between different regions, without bypassing the
/// circuit breaker mechanism, will result in automatic SSH detection being initiated. Once the
/// failure count is manually refreshed, or when the target is changed or the selection cycle is
/// reset, sampling should be resumed immediately.
///
/// @author kongweiguang
#[test]
fn paused_monitor_does_not_bypass_circuit_breaker_on_panel_reopen() {
    let mut configuration = super::super::ServerMonitorConfiguration {
        revision: 12,
        server_generation: 3,
        immediate_revision: 6,
        manual_refresh_revision: 0,
        consecutive_failures: 5,
        panel_active: true,
        server_section_visible: true,
        interval: ServerInfoRefreshInterval::ThreeSeconds,
        wake: CancellationToken::new(),
    };

    assert!(!server_sample_is_immediate(
        &configuration,
        Some(3),
        Some(5),
        false,
        false,
        Some(std::time::Instant::now()),
    ));

    configuration.consecutive_failures = 0;
    assert!(server_sample_is_immediate(
        &configuration,
        Some(3),
        Some(5),
        false,
        false,
        Some(std::time::Instant::now()),
    ));
}

/// Deterministic errors such as authentication failures and incompatibility must be handled in a
/// single instance to avoid triggering fail2ban or repeated attempts on Windows/macOS.
/// Network/timeout-related transient errors should be handled incrementally until reaching a
/// maximum of 5 retries.
///
/// @author kongweiguang
#[test]
fn deterministic_monitor_errors_trip_circuit_breaker_immediately() {
    use kerminal_application::PublicErrorCode;

    for deterministic in [
        PublicErrorCode::AuthenticationFailed,
        PublicErrorCode::Unsupported,
        PublicErrorCode::CapabilityNotSupported,
        PublicErrorCode::NotFound,
        PublicErrorCode::Invalid,
        PublicErrorCode::ConfigurationCorrupt,
    ] {
        let count = next_server_monitor_failure_count(0, deterministic);
        assert!(
            server_monitor_paused_after_failures(count),
            "{deterministic:?} 应单次即触发熔断"
        );
    }

    for transient in [
        PublicErrorCode::Infrastructure,
        PublicErrorCode::Timeout,
        PublicErrorCode::RemoteExit,
    ] {
        assert_eq!(next_server_monitor_failure_count(0, transient), 1);
        assert_eq!(next_server_monitor_failure_count(4, transient), 5);
    }
}

/// When there is already a snapshot, the backend will silently poll to keep the Ready phase from flashing. Both canceling and completing operations can be processed correctly.
///
/// @author kongweiguang
#[test]
fn background_section_polling_keeps_ready_phase_without_flicker() {
    use super::super::state::{SectionPhase, SectionState};

    let mut section = SectionState::<u8>::new();
    let initial = section.begin_background(1);
    assert_eq!(section.phase(), SectionPhase::Loading);
    assert!(!section.is_background_loading());
    assert!(section.complete(&initial, Ok(10)));
    assert_eq!(section.phase(), SectionPhase::Ready);

    let bg = section.begin_background(1);
    assert_eq!(section.phase(), SectionPhase::Ready);
    assert!(section.is_loading());
    assert!(section.is_background_loading());
    assert!(section.is_current(&bg));
    assert!(section.cancel(&bg));
    assert_eq!(section.phase(), SectionPhase::Ready);
    assert!(!section.is_background_loading());
    assert_eq!(section.data(), Some(&10));

    let bg2 = section.begin_background(1);
    assert!(section.complete(&bg2, Ok(20)));
    assert_eq!(section.phase(), SectionPhase::Ready);
    assert!(!section.is_background_loading());
    assert_eq!(section.data(), Some(&20));
}

/// The target switch clears the historical data. By default, the disk uses tmpfs/devtmpfs/overlay/squashfs/loop for filtering purposes.
///
/// @author kongweiguang
#[test]
fn server_history_clear_and_disk_filter_behave_cleanly() {
    use super::super::state::{ServerDiskFilter, ServerInfoHistory, filtered_disks};

    let mut history = ServerInfoHistory::default();
    let mut sample = snapshot(1_000);
    sample.sample_times.fast_at_unix_ms = Some(1_000);
    sample.sample_times.slow_at_unix_ms = Some(1_000);
    sample.sample_times.gpu_at_unix_ms = Some(1_000);
    sample.cpu.usage_percent = Some(25.0);
    sample.disk_probe_status = ServerInfoProbeStatus::Available;
    sample.disks.push(DiskSnapshot {
        filesystem: "/dev/nvme0n1p1".to_owned(),
        mount: "/".to_owned(),
        total_bytes: Some(1_000),
        used_bytes: Some(400),
        available_bytes: Some(600),
    });
    assert!(history.record(&sample));
    assert_eq!(history.samples().len(), 1);
    assert_eq!(history.disk_samples().len(), 1);
    assert_eq!(history.gpu_samples().len(), 1);
    assert_eq!(history.disk_mount(), Some("/"));
    assert_eq!(history.last_disk_at_unix_ms(), Some(1_000));
    assert_eq!(history.last_gpu_at_unix_ms(), Some(1_000));

    history.clear();
    assert!(history.samples().is_empty());
    assert!(history.disk_samples().is_empty());
    assert!(history.gpu_samples().is_empty());
    assert_eq!(history.disk_mount(), None);
    assert_eq!(history.last_disk_at_unix_ms(), None);
    assert_eq!(history.last_gpu_at_unix_ms(), None);

    let disks = vec![
        DiskSnapshot {
            filesystem: "/dev/sda1".to_owned(),
            mount: "/".to_owned(),
            total_bytes: Some(100),
            used_bytes: Some(50),
            available_bytes: Some(50),
        },
        DiskSnapshot {
            filesystem: "tmpfs".to_owned(),
            mount: "/run".to_owned(),
            total_bytes: Some(100),
            used_bytes: Some(1),
            available_bytes: Some(99),
        },
        DiskSnapshot {
            filesystem: "overlay".to_owned(),
            mount: "/var/lib/docker/overlay2".to_owned(),
            total_bytes: Some(100),
            used_bytes: Some(10),
            available_bytes: Some(90),
        },
        DiskSnapshot {
            filesystem: "/dev/loop0".to_owned(),
            mount: "/snap/core/1".to_owned(),
            total_bytes: Some(100),
            used_bytes: Some(100),
            available_bytes: Some(0),
        },
    ];
    let primary = filtered_disks(&disks, ServerDiskFilter::Primary);
    assert_eq!(primary.len(), 1);
    assert_eq!(primary[0].mount, "/");
    let all = filtered_disks(&disks, ServerDiskFilter::All);
    assert_eq!(all.len(), 4);
}

/// Create a minimal snapshot without any false sampling times for testing the contract merging process.
///
/// @author kongweiguang
fn snapshot(captured_at_unix_ms: u64) -> ServerInfoSnapshot {
    ServerInfoSnapshot {
        target: ServerInfoTarget::Local,
        captured_at_unix_ms,
        sample_times: ServerInfoSampleTimes::default(),
        uptime_seconds: None,
        hostname: None,
        operating_system: None,
        architecture: None,
        kernel: None,
        cpu: CpuSnapshot::default(),
        memory: MemorySnapshot::default(),
        disks: Vec::new(),
        network_counters: Vec::new(),
        network_rates: Vec::new(),
        process_count: None,
        running_process_count: None,
        processes: Vec::new(),
        disk_probe_status: ServerInfoProbeStatus::NotSampled,
        network_probe_status: ServerInfoProbeStatus::NotSampled,
        process_probe_status: ServerInfoProbeStatus::NotSampled,
        gpu_probe_status: ServerInfoProbeStatus::NotSampled,
        gpus: Vec::new(),
        npu_probe_status: ServerInfoProbeStatus::NotSampled,
        npus: Vec::new(),
    }
}

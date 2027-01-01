//! In Linux, the concept of “projection of process numbers” maintains separate meanings for the total number of processes and the number of processes that are actually running.
//!
//! @author kongweiguang

use std::collections::HashMap;

use super::local::LOCAL_CPU_INIT_INTERVAL;
use super::probes::{
    DeviceProbePlan, LinuxProbeScriptOptions, SEC_CPUINFO, SEC_GPU_NVIDIA_RC, SEC_NPU_RC, SEC_OS,
    build_linux_probe_script, failure_status, parse_lspci_gpus, parse_npu_smi_info,
    parse_nvidia_smi_csv, parse_script_device_probes, parse_script_sections, probe_exit_status,
    section_exit_code,
};
use super::*;
use kerminal_application::diagnostics::{DiagnosticUnavailableReason, RuntimeGpuHealth};
use kerminal_domain::operations::{NetworkCounterSnapshot, ServerInfoProbeFailure};

/// This device supports one-time collection of thinly packaged data (for testing purposes only. The driver process is divided into two stages: `LocalSystemSampler`).
///
/// @author kongweiguang
fn collect_local_snapshot_with(
    sampler: &mut LocalSystemSampler,
    tier: ServerInfoTier,
) -> AppResult<ServerInfoSnapshot> {
    match sampler.begin_collect(tier)? {
        local::LocalCollectStep::Ready(snapshot) => Ok(*snapshot),
        local::LocalCollectStep::WaitCpuWindow { ready_at } => {
            let now = tokio::time::Instant::now();
            if ready_at > now {
                std::thread::sleep(ready_at.duration_since(now));
            }
            sampler.finish_collect(tier)
        }
    }
}

/// Convenient single-sample packaging, utilizing a two-stage testing approach for reusable samplers.
///
/// @author kongweiguang
fn collect_local_snapshot(tier: ServerInfoTier) -> AppResult<ServerInfoSnapshot> {
    let mut sampler = LocalSystemSampler::default();
    collect_local_snapshot_with(&mut sampler, tier)
}

/// The uptime data for this machine is only available for Fast/Full sampling purposes. Avoid using Slow/Static sampling methods to obtain fresh Fast values.
///
/// @author kongweiguang
#[test]
fn local_uptime_is_present_only_in_fast_tiers() {
    for tier in [ServerInfoTier::Slow, ServerInfoTier::Static] {
        let snapshot = collect_local_snapshot(tier).unwrap();
        assert_eq!(snapshot.uptime_seconds, None, "{tier:?}");
    }
    for tier in [ServerInfoTier::Fast, ServerInfoTier::Full] {
        let snapshot = collect_local_snapshot(tier).unwrap();
        assert!(snapshot.uptime_seconds.is_some(), "{tier:?}");
    }
}

/// Fixed CSV fields are used to restore NVIDIA metrics. All other values remain unknown, without being set to zero.
#[test]
fn nvidia_smi_csv_preserves_optional_metrics() {
    let gpus =
        parse_nvidia_smi_csv("NVIDIA RTX 4090, 555.42, 24576, 6144, 36.5, 54, 220.1\n").unwrap();

    assert_eq!(gpus.len(), 1);
    assert_eq!(gpus[0].vendor.as_deref(), Some("NVIDIA"));
    assert_eq!(gpus[0].driver_version.as_deref(), Some("555.42"));
    assert_eq!(gpus[0].memory_total_bytes, Some(24 * 1024 * 1024 * 1024));
    assert_eq!(gpus[0].utilization_percent, Some(36.5));
    assert_eq!(gpus[0].temperature_celsius, Some(54.0));
    assert_eq!(gpus[0].power_watts, Some(220.1));

    let partial = parse_nvidia_smi_csv("NVIDIA device, N/A, N/A, N/A, N/A, N/A\n").unwrap();
    assert!(partial[0].memory_total_bytes.is_none());
    assert!(partial[0].utilization_percent.is_none());
}

/// The fallback only provides the names of devices that are identified, without fabricating actual utilization or temperature data.
#[test]
fn lspci_fallback_reports_device_identity_only() {
    let gpus = parse_lspci_gpus(
        "01:00.0 VGA compatible controller: NVIDIA Corporation AD102 [GeForce RTX 4090]\n02:00.0 Ethernet controller: Intel\n",
    );

    assert_eq!(gpus.len(), 1);
    assert_eq!(gpus[0].id, "01:00.0");
    assert_eq!(gpus[0].vendor.as_deref(), Some("NVIDIA"));
    assert!(
        gpus[0]
            .model
            .as_deref()
            .unwrap()
            .contains("GeForce RTX 4090")
    );
    assert!(gpus[0].utilization_percent.is_none());
}

/// In the Ascend multi-row device configuration, components such as health status, chip/bus resources, AI Core, and HBM are all mapped to the same device.
#[test]
fn npu_smi_info_parses_device_and_chip_rows() {
    let output =
        "| 2 910B4 | OK | 84 W 44 C |\n| 0 | 0000:06:00.0 | 0 %, 4 / 8 MB, 2657 / 32768 MB |\n";
    let npus = parse_npu_smi_info(output).unwrap();

    assert_eq!(npus.len(), 1);
    assert_eq!(npus[0].id, "2:0");
    assert_eq!(npus[0].chip_id, Some(0));
    assert_eq!(npus[0].model.as_deref(), Some("910B4"));
    assert_eq!(npus[0].health.as_deref(), Some("OK"));
    assert_eq!(npus[0].bus_id.as_deref(), Some("0000:06:00.0"));
    assert_eq!(npus[0].aicore_percent, Some(0.0));
    assert_eq!(npus[0].hbm_used_bytes, Some(2657 * 1024 * 1024));
    assert_eq!(npus[0].hbm_total_bytes, Some(32768 * 1024 * 1024));
    assert_eq!(npus[0].power_watts, Some(84.0));
    assert_eq!(npus[0].temperature_celsius, Some(44.0));
}

/// The probe exit type only displays the reasons for stability issues, without including any output related to remote errors in the UI.
#[test]
fn optional_probe_failure_is_classified_without_raw_output() {
    assert_eq!(
        failure_status(&AppError::remote_exit(Some(126))),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::PermissionDenied)
    );
    assert_eq!(
        failure_status(&AppError::timeout("GPU probe")),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::TimedOut)
    );
}

/// When the GPU of this device is used for diagnostic purposes, known metrics will be retained; unknown power consumption values will remain as “None”.
#[test]
fn local_gpu_projection_preserves_only_measured_values() {
    let snapshots = runtime_gpus_to_snapshots(vec![RuntimeGpuHealth {
        name: "NVIDIA RTX fixture".to_owned(),
        vendor: Some("NVIDIA".to_owned()),
        driver_version: Some("555.42".to_owned()),
        memory_total_bytes: Some(8_192),
        memory_used_bytes: Some(2_048),
        utilization_percent: Some(42.5),
        temperature_celsius: Some(55.0),
    }]);

    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].id, "0");
    assert_eq!(snapshots[0].model.as_deref(), Some("NVIDIA RTX fixture"));
    assert_eq!(snapshots[0].driver_version.as_deref(), Some("555.42"));
    assert_eq!(snapshots[0].memory_total_bytes, Some(8_192));
    assert_eq!(snapshots[0].utilization_percent, Some(42.5));
    assert_eq!(snapshots[0].power_watts, None);
}

/// The reason for the unavailable GPU is a fixed classification, to prevent local probe data from being included in the running state results.
#[test]
fn local_gpu_failure_maps_to_stable_probe_status() {
    assert_eq!(
        unavailable_gpu_status(crate::diagnostics::gpu::LocalGpuProbeFailure::Unavailable(
            DiagnosticUnavailableReason::PermissionDenied,
        )),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::PermissionDenied)
    );
    assert_eq!(
        unavailable_gpu_status(crate::diagnostics::gpu::LocalGpuProbeFailure::Unavailable(
            DiagnosticUnavailableReason::CollectionFailed,
        )),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::CommandFailed)
    );
    assert_eq!(
        unavailable_gpu_status(crate::diagnostics::gpu::LocalGpuProbeFailure::TimedOut),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::TimedOut)
    );
}

/// Only those processes with values of R/R+ are counted in the total number of running processes. Processes that are in the sleeping or stopped state are still included in the total count.
#[test]
fn linux_process_summary_counts_running_state_separately() {
    let output = "101 R 1.5 2.0 64 bash\n102 S 0.0 0.5 32 sshd: worker\n103 R+ 3.0 1.0 16 top\n104 T 0.0 0.1 8 stopped\ninvalid row\n";

    let (process_count, running_count, processes) = parse_linux_processes(output);

    assert_eq!(process_count, Some(4));
    assert_eq!(running_count, Some(2));
    assert_eq!(processes.len(), 4);
    assert_eq!(
        processes
            .iter()
            .find(|process| process.pid == 102)
            .unwrap()
            .name,
        "sshd: worker"
    );
    assert_eq!(
        processes
            .iter()
            .find(|process| process.pid == 101)
            .unwrap()
            .memory_bytes,
        Some(64 * 1024)
    );
}

/// uptime parser floor-quantizes valid kernel seconds and leaves malformed/negative values unknown.
///
/// @author kongweiguang
#[test]
fn linux_uptime_parser_keeps_invalid_samples_unknown() {
    assert_eq!(parse_linux_uptime("3723.875 931.25\n"), Some(3_723));
    assert_eq!(parse_linux_uptime("0.9 0.2"), Some(0));
    assert_eq!(parse_linux_uptime(""), None);
    assert_eq!(parse_linux_uptime("-1.0 2.0"), None);
    assert_eq!(parse_linux_uptime("NaN 2.0"), None);
    assert_eq!(parse_linux_uptime("not-uptime"), None);
}

/// The Cached version of meminfo is converted to bytes as is. If the old kernel does not contain this field, it is left as unknown, without affecting the essential fields.
///
/// @author kongweiguang
#[test]
fn linux_memory_parser_keeps_cached_optional() {
    let with_cached = parse_linux_memory(
        "MemTotal: 32768 kB\nMemAvailable: 16384 kB\nCached: 1234 kB\nSwapTotal: 4096 kB\nSwapFree: 1024 kB\n",
    )
    .unwrap();
    assert_eq!(with_cached.cached_bytes, Some(1_234 * 1024));
    assert_eq!(with_cached.total_bytes, Some(32_768 * 1024));

    let legacy =
        parse_linux_memory("MemTotal: 2048 kB\nMemFree: 512 kB\nCached: malformed kB\n").unwrap();
    assert_eq!(legacy.cached_bytes, None);
    assert_eq!(legacy.available_bytes, Some(512 * 1024));
}

/// The merged script parsing should be compatible with LF/CRLF formats. Noise in front of the delimiters should be ignored, and the content of each segment along with the exit code should be retained.
///
/// @author kongweiguang
#[test]
fn script_sections_parser_splits_crlf_and_lf_without_bleeding() {
    let raw = concat!(
        "noise before header\r\n",
        "===KERMINAL_SI_OS===\r\n",
        "Linux\r\n",
        "===KERMINAL_SI_CPUINFO===\n",
        "model name\t: AMD EPYC 9654\n",
        "===KERMINAL_SI_GPU_NVIDIA_RC===\n",
        "127\n",
        "===KERMINAL_SI_EMPTY===\n",
        "===KERMINAL_SI_NPU_RC===\r\n",
        "124\r\n",
    );
    let sections = parse_script_sections(raw);
    assert_eq!(sections.get(SEC_OS).map(String::as_str), Some("Linux"));
    assert_eq!(
        parse_cpu_model(sections.get(SEC_CPUINFO).map(String::as_str).unwrap_or("")).as_deref(),
        Some("AMD EPYC 9654")
    );
    assert_eq!(section_exit_code(&sections, SEC_GPU_NVIDIA_RC), Some(127));
    assert_eq!(section_exit_code(&sections, SEC_NPU_RC), Some(124));
    assert_eq!(sections.get("EMPTY").map(String::as_str), Some(""));
    assert_eq!(
        probe_exit_status(124),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::TimedOut)
    );
    assert_eq!(
        probe_exit_status(126),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::PermissionDenied)
    );
    assert_eq!(
        probe_exit_status(127),
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
}

/// The construction of the merge script must adhere to several principles: zero sleep intervals, minimal use of CPU resources, and avoidance of unnecessary caching operations.
///
/// @author kongweiguang
#[test]
fn linux_probe_script_respects_inline_delta_and_device_plan() {
    let first_frame = build_linux_probe_script(LinuxProbeScriptOptions {
        collect_static: true,
        collect_fast: true,
        collect_slow: false,
        inline_cpu_delta: true,
        device_plan: DeviceProbePlan::default(),
    });
    assert!(first_frame.contains("sleep 0.2"));
    assert!(first_frame.contains("===KERMINAL_SI_STAT_BEFORE==="));
    assert!(first_frame.contains("===KERMINAL_SI_STAT_AFTER==="));
    assert!(first_frame.contains("===KERMINAL_SI_NET_DEV_BEFORE==="));
    assert!(first_frame.contains("===KERMINAL_SI_NET_DEV_AFTER==="));
    assert!(first_frame.contains("grep -m1 -E"));
    assert!(!first_frame.contains("cat /proc/cpuinfo"));

    let steady_fast = build_linux_probe_script(LinuxProbeScriptOptions {
        collect_static: false,
        collect_fast: true,
        collect_slow: false,
        inline_cpu_delta: false,
        device_plan: DeviceProbePlan::default(),
    });
    assert!(!steady_fast.contains("sleep 0.2"));
    assert!(steady_fast.contains("===KERMINAL_SI_STAT==="));
    assert!(!steady_fast.contains("===KERMINAL_SI_STAT_BEFORE==="));

    let cached_slow = build_linux_probe_script(LinuxProbeScriptOptions {
        collect_static: false,
        collect_fast: false,
        collect_slow: true,
        inline_cpu_delta: false,
        device_plan: DeviceProbePlan {
            probe_nvidia: false,
            probe_lspci: false,
            probe_npu: false,
        },
    });
    assert!(cached_slow.contains("df -Pk"));
    assert!(!cached_slow.contains("nvidia-smi"));
    assert!(!cached_slow.contains("lspci"));
    assert!(!cached_slow.contains("npu-smi"));
}

/// By calculating the difference in CPU usage between frames, it’s possible to determine the overall utilization and the usage of each core. This method also allows for accurate identification of any delays caused by restarts.
///
/// @author kongweiguang
#[test]
fn cpu_delta_computes_aggregate_and_per_core_and_detects_regression() {
    let previous = parse_cpu_counters(
        "cpu  100 0 100 800 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0\ncpu1 50 0 50 400 0 0 0 0\n",
    )
    .unwrap();
    let current = parse_cpu_counters(
        "cpu  150 0 150 900 0 0 0 0\ncpu0 90 0 60 450 0 0 0 0\ncpu1 60 0 90 450 0 0 0 0\n",
    )
    .unwrap();
    assert!(!cpu_counters_regressed(&previous, &current));

    let snapshot = compute_linux_cpu(
        &previous,
        &current,
        "0.50 0.40 0.30 1/120 42",
        "Processor : ARMv8\n",
    );
    assert_eq!(snapshot.usage_percent, Some(50.0));
    assert_eq!(snapshot.per_core_percent, vec![Some(50.0), Some(50.0)]);
    assert_eq!(snapshot.load_average, vec![0.5, 0.4, 0.3]);
    assert_eq!(snapshot.model.as_deref(), Some("ARMv8"));

    let rebooted = parse_cpu_counters("cpu  10 0 10 80 0 0 0 0\n").unwrap();
    assert!(cpu_counters_regressed(&current, &rebooted));
}

/// The network rate for the first frame is only calculated when there is a reasonable and finite window between the two values. In cases of abnormal windows, None is used instead.
///
/// @author kongweiguang
#[test]
fn first_frame_network_rate_uses_uptime_delta_and_rejects_invalid_window() {
    let before = vec![NetworkCounterSnapshot {
        name: "eth0".to_owned(),
        rx_bytes: 1_000,
        tx_bytes: 2_000,
    }];
    let after = vec![NetworkCounterSnapshot {
        name: "eth0".to_owned(),
        rx_bytes: 1_500,
        tx_bytes: 3_000,
    }];
    let rates = derive_first_frame_network_rates(&before, &after, Some(100.0), Some(100.25));
    assert_eq!(rates[0].rx_bytes_per_second, Some(2_000.0));
    assert_eq!(rates[0].tx_bytes_per_second, Some(4_000.0));

    let unknown = derive_first_frame_network_rates(&before, &after, Some(100.0), Some(100.01));
    assert!(unknown[0].rx_bytes_per_second.is_none());
    assert!(unknown[0].tx_bytes_per_second.is_none());
}

/// The negative probe cache only remembers the definite NotFound (127) and never stores PermissionDenied/TimedOut in the negative cache.
///
/// @author kongweiguang
#[test]
fn device_probe_cache_skips_not_found_and_does_not_cache_permission_or_timeout() {
    let cache = DeviceProbeCache::new(Duration::from_secs(300), 8);
    let target = ServerInfoTarget::Ssh {
        host_id: HostId::new(),
    };

    let not_found_sections = parse_script_sections(concat!(
        "===KERMINAL_SI_GPU_NVIDIA_RC===\n127\n",
        "===KERMINAL_SI_GPU_LSPCI_RC===\n127\n",
        "===KERMINAL_SI_NPU_RC===\n127\n",
    ));
    let parsed_not_found = parse_script_device_probes(&not_found_sections, cache.plan_for(&target));
    assert_eq!(
        parsed_not_found.gpu_status,
        Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::NotFound
        ))
    );
    assert_eq!(
        parsed_not_found.npu_status,
        Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::NotFound
        ))
    );
    cache.record(&target, &parsed_not_found);

    let next_plan = cache.plan_for(&target);
    assert_eq!(
        next_plan,
        DeviceProbePlan {
            probe_nvidia: false,
            probe_lspci: false,
            probe_npu: false,
        }
    );
    // After the script detection is skipped due to the negative cache hit, the status remains Unavailable (NotFound). Contract.
    let cached_parsed = parse_script_device_probes(&HashMap::new(), next_plan);
    assert_eq!(
        cached_parsed.gpu_status,
        Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::NotFound
        ))
    );
    assert_eq!(
        cached_parsed.npu_status,
        Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::NotFound
        ))
    );

    // Permission denied and timeout conditions cannot be written to the negative cache. Ensure that the next refresh attempt will succeed.
    let target_perm = ServerInfoTarget::Ssh {
        host_id: HostId::new(),
    };
    let perm_sections = parse_script_sections(concat!(
        "===KERMINAL_SI_GPU_NVIDIA_RC===\n126\n",
        "===KERMINAL_SI_GPU_LSPCI_RC===\n127\n",
        "===KERMINAL_SI_NPU_RC===\n124\n",
    ));
    let parsed_perm = parse_script_device_probes(&perm_sections, cache.plan_for(&target_perm));
    assert_eq!(
        parsed_perm.gpu_status,
        Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::PermissionDenied
        ))
    );
    assert_eq!(
        parsed_perm.npu_status,
        Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::TimedOut
        ))
    );
    cache.record(&target_perm, &parsed_perm);
    let retry_plan = cache.plan_for(&target_perm);
    assert!(retry_plan.probe_nvidia);
    assert!(!retry_plan.probe_lspci);
    assert!(retry_plan.probe_npu);
}

/// The persistent local sampler directly measures the CPU usage during the second Fast sampling session, without any additional 200ms sleep periods.
///
/// @author kongweiguang
#[test]
fn local_sampler_reuses_cpu_baseline_without_sleeping_on_second_fast_sample() {
    let mut sampler = LocalSystemSampler::default();
    let first = collect_local_snapshot_with(&mut sampler, ServerInfoTier::Fast).unwrap();
    assert!(first.uptime_seconds.is_some());
    assert!(first.cpu.usage_percent.is_some());

    let started = Instant::now();
    let second = collect_local_snapshot_with(&mut sampler, ServerInfoTier::Fast).unwrap();
    let elapsed = started.elapsed();
    assert!(second.uptime_seconds.is_some());
    assert!(second.cpu.usage_percent.is_some());
    assert!(
        elapsed < LOCAL_CPU_INIT_INTERVAL,
        "second local fast sample should not sleep 200ms, took {elapsed:?}"
    );
}

/// When the reused monitoring connection fails, only one transparent reconstruction is performed for the transport layer. Authentication failures, timeouts, and remote exit codes should not cause duplicate occurrences.
///
/// @author kongweiguang
#[test]
fn should_retry_on_fresh_lease_only_retries_infrastructure_disconnects() {
    assert!(should_retry_on_fresh_lease(&AppError::infrastructure(
        "SSH channel broken pipe"
    )));
    assert!(!should_retry_on_fresh_lease(
        &AppError::authentication_failed()
    ));
    assert!(!should_retry_on_fresh_lease(&AppError::timeout(
        "server info sample"
    )));
    assert!(!should_retry_on_fresh_lease(&AppError::remote_exit(Some(
        1
    ))));
    assert!(!should_retry_on_fresh_lease(&AppError::cancelled(
        "cancelled"
    )));
}

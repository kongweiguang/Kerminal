//! Remote Linux and container resources are parsed and snapshots are generated using pure functions.
//!
//! Keep the parsing logic separate from the connection management and scheduling processes. This makes it easier for unit tests to cover all possible boundary cases and conversions between different units.
//!
//! @author kongweiguang

use std::{
    cmp::Ordering,
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use kerminal_application::{
    AppError, AppResult, diagnostics::DiagnosticUnavailableReason, diagnostics::RuntimeGpuHealth,
};
use kerminal_domain::operations::{
    CpuSnapshot, DiskSnapshot, GpuSnapshot, MemorySnapshot, NetworkCounterSnapshot,
    NetworkRateSnapshot, ProcessSnapshot, ServerInfoProbeFailure, ServerInfoProbeStatus,
    ServerInfoSampleTimes, ServerInfoSnapshot, ServerInfoTarget, server_info::derive_network_rate,
};

use super::probes::section_exit_code;

pub(super) const REMOTE_COMMAND_LIMIT: usize = 2 * 1024 * 1024;
const MIN_FIRST_FRAME_NET_WINDOW_SECS: f64 = 0.05;
const MAX_FIRST_FRAME_NET_WINDOW_SECS: f64 = 30.0;

/// Verify the required command exit codes in the merge script; non-zero exit codes will be propagated as `RemoteExit` to retain existing errors in the contract.
///
/// @author kongweiguang
pub(super) fn ensure_section_succeeded(
    sections: &HashMap<&str, String>,
    rc_key: &str,
) -> AppResult<()> {
    match section_exit_code(sections, rc_key) {
        Some(0) => Ok(()),
        Some(code) => Err(AppError::remote_exit(Some(code))),
        None => Err(AppError::infrastructure("远程资源探针缺少分段状态码")),
    }
}

/// Construct a placeholder with an unknown rate (None) for the current network card list. Never create a zero-rate situation.
///
/// @author kongweiguang
pub(super) fn unknown_network_rates(
    counters: &[NetworkCounterSnapshot],
) -> Vec<NetworkRateSnapshot> {
    counters
        .iter()
        .map(|counter| NetworkRateSnapshot {
            name: counter.name.clone(),
            rx_bytes_per_second: None,
            tx_bytes_per_second: None,
            counter_reset: false,
        })
        .collect()
}

/// The real-time network speed at the first screen can be determined by using the precise time difference between the two occurrences of `/proc/uptime` in the first frame, along with the `/proc/net/dev` count.
///
/// @author kongweiguang
pub(super) fn derive_first_frame_network_rates(
    before: &[NetworkCounterSnapshot],
    after: &[NetworkCounterSnapshot],
    uptime_before: Option<f64>,
    uptime_after: Option<f64>,
) -> Vec<NetworkRateSnapshot> {
    let elapsed = uptime_before
        .zip(uptime_after)
        .map(|(start, end)| end - start)
        .filter(|seconds| {
            seconds.is_finite()
                && *seconds >= MIN_FIRST_FRAME_NET_WINDOW_SECS
                && *seconds <= MAX_FIRST_FRAME_NET_WINDOW_SECS
        });
    let Some(elapsed) = elapsed else {
        return unknown_network_rates(after);
    };
    after
        .iter()
        .map(|counter| {
            before
                .iter()
                .find(|candidate| candidate.name == counter.name)
                .map(|previous| derive_network_rate(previous, counter, elapsed))
                .unwrap_or_else(|| NetworkRateSnapshot {
                    name: counter.name.clone(),
                    rx_bytes_per_second: None,
                    tx_bytes_per_second: None,
                    counter_reset: false,
                })
        })
        .collect()
}

/// Check whether there is any backward transition in the total number of CPU ticks between two frames (e.g., due to a restart of the remote host).
///
/// @author kongweiguang
pub(super) fn cpu_counters_regressed(previous: &[Vec<u64>], current: &[Vec<u64>]) -> bool {
    let Some(prev_agg) = previous.first() else {
        return true;
    };
    let Some(curr_agg) = current.first() else {
        return true;
    };
    let prev_total: u128 = prev_agg
        .iter()
        .fold(0_u128, |acc, value| acc + u128::from(*value));
    let curr_total: u128 = curr_agg
        .iter()
        .fold(0_u128, |acc, value| acc + u128::from(*value));
    curr_total < prev_total
}

/// The unexecuted partitions are marked as “NotSampled” to prevent empty lists from being mistakenly interpreted as indicating that the device does not exist.
pub(super) fn probe_status_for_tier(sampled: bool) -> ServerInfoProbeStatus {
    if sampled {
        ServerInfoProbeStatus::Available
    } else {
        ServerInfoProbeStatus::NotSampled
    }
}

/// Project the diagnostic GPU contract onto the operation and maintenance snapshot, retaining the common fields of the platform while not falsifying power consumption data.
pub(super) fn runtime_gpus_to_snapshots(gpus: Vec<RuntimeGpuHealth>) -> Vec<GpuSnapshot> {
    gpus.into_iter()
        .enumerate()
        .map(|(index, gpu)| GpuSnapshot {
            id: index.to_string(),
            model: Some(gpu.name),
            vendor: gpu.vendor,
            driver_version: gpu.driver_version,
            utilization_percent: gpu.utilization_percent.map(f64::from),
            memory_total_bytes: gpu.memory_total_bytes,
            memory_used_bytes: gpu.memory_used_bytes,
            temperature_celsius: gpu.temperature_celsius.map(f64::from),
            power_watts: None,
        })
        .collect()
}

/// Compress diagnostic probe errors into UI-readable formats, without exposing local commands, paths, or underlying error texts.
pub(super) fn unavailable_gpu_status(
    reason: crate::diagnostics::gpu::LocalGpuProbeFailure,
) -> ServerInfoProbeStatus {
    let failure = match reason {
        crate::diagnostics::gpu::LocalGpuProbeFailure::TimedOut => ServerInfoProbeFailure::TimedOut,
        crate::diagnostics::gpu::LocalGpuProbeFailure::Unavailable(reason) => match reason {
            DiagnosticUnavailableReason::NotFound => ServerInfoProbeFailure::NotFound,
            DiagnosticUnavailableReason::InvalidData => ServerInfoProbeFailure::InvalidData,
            DiagnosticUnavailableReason::PermissionDenied => {
                ServerInfoProbeFailure::PermissionDenied
            }
            DiagnosticUnavailableReason::Unsupported => ServerInfoProbeFailure::Unsupported,
            DiagnosticUnavailableReason::CollectionFailed => ServerInfoProbeFailure::CommandFailed,
        },
    };
    ServerInfoProbeStatus::Unavailable(failure)
}

/// Returns an empty projection with explicit targets at non-monitoring levels. No commands related to unrelated container runtimes are issued.
///
/// @author kongweiguang
pub(super) fn empty_snapshot(target: ServerInfoTarget) -> ServerInfoSnapshot {
    ServerInfoSnapshot {
        target,
        captured_at_unix_ms: unix_time_ms(),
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

/// Retain the Linux platform verification for uname, and separately parse the display name of the distribution. In case of a missing display name, it will be reverted to Linux by the caller.
///
/// @author kongweiguang
pub(super) fn parse_linux_identity_output(
    output: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let mut platform = None;
    let mut architecture = None;
    let mut kernel = None;
    let mut distribution = None;
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = nonempty(value.to_owned());
        match key {
            "os" => platform = value,
            "architecture" => architecture = value,
            "kernel" => kernel = value,
            "distribution" => {
                distribution = value
                    .map(|value| {
                        let value = value.trim();
                        value
                            .strip_prefix('"')
                            .and_then(|value| value.strip_suffix('"'))
                            .or_else(|| {
                                value
                                    .strip_prefix('\'')
                                    .and_then(|value| value.strip_suffix('\''))
                            })
                            .unwrap_or(value)
                            .to_owned()
                    })
                    .and_then(nonempty)
            }
            _ => {}
        }
    }
    (platform, distribution, architecture, kernel)
}

/// The first column of `/proc/uptime` indicates the limited number of non-negative seconds, which is used for calculating the exact time difference between the uptime value and the first frame.
///
/// @author kongweiguang
pub(super) fn parse_linux_uptime_f64(output: &str) -> Option<f64> {
    let seconds = output.split_whitespace().next()?.parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

/// In Linux `/proc/uptime`, the first column can contain fractional seconds. Negative values, infinite values, and corrupted text should be rejected. This helps prevent unknown values from being misinterpreted as zero.
///
/// @author kongweiguang
pub(super) fn parse_linux_uptime(output: &str) -> Option<u64> {
    parse_linux_uptime_f64(output).map(|seconds| seconds.floor() as u64)
}

/// The output of a single command has a maximum size limit. If the number of resources in the list exceeds this limit, an error will be returned instead of the content being truncated.
pub(super) fn append_limited(output: &mut Vec<u8>, bytes: Vec<u8>) -> AppResult<()> {
    if output.len().saturating_add(bytes.len()) > REMOTE_COMMAND_LIMIT {
        return Err(AppError::infrastructure("远程资源探针输出超过读取上限"));
    }
    output.extend_from_slice(&bytes);
    Ok(())
}

/// Extract the CPU model from the lightweight `/proc/cpuinfo` segment. Compatible with x86 (`model name`) and ARM (`Hardware`/`Processor`).
///
/// @author kongweiguang
pub(super) fn parse_cpu_model(cpuinfo: &str) -> Option<String> {
    cpuinfo
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(key, _)| matches!(key.trim(), "model name" | "Hardware" | "Processor"))
        })
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The total CPU usage and the utilization of each core are calculated based on the parsed data for two frames of `/proc/stat` ticks. This information is useful for determining differences between frames, as well as for tracking overall usage in the first frame.
///
/// @author kongweiguang
pub(super) fn compute_linux_cpu(
    previous: &[Vec<u64>],
    current: &[Vec<u64>],
    load: &str,
    cpuinfo: &str,
) -> CpuSnapshot {
    let usage = previous
        .first()
        .zip(current.first())
        .and_then(|(prev, curr)| cpu_usage(prev, curr));
    let load_average = load
        .split_whitespace()
        .take(3)
        .filter_map(|part| part.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .collect();
    let model = parse_cpu_model(cpuinfo);
    CpuSnapshot {
        usage_percent: usage,
        per_core_percent: current
            .iter()
            .zip(previous.iter())
            .skip(1)
            .map(|(now, then)| cpu_usage(then, now))
            .collect(),
        load_average,
        model,
    }
}

/// Parsing data related to aggregate values and per-core CPU ticks; the first item must be a reference to the "aggregate cpu" row.
pub(super) fn parse_cpu_counters(output: &str) -> AppResult<Vec<Vec<u64>>> {
    let counters: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let label = fields.next()?;
            if label != "cpu"
                && !label
                    .strip_prefix("cpu")
                    .is_some_and(|suffix| suffix.parse::<u32>().is_ok())
            {
                return None;
            }
            let values: Vec<_> = fields.filter_map(|field| field.parse().ok()).collect();
            (!values.is_empty()).then_some(values)
        })
        .collect();
    if counters.is_empty() || counters[0].len() < 4 {
        return Err(AppError::infrastructure("远程 CPU 计数格式无效"));
    }
    Ok(counters)
}

/// Calculate the percentage based on the difference between the number of ticks spent and the total number of ticks available. A u128 type is used for storage to prevent overflows or panics due to extremely large counts.
pub(super) fn cpu_usage(previous: &[u64], current: &[u64]) -> Option<f64> {
    let previous_total: u128 = previous
        .iter()
        .fold(0_u128, |acc, value| acc + u128::from(*value));
    let current_total: u128 = current
        .iter()
        .fold(0_u128, |acc, value| acc + u128::from(*value));
    if current_total <= previous_total || previous.len() < 4 || current.len() < 4 {
        return None;
    }
    let previous_idle = u128::from(previous[3]) + u128::from(previous.get(4).copied().unwrap_or(0));
    let current_idle = u128::from(current[3]) + u128::from(current.get(4).copied().unwrap_or(0));
    let elapsed = current_total - previous_total;
    let idle = current_idle.saturating_sub(previous_idle).min(elapsed);
    Some((elapsed - idle) as f64 * 100.0 / elapsed as f64)
}

/// Convert all values in Linux meminfo output from KiB to bytes. “Cached” is an optional parameter; if not provided, no calculation will be performed for this field.
///
/// @author kongweiguang
pub(super) fn parse_linux_memory(output: &str) -> AppResult<MemorySnapshot> {
    let values: HashMap<_, _> = output
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(':')?;
            let value = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            Some((name.trim(), value.saturating_mul(1024)))
        })
        .collect();
    let total = values.get("MemTotal").copied();
    let available = values
        .get("MemAvailable")
        .copied()
        .or_else(|| values.get("MemFree").copied());
    if total.is_none() || available.is_none() {
        return Err(AppError::infrastructure("远程内存采样字段缺失"));
    }
    let swap_total = values.get("SwapTotal").copied();
    let swap_free = values.get("SwapFree").copied();
    Ok(MemorySnapshot {
        total_bytes: total,
        used_bytes: total
            .zip(available)
            .map(|(total, available)| total.saturating_sub(available)),
        available_bytes: available,
        cached_bytes: values.get("Cached").copied(),
        swap_total_bytes: swap_total,
        swap_used_bytes: swap_total
            .zip(swap_free)
            .map(|(total, free)| total.saturating_sub(free)),
    })
}

/// Analyzed the space-related fields in the Linux `df -Pk` output. Leading empty lines were ignored. Disk labels may contain spaces, so numerical values are read from the end of each line.
///
/// @author kongweiguang
pub(super) fn parse_linux_disks(output: &str) -> Vec<DiskSnapshot> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 6 {
                return None;
            }
            let offset = fields.len() - 5;
            let total = fields[offset].parse::<u64>().ok()?.saturating_mul(1024);
            let used = fields[offset + 1].parse::<u64>().ok()?.saturating_mul(1024);
            let available = fields[offset + 2].parse::<u64>().ok()?.saturating_mul(1024);
            Some(DiskSnapshot {
                filesystem: fields[..offset].join(" "),
                mount: fields[fields.len() - 1].to_owned(),
                total_bytes: Some(total),
                used_bytes: Some(used),
                available_bytes: Some(available),
            })
        })
        .collect()
}

/// `/proc/net/dev` maintains a fixed column order. Leading empty lines and two-row headers are ignored. The cumulative count for each network card is retained for rate calculation purposes.
///
/// @author kongweiguang
pub(super) fn parse_linux_network(output: &str) -> Vec<NetworkCounterSnapshot> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .skip(2)
        .filter_map(|line| {
            let (name, values) = line.split_once(':')?;
            let fields: Vec<_> = values.split_whitespace().collect();
            Some(NetworkCounterSnapshot {
                name: name.trim().to_owned(),
                rx_bytes: fields.first()?.parse().ok()?,
                tx_bytes: fields.get(8)?.parse().ok()?,
            })
        })
        .filter(|counter| !counter.name.is_empty())
        .collect()
}

/// The “PS” column is used to accurately count the number of processes that are currently running. The “RSS” value is converted from KiB to bytes, and the number of details displayed is also limited accordingly.
pub(super) fn parse_linux_processes(
    output: &str,
) -> (Option<u64>, Option<u64>, Vec<ProcessSnapshot>) {
    let mut process_count = 0_u64;
    let mut running_process_count = 0_u64;
    let mut processes = Vec::new();
    for line in output.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let Some(pid) = fields.first().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(state) = fields.get(1) else {
            continue;
        };
        process_count = process_count.saturating_add(1);
        if state.starts_with('R') {
            running_process_count = running_process_count.saturating_add(1);
        }
        let Some(cpu) = fields
            .get(2)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
        else {
            continue;
        };
        let Some(memory_percent) = fields
            .get(3)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
        else {
            continue;
        };
        let Some(resident) = fields.get(4).and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        let name = fields.get(5..).unwrap_or_default().join(" ");
        if name.is_empty() {
            continue;
        }
        processes.push(ProcessSnapshot {
            pid,
            name,
            cpu_percent: Some(cpu),
            memory_percent: Some(memory_percent),
            memory_bytes: Some(resident.saturating_mul(1024)),
        });
    }
    processes.sort_by(|left, right| {
        right
            .cpu_percent
            .partial_cmp(&left.cpu_percent)
            .unwrap_or(Ordering::Equal)
    });
    processes.truncate(100);
    (Some(process_count), Some(running_process_count), processes)
}

/// The percentage field accepts values in the format used by the Docker CLI, with percentages enclosed between percent signs. Values that are infinite or exceed the specified range are not allowed.
pub(super) fn parse_percent(value: &str) -> Option<f64> {
    let percent = value.trim().trim_end_matches('%').parse::<f64>().ok()?;
    (percent.is_finite() && (0.0..=100.0).contains(&percent)).then_some(percent)
}

/// Convert the human-readable memory value of Docker to bytes. If the unit is missing or the format is incorrect, return a null value.
pub(super) fn parse_memory_usage(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (used, total) = value.split_once('/')?;
    Some((parse_size(used.trim()), parse_size(total.trim())))
}

/// The order in which Docker/Podman uses NetIO is based on the cumulative bytes received and sent. This method is only used when both units can be parsed correctly.
pub(super) fn parse_network_io(value: &str) -> Option<(u64, u64)> {
    let (received, sent) = value.split_once('/')?;
    Some((parse_size(received.trim())?, parse_size(sent.trim())?))
}

/// Convert common SI/IEC units properly, avoiding the tendency to misinterpret unknown units as bytes.
pub(super) fn parse_size(value: &str) -> Option<u64> {
    let split = value.find(|character: char| !(character.is_ascii_digit() || character == '.'))?;
    let number = value[..split].parse::<f64>().ok()?;
    let multiplier = match value[split..].trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" | "kib" => 1024.0,
        "mb" | "mib" => 1024.0_f64.powi(2),
        "gb" | "gib" => 1024.0_f64.powi(3),
        "tb" | "tib" => 1024.0_f64.powi(4),
        _ => return None,
    };
    let bytes = number * multiplier;
    (bytes.is_finite() && bytes >= 0.0 && bytes <= u64::MAX as f64).then_some(bytes as u64)
}

/// The field names in the container stats JSON format may differ in case sensitivity depending on the version of Docker/Podman used. However, we have made efforts to ensure that these fields are compatible with both versions.
pub(super) fn json_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    })
}

/// The values of sysinfo are uniformly limited to a finite set of available options. A value of zero indicates an unavailable memory capacity, rather than indicating imprecise data.
pub(super) fn finite_percent(value: f32) -> Option<f64> {
    (value.is_finite() && (0.0..=100.0).contains(&value)).then_some(value as f64)
}

/// For zero-capacity states that cannot be distinguished, it’s better to set them to None. This prevents the UI from displaying “no swap” or unreadable capacity as if it were actually zero.
pub(super) fn positive(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

/// The output of empty commands will not be written into the snapshot as host names or system information.
pub(super) fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Domain time is stored in Unix milliseconds. The system’s clock uses zero as the baseline when measuring time since the epoch.
pub(super) fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

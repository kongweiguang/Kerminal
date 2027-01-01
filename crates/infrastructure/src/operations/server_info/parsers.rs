//! 远程 Linux 与容器资源输出解析与快照构建纯函数。
//!
//! 保持解析逻辑与连接复用/调度解耦，便于单元测试直接覆盖边界格式与单位换算。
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

/// 校验合并脚本中的必需命令退出码；非零退出按 `RemoteExit` 传播以保留既有错误契约。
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

/// 为当前网卡列表构造占位未知速率（None），绝不伪造零速率。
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

/// 利用首帧脚本内前后两次 `/proc/uptime` 精确时间差与 `/proc/net/dev` 计数推导首屏实时网速。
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

/// 检测两帧 aggregate CPU 总 tick 是否发生倒退（如远端主机重启）。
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

/// 未执行的分区明确保留 NotSampled，避免空列表被误认为设备不存在。
pub(super) fn probe_status_for_tier(sampled: bool) -> ServerInfoProbeStatus {
    if sampled {
        ServerInfoProbeStatus::Available
    } else {
        ServerInfoProbeStatus::NotSampled
    }
}

/// 把诊断 GPU 契约投影到运维快照，保留平台共有字段且不伪造功耗数据。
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

/// 将诊断探针错误压缩成 UI 可解释原因，不暴露本机命令、路径或底层错误文本。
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

/// 非监控层级返回带显式目标的空投影，不发出无关容器 runtime 命令。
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

/// 保留 uname 的 Linux 平台校验，并单独解析发行版展示名，缺失时由调用方回退到 Linux。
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

/// 解析 `/proc/uptime` 首列有限非负秒数，供 uptime 整数投影与首帧精确时间差共用。
///
/// @author kongweiguang
pub(super) fn parse_linux_uptime_f64(output: &str) -> Option<f64> {
    let seconds = output.split_whitespace().next()?.parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

/// Linux `/proc/uptime` 首列允许小数秒；拒绝负数、非有限值和损坏文本，避免把未知伪装成零。
///
/// @author kongweiguang
pub(super) fn parse_linux_uptime(output: &str) -> Option<u64> {
    parse_linux_uptime_f64(output).map(|seconds| seconds.floor() as u64)
}

/// 单条命令输出设有上限，资源列表过大时返回错误而不是解析截断内容。
pub(super) fn append_limited(output: &mut Vec<u8>, bytes: Vec<u8>) -> AppResult<()> {
    if output.len().saturating_add(bytes.len()) > REMOTE_COMMAND_LIMIT {
        return Err(AppError::infrastructure("远程资源探针输出超过读取上限"));
    }
    output.extend_from_slice(&bytes);
    Ok(())
}

/// 从轻量 `/proc/cpuinfo` 片段提取 CPU 型号，兼容 x86(`model name`) 与 ARM(`Hardware`/`Processor`)。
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

/// 基于已解析的两帧 `/proc/stat` tick 向量计算总 CPU 与各核使用率，供跨帧差分和首帧双采共用。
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

/// 解析 aggregate 与 per-core CPU tick；第一项必须为 aggregate cpu 行。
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

/// 以 busy/total tick 差计算百分比；采用 u128 累加防止异常大计数触发溢出 panic 或静默回绕。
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

/// 将 Linux meminfo 的 KiB 单位统一换算为字节；Cached 是可选观测，缺失时不推算。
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

/// 解析 Linux df -Pk 的空间字段；忽略前导空行，磁盘标签可带空格因此从行尾读取数值列。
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

/// `/proc/net/dev` 固定列序，忽略前导空行与两行表头，保留每个网卡累计计数以供速率计算。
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

/// ps 状态列用于精确计数正在运行的进程；RSS 从 KiB 换算为字节并限制明细数量。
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

/// 百分比字段接受 Docker CLI 的带百分号格式，并拒绝无穷或超范围值。
pub(super) fn parse_percent(value: &str) -> Option<f64> {
    let percent = value.trim().trim_end_matches('%').parse::<f64>().ok()?;
    (percent.is_finite() && (0.0..=100.0).contains(&percent)).then_some(percent)
}

/// Docker 的人类可读内存值转为字节；单位缺失或格式不明时返回空值。
pub(super) fn parse_memory_usage(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (used, total) = value.split_once('/')?;
    Some((parse_size(used.trim()), parse_size(total.trim())))
}

/// Docker/Podman 的 NetIO 顺序为接收和发送累计字节；只在两项单位都能解析时输出。
pub(super) fn parse_network_io(value: &str) -> Option<(u64, u64)> {
    let (received, sent) = value.split_once('/')?;
    Some((parse_size(received.trim())?, parse_size(sent.trim())?))
}

/// 转换常见 SI/IEC 单位，避免把未识别单位猜成字节。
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

/// 容器 stats JSON 中字段名随 Docker/Podman 版本存在大小写差异，集中兼容两者。
pub(super) fn json_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    })
}

/// sysinfo 的数值统一为 finite 可用值，零内存容量表示 unavailable 而非伪精确数据。
pub(super) fn finite_percent(value: f32) -> Option<f64> {
    (value.is_finite() && (0.0..=100.0).contains(&value)).then_some(value as f64)
}

/// 无法区分的零容量保持 None，避免 UI 将无 swap 或不可读容量显示成真实零。
pub(super) fn positive(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

/// 空白命令输出不作为主机名或系统信息写入快照。
pub(super) fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// 领域时间以 Unix 毫秒保存，系统时钟早于 epoch 时明确使用零基线。
pub(super) fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

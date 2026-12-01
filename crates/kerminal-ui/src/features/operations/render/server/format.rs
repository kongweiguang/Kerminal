//! 服务器信息与系统监控的纯格式化、排序、筛选与状态文案投影。
//!
//! @author kongweiguang

use super::super::super::ServerInfoRefreshInterval;
use super::super::super::state::{
    SectionPhase, SectionState, ServerInfoMetricSample, ServerInfoPanel, ServerNetworkFilter,
    ServerNetworkRole,
};
use super::super::localized_text;
use crate::theme::ThemeTokens;
use gpui_kit::{Hsla, IntoElement, SharedString, div, prelude::*};
use kerminal_domain::identity::HostId;
use kerminal_domain::operations::{
    ContainerRuntime, DiskSnapshot, MemorySnapshot, ProcessSnapshot, ServerInfoProbeFailure,
    ServerInfoProbeStatus, ServerInfoSnapshot, ServerInfoTarget,
};
use std::collections::HashMap;

pub(super) const SERVER_PROCESS_DEFAULT_LIMIT: usize = 8;
pub(super) const SERVER_PROCESS_EXPANDED_LIMIT: usize = 25;
pub(super) const SERVER_NETWORK_DISPLAY_LIMIT: usize = 6;

/// 进程排序只影响当前投影；CPU 是传统默认顺序，内存列可随时恢复原排序。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ServerProcessSort {
    #[default]
    Cpu,
    Memory,
}

/// 已有快照时绝不在页头与正文之间挂载额外反馈条，彻底消除正文 Y 坐标跳动；
/// 仅在尚无快照时渲染正文空态或错误态。
///
/// @author kongweiguang
pub(super) fn should_render_server_feedback<T>(state: &SectionState<T>) -> bool {
    state.data().is_none()
}

/// 页头始终提供当前服务器的刷新入口；无目标或显式前台采集中时禁用以防重入，
/// 后台静默轮询不禁用刷新按钮，允许用户随时立即手动刷新。
///
/// @author kongweiguang
pub(super) fn server_refresh_disabled(
    phase: SectionPhase,
    target_available: bool,
    background_refreshing: bool,
) -> bool {
    !target_available || (phase == SectionPhase::Loading && !background_refreshing)
}

/// 采样状态文案原地显示在页头固定状态槽；后台静默轮询不把“实时采集中”闪成“正在采集”，
/// 已有快照遇到失败或取消时明确切为“采样失败”/“已取消”，连续失败熔断后显示“连续失败已暂停”。
///
/// @author kongweiguang
pub(super) fn server_sampling_status(
    phase: SectionPhase,
    interval: ServerInfoRefreshInterval,
    background_refreshing: bool,
    paused_after_failures: bool,
) -> SharedString {
    if background_refreshing && phase == SectionPhase::Loading {
        return if interval == ServerInfoRefreshInterval::Manual {
            crate::locale::text("自动采集已暂停", "Automatic sampling paused")
        } else {
            crate::locale::text("实时采集中", "Live sampling")
        };
    }
    match phase {
        SectionPhase::Ready if interval == ServerInfoRefreshInterval::Manual => {
            crate::locale::text("自动采集已暂停", "Automatic sampling paused")
        }
        SectionPhase::Ready => crate::locale::text("实时采集中", "Live sampling"),
        SectionPhase::Loading => crate::locale::text("正在采集", "Sampling"),
        SectionPhase::Failed if paused_after_failures => {
            crate::locale::text("连续失败已暂停", "Paused after failures")
        }
        SectionPhase::Failed => crate::locale::text("采样失败", "Sampling failed"),
        SectionPhase::Cancelled if paused_after_failures => {
            crate::locale::text("连续失败已暂停", "Paused after failures")
        }
        SectionPhase::Cancelled => crate::locale::text("已取消", "Cancelled"),
        SectionPhase::NotLoaded => crate::locale::text("等待首次采样", "Waiting for first sample"),
    }
}

/// 健康点沿用语义色阶；后台静默刷新保持既有状态色，连续失败熔断使用暂停语义色。
///
/// @author kongweiguang
pub(super) fn server_sampling_color(
    theme: ThemeTokens,
    phase: SectionPhase,
    interval: ServerInfoRefreshInterval,
    background_refreshing: bool,
    paused_after_failures: bool,
) -> Hsla {
    if background_refreshing && phase == SectionPhase::Loading {
        return if interval == ServerInfoRefreshInterval::Manual {
            theme.monitor_paused
        } else {
            theme.monitor_live
        };
    }
    match phase {
        SectionPhase::Ready if interval == ServerInfoRefreshInterval::Manual => {
            theme.monitor_paused
        }
        SectionPhase::Ready => theme.monitor_live,
        SectionPhase::Failed if paused_after_failures => theme.monitor_paused,
        SectionPhase::Failed => theme.monitor_error,
        SectionPhase::Cancelled => theme.monitor_paused,
        SectionPhase::Loading | SectionPhase::NotLoaded => theme.muted,
    }
}

/// 页头固定状态槽的 Tooltip：失败与取消附脱敏可读原因与重试提示，熔断暂停时说明已停止自动建连。
///
/// @author kongweiguang
pub(super) fn server_header_status_tooltip(
    phase: SectionPhase,
    interval: ServerInfoRefreshInterval,
    target_available: bool,
    error: Option<&str>,
    sampled_at_unix_ms: Option<u64>,
    background_refreshing: bool,
    paused_after_failures: bool,
) -> SharedString {
    if !target_available {
        return crate::locale::text(
            "当前目标不可用；请选择 SSH 主机或切回有效终端。",
            "Current target unavailable; select an SSH host or switch to an active terminal.",
        );
    }
    let timestamp = server_timestamp_label(sampled_at_unix_ms);
    match phase {
        SectionPhase::Failed if paused_after_failures => {
            match error.map(str::trim).filter(|text| !text.is_empty()) {
                Some(reason) => crate::locale::text(
                    format!("采样失败：{reason}；连续失败已暂停自动采样，点击刷新按钮恢复"),
                    format!(
                        "Sampling failed: {reason}; automatic sampling paused after repeated failures, click refresh to resume"
                    ),
                ),
                None => crate::locale::text(
                    "连续采样失败已暂停自动刷新，避免重复建连；点击刷新按钮恢复。",
                    "Automatic sampling paused after repeated failures to avoid reconnect bursts. Click refresh to resume.",
                ),
            }
        }
        SectionPhase::Failed => match error.map(str::trim).filter(|text| !text.is_empty()) {
            Some(reason) => crate::locale::text(
                format!("采样失败：{reason}（点击刷新按钮重试）"),
                format!("Sampling failed: {reason} (click refresh to retry)"),
            ),
            None => crate::locale::text(
                "最近一次采样失败，点击刷新按钮重试。",
                "Last sample failed. Click refresh to retry.",
            ),
        },
        SectionPhase::Cancelled if paused_after_failures => crate::locale::text(
            "连续采样失败已暂停自动刷新，避免重复建连；点击刷新按钮恢复。",
            "Automatic sampling paused after repeated failures to avoid reconnect bursts. Click refresh to resume.",
        ),
        SectionPhase::Cancelled => crate::locale::text(
            "采样已取消，点击刷新按钮重试。",
            "Sampling cancelled. Click refresh to retry.",
        ),
        _ => {
            let status = server_sampling_status(
                phase,
                interval,
                background_refreshing,
                paused_after_failures,
            );
            if sampled_at_unix_ms.is_some() {
                crate::locale::text(
                    format!("{status} · 更新于 {timestamp}"),
                    format!("{status} · Updated {timestamp}"),
                )
            } else {
                status
            }
        }
    }
}

/// 页头主标题优先直接展示保存连接名或采集到的主机名，不再用“远程服务器”等泛化标题浪费纵深。
///
/// @author kongweiguang
pub(super) fn server_header_primary_title(
    target: &ServerInfoTarget,
    snapshot: Option<&ServerInfoSnapshot>,
    host_display_names: &HashMap<HostId, SharedString>,
    host_subtitles: &HashMap<HostId, SharedString>,
    target_available: bool,
) -> SharedString {
    if !target_available && snapshot.is_none() {
        return crate::locale::text("系统监控", "System monitor");
    }
    let effective_target = if target_available {
        target
    } else {
        snapshot.map_or(target, |item| &item.target)
    };
    let snapshot_hostname = snapshot
        .and_then(|item| item.hostname.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty());
    match effective_target {
        ServerInfoTarget::Local => snapshot_hostname.map_or_else(
            || crate::locale::text("本机", "Local machine"),
            |name| SharedString::from(name.to_owned()),
        ),
        ServerInfoTarget::Ssh { host_id } => {
            if let Some(saved) = saved_host_display_name(host_id, host_display_names) {
                return SharedString::from(saved.to_owned());
            }
            if let Some(hostname) = snapshot_hostname {
                return SharedString::from(hostname.to_owned());
            }
            if let Some(endpoint) = host_subtitles
                .get(host_id)
                .map(SharedString::as_ref)
                .map(str::trim)
                .filter(|subtitle| !subtitle.is_empty())
                .map(server_ssh_endpoint_subtitle)
            {
                return SharedString::from(endpoint.to_owned());
            }
            SharedString::from(server_target_label(effective_target, None))
        }
        ServerInfoTarget::Container { host_id, .. } => {
            let display_name = host_id
                .as_ref()
                .and_then(|id| saved_host_display_name(id, host_display_names));
            SharedString::from(server_target_label(effective_target, display_name))
        }
    }
}

/// 页头标题的悬停提示汇总目标类型、端点与主机 ID，压缩页头后仍保持完整可核对信息。
///
/// @author kongweiguang
pub(super) fn server_header_target_tooltip(
    target: &ServerInfoTarget,
    snapshot: Option<&ServerInfoSnapshot>,
    host_display_names: &HashMap<HostId, SharedString>,
    host_subtitles: &HashMap<HostId, SharedString>,
    target_available: bool,
) -> SharedString {
    if !target_available && snapshot.is_none() {
        return crate::locale::text(
            "无明确目标 · 请选择 SSH 主机或恢复当前终端",
            "No explicit target · select an SSH host or restore the current terminal",
        );
    }
    let effective_target = if target_available {
        target
    } else {
        snapshot.map_or(target, |item| &item.target)
    };
    let host_id = server_target_host_id(effective_target);
    let display_name = host_id.and_then(|id| saved_host_display_name(id, host_display_names));
    let fallback = server_target_label(effective_target, display_name);
    let endpoint = server_target_subtitle(effective_target, host_subtitles, &fallback);
    let kind = server_page_title(effective_target);
    let mut parts = vec![format!("{kind} · {endpoint}")];
    if let Some(hostname) = snapshot
        .and_then(|item| item.hostname.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != endpoint)
    {
        parts.push(
            crate::locale::text(
                format!("主机名：{hostname}"),
                format!("Hostname: {hostname}"),
            )
            .to_string(),
        );
    }
    if let Some(host_id) = host_id {
        parts.push(
            crate::locale::text(
                format!("主机 ID：{}", host_id.as_str()),
                format!("Host ID: {}", host_id.as_str()),
            )
            .to_string(),
        );
    }
    if !target_available {
        parts.push(localized_text(
            "最近快照（当前目标不可用）",
            "Last snapshot (target unavailable)",
        ));
    }
    SharedString::from(parts.join(" · "))
}

/// 服务器页只负责页面几何和窄栏摊平，阅读底色由内部卡片绘制，避免外壳再次叠色。
///
/// @author kongweiguang
pub(super) fn server_section_page(
    content: impl IntoElement,
    _theme: ThemeTokens,
    compact: bool,
    fixed: bool,
) -> impl IntoElement {
    let flattened = super::super::is_fixed_compact_operations_panel(compact, fixed);
    let mut page = div().w_full().flex().flex_col().gap_2();
    if !flattened {
        page = page
            .when(compact, |page| page.gap_1().p_2())
            .when(!compact, |page| page.p_3())
            .rounded_md();
    }
    page.child(content)
}

/// 概览折叠系统卡的标题摘要：优先操作系统名，缺失时退回架构或短横线。
///
/// @author kongweiguang
pub(super) fn server_system_summary(snapshot: &ServerInfoSnapshot) -> String {
    if let Some(os) = snapshot
        .operating_system
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return os.to_owned();
    }
    if let Some(arch) = snapshot
        .architecture
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return arch.to_owned();
    }
    "—".to_owned()
}

/// CPU 概览卡片的 1m / 5m 负载副标；仅在存在有效有限值时拼接，不伪造零负载。
///
/// @author kongweiguang
pub(super) fn server_load_pair_label(values: &[f64]) -> String {
    let valid = values
        .iter()
        .copied()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .take(2)
        .map(|value| format!("{value:.2}"))
        .collect::<Vec<_>>();
    if valid.is_empty() {
        "—".to_owned()
    } else {
        valid.join(" / ")
    }
}

/// 网络趋势右上角的峰值标尺文本；尚无有效观测时返回短横线占位以维持两列等高对齐。
///
/// @author kongweiguang
pub(super) fn network_peak_label(samples: &[ServerInfoMetricSample]) -> String {
    let peak = samples
        .iter()
        .filter_map(|sample| sample.value)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .reduce(f64::max);
    match peak {
        Some(value) => crate::locale::text(
            format!("峰值 {}", server_rate_label(Some(value))),
            format!("Peak {}", server_rate_label(Some(value))),
        )
        .to_string(),
        None => "—".to_owned(),
    }
}

/// 将 uptime 秒数压成一行可扫读时长；不推导开机时间或使用本机时区。
///
/// @author kongweiguang
pub(super) fn server_uptime_label(seconds: Option<u64>) -> String {
    let Some(seconds) = seconds else {
        return "—".to_owned();
    };
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        crate::locale::text(
            format!("{days} 天 {hours} 小时"),
            format!("{days}d {hours}h"),
        )
        .to_string()
    } else if hours > 0 {
        crate::locale::text(
            format!("{hours} 小时 {minutes} 分钟"),
            format!("{hours}h {minutes}m"),
        )
        .to_string()
    } else if minutes > 0 {
        crate::locale::text(format!("{minutes} 分钟"), format!("{minutes}m")).to_string()
    } else {
        crate::locale::text(format!("{seconds} 秒"), format!("{seconds}s")).to_string()
    }
}

/// Used/total 缺失或自相矛盾时不推算百分比，只有同一快照的有效容量对参与计算。
///
/// @author kongweiguang
pub(super) fn server_memory_percent(memory: &MemorySnapshot) -> Option<f64> {
    let total = memory.total_bytes.filter(|total| *total > 0)?;
    let used = memory.used_bytes.or_else(|| {
        memory
            .available_bytes
            .filter(|available| *available <= total)
            .map(|available| total - available)
    })?;
    (used <= total).then(|| used as f64 / total as f64 * 100.0)
}

/// 根分区百分比优先用已用量，缺失时才由同一挂载点的总量与可用量推导。
///
/// @author kongweiguang
pub(super) fn server_disk_percent(disk: &DiskSnapshot) -> Option<f64> {
    let total = disk.total_bytes.filter(|total| *total > 0)?;
    let used = disk.used_bytes.or_else(|| {
        disk.available_bytes
            .filter(|available| *available <= total)
            .map(|available| total - available)
    })?;
    (used <= total).then(|| used as f64 / total as f64 * 100.0)
}

/// 只将 POSIX 根挂载或 Windows 驱动器根视为根分区，避免把首个任意挂载误标为系统盘。
///
/// @author kongweiguang
pub(super) fn server_root_disk(disks: &[DiskSnapshot]) -> Option<&DiskSnapshot> {
    disks.iter().find(|disk| {
        let mount = disk.mount.as_str();
        mount == "/"
            || mount == "\\"
            || (mount.len() == 3
                && mount.as_bytes()[0].is_ascii_alphabetic()
                && mount.as_bytes()[1] == b':'
                && matches!(mount.as_bytes()[2], b'/' | b'\\'))
    })
}

/// 用二进制单位展示人类可读容量，不在未知时借用 0 或其他采样层级的值。
///
/// @author kongweiguang
pub(super) fn server_bytes_label(value: Option<u64>) -> String {
    let Some(value) = value else {
        return "—".to_owned();
    };
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;
    if value >= TIB {
        format!("{:.1} TB", value as f64 / TIB as f64)
    } else if value >= GIB {
        format!("{:.1} GB", value as f64 / GIB as f64)
    } else if value >= MIB {
        format!("{:.1} MB", value as f64 / MIB as f64)
    } else if value >= KIB {
        format!("{:.1} KB", value as f64 / KIB as f64)
    } else {
        format!("{value} B")
    }
}

/// 网络速率沿用采样中占位和字节单位；非法读数保持未知，不伪装成有效速率。
///
/// @author kongweiguang
pub(super) fn server_rate_label(value: Option<f64>) -> String {
    let Some(value) = value else {
        return localized_text("采样中", "Sampling…");
    };
    if !value.is_finite() || value < 0.0 {
        return "—".to_owned();
    }
    if value >= 1_099_511_627_776.0 {
        format!("{:.1} TB/s", value / 1_099_511_627_776.0)
    } else if value >= 1_073_741_824.0 {
        format!("{:.1} GB/s", value / 1_073_741_824.0)
    } else if value >= 1_048_576.0 {
        format!("{:.1} MB/s", value / 1_048_576.0)
    } else if value >= 1024.0 {
        format!("{:.1} KB/s", value / 1024.0)
    } else {
        format!("{value:.0} B/s")
    }
}

/// 设备数只在探针成功且本次存在采样时间时输出，防止“未采样”被渲染成零张卡。
///
/// @author kongweiguang
pub(super) fn server_device_count_label(
    count: usize,
    unit_zh: &str,
    unit_en: &str,
    status: &ServerInfoProbeStatus,
    sampled_at_unix_ms: Option<u64>,
) -> String {
    if *status != ServerInfoProbeStatus::Available || sampled_at_unix_ms.is_none() {
        return probe_sample_label(status, sampled_at_unix_ms);
    }
    crate::locale::text(format!("{count} {unit_zh}"), format!("{count} {unit_en}")).to_string()
}

/// 简短接口角色名帮助用户理解筛选结果，同时保留原始系统接口名称。
///
/// @author kongweiguang
pub(super) fn network_role_label(role: ServerNetworkRole) -> String {
    match role {
        ServerNetworkRole::Bridge => localized_text("网桥", "Bridge"),
        ServerNetworkRole::Loopback => localized_text("回环", "Loopback"),
        ServerNetworkRole::Physical => localized_text("主要", "Primary"),
        ServerNetworkRole::Tunnel => localized_text("隧道", "Tunnel"),
        ServerNetworkRole::Virtual => localized_text("虚拟", "Virtual"),
    }
}

/// 可选进程读数按降序比较，未知或非有限值排在有效观测之后。
///
/// @author kongweiguang
pub(super) fn compare_server_processes(
    left: &ProcessSnapshot,
    right: &ProcessSnapshot,
    sort: ServerProcessSort,
) -> std::cmp::Ordering {
    let primary = match sort {
        ServerProcessSort::Cpu => compare_optional_cpu_desc(left.cpu_percent, right.cpu_percent),
        ServerProcessSort::Memory => {
            compare_optional_memory_desc(left.memory_bytes, right.memory_bytes)
        }
    };
    let secondary = match sort {
        ServerProcessSort::Cpu => {
            compare_optional_memory_desc(left.memory_bytes, right.memory_bytes)
        }
        ServerProcessSort::Memory => compare_optional_cpu_desc(left.cpu_percent, right.cpu_percent),
    };
    primary
        .then(secondary)
        .then_with(|| left.pid.cmp(&right.pid))
}

/// 先按当前选定列（CPU 或内存）对全量进程排序，再按展开态截断至前 8 条或前 25 条，
/// 避免高内存低 CPU 进程在按内存排序前就被 CPU 排名提前裁掉。
///
/// @author kongweiguang
pub(super) fn server_processes_for_display(
    processes: &[ProcessSnapshot],
    sort: ServerProcessSort,
    expanded: bool,
) -> Vec<ProcessSnapshot> {
    let limit = if expanded {
        SERVER_PROCESS_EXPANDED_LIMIT
    } else {
        SERVER_PROCESS_DEFAULT_LIMIT
    };
    let mut candidates = processes.to_vec();
    candidates.sort_by(|left, right| compare_server_processes(left, right, sort));
    candidates.truncate(limit);
    candidates
}

/// None 和坏 CPU 读数置后，读取值按从高到低排序以保持榜单可预测。
///
/// @author kongweiguang
fn compare_optional_cpu_desc(left: Option<f64>, right: Option<f64>) -> std::cmp::Ordering {
    match (
        left.filter(|value| value.is_finite() && *value >= 0.0),
        right.filter(|value| value.is_finite() && *value >= 0.0),
    ) {
        (Some(left), Some(right)) => right.total_cmp(&left),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// None 内存读数排在已采集值后面，避免用零参与资源排行。
///
/// @author kongweiguang
fn compare_optional_memory_desc(left: Option<u64>, right: Option<u64>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// 进程 CPU 可能超过 100%（多核并行），只拒绝负数和非有限采样。
///
/// @author kongweiguang
pub(super) fn server_process_percent(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map_or_else(|| "—".to_owned(), |value| format!("{value:.1}%"))
}

/// GPU 使用快照内带时间戳的可用探针读数；坏值、未采样或失败均保持未知而非零。
///
/// @author kongweiguang
pub(super) fn server_gpu_utilization(
    status: &ServerInfoProbeStatus,
    sampled_at_unix_ms: Option<u64>,
    readings: impl Iterator<Item = Option<f64>>,
) -> Option<f64> {
    if *status != ServerInfoProbeStatus::Available || sampled_at_unix_ms.is_none() {
        return None;
    }
    let readings = readings
        .filter_map(|value| {
            value.filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
        })
        .collect::<Vec<_>>();
    (!readings.is_empty()).then(|| readings.iter().sum::<f64>() / readings.len() as f64)
}

/// 百分比仅接受已验证的 0–100 读数；越界采样保持未知，不伪装成有效边界值。
///
/// @author kongweiguang
pub(super) fn percentage_label(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
        .map_or_else(|| "—".to_owned(), |value| format!("{value:.1}%"))
}

/// 网络曲线只从有效观测值推导量程；无观测时返回 None，由绘图层另取安全下界。
///
/// @author kongweiguang
pub(super) fn dynamic_rate_max(samples: &[ServerInfoMetricSample]) -> Option<f64> {
    samples
        .iter()
        .filter_map(|sample| sample.value)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .reduce(f64::max)
        .map(|maximum| if maximum <= 0.0 { 1.0 } else { maximum * 1.1 })
}

/// 探针状态与最后真实采样时间并列展示，区分未采样、无设备和采集失败。
///
/// @author kongweiguang
pub(super) fn probe_sample_label(
    status: &ServerInfoProbeStatus,
    sampled_at_unix_ms: Option<u64>,
) -> String {
    let label = match status {
        ServerInfoProbeStatus::NotSampled => {
            return localized_text("未采样", "Not sampled");
        }
        ServerInfoProbeStatus::Available => localized_text("采样正常", "Sampled"),
        ServerInfoProbeStatus::Unavailable(reason) => match reason {
            ServerInfoProbeFailure::Unsupported => localized_text("能力不支持", "Unsupported"),
            ServerInfoProbeFailure::NotFound => localized_text("命令或设备未发现", "Not found"),
            ServerInfoProbeFailure::PermissionDenied => {
                localized_text("权限不足", "Permission denied")
            }
            ServerInfoProbeFailure::TimedOut => localized_text("采样超时", "Timed out"),
            ServerInfoProbeFailure::CommandFailed => {
                localized_text("探针命令失败", "Probe command failed")
            }
            ServerInfoProbeFailure::InvalidData => {
                localized_text("返回数据无法解析", "Invalid probe data")
            }
        },
    };
    match sampled_at_unix_ms {
        Some(sampled_at) => format!("{label} · {}", sample_age_label(sampled_at)),
        None => label,
    }
}

/// 时间戳以相对时长呈现，慢速数据保留在界面时不会被误读为当前采样。
///
/// @author kongweiguang
fn sample_age_label(sampled_at_unix_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default();
    let seconds = now.saturating_sub(sampled_at_unix_ms) / 1_000;
    if seconds < 2 {
        localized_text("刚刚", "just now")
    } else if seconds < 60 {
        crate::locale::text(format!("{seconds} 秒前"), format!("{seconds}s ago")).to_string()
    } else if seconds < 3_600 {
        let minutes = seconds / 60;
        crate::locale::text(format!("{minutes} 分钟前"), format!("{minutes}m ago")).to_string()
    } else {
        let hours = seconds / 3_600;
        crate::locale::text(format!("{hours} 小时前"), format!("{hours}h ago")).to_string()
    }
}

/// 页头与悬停提示显示本地绝对采样时刻；超出 Chrono 可表示范围时回退为未知。
///
/// @author kongweiguang
pub(super) fn server_timestamp_label(sampled_at_unix_ms: Option<u64>) -> String {
    sampled_at_unix_ms
        .and_then(|timestamp| i64::try_from(timestamp).ok())
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
        .map(|timestamp| {
            timestamp
                .with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_owned())
}

/// 离开资源/进程页时恢复默认筛选与排序；在同页切换不丢弃用户选择。
///
/// @author kongweiguang
pub(super) fn server_panel_control_state(
    current: ServerInfoPanel,
    next: ServerInfoPanel,
    mut network_filter: ServerNetworkFilter,
    mut process_sort: ServerProcessSort,
) -> (ServerNetworkFilter, ServerProcessSort) {
    if current != next {
        match current {
            ServerInfoPanel::Overview => {}
            ServerInfoPanel::Resources => network_filter = ServerNetworkFilter::Primary,
            ServerInfoPanel::Processes => process_sort = ServerProcessSort::Cpu,
        }
    }
    (network_filter, process_sort)
}

/// 页面主标题显示已保存主机名；HostId 只作为缺名回退和辅助技术提示。
///
/// @author kongweiguang
pub(super) fn server_target_label(target: &ServerInfoTarget, host_name: Option<&str>) -> String {
    match target {
        ServerInfoTarget::Local => localized_text("本机", "Local machine"),
        ServerInfoTarget::Ssh { host_id } => host_name
            .map(str::to_owned)
            .unwrap_or_else(|| format!("SSH · {}", host_id.as_str())),
        ServerInfoTarget::Container {
            host_id,
            runtime,
            container_id,
        } => {
            let runtime = match runtime {
                ContainerRuntime::Docker => "Docker",
                ContainerRuntime::Podman => "Podman",
            };
            let host = host_id.as_ref().map_or_else(
                || localized_text("本机容器", "Local container"),
                |host_id| {
                    host_name
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("SSH · {}", host_id.as_str()))
                },
            );
            format!("{host} · {runtime} · {container_id}")
        }
    }
}

/// 目标副标题优先展示连接端点；缺少端点元数据时回退到已有名称，容器附加其精确范围。
///
/// @author kongweiguang
pub(super) fn server_target_subtitle(
    target: &ServerInfoTarget,
    host_subtitles: &HashMap<HostId, SharedString>,
    fallback: &str,
) -> String {
    match target {
        ServerInfoTarget::Local => fallback.to_owned(),
        ServerInfoTarget::Ssh { host_id } => host_subtitles
            .get(host_id)
            .map(SharedString::as_ref)
            .filter(|subtitle| !subtitle.trim().is_empty())
            .map(server_ssh_endpoint_subtitle)
            .map(str::to_owned)
            .unwrap_or_else(|| fallback.to_owned()),
        ServerInfoTarget::Container {
            host_id: Some(host_id),
            runtime,
            container_id,
        } => {
            let Some(host_subtitle) = host_subtitles
                .get(host_id)
                .map(SharedString::as_ref)
                .filter(|subtitle| !subtitle.trim().is_empty())
            else {
                return fallback.to_owned();
            };
            let runtime = match runtime {
                ContainerRuntime::Docker => "Docker",
                ContainerRuntime::Podman => "Podman",
            };
            format!("{host_subtitle} · {runtime} · {container_id}")
        }
        ServerInfoTarget::Container { host_id: None, .. } => fallback.to_owned(),
    }
}

/// SSH 页面只显示端点；协议名由页面类型表达，其他连接类型的摘要不在此处改写。
///
/// @author kongweiguang
pub(super) fn server_ssh_endpoint_subtitle(subtitle: &str) -> &str {
    subtitle.strip_suffix(" · SSH").unwrap_or(subtitle)
}

/// 只从精确目标提取 HostId 用于提示和辅助技术，不参与任何目标选择或操作 binding。
///
/// @author kongweiguang
pub(super) fn server_target_host_id(target: &ServerInfoTarget) -> Option<&HostId> {
    match target {
        ServerInfoTarget::Local => None,
        ServerInfoTarget::Ssh { host_id } => Some(host_id),
        ServerInfoTarget::Container { host_id, .. } => host_id.as_ref(),
    }
}

/// 保持用户可读主机名优先，同时在缺少目录投影时退回稳定 HostId。
///
/// @author kongweiguang
#[allow(dead_code, reason = "保留供运维兄弟渲染模块与单元测试复用")]
pub(in crate::features::operations::render) fn preferred_host_display_name<'a>(
    host_id: &'a HostId,
    names: &'a HashMap<HostId, SharedString>,
) -> &'a str {
    saved_host_display_name(host_id, names).unwrap_or_else(|| host_id.as_str())
}

/// 标题保留已保存名称原样；仅在名称缺省时退回协议与稳定 ID。
///
/// @author kongweiguang
pub(in crate::features::operations::render) fn operations_target_label(
    host_id: &HostId,
    names: &HashMap<HostId, SharedString>,
) -> String {
    saved_host_display_name(host_id, names)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("SSH · {}", host_id.as_str()))
}

/// 返回非空白的已保存主机名，不改写用户自定义前缀或空格。
///
/// @author kongweiguang
pub(super) fn saved_host_display_name<'a>(
    host_id: &HostId,
    names: &'a HashMap<HostId, SharedString>,
) -> Option<&'a str> {
    names
        .get(host_id)
        .map(SharedString::as_ref)
        .filter(|name| !name.trim().is_empty())
}

/// 按目标类型标出本机、远程主机或容器，避免把所有监控页都叫作同一泛化标题。
///
/// @author kongweiguang
pub(super) fn server_page_title(target: &ServerInfoTarget) -> SharedString {
    match target {
        ServerInfoTarget::Local => crate::locale::text("本机服务器", "Local server"),
        ServerInfoTarget::Ssh { .. } => crate::locale::text("远程服务器", "Remote server"),
        ServerInfoTarget::Container { .. } => crate::locale::text("容器服务器", "Container server"),
    }
}

/// 只保留进程总数/运行数信息；显式接收语言可避免摘要投影依赖全局 locale。
///
/// @author kongweiguang
pub(super) fn server_process_summary_label(
    process_count: Option<u64>,
    running_count: Option<u64>,
    language: crate::locale::UiLanguage,
) -> String {
    match (process_count, running_count) {
        (Some(total), Some(running)) => match language {
            crate::locale::UiLanguage::ZhCn => format!("{total} 个 / 运行 {running}"),
            crate::locale::UiLanguage::EnUs => format!("{total} total / {running} running"),
        },
        (Some(total), None) => match language {
            crate::locale::UiLanguage::ZhCn => format!("{total} 个"),
            crate::locale::UiLanguage::EnUs => total.to_string(),
        },
        (None, _) => "-".to_owned(),
    }
}

/// 生成 CPU load 文本时保留采集结果的精度且不将空数组解释成 0。
///
/// @author kongweiguang
pub(super) fn numeric_list(values: &[f64]) -> String {
    if values.is_empty() {
        "—".to_owned()
    } else {
        values
            .iter()
            .map(|value| format!("{value:.2}"))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// 已用/总量均按统一二进制单位格式化，不将未采集字段填成零。
///
/// @author kongweiguang
pub(super) fn memory_pair(used: Option<u64>, total: Option<u64>) -> String {
    format!(
        "{} / {}",
        server_bytes_label(used),
        server_bytes_label(total)
    )
}

/// 设备、磁盘等百分比只接受有限的 0–100 读数；进程 CPU 的多核语义单独处理。
///
/// @author kongweiguang
pub(super) fn percent(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
        .map_or_else(|| "—".to_owned(), |value| format!("{value:.1}%"))
}

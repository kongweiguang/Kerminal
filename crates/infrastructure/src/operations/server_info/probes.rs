//! Linux 合并探针脚本构造、分段解析、GPU/NPU 探针输出解析与稳定失败分类。
//!
//! @author kongweiguang

use std::collections::HashMap;

use kerminal_application::{AppError, PublicErrorCode};
use kerminal_domain::operations::{
    GpuSnapshot, NpuSnapshot, ServerInfoProbeFailure, ServerInfoProbeStatus,
};

pub(super) const SECTION_PREFIX: &str = "===KERMINAL_SI_";
pub(super) const SECTION_SUFFIX: &str = "===";

pub(super) const SEC_OS: &str = "OS";
pub(super) const SEC_IDENTITY: &str = "IDENTITY";
pub(super) const SEC_HOSTNAME: &str = "HOSTNAME";
pub(super) const SEC_CPUINFO: &str = "CPUINFO";
pub(super) const SEC_UPTIME: &str = "UPTIME";
pub(super) const SEC_UPTIME_BEFORE: &str = "UPTIME_BEFORE";
pub(super) const SEC_UPTIME_AFTER: &str = "UPTIME_AFTER";
pub(super) const SEC_LOADAVG: &str = "LOADAVG";
pub(super) const SEC_LOADAVG_RC: &str = "LOADAVG_RC";
pub(super) const SEC_MEMINFO: &str = "MEMINFO";
pub(super) const SEC_MEMINFO_RC: &str = "MEMINFO_RC";
pub(super) const SEC_STAT: &str = "STAT";
pub(super) const SEC_STAT_RC: &str = "STAT_RC";
pub(super) const SEC_STAT_BEFORE: &str = "STAT_BEFORE";
pub(super) const SEC_STAT_BEFORE_RC: &str = "STAT_BEFORE_RC";
pub(super) const SEC_STAT_AFTER: &str = "STAT_AFTER";
pub(super) const SEC_STAT_AFTER_RC: &str = "STAT_AFTER_RC";
pub(super) const SEC_NET_DEV: &str = "NET_DEV";
pub(super) const SEC_NET_DEV_RC: &str = "NET_DEV_RC";
pub(super) const SEC_NET_DEV_BEFORE: &str = "NET_DEV_BEFORE";
pub(super) const SEC_NET_DEV_AFTER: &str = "NET_DEV_AFTER";
pub(super) const SEC_NET_DEV_AFTER_RC: &str = "NET_DEV_AFTER_RC";
pub(super) const SEC_DISKS: &str = "DISKS";
pub(super) const SEC_DISKS_RC: &str = "DISKS_RC";
pub(super) const SEC_PROCESSES: &str = "PROCESSES";
pub(super) const SEC_PROCESSES_RC: &str = "PROCESSES_RC";
pub(super) const SEC_GPU_NVIDIA: &str = "GPU_NVIDIA";
pub(super) const SEC_GPU_NVIDIA_RC: &str = "GPU_NVIDIA_RC";
pub(super) const SEC_GPU_LSPCI: &str = "GPU_LSPCI";
pub(super) const SEC_GPU_LSPCI_RC: &str = "GPU_LSPCI_RC";
pub(super) const SEC_NPU: &str = "NPU";
pub(super) const SEC_NPU_RC: &str = "NPU_RC";

/// 控制 Slow/Full 脚本中哪些可选硬件探针需要实际执行；命中负缓存时直接跳过。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DeviceProbePlan {
    pub probe_nvidia: bool,
    pub probe_lspci: bool,
    pub probe_npu: bool,
}

impl Default for DeviceProbePlan {
    fn default() -> Self {
        Self {
            probe_nvidia: true,
            probe_lspci: true,
            probe_npu: true,
        }
    }
}

/// 描述一次 Linux SSH 单命令合并采集脚本应包含的分段与采样模式。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct LinuxProbeScriptOptions {
    pub collect_static: bool,
    pub collect_fast: bool,
    pub collect_slow: bool,
    /// 为 true 时在脚本内执行 `sleep 0.2` 并读取前后两帧 `/proc/stat` 与 `/proc/net/dev`；
    /// 为 false 时零 sleep 单次读取，由 Rust 侧与上一帧基线差分。
    pub inline_cpu_delta: bool,
    pub device_plan: DeviceProbePlan,
}

/// 描述一次可选硬件探测解析结果及应更新到负缓存的观测状态。
///
/// @author kongweiguang
#[derive(Debug, Default)]
pub(super) struct ParsedDeviceProbes {
    pub gpus: Vec<GpuSnapshot>,
    pub gpu_status: Option<ServerInfoProbeStatus>,
    pub npus: Vec<NpuSnapshot>,
    pub npu_status: Option<ServerInfoProbeStatus>,
    /// `Some(true)` 表示本次明确观测到 NotFound(127)，`Some(false)` 表示观测到存在或非 NotFound 错误，
    /// `None` 表示本次未执行该探针（沿用既有缓存）。
    pub nvidia_not_found: Option<bool>,
    pub lspci_not_found: Option<bool>,
    pub npu_not_found: Option<bool>,
}

/// 将单命令内捕获的退出码映射为稳定探针状态，兼容 GNU/BusyBox `timeout` 超时退出码。
///
/// @author kongweiguang
pub(super) fn probe_exit_status(code: i32) -> ServerInfoProbeStatus {
    let failure = match code {
        124 | 137 | 143 => ServerInfoProbeFailure::TimedOut,
        126 => ServerInfoProbeFailure::PermissionDenied,
        127 => ServerInfoProbeFailure::NotFound,
        _ => ServerInfoProbeFailure::CommandFailed,
    };
    ServerInfoProbeStatus::Unavailable(failure)
}

/// 仅将受支持的固定错误码投影给 UI，不把远端 stderr、设备路径或主机输入写入快照。
pub(super) fn failure_status(error: &AppError) -> ServerInfoProbeStatus {
    let failure = match error {
        AppError::RemoteExit { status: Some(126) } => ServerInfoProbeFailure::PermissionDenied,
        AppError::RemoteExit { status: Some(127) } => ServerInfoProbeFailure::NotFound,
        _ => match error.public_code() {
            PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
                ServerInfoProbeFailure::Unsupported
            }
            PublicErrorCode::NotFound => ServerInfoProbeFailure::NotFound,
            PublicErrorCode::Timeout => ServerInfoProbeFailure::TimedOut,
            PublicErrorCode::Invalid => ServerInfoProbeFailure::InvalidData,
            _ => ServerInfoProbeFailure::CommandFailed,
        },
    };
    ServerInfoProbeStatus::Unavailable(failure)
}

/// 构造单个 POSIX `sh` 脚本以在一次 SSH exec 中完成整个层级的 Linux 主机指标采集。
///
/// 非 Linux 主机在首段 `uname -s` 判定后即刻退出，避免误读 `/proc`；
/// 硬件可选探针先经 `command -v` 预检并配合 `timeout 4` 防止驱动挂死阻塞主监控数据。
///
/// @author kongweiguang
pub(super) fn build_linux_probe_script(options: LinuxProbeScriptOptions) -> String {
    let mut script = String::with_capacity(2048);
    script.push_str("_k_os=$(uname -s 2>/dev/null || true)\n");
    script.push_str("printf '===KERMINAL_SI_OS===\\n%s\\n' \"$_k_os\"\n");
    script.push_str("case \"$_k_os\" in\n  [Ll][Ii][Nn][Uu][Xx]) ;;\n  *) exit 0 ;;\nesac\n");

    if options.collect_static {
        append_static_sections(&mut script, true);
    }

    if options.collect_fast {
        script.push_str("printf '\\n===KERMINAL_SI_LOADAVG===\\n'\n");
        script.push_str("cat /proc/loadavg 2>/dev/null\n");
        script.push_str("_k_rc=$?\n");
        script.push_str("printf '\\n===KERMINAL_SI_LOADAVG_RC===\\n%s\\n' \"$_k_rc\"\n");

        script.push_str("printf '\\n===KERMINAL_SI_MEMINFO===\\n'\n");
        script.push_str("cat /proc/meminfo 2>/dev/null\n");
        script.push_str("_k_rc=$?\n");
        script.push_str("printf '\\n===KERMINAL_SI_MEMINFO_RC===\\n%s\\n' \"$_k_rc\"\n");

        if options.inline_cpu_delta {
            script.push_str("printf '\\n===KERMINAL_SI_UPTIME_BEFORE===\\n'\n");
            script.push_str("cat /proc/uptime 2>/dev/null || true\n");

            script.push_str("printf '\\n===KERMINAL_SI_STAT_BEFORE===\\n'\n");
            script.push_str("cat /proc/stat 2>/dev/null\n");
            script.push_str("_k_rc=$?\n");
            script.push_str("printf '\\n===KERMINAL_SI_STAT_BEFORE_RC===\\n%s\\n' \"$_k_rc\"\n");

            script.push_str("printf '\\n===KERMINAL_SI_NET_DEV_BEFORE===\\n'\n");
            script.push_str("cat /proc/net/dev 2>/dev/null\n");
            script.push_str("_k_rc=$?\n");
            script.push_str("printf '\\n===KERMINAL_SI_NET_DEV_BEFORE_RC===\\n%s\\n' \"$_k_rc\"\n");

            script.push_str("sleep 0.2 2>/dev/null || sleep 1\n");

            script.push_str("printf '\\n===KERMINAL_SI_UPTIME_AFTER===\\n'\n");
            script.push_str("cat /proc/uptime 2>/dev/null || true\n");

            script.push_str("printf '\\n===KERMINAL_SI_STAT_AFTER===\\n'\n");
            script.push_str("cat /proc/stat 2>/dev/null\n");
            script.push_str("_k_rc=$?\n");
            script.push_str("printf '\\n===KERMINAL_SI_STAT_AFTER_RC===\\n%s\\n' \"$_k_rc\"\n");

            script.push_str("printf '\\n===KERMINAL_SI_NET_DEV_AFTER===\\n'\n");
            script.push_str("cat /proc/net/dev 2>/dev/null\n");
            script.push_str("_k_rc=$?\n");
            script.push_str("printf '\\n===KERMINAL_SI_NET_DEV_AFTER_RC===\\n%s\\n' \"$_k_rc\"\n");
        } else {
            script.push_str("printf '\\n===KERMINAL_SI_UPTIME===\\n'\n");
            script.push_str("cat /proc/uptime 2>/dev/null || true\n");

            script.push_str("printf '\\n===KERMINAL_SI_STAT===\\n'\n");
            script.push_str("cat /proc/stat 2>/dev/null\n");
            script.push_str("_k_rc=$?\n");
            script.push_str("printf '\\n===KERMINAL_SI_STAT_RC===\\n%s\\n' \"$_k_rc\"\n");

            script.push_str("printf '\\n===KERMINAL_SI_NET_DEV===\\n'\n");
            script.push_str("cat /proc/net/dev 2>/dev/null\n");
            script.push_str("_k_rc=$?\n");
            script.push_str("printf '\\n===KERMINAL_SI_NET_DEV_RC===\\n%s\\n' \"$_k_rc\"\n");
        }
    }

    if options.collect_slow {
        append_slow_sections(&mut script, false, options.device_plan);
    }

    script.push_str("exit 0\n");
    script
}

/// 当检测到远端 `/proc/stat` tick 倒退（如主机重启）时，用单次轻量双采脚本立即恢复 CPU% 与基线。
///
/// @author kongweiguang
pub(super) fn build_linux_cpu_recovery_script() -> String {
    let mut script = String::with_capacity(384);
    script.push_str("printf '===KERMINAL_SI_STAT_BEFORE===\\n'\n");
    script.push_str("cat /proc/stat 2>/dev/null\n");
    script.push_str("_k_rc=$?\n");
    script.push_str("printf '\\n===KERMINAL_SI_STAT_BEFORE_RC===\\n%s\\n' \"$_k_rc\"\n");
    script.push_str("sleep 0.2 2>/dev/null || sleep 1\n");
    script.push_str("printf '\\n===KERMINAL_SI_STAT_AFTER===\\n'\n");
    script.push_str("cat /proc/stat 2>/dev/null\n");
    script.push_str("_k_rc=$?\n");
    script.push_str("printf '\\n===KERMINAL_SI_STAT_AFTER_RC===\\n%s\\n' \"$_k_rc\"\n");
    script.push_str("exit 0\n");
    script
}

/// 构造容器内单次 `sh -c` 合并探针脚本，将 Static 与 Slow 探针合并为 1 次 runtime exec。
///
/// 每个子探针独立上报退出码，容器缺少单个工具（如 `ps`、`df`、`nvidia-smi`）不会阻断其他字段。
///
/// @author kongweiguang
pub(super) fn build_container_detail_script(
    collect_static: bool,
    collect_slow: bool,
    device_plan: DeviceProbePlan,
) -> String {
    let mut script = String::with_capacity(1536);
    if collect_static {
        append_static_sections(&mut script, false);
    }
    if collect_slow {
        append_slow_sections(&mut script, true, device_plan);
    }
    script.push_str("exit 0\n");
    script
}

/// 追加静态系统标识、主机名与可选轻量 CPU 型号段，避免全量传输 `/proc/cpuinfo`。
///
/// @author kongweiguang
fn append_static_sections(script: &mut String, include_cpuinfo: bool) {
    script.push_str("printf '\\n===KERMINAL_SI_IDENTITY===\\n'\n");
    script.push_str("printf 'os='; uname -s 2>/dev/null || true\n");
    script.push_str("printf '\\narchitecture='; uname -m 2>/dev/null || true\n");
    script.push_str("printf '\\nkernel='; uname -r 2>/dev/null || true\n");
    script.push_str("printf '\\ndistribution='; if [ -r /etc/os-release ]; then sed -n 's/^PRETTY_NAME=//p' /etc/os-release | head -n 1; fi\n");
    script.push_str("printf '\\n'\n");

    script.push_str("printf '\\n===KERMINAL_SI_HOSTNAME===\\n'\n");
    script.push_str("hostname 2>/dev/null || cat /proc/sys/kernel/hostname 2>/dev/null || true\n");

    if include_cpuinfo {
        script.push_str("printf '\\n===KERMINAL_SI_CPUINFO===\\n'\n");
        script.push_str(
            "if [ -r /proc/cpuinfo ]; then grep -m1 -E '^(model name|Hardware|Processor)[[:space:]]*:' /proc/cpuinfo 2>/dev/null || sed -n '/^\\(model name\\|Hardware\\|Processor\\)/{p;q;}' /proc/cpuinfo 2>/dev/null || true; fi\n",
        );
    }
}

/// 追加磁盘、可选网卡（容器 Slow）、进程以及带 `command -v` 预检的 GPU/NPU 段。
///
/// @author kongweiguang
fn append_slow_sections(script: &mut String, include_net_dev: bool, device_plan: DeviceProbePlan) {
    script.push_str("printf '\\n===KERMINAL_SI_DISKS===\\n'\n");
    script.push_str("df -Pk 2>/dev/null\n");
    script.push_str("_k_rc=$?\n");
    script.push_str("printf '\\n===KERMINAL_SI_DISKS_RC===\\n%s\\n' \"$_k_rc\"\n");

    if include_net_dev {
        script.push_str("printf '\\n===KERMINAL_SI_NET_DEV===\\n'\n");
        script.push_str("cat /proc/net/dev 2>/dev/null\n");
        script.push_str("_k_rc=$?\n");
        script.push_str("printf '\\n===KERMINAL_SI_NET_DEV_RC===\\n%s\\n' \"$_k_rc\"\n");
    }

    script.push_str("printf '\\n===KERMINAL_SI_PROCESSES===\\n'\n");
    script.push_str("ps -eo pid=,stat=,%cpu=,%mem=,rss=,comm= 2>/dev/null\n");
    script.push_str("_k_rc=$?\n");
    script.push_str("printf '\\n===KERMINAL_SI_PROCESSES_RC===\\n%s\\n' \"$_k_rc\"\n");

    if device_plan.probe_nvidia || device_plan.probe_lspci || device_plan.probe_npu {
        script.push_str(
            "_k_to=\"\"\n_k_run() { if [ -z \"$_k_to\" ]; then if command -v timeout >/dev/null 2>&1 && timeout 1 true >/dev/null 2>&1; then _k_to=yes; else _k_to=no; fi; fi; if [ \"$_k_to\" = yes ]; then timeout 4 \"$@\"; else \"$@\"; fi; }\n",
        );
    }

    if device_plan.probe_nvidia {
        script.push_str(
            "if command -v nvidia-smi >/dev/null 2>&1; then\n  _k_nv=$(_k_run nvidia-smi --query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw --format=csv,noheader,nounits 2>/dev/null)\n  _k_nv_rc=$?\nelse\n  _k_nv=\"\"\n  _k_nv_rc=127\nfi\n",
        );
        script.push_str(
            "printf '\\n===KERMINAL_SI_GPU_NVIDIA===\\n%s\\n===KERMINAL_SI_GPU_NVIDIA_RC===\\n%s\\n' \"$_k_nv\" \"$_k_nv_rc\"\n",
        );
    }

    if device_plan.probe_lspci {
        if device_plan.probe_nvidia {
            script.push_str("if [ \"$_k_nv_rc\" -ne 0 ] || [ -z \"$_k_nv\" ]; then\n");
        }
        script.push_str("  printf '\\n===KERMINAL_SI_GPU_LSPCI===\\n'\n");
        script.push_str(
            "  if command -v lspci >/dev/null 2>&1; then _k_run lspci 2>/dev/null; _k_lspci_rc=$?; else _k_lspci_rc=127; fi\n",
        );
        script.push_str("  printf '\\n===KERMINAL_SI_GPU_LSPCI_RC===\\n%s\\n' \"$_k_lspci_rc\"\n");
        if device_plan.probe_nvidia {
            script.push_str("fi\n");
        }
    }

    if device_plan.probe_npu {
        script.push_str("printf '\\n===KERMINAL_SI_NPU===\\n'\n");
        script.push_str(
            "if command -v npu-smi >/dev/null 2>&1; then _k_run npu-smi info 2>/dev/null; _k_npu_rc=$?; else _k_npu_rc=127; fi\n",
        );
        script.push_str("printf '\\n===KERMINAL_SI_NPU_RC===\\n%s\\n' \"$_k_npu_rc\"\n");
    }
}

/// 按唯一边界标记 `===KERMINAL_SI_<NAME>===` 切分合并脚本输出，保留各段原始行内容。
///
/// 兼容 LF 与 CRLF 行尾；忽略首个标记前的噪音文本。
///
/// @author kongweiguang
pub(super) fn parse_script_sections(output: &str) -> HashMap<&str, String> {
    let mut sections: HashMap<&str, String> = HashMap::new();
    let mut current: Option<&str> = None;
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if let Some(name) = trimmed
            .strip_prefix(SECTION_PREFIX)
            .and_then(|rest| rest.strip_suffix(SECTION_SUFFIX))
            .filter(|name| !name.is_empty())
        {
            current = Some(name);
            sections.entry(name).or_default();
            continue;
        }
        if let Some(name) = current {
            let entry = sections.entry(name).or_default();
            if !entry.is_empty() {
                entry.push('\n');
            }
            entry.push_str(raw_line.trim_end_matches('\r'));
        }
    }
    sections
}

/// 读取脚本输出中某段的数字退出码；缺失或格式非法返回 None。
///
/// @author kongweiguang
pub(super) fn section_exit_code(sections: &HashMap<&str, String>, key: &str) -> Option<i32> {
    sections.get(key)?.trim().parse::<i32>().ok()
}

/// 从合并脚本输出中解析 GPU（nvidia-smi + lspci 回退）与 NPU 状态，并输出负缓存观测结果。
///
/// @author kongweiguang
pub(super) fn parse_script_device_probes(
    sections: &HashMap<&str, String>,
    plan: DeviceProbePlan,
) -> ParsedDeviceProbes {
    let mut parsed = ParsedDeviceProbes::default();

    // GPU：优先 nvidia-smi，缺失或无结果时按计划回退 lspci。
    let mut nvidia_status = ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);
    let mut gpus = Vec::new();
    let mut resolved_gpu_status =
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);

    if plan.probe_nvidia {
        let rc = section_exit_code(sections, SEC_GPU_NVIDIA_RC);
        match rc {
            Some(0) => {
                parsed.nvidia_not_found = Some(false);
                let raw = sections
                    .get(SEC_GPU_NVIDIA)
                    .map(String::as_str)
                    .unwrap_or("");
                match parse_nvidia_smi_csv(raw) {
                    Ok(found) if !found.is_empty() => {
                        gpus = found;
                        nvidia_status = ServerInfoProbeStatus::Available;
                        resolved_gpu_status = ServerInfoProbeStatus::Available;
                    }
                    Ok(_) => {
                        nvidia_status = ServerInfoProbeStatus::Available;
                        resolved_gpu_status = ServerInfoProbeStatus::Available;
                    }
                    Err(failure) => {
                        nvidia_status = ServerInfoProbeStatus::Unavailable(failure);
                        resolved_gpu_status = ServerInfoProbeStatus::Unavailable(failure);
                    }
                }
            }
            Some(127) => {
                parsed.nvidia_not_found = Some(true);
                nvidia_status =
                    ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);
                resolved_gpu_status = nvidia_status.clone();
            }
            Some(code) => {
                parsed.nvidia_not_found = Some(false);
                nvidia_status = probe_exit_status(code);
                resolved_gpu_status = nvidia_status.clone();
            }
            None => {
                nvidia_status =
                    ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
                resolved_gpu_status = nvidia_status.clone();
            }
        }
    }

    if gpus.is_empty()
        && !matches!(
            resolved_gpu_status,
            ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData)
        )
    {
        if plan.probe_lspci {
            if let Some(rc) = section_exit_code(sections, SEC_GPU_LSPCI_RC) {
                match rc {
                    0 => {
                        parsed.lspci_not_found = Some(false);
                        let raw = sections
                            .get(SEC_GPU_LSPCI)
                            .map(String::as_str)
                            .unwrap_or("");
                        gpus = parse_lspci_gpus(raw);
                        resolved_gpu_status = ServerInfoProbeStatus::Available;
                    }
                    127 => {
                        parsed.lspci_not_found = Some(true);
                        let lspci_status =
                            ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);
                        resolved_gpu_status =
                            merge_gpu_fallback_status(nvidia_status, lspci_status);
                    }
                    code => {
                        parsed.lspci_not_found = Some(false);
                        let lspci_status = probe_exit_status(code);
                        resolved_gpu_status =
                            merge_gpu_fallback_status(nvidia_status, lspci_status);
                    }
                }
            } else {
                let lspci_status =
                    ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
                resolved_gpu_status = merge_gpu_fallback_status(nvidia_status, lspci_status);
            }
        } else if !plan.probe_nvidia {
            resolved_gpu_status =
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);
        }
    }

    parsed.gpus = gpus;
    parsed.gpu_status = Some(resolved_gpu_status);

    // NPU：npu-smi info。
    if plan.probe_npu {
        let npu_status = match section_exit_code(sections, SEC_NPU_RC) {
            Some(0) => {
                parsed.npu_not_found = Some(false);
                let raw = sections.get(SEC_NPU).map(String::as_str).unwrap_or("");
                match parse_npu_smi_info(raw) {
                    Ok(npus) => {
                        parsed.npus = npus;
                        ServerInfoProbeStatus::Available
                    }
                    Err(failure) => ServerInfoProbeStatus::Unavailable(failure),
                }
            }
            Some(127) => {
                parsed.npu_not_found = Some(true);
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
            }
            Some(code) => {
                parsed.npu_not_found = Some(false);
                probe_exit_status(code)
            }
            None => ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData),
        };
        parsed.npu_status = Some(npu_status);
    } else {
        parsed.npu_status = Some(ServerInfoProbeStatus::Unavailable(
            ServerInfoProbeFailure::NotFound,
        ));
    }

    parsed
}

/// 当 nvidia-smi 遇到权限、超时或命令失败时保留更具体的错误分类，否则回落到 lspci 状态。
///
/// @author kongweiguang
fn merge_gpu_fallback_status(
    nvidia_status: ServerInfoProbeStatus,
    lspci_status: ServerInfoProbeStatus,
) -> ServerInfoProbeStatus {
    if matches!(
        nvidia_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::PermissionDenied)
            | ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::TimedOut)
            | ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::CommandFailed)
    ) {
        nvidia_status
    } else {
        lspci_status
    }
}

/// 将 nvidia-smi 的逗号分隔输出映射成可缺省的度量，不支持或 N/A 值保持未知。
pub(super) fn parse_nvidia_smi_csv(
    output: &str,
) -> Result<Vec<GpuSnapshot>, ServerInfoProbeFailure> {
    let mut gpus = Vec::new();
    for line in output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let fields: Vec<_> = line.split(',').map(str::trim).collect();
        if fields.len() < 6 || fields[0].is_empty() {
            return Err(ServerInfoProbeFailure::InvalidData);
        }
        let index = gpus.len();
        gpus.push(GpuSnapshot {
            id: index.to_string(),
            model: Some(fields[0].to_owned()),
            vendor: Some("NVIDIA".to_owned()),
            driver_version: optional_field(fields.get(1).copied()),
            memory_total_bytes: mib_field(fields.get(2).copied()),
            memory_used_bytes: mib_field(fields.get(3).copied()),
            utilization_percent: percent_field(fields.get(4).copied()),
            temperature_celsius: number_field(fields.get(5).copied()),
            power_watts: number_field(fields.get(6).copied()),
        });
    }
    Ok(gpus)
}

/// 从 lspci 的设备类别行提取 GPU 名称，回退探针只承诺设备识别、不伪造运行计量。
pub(super) fn parse_lspci_gpus(output: &str) -> Vec<GpuSnapshot> {
    output
        .lines()
        .filter_map(|line| {
            let normalized = line.to_ascii_lowercase();
            if ![
                "vga compatible controller",
                "3d controller",
                "display controller",
            ]
            .iter()
            .any(|kind| normalized.contains(kind))
            {
                return None;
            }
            let (_, model) = line.rsplit_once(": ")?;
            let model = model.trim();
            let vendor = if normalized.contains("nvidia") {
                Some("NVIDIA".to_owned())
            } else if normalized.contains("amd") || normalized.contains("ati") {
                Some("AMD".to_owned())
            } else if normalized.contains("intel") {
                Some("Intel".to_owned())
            } else {
                None
            };
            let id = line.split_whitespace().next()?.to_owned();
            (!model.is_empty()).then(|| GpuSnapshot {
                id,
                model: Some(model.to_owned()),
                vendor,
                driver_version: None,
                utilization_percent: None,
                memory_total_bytes: None,
                memory_used_bytes: None,
                temperature_celsius: None,
                power_watts: None,
            })
        })
        .collect()
}

/// 解析 npu-smi 的设备与后续 chip 行；格式未识别时报告 InvalidData 而不返回假空列表。
pub(super) fn parse_npu_smi_info(output: &str) -> Result<Vec<NpuSnapshot>, ServerInfoProbeFailure> {
    let mut devices = Vec::<NpuSnapshot>::new();
    let mut active_device = None;
    for line in output.lines() {
        let columns: Vec<_> = line.split('|').map(str::trim).collect();
        if columns.len() < 4 {
            continue;
        }
        let identity = columns[1];
        let health = columns[2];
        if is_npu_health(health) {
            let mut parts = identity.split_whitespace();
            let Some(device_id) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
                continue;
            };
            let model = parts.collect::<Vec<_>>().join(" ");
            let stats: Vec<_> = numeric_values(columns[3]).into_iter().collect();
            let mut device = NpuSnapshot {
                id: device_id.to_string(),
                model: (!model.is_empty()).then_some(model),
                chip_id: None,
                health: Some(health.to_owned()),
                aicore_percent: None,
                hbm_total_bytes: None,
                hbm_used_bytes: None,
                temperature_celsius: stats.get(1).copied(),
                power_watts: stats.first().copied(),
                bus_id: None,
            };
            if device.model.is_none() {
                device.health = None;
                continue;
            }
            devices.push(device);
            active_device = Some(devices.len() - 1);
            continue;
        }

        let Some(index) = active_device else {
            continue;
        };
        let Some(chip_id) = identity.parse::<u32>().ok() else {
            continue;
        };
        if columns[2].is_empty() {
            continue;
        }
        let device = &mut devices[index];
        device.chip_id = Some(chip_id);
        device.bus_id = Some(columns[2].to_owned());
        device.id = format!("{}:{chip_id}", device.id);
        let stats: Vec<_> = columns[3].split(',').map(str::trim).collect();
        device.aicore_percent = stats.first().and_then(|value| first_number(value));
        if let Some((used, total)) = stats.get(2).and_then(|value| number_pair(value)) {
            device.hbm_used_bytes = mib_bytes(used);
            device.hbm_total_bytes = mib_bytes(total);
        }
        active_device = None;
    }
    if devices.is_empty() && !output.trim().is_empty() {
        return Err(ServerInfoProbeFailure::InvalidData);
    }
    Ok(devices)
}

/// NPU 状态列使用 npu-smi 已知健康枚举，表头/分隔线不会被当作设备行。
fn is_npu_health(value: &str) -> bool {
    matches!(value, "OK" | "Warning" | "Alarm" | "Critical" | "UNKNOWN")
}

/// 解析人类可读计量中的数字片段；单位和标点不会被错误拼进浮点输入。
fn numeric_values(value: &str) -> Vec<f64> {
    value
        .split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .filter_map(|part| part.parse::<f64>().ok())
        .filter(|number| number.is_finite() && *number >= 0.0)
        .collect()
}

/// 从形如“已用 / 总量”的 NPU 内存字段读取两个非负数。
fn number_pair(value: &str) -> Option<(f64, f64)> {
    let mut values = numeric_values(value).into_iter();
    Some((values.next()?, values.next()?))
}

/// 从单个探针字段提取首个有限非负数。
fn first_number(value: &str) -> Option<f64> {
    numeric_values(value).into_iter().next()
}

/// 百分比只接受设备能表达的 0–100 区间。
fn percent_field(value: Option<&str>) -> Option<f64> {
    let value = first_number(value?)?;
    (value <= 100.0).then_some(value)
}

/// 转换 MiB 数值，范围或单位未知时保留 None。
fn mib_field(value: Option<&str>) -> Option<u64> {
    mib_bytes(first_number(value?)?)
}

/// 只转换有限、非负且未溢出的 MiB 数值。
fn mib_bytes(value: f64) -> Option<u64> {
    let bytes = value * 1024.0 * 1024.0;
    (bytes.is_finite() && bytes <= u64::MAX as f64).then_some(bytes as u64)
}

/// 解析温度或功耗字段；N/A、空值与非法范围仍以未知表示。
fn number_field(value: Option<&str>) -> Option<f64> {
    let number = first_number(value?)?;
    (number <= 100_000.0).then_some(number)
}

/// 仅将明确的 N/A/空值转换成 None，保留原始版本标签用于诊断展示。
fn optional_field(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (!value.is_empty()
        && !value.eq_ignore_ascii_case("n/a")
        && !value.eq_ignore_ascii_case("not supported"))
    .then(|| value.to_owned())
}

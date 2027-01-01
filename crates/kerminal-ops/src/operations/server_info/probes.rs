//! Linux probe script construction, segmented parsing, GPU/NPU probe output parsing, and stable failure classification.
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

/// Control which optional hardware probes in the Slow/Full script actually need to be executed; those that hit negative caches can be skipped directly.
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

/// Describe the segments and sampling patterns that should be included in a single-command collection script for Linux SSH.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct LinuxProbeScriptOptions {
    pub collect_static: bool,
    pub collect_fast: bool,
    pub collect_slow: bool,
    /// When set to true, `sleep 0.2` will be executed within the script, and `/proc/stat` and
    /// `/proc/net/dev` from the previous frame will be read. When set to false, only a single read
    /// will be performed after a short sleep period. The difference between the current frame and
    /// the previous frame is calculated by Rust.
    pub inline_cpu_delta: bool,
    pub device_plan: DeviceProbePlan,
}

/// Describe the results of optional hardware detection and analysis, as well as the observation states that need to be updated in the negative cache.
///
/// @author kongweiguang
#[derive(Debug, Default)]
pub(super) struct ParsedDeviceProbes {
    pub gpus: Vec<GpuSnapshot>,
    pub gpu_status: Option<ServerInfoProbeStatus>,
    pub npus: Vec<NpuSnapshot>,
    pub npu_status: Option<ServerInfoProbeStatus>,
    /// `Some(true)` indicates that a NotFound error (127) was explicitly observed this time.
    /// `Some(false)` indicates that a valid or non-NotFound error was detected. `None` indicates
    /// that this probe was not executed this time (continuing with the existing cache).
    pub nvidia_not_found: Option<bool>,
    pub lspci_not_found: Option<bool>,
    pub npu_not_found: Option<bool>,
}

/// Map the exit code captured within a single command to a stable probe state, compatible with the GNU/BusyBox `timeout` timeout exit code.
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

/// Only the supported fixed error codes are projected to the UI. The remote stderr, device paths, and host inputs are not written to the snapshot.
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

/// Create a single POSIX `sh` script to perform the collection of all Linux host metrics at once, through a single SSH exec.
///
/// Non-Linux hosts will exit immediately after the first `uname -s` determination, to avoid
/// misinterpretation `/proc`; optional hardware probes are pre-checked by `command -v` and
/// protected by `timeout 4` to prevent driver deadlocks and blocking of main monitoring data.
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

/// When a backtracking of `/proc/stat` ticks at the remote end is detected (e.g., due to a host reboot), a single lightweight recovery script can be used to restore the CPU utilization to its baseline value.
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

/// Construct a probe script for a single `sh -c` merge within the container. Combine the Static and Slow probes into one runtime execution.
///
/// Each probe independently reports the exit code. If a container lacks certain tools (such as `ps`, `df`, `nvidia-smi`), it will not block other fields.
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

/// Additional static system identifiers, host names, and optional lightweight CPU models are included to avoid full transmission of `/proc/cpuinfo`.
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

/// Additional disks, optional network cards (for containers), processes, and GPU/NPU segments with `command -v` pre-checking.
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

/// Split and merge the script output based on the unique boundary marker `===KERMINAL_SI_<NAME>===`. Keep the original line contents of each segment intact.
///
/// Supports both LF and CRLF line endings. Noise text before the first delimiter is ignored.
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

/// Read the numerical exit code specified in the script output. If the value is missing or incorrect, return None.
///
/// @author kongweiguang
pub(super) fn section_exit_code(sections: &HashMap<&str, String>, key: &str) -> Option<i32> {
    sections.get(key)?.trim().parse::<i32>().ok()
}

/// Parse the GPU (nvidia-smi + lspci fallback) and NPU status from the merged script output, and output the negative cache observation results.
///
/// @author kongweiguang
pub(super) fn parse_script_device_probes(
    sections: &HashMap<&str, String>,
    plan: DeviceProbePlan,
) -> ParsedDeviceProbes {
    let mut parsed = ParsedDeviceProbes::default();

    // GPU: Prioritize nvidia-smi. If it is missing or returns no results, then fall back to lspci as planned.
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

/// When nvidia-smi encounters permissions issues, timeouts, or command failures, it retains more specific error categories. Otherwise, it reverts to the lspci state.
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

/// Convert the comma-separated output from nvidia-smi into default values. Values that are not supported should be represented as “N/A”; unknown values should remain unmarked.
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

/// Extract the GPU name from the device category row of lspci. The fallback probe only guarantees device identification, without attempting to falsify performance metrics.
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

/// Parses the NPU-SMI format and identifies relevant devices and subsequent chip rows. If the format cannot be recognized, it reports InvalidData instead of returning an empty list.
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

/// The NPU status column uses the known health enumeration format defined in npu-smi. Header/splitters are not considered as part of the device row information.
fn is_npu_health(value: &str) -> bool {
    matches!(value, "OK" | "Warning" | "Alarm" | "Critical" | "UNKNOWN")
}

/// Parses numerical segments in human-readable formats; units and punctuation marks are prevented from being incorrectly incorporated into floating-point representations.
fn numeric_values(value: &str) -> Vec<f64> {
    value
        .split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .filter_map(|part| part.parse::<f64>().ok())
        .filter(|number| number.is_finite() && *number >= 0.0)
        .collect()
}

/// Read two non-negative values from the NPU memory field, in the format “Used / Total”.
fn number_pair(value: &str) -> Option<(f64, f64)> {
    let mut values = numeric_values(value).into_iter();
    Some((values.next()?, values.next()?))
}

/// Extract the first finite non-negative value from a single probe field.
fn first_number(value: &str) -> Option<f64> {
    numeric_values(value).into_iter().next()
}

/// The percentage should be within the range of 0 to 100, as determined by the device.
fn percent_field(value: Option<&str>) -> Option<f64> {
    let value = first_number(value?)?;
    (value <= 100.0).then_some(value)
}

/// Keep “None” if the value of MiB, range, or unit is unknown.
fn mib_field(value: Option<&str>) -> Option<u64> {
    mib_bytes(first_number(value?)?)
}

/// Only those MiB values that are finite, non-negative, and not exceeding the maximum allowed range will be converted.
fn mib_bytes(value: f64) -> Option<u64> {
    let bytes = value * 1024.0 * 1024.0;
    (bytes.is_finite() && bytes <= u64::MAX as f64).then_some(bytes as u64)
}

/// Parsing temperature or power consumption fields; values that are N/A, empty, or outside the valid range are still represented as “unknown”.
fn number_field(value: Option<&str>) -> Option<f64> {
    let number = first_number(value?)?;
    (number <= 100_000.0).then_some(number)
}

/// Only those cases where the value is clearly N/A or empty will be converted to None. The original version labels remain intact for diagnostic purposes.
fn optional_field(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (!value.is_empty()
        && !value.eq_ignore_ascii_case("n/a")
        && !value.eq_ignore_ascii_case("not supported"))
    .then(|| value.to_owned())
}

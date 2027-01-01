//! Container (Docker/Podman) resources statistics, including detailed information on layers within the container.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_application::{
    AppError, AppResult,
    operations::{
        CommandExecutionLimits, CommandExecutionTarget, CommandInvocation, ServerInfoTier,
    },
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ContainerRuntime, CpuSnapshot, MemorySnapshot, NetworkCounterSnapshot,
        ServerInfoProbeFailure, ServerInfoProbeStatus, ServerInfoSampleTimes, ServerInfoSnapshot,
        ServerInfoTarget,
    },
};
use tokio_util::sync::CancellationToken;

use super::SystemServerInfoCollector;
use super::parsers::{
    empty_snapshot, json_string, nonempty, parse_linux_disks, parse_linux_identity_output,
    parse_linux_network, parse_linux_processes, parse_memory_usage, parse_network_io,
    parse_percent, unix_time_ms, unknown_network_rates,
};
use super::probes::{
    DeviceProbePlan, ParsedDeviceProbes, SEC_DISKS, SEC_DISKS_RC, SEC_HOSTNAME, SEC_IDENTITY,
    SEC_NET_DEV, SEC_NET_DEV_RC, SEC_PROCESSES, SEC_PROCESSES_RC, build_container_detail_script,
    failure_status, parse_lspci_gpus, parse_npu_smi_info, parse_nvidia_smi_csv,
    parse_script_device_probes, parse_script_sections, probe_exit_status, section_exit_code,
};

const CONTAINER_COMMAND_LIMIT: usize = 256 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(6);

/// Bind the container commands to the appropriate identities, to prevent the parameters of the helper functions from being separated during the invocation chain.
struct ContainerCommandContext<'a> {
    host_id: Option<HostId>,
    runtime_program: &'a str,
    container_id: &'a str,
}

impl SystemServerInfoCollector {
    /// Stats and slow probe data within the container are read in layers; it is optional that probe failures do not affect the status of other resources.
    ///
    /// @author kongweiguang
    pub(super) async fn collect_container(
        &self,
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
        container_id: String,
        tier: ServerInfoTier,
        cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        let snapshot_target = ServerInfoTarget::Container {
            host_id: host_id.clone(),
            runtime,
            container_id: container_id.clone(),
        };
        let runtime_program = match runtime {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Podman => "podman",
        };
        if matches!(tier, ServerInfoTier::Slow | ServerInfoTier::Static) {
            let mut snapshot = empty_snapshot(snapshot_target);
            self.collect_container_details(
                ContainerCommandContext {
                    host_id,
                    runtime_program,
                    container_id: &container_id,
                },
                &mut snapshot,
                tier == ServerInfoTier::Static,
                tier == ServerInfoTier::Slow,
                cancel.clone(),
            )
            .await?;
            if tier == ServerInfoTier::Static
                && snapshot.sample_times.static_info_at_unix_ms.is_none()
            {
                return Err(AppError::unsupported(
                    "容器静态信息采样当前需要返回有效 Linux 系统标识",
                ));
            }
            snapshot.captured_at_unix_ms = unix_time_ms();
            return Ok(snapshot);
        }
        let target = match &host_id {
            Some(host_id) => CommandExecutionTarget::Host(host_id.clone()),
            None => CommandExecutionTarget::Local,
        };
        let result = self
            .commands
            .execute(
                target,
                CommandInvocation::new(
                    runtime_program,
                    vec![
                        "stats".into(),
                        "--no-stream".into(),
                        "--format".into(),
                        "{{json .}}".into(),
                        container_id.clone(),
                    ],
                ),
                CommandExecutionLimits {
                    timeout: COMMAND_TIMEOUT,
                    max_output_bytes: CONTAINER_COMMAND_LIMIT,
                },
                cancel.clone(),
            )
            .await?;
        if result.truncated {
            return Err(AppError::infrastructure("容器资源采样输出超过读取上限"));
        }
        if result.exit_code != Some(0) {
            return Err(AppError::remote_exit(result.exit_code));
        }
        let line = result
            .stdout
            .split(|byte| *byte == b'\n')
            .find(|line| !line.iter().all(u8::is_ascii_whitespace))
            .ok_or_else(|| AppError::not_found("容器资源采样结果为空"))?;
        let value: serde_json::Value = serde_json::from_slice(line)
            .map_err(|_| AppError::infrastructure("容器资源采样结果无法解析"))?;
        let cpu_percent =
            json_string(&value, &["CPUPerc", "cpuPercent"]).and_then(|value| parse_percent(&value));
        let (mut memory_used_bytes, memory_total_bytes) =
            json_string(&value, &["MemUsage", "memoryUsage"])
                .as_deref()
                .and_then(parse_memory_usage)
                .unwrap_or((None, None));
        let memory_percent = json_string(&value, &["MemPerc", "memoryPercent"])
            .and_then(|value| parse_percent(&value));
        if memory_used_bytes.is_none() {
            memory_used_bytes = memory_percent
                .zip(memory_total_bytes)
                .map(|(percent, total)| (total as f64 * percent / 100.0) as u64);
        }
        let memory = MemorySnapshot {
            total_bytes: memory_total_bytes,
            used_bytes: memory_used_bytes,
            available_bytes: memory_total_bytes
                .zip(memory_used_bytes)
                .map(|(total, used)| total.saturating_sub(used)),
            ..MemorySnapshot::default()
        };
        let process_count =
            json_string(&value, &["PIDs", "Pids", "pids"]).and_then(|value| value.parse().ok());
        let network_counters = json_string(&value, &["NetIO", "netIO", "networkIO"])
            .as_deref()
            .and_then(parse_network_io)
            .map(|(rx_bytes, tx_bytes)| {
                vec![NetworkCounterSnapshot {
                    name: "container".to_owned(),
                    rx_bytes,
                    tx_bytes,
                }]
            });
        let captured_at = unix_time_ms();
        let mut snapshot = ServerInfoSnapshot {
            target: snapshot_target,
            captured_at_unix_ms: captured_at,
            sample_times: ServerInfoSampleTimes {
                fast_at_unix_ms: Some(captured_at),
                ..ServerInfoSampleTimes::default()
            },
            uptime_seconds: None,
            hostname: None,
            operating_system: None,
            architecture: None,
            kernel: None,
            cpu: CpuSnapshot {
                usage_percent: cpu_percent,
                ..CpuSnapshot::default()
            },
            memory,
            disks: Vec::new(),
            network_counters: network_counters.clone().unwrap_or_default(),
            network_rates: unknown_network_rates(network_counters.as_deref().unwrap_or_default()),
            process_count,
            running_process_count: None,
            processes: Vec::new(),
            disk_probe_status: ServerInfoProbeStatus::NotSampled,
            network_probe_status: network_counters.map_or(
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData),
                |_| ServerInfoProbeStatus::Available,
            ),
            process_probe_status: process_count.map_or(
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData),
                |_| ServerInfoProbeStatus::Available,
            ),
            gpu_probe_status: ServerInfoProbeStatus::NotSampled,
            gpus: Vec::new(),
            npu_probe_status: ServerInfoProbeStatus::NotSampled,
            npus: Vec::new(),
        };
        if tier == ServerInfoTier::Full {
            self.collect_container_details(
                ContainerCommandContext {
                    host_id,
                    runtime_program,
                    container_id: &container_id,
                },
                &mut snapshot,
                true,
                true,
                cancel,
            )
            .await?;
        }
        Ok(snapshot)
    }

    /// Prioritize the collection of static and slow details of containers through a single `sh -c`
    /// merge script. If the container does not contain `sh` (NotFound), automatically fall back to
    /// the per-command `runtime exec` detection. This ensures that the failure of a single probe
    /// does not affect the fault tolerance of other fields.
    ///
    /// @author kongweiguang
    async fn collect_container_details(
        &self,
        command_context: ContainerCommandContext<'_>,
        snapshot: &mut ServerInfoSnapshot,
        collect_static: bool,
        collect_slow: bool,
        cancel: CancellationToken,
    ) -> AppResult<()> {
        let device_plan = if collect_slow {
            self.device_probe_cache.plan_for(&snapshot.target)
        } else {
            DeviceProbePlan {
                probe_nvidia: false,
                probe_lspci: false,
                probe_npu: false,
            }
        };
        let script = build_container_detail_script(collect_static, collect_slow, device_plan);
        let (script_output, script_status) = self
            .probe_container_command(
                command_context.host_id.clone(),
                command_context.runtime_program,
                command_context.container_id,
                "sh",
                vec!["-c".into(), script],
                cancel.clone(),
            )
            .await?;

        if let Some(output) = script_output {
            let sections = parse_script_sections(&output);
            if collect_static {
                if let Some(identity_output) = sections.get(SEC_IDENTITY) {
                    let (platform, distribution, architecture, kernel) =
                        parse_linux_identity_output(identity_output);
                    if platform
                        .as_deref()
                        .is_some_and(|platform| platform.eq_ignore_ascii_case("linux"))
                    {
                        snapshot.operating_system = distribution.or(platform);
                        snapshot.architecture = architecture;
                        snapshot.kernel = kernel;
                        snapshot.sample_times.static_info_at_unix_ms = Some(unix_time_ms());
                    }
                }
                snapshot.hostname = sections.get(SEC_HOSTNAME).cloned().and_then(nonempty);
            }
            if !collect_slow {
                return Ok(());
            }

            // Disk
            match section_exit_code(&sections, SEC_DISKS_RC) {
                Some(0) => {
                    let disk_text = sections.get(SEC_DISKS).map(String::as_str).unwrap_or("");
                    snapshot.disks = parse_linux_disks(disk_text);
                    snapshot.disk_probe_status = if snapshot.disks.is_empty() {
                        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData)
                    } else {
                        ServerInfoProbeStatus::Available
                    };
                }
                Some(code) => {
                    snapshot.disks.clear();
                    snapshot.disk_probe_status = probe_exit_status(code);
                }
                None => {
                    snapshot.disks.clear();
                    snapshot.disk_probe_status =
                        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
                }
            }

            // Network counters (Prefer using /proc/net/dev within the container. If reading the data fails, use the aggregated counts provided by stats instead.)
            match section_exit_code(&sections, SEC_NET_DEV_RC) {
                Some(0) => {
                    let net_text = sections.get(SEC_NET_DEV).map(String::as_str).unwrap_or("");
                    let counters = parse_linux_network(net_text);
                    if !counters.is_empty() {
                        snapshot.network_rates = unknown_network_rates(&counters);
                        snapshot.network_counters = counters;
                        snapshot.network_probe_status = ServerInfoProbeStatus::Available;
                    } else if snapshot.network_counters.is_empty() {
                        snapshot.network_probe_status =
                            ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
                    }
                }
                Some(code) => {
                    if snapshot.network_counters.is_empty() {
                        snapshot.network_probe_status = probe_exit_status(code);
                    }
                }
                None => {
                    if snapshot.network_counters.is_empty() {
                        snapshot.network_probe_status =
                            ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
                    }
                }
            }

            // processes
            match section_exit_code(&sections, SEC_PROCESSES_RC) {
                Some(0) => {
                    let ps_text = sections
                        .get(SEC_PROCESSES)
                        .map(String::as_str)
                        .unwrap_or("");
                    let (count, running, processes) = parse_linux_processes(ps_text);
                    snapshot.process_count = count;
                    snapshot.running_process_count = running;
                    snapshot.processes = processes;
                    snapshot.process_probe_status = count.map_or(
                        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData),
                        |_| ServerInfoProbeStatus::Available,
                    );
                }
                Some(code) => {
                    snapshot.process_probe_status = probe_exit_status(code);
                }
                None => {
                    snapshot.process_probe_status =
                        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
                }
            }

            // GPU / NPU
            let parsed_devices = parse_script_device_probes(&sections, device_plan);
            self.device_probe_cache
                .record(&snapshot.target, &parsed_devices);
            snapshot.gpus = parsed_devices.gpus;
            snapshot.gpu_probe_status = parsed_devices
                .gpu_status
                .unwrap_or(ServerInfoProbeStatus::NotSampled);
            snapshot.npus = parsed_devices.npus;
            snapshot.npu_probe_status = parsed_devices
                .npu_status
                .unwrap_or(ServerInfoProbeStatus::NotSampled);

            let sampled_at = unix_time_ms();
            snapshot.sample_times.slow_at_unix_ms = Some(sampled_at);
            snapshot.sample_times.gpu_at_unix_ms = Some(sampled_at);
            snapshot.sample_times.npu_at_unix_ms = Some(sampled_at);
            return Ok(());
        }

        // No distroless/simplified containers with `sh` available (127 NotFound, or those where
        // runc returns 126 PermissionDenied). It’s necessary to revert to a command-by-command
        // approach for argv detection, and try to retrieve any available fields.
        if matches!(
            script_status,
            ServerInfoProbeStatus::Unavailable(
                ServerInfoProbeFailure::NotFound | ServerInfoProbeFailure::PermissionDenied
            )
        ) {
            return self
                .collect_container_details_without_shell(
                    command_context,
                    snapshot,
                    collect_static,
                    collect_slow,
                    device_plan,
                    cancel,
                )
                .await;
        }

        if collect_slow {
            snapshot.disk_probe_status = script_status.clone();
            if snapshot.network_counters.is_empty() {
                snapshot.network_probe_status = script_status.clone();
            }
            snapshot.process_probe_status = script_status.clone();
            snapshot.gpu_probe_status = script_status.clone();
            snapshot.npu_probe_status = script_status;
            let sampled_at = unix_time_ms();
            snapshot.sample_times.slow_at_unix_ms = Some(sampled_at);
            snapshot.sample_times.gpu_at_unix_ms = Some(sampled_at);
            snapshot.sample_times.npu_at_unix_ms = Some(sampled_at);
        }
        Ok(())
    }

    /// Attempt to fix the argv probe for each container that does not contain `/bin/sh`, to ensure that fault tolerance does not deteriorate.
    ///
    /// @author kongweiguang
    async fn collect_container_details_without_shell(
        &self,
        command_context: ContainerCommandContext<'_>,
        snapshot: &mut ServerInfoSnapshot,
        collect_static: bool,
        collect_slow: bool,
        device_plan: DeviceProbePlan,
        cancel: CancellationToken,
    ) -> AppResult<()> {
        let ContainerCommandContext {
            host_id,
            runtime_program,
            container_id,
        } = command_context;
        if collect_static {
            let (hostname_output, _) = self
                .probe_container_command(
                    host_id.clone(),
                    runtime_program,
                    container_id,
                    "hostname",
                    Vec::new(),
                    cancel.clone(),
                )
                .await?;
            snapshot.hostname = hostname_output.and_then(nonempty);
        }
        if !collect_slow {
            return Ok(());
        }

        let (disk_output, disk_status) = self
            .probe_container_command(
                host_id.clone(),
                runtime_program,
                container_id,
                "df",
                vec!["-Pk".into()],
                cancel.clone(),
            )
            .await?;
        snapshot.disks = disk_output
            .as_deref()
            .map(parse_linux_disks)
            .unwrap_or_default();
        snapshot.disk_probe_status =
            if snapshot.disks.is_empty() && disk_status == ServerInfoProbeStatus::Available {
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData)
            } else {
                disk_status
            };

        let (network_output, network_status) = self
            .probe_container_command(
                host_id.clone(),
                runtime_program,
                container_id,
                "cat",
                vec!["/proc/net/dev".into()],
                cancel.clone(),
            )
            .await?;
        if let Some(output) = network_output {
            let counters = parse_linux_network(&output);
            if !counters.is_empty() {
                snapshot.network_rates = unknown_network_rates(&counters);
                snapshot.network_counters = counters;
                snapshot.network_probe_status = ServerInfoProbeStatus::Available;
            } else if snapshot.network_counters.is_empty() {
                snapshot.network_probe_status =
                    ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData);
            }
        } else if snapshot.network_counters.is_empty() {
            snapshot.network_probe_status = network_status;
        }

        let (process_output, process_status) = self
            .probe_container_command(
                host_id.clone(),
                runtime_program,
                container_id,
                "ps",
                vec!["-eo".into(), "pid=,stat=,%cpu=,%mem=,rss=,comm=".into()],
                cancel.clone(),
            )
            .await?;
        if let Some(output) = process_output {
            let (count, running, processes) = parse_linux_processes(&output);
            snapshot.process_count = count;
            snapshot.running_process_count = running;
            snapshot.processes = processes;
            snapshot.process_probe_status = count.map_or(
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::InvalidData),
                |_| ServerInfoProbeStatus::Available,
            );
        } else {
            snapshot.process_probe_status = process_status;
        }

        let mut parsed_devices = ParsedDeviceProbes::default();
        let (mut gpus, mut resolved_gpu_status) = if device_plan.probe_nvidia {
            let (gpu_output, gpu_status) = self
                .probe_container_command(
                    host_id.clone(),
                    runtime_program,
                    container_id,
                    "nvidia-smi",
                    vec![
                        "--query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw".into(),
                        "--format=csv,noheader,nounits".into(),
                    ],
                    cancel.clone(),
                )
                .await?;
            parsed_devices.nvidia_not_found = Some(
                gpu_output.is_none()
                    && gpu_status
                        == ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound),
            );
            match gpu_output {
                Some(output) => match parse_nvidia_smi_csv(&output) {
                    Ok(gpus) if !gpus.is_empty() => (gpus, ServerInfoProbeStatus::Available),
                    Ok(_) => (Vec::new(), gpu_status),
                    Err(failure) => (Vec::new(), ServerInfoProbeStatus::Unavailable(failure)),
                },
                None => (Vec::new(), gpu_status),
            }
        } else {
            (
                Vec::new(),
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound),
            )
        };
        if gpus.is_empty() && device_plan.probe_lspci {
            let (lspci_output, lspci_status) = self
                .probe_container_command(
                    host_id.clone(),
                    runtime_program,
                    container_id,
                    "lspci",
                    Vec::new(),
                    cancel.clone(),
                )
                .await?;
            parsed_devices.lspci_not_found = Some(
                lspci_output.is_none()
                    && lspci_status
                        == ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound),
            );
            if let Some(output) = lspci_output {
                gpus = parse_lspci_gpus(&output);
                resolved_gpu_status = ServerInfoProbeStatus::Available;
            } else if !matches!(
                resolved_gpu_status,
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::PermissionDenied)
                    | ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::TimedOut)
                    | ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::CommandFailed)
            ) {
                resolved_gpu_status = lspci_status;
            }
        }
        snapshot.gpus = gpus;
        snapshot.gpu_probe_status = resolved_gpu_status;

        if device_plan.probe_npu {
            let (npu_output, npu_status) = self
                .probe_container_command(
                    host_id,
                    runtime_program,
                    container_id,
                    "npu-smi",
                    vec!["info".into()],
                    cancel,
                )
                .await?;
            parsed_devices.npu_not_found = Some(
                npu_output.is_none()
                    && npu_status
                        == ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound),
            );
            match npu_output {
                Some(output) => match parse_npu_smi_info(&output) {
                    Ok(npus) => {
                        snapshot.npus = npus;
                        snapshot.npu_probe_status = ServerInfoProbeStatus::Available;
                    }
                    Err(failure) => {
                        snapshot.npu_probe_status = ServerInfoProbeStatus::Unavailable(failure);
                    }
                },
                None => snapshot.npu_probe_status = npu_status,
            }
        } else {
            snapshot.npu_probe_status =
                ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);
        }
        self.device_probe_cache
            .record(&snapshot.target, &parsed_devices);

        let sampled_at = unix_time_ms();
        snapshot.sample_times.slow_at_unix_ms = Some(sampled_at);
        snapshot.sample_times.gpu_at_unix_ms = Some(sampled_at);
        snapshot.sample_times.npu_at_unix_ms = Some(sampled_at);
        Ok(())
    }

    /// Container probes use fixed argv to call runtime exec, preventing the shell from concatenating container names or internal paths.
    async fn execute_container_command(
        &self,
        host_id: Option<HostId>,
        runtime_program: &str,
        container_id: &str,
        program: &str,
        arguments: Vec<String>,
        cancel: CancellationToken,
    ) -> AppResult<String> {
        let target = match host_id {
            Some(host_id) => CommandExecutionTarget::Host(host_id),
            None => CommandExecutionTarget::Local,
        };
        let mut args = vec![
            "exec".into(),
            "--".into(),
            container_id.to_owned(),
            program.to_owned(),
        ];
        args.extend(arguments);
        let result = self
            .commands
            .execute(
                target,
                CommandInvocation::new(runtime_program, args),
                CommandExecutionLimits {
                    timeout: COMMAND_TIMEOUT,
                    max_output_bytes: CONTAINER_COMMAND_LIMIT,
                },
                cancel,
            )
            .await?;
        if result.truncated {
            return Err(AppError::infrastructure("容器资源采样输出超过读取上限"));
        }
        if result.exit_code != Some(0) {
            return Err(AppError::remote_exit(result.exit_code));
        }
        String::from_utf8(result.stdout)
            .map_err(|_| AppError::infrastructure("容器资源采样结果不是 UTF-8"))
    }

    /// If the optional container command fails, only the masked state will be preserved. If the cancel button is clicked, the current snapshot request will still be terminated.
    async fn probe_container_command(
        &self,
        host_id: Option<HostId>,
        runtime_program: &str,
        container_id: &str,
        program: &str,
        arguments: Vec<String>,
        cancel: CancellationToken,
    ) -> AppResult<(Option<String>, ServerInfoProbeStatus)> {
        match self
            .execute_container_command(
                host_id,
                runtime_program,
                container_id,
                program,
                arguments,
                cancel.clone(),
            )
            .await
        {
            Ok(output) => Ok((Some(output), ServerInfoProbeStatus::Available)),
            Err(error) if cancel.is_cancelled() => Err(error),
            Err(error) => Ok((None, failure_status(&error))),
        }
    }
}

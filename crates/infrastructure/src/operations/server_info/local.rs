//! 本机 sysinfo 持久采样器。
//!
//! 首次或基线过期需要一段短 CPU 差分窗口；通过两阶段接口把等待移到异步层
//! `tokio::time::sleep_until` 与 `CancellationToken` 选择器中，既不占用阻塞线程池，
//! 也不持锁睡眠或吞掉取消信号。
//!
//! @author kongweiguang

use std::{
    cmp::Ordering,
    sync::{Arc, Mutex as StdMutex, PoisonError},
    time::{Duration, Instant},
};

use kerminal_application::{AppError, AppResult, operations::ServerInfoTier};
use kerminal_domain::operations::{
    CpuSnapshot, DiskSnapshot, MemorySnapshot, NetworkCounterSnapshot, ProcessSnapshot,
    ServerInfoProbeStatus, ServerInfoSampleTimes, ServerInfoSnapshot, ServerInfoTarget,
};
use sysinfo::{
    CpuRefreshKind, Disks, MemoryRefreshKind, Networks, ProcessRefreshKind, ProcessesToUpdate,
    RefreshKind, System,
};
use tokio_util::sync::CancellationToken;

use super::parsers::{
    finite_percent, positive, probe_status_for_tier, unix_time_ms, unknown_network_rates,
};

pub(super) const LOCAL_CPU_INIT_INTERVAL: Duration = Duration::from_millis(200);
const CPU_BASELINE_TTL: Duration = Duration::from_secs(60);

/// 两阶段本机采集的第一阶段结果：要么已可直接装配快照，要么需等待短 CPU 差分窗口。
///
/// @author kongweiguang
pub(super) enum LocalCollectStep {
    Ready(Box<ServerInfoSnapshot>),
    WaitCpuWindow { ready_at: tokio::time::Instant },
}

/// 持久本机 sysinfo 采样器；复用 System/Disks/Networks 状态，使非首帧 CPU 采样零等待。
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct LocalSystemSampler {
    system: Option<System>,
    disks: Option<Disks>,
    networks: Option<Networks>,
    cpu_initialized: bool,
    last_cpu_refresh: Option<Instant>,
    processes_initialized: bool,
}

impl LocalSystemSampler {
    /// 阶段一：确保 sysinfo 已初始化；若需要首次或过期 CPU 差分窗口，仅建立基线并返回异步唤醒时刻。
    ///
    /// 调用方在等待窗口期间不持有 `LocalSystemSampler` 锁，也不阻塞 Tokio 阻塞线程池。
    ///
    /// @author kongweiguang
    pub(super) fn begin_collect(&mut self, tier: ServerInfoTier) -> AppResult<LocalCollectStep> {
        let collect_fast = matches!(tier, ServerInfoTier::Fast | ServerInfoTier::Full);
        let collect_slow = matches!(tier, ServerInfoTier::Slow | ServerInfoTier::Full);
        let collect_static = matches!(tier, ServerInfoTier::Static | ServerInfoTier::Full);
        let cpu_refresh = CpuRefreshKind::nothing().with_usage();
        let process_refresh = ProcessRefreshKind::nothing().with_cpu().with_memory();

        self.ensure_system_initialized()?;
        let system = self
            .system
            .as_mut()
            .ok_or_else(|| AppError::infrastructure("本机系统采样器未初始化"))?;
        if (collect_static || collect_fast) && system.cpus().is_empty() {
            system.refresh_cpu_list(if collect_fast {
                cpu_refresh
            } else {
                CpuRefreshKind::nothing()
            });
            if collect_fast {
                // 刚建立 CPU 列表只完成了首帧基线，需要完成第二次采样才能得到非零差分。
                self.cpu_initialized = false;
            }
        }

        let Some(system) = self.system.as_mut() else {
            return Err(AppError::infrastructure("本机系统采样器未初始化"));
        };
        if collect_fast {
            system.refresh_memory_specifics(MemoryRefreshKind::everything());
            let need_initial_window = !self.cpu_initialized
                || self
                    .last_cpu_refresh
                    .is_none_or(|instant| instant.elapsed() > CPU_BASELINE_TTL);
            if need_initial_window {
                system.refresh_cpu_specifics(cpu_refresh);
                if collect_slow && !self.processes_initialized {
                    system.refresh_processes_specifics(
                        ProcessesToUpdate::All,
                        true,
                        process_refresh,
                    );
                }
                return Ok(LocalCollectStep::WaitCpuWindow {
                    ready_at: tokio::time::Instant::now() + LOCAL_CPU_INIT_INTERVAL,
                });
            }
            system.refresh_cpu_usage();
            self.last_cpu_refresh = Some(Instant::now());
        } else if collect_slow {
            system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        }

        Ok(LocalCollectStep::Ready(Box::new(
            self.build_snapshot(tier)?,
        )))
    }

    /// 阶段二：在异步等待 CPU 差分窗口结束后完成第二次 CPU 读取并装配完整快照。
    ///
    /// @author kongweiguang
    pub(super) fn finish_collect(&mut self, tier: ServerInfoTier) -> AppResult<ServerInfoSnapshot> {
        self.ensure_system_initialized()?;
        let collect_fast = matches!(tier, ServerInfoTier::Fast | ServerInfoTier::Full);
        if collect_fast {
            let system = self
                .system
                .as_mut()
                .ok_or_else(|| AppError::infrastructure("本机系统采样器未初始化"))?;
            system.refresh_cpu_usage();
            self.cpu_initialized = true;
            self.last_cpu_refresh = Some(Instant::now());
        }
        self.build_snapshot(tier)
    }

    /// 按需创建 `sysinfo::System`；只返回初始化结果，避免跨字段借用冲突。
    ///
    /// @author kongweiguang
    fn ensure_system_initialized(&mut self) -> AppResult<()> {
        if self.system.is_none() {
            let system = System::new_with_specifics(RefreshKind::nothing()).map_err(|error| {
                AppError::infrastructure_with_source("读取本机系统状态失败", error)
            })?;
            self.system = Some(system);
        }
        Ok(())
    }

    /// 依据当前 `sysinfo` 缓存与采样层级构建快照，不在本函数内执行任何睡眠等待。
    ///
    /// @author kongweiguang
    fn build_snapshot(&mut self, tier: ServerInfoTier) -> AppResult<ServerInfoSnapshot> {
        let collect_fast = matches!(tier, ServerInfoTier::Fast | ServerInfoTier::Full);
        let collect_slow = matches!(tier, ServerInfoTier::Slow | ServerInfoTier::Full);
        let collect_static = matches!(tier, ServerInfoTier::Static | ServerInfoTier::Full);
        let process_refresh = ProcessRefreshKind::nothing().with_cpu().with_memory();

        self.ensure_system_initialized()?;
        let system = self
            .system
            .as_mut()
            .ok_or_else(|| AppError::infrastructure("本机系统采样器未初始化"))?;
        if collect_slow {
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh);
            self.processes_initialized = true;
        }
        let system = self
            .system
            .as_ref()
            .ok_or_else(|| AppError::infrastructure("本机系统采样器未初始化"))?;

        let load = System::load_average().ok();
        let total_memory = system.total_memory();
        let used_memory = system.used_memory();
        let total_swap = system.total_swap();
        let used_swap = system.used_swap();
        let cpu = CpuSnapshot {
            usage_percent: collect_fast
                .then(|| finite_percent(system.global_cpu_usage()))
                .flatten(),
            per_core_percent: if collect_fast {
                system
                    .cpus()
                    .iter()
                    .map(|cpu| finite_percent(cpu.usage()))
                    .collect()
            } else {
                Vec::new()
            },
            load_average: if collect_fast {
                load.map(|load| {
                    [load.one, load.five, load.fifteen]
                        .into_iter()
                        .filter(|value| value.is_finite())
                        .collect()
                })
                .unwrap_or_default()
            } else {
                Vec::new()
            },
            model: collect_static
                .then(|| {
                    system
                        .cpus()
                        .first()
                        .map(|cpu| cpu.brand().trim().to_owned())
                        .filter(|model| !model.is_empty())
                })
                .flatten(),
        };
        let memory = if collect_fast {
            MemorySnapshot {
                total_bytes: positive(total_memory),
                used_bytes: positive(used_memory),
                available_bytes: positive(system.available_memory()),
                // sysinfo 未提供可靠的 page-cache 值时保持未知，不用 total-used 估算 Cached。
                cached_bytes: None,
                swap_total_bytes: positive(total_swap),
                swap_used_bytes: positive(used_swap),
            }
        } else {
            MemorySnapshot::default()
        };

        let disks = if collect_slow {
            if let Some(disks) = self.disks.as_mut() {
                disks.refresh(true);
            } else {
                self.disks = Disks::new_with_refreshed_list().ok();
            }
            self.disks
                .as_ref()
                .map(|disks| {
                    disks
                        .iter()
                        .map(|disk| {
                            let total = disk.total_space();
                            let available = disk.available_space();
                            DiskSnapshot {
                                filesystem: disk.file_system().to_string_lossy().into_owned(),
                                mount: disk.mount_point().to_string_lossy().into_owned(),
                                total_bytes: positive(total),
                                used_bytes: total.checked_sub(available),
                                available_bytes: Some(available),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let network_counters: Vec<_> = if collect_fast {
            if let Some(networks) = self.networks.as_mut() {
                networks.refresh(true);
            } else {
                self.networks = Networks::new_with_refreshed_list().ok();
            }
            self.networks
                .as_ref()
                .map(|networks| {
                    networks
                        .iter()
                        .map(|(name, network)| NetworkCounterSnapshot {
                            name: name.to_string_lossy().into_owned(),
                            rx_bytes: network.total_received(),
                            tx_bytes: network.total_transmitted(),
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let network_rates = unknown_network_rates(&network_counters);

        let mut processes: Vec<_> = if collect_slow {
            system
                .processes()
                .values()
                .map(|process| ProcessSnapshot {
                    pid: process.pid().as_u32(),
                    name: process.name().to_string_lossy().into_owned(),
                    cpu_percent: (collect_fast || self.processes_initialized)
                        .then(|| finite_percent(process.cpu_usage()))
                        .flatten(),
                    memory_percent: (total_memory > 0)
                        .then(|| process.memory() as f64 * 100.0 / total_memory as f64),
                    memory_bytes: positive(process.memory()),
                })
                .collect()
        } else {
            Vec::new()
        };
        processes.sort_by(|left, right| {
            right
                .cpu_percent
                .partial_cmp(&left.cpu_percent)
                .unwrap_or(Ordering::Equal)
        });
        let process_count = collect_slow.then(|| system.processes().len() as u64);
        let running_process_count = collect_slow.then(|| {
            system
                .processes()
                .values()
                .filter(|process| process.status() == sysinfo::ProcessStatus::Run)
                .count() as u64
        });
        processes.truncate(100);

        let captured_at = unix_time_ms();
        Ok(ServerInfoSnapshot {
            target: ServerInfoTarget::Local,
            captured_at_unix_ms: captured_at,
            sample_times: ServerInfoSampleTimes {
                static_info_at_unix_ms: collect_static.then_some(captured_at),
                fast_at_unix_ms: collect_fast.then_some(captured_at),
                slow_at_unix_ms: collect_slow.then_some(captured_at),
                ..ServerInfoSampleTimes::default()
            },
            uptime_seconds: collect_fast.then(|| System::uptime().ok()).flatten(),
            hostname: collect_static.then(|| System::host_name().ok()).flatten(),
            operating_system: collect_static
                .then(|| {
                    System::long_os_version()
                        .ok()
                        .or_else(|| System::name().ok())
                })
                .flatten(),
            architecture: collect_static.then(|| std::env::consts::ARCH.to_owned()),
            kernel: collect_static
                .then(|| System::kernel_version().ok())
                .flatten(),
            cpu,
            memory,
            disks,
            network_counters,
            network_rates,
            process_count,
            running_process_count,
            processes,
            disk_probe_status: probe_status_for_tier(collect_slow),
            network_probe_status: probe_status_for_tier(collect_fast),
            process_probe_status: probe_status_for_tier(collect_slow),
            gpu_probe_status: ServerInfoProbeStatus::NotSampled,
            gpus: Vec::new(),
            npu_probe_status: ServerInfoProbeStatus::NotSampled,
            npus: Vec::new(),
        })
    }
}

/// 以非阻塞异步方式执行两阶段本机采集：等待 CPU 差分窗口时释放锁并可立即响应取消。
///
/// @author kongweiguang
pub(super) async fn collect_local_snapshot(
    local_sampler: Arc<StdMutex<LocalSystemSampler>>,
    tier: ServerInfoTier,
    cancel: &CancellationToken,
) -> AppResult<ServerInfoSnapshot> {
    let sampler_for_begin = Arc::clone(&local_sampler);
    let step = tokio::task::spawn_blocking(move || {
        let mut sampler = sampler_for_begin
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        sampler.begin_collect(tier)
    })
    .await
    .map_err(|source| AppError::infrastructure_with_source("本机资源采样线程失败", source))??;

    let ready_at = match step {
        LocalCollectStep::Ready(snapshot) => return Ok(*snapshot),
        LocalCollectStep::WaitCpuWindow { ready_at } => ready_at,
    };

    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::cancelled("资源采样已取消")),
        _ = tokio::time::sleep_until(ready_at) => {}
    }

    if cancel.is_cancelled() {
        return Err(AppError::cancelled("资源采样已取消"));
    }

    tokio::task::spawn_blocking(move || {
        let mut sampler = local_sampler.lock().unwrap_or_else(PoisonError::into_inner);
        sampler.finish_collect(tier)
    })
    .await
    .map_err(|source| AppError::infrastructure_with_source("本机资源采样线程失败", source))?
}

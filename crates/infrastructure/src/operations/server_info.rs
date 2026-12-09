//! 本机、Linux SSH 主机与容器资源采样适配。
//!
//! 通过单命令合并 POSIX 脚本、跨帧 CPU tick 差分、硬件负探针 TTL 缓存、有界 SSH 监控连接复用池
//! 与持久本机 sysinfo 采样器消除串行 exec 和重复握手开销，同时保持既有取消、超时与错误语义。
//!
//! @author kongweiguang

mod probes;

use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        CommandEvent, ConnectionIntent, ExecRequest, RemoteConnectionLease,
        RemoteConnectionService, RemoteShellDialect,
    },
    diagnostics::{DiagnosticUnavailableReason, RuntimeGpuHealth},
    operations::{
        CommandExecutionLimits, CommandExecutionTarget, CommandInvocation,
        OperationsCommandExecutor, ServerInfoCollector, ServerInfoTier,
    },
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ContainerRuntime, CpuSnapshot, DiskSnapshot, GpuSnapshot, MemorySnapshot,
        NetworkCounterSnapshot, NetworkRateSnapshot, ProcessSnapshot, ServerInfoProbeFailure,
        ServerInfoProbeStatus, ServerInfoSampleTimes, ServerInfoSnapshot, ServerInfoTarget,
        server_info::derive_network_rate,
    },
};
use sysinfo::{
    CpuRefreshKind, Disks, MemoryRefreshKind, Networks, ProcessRefreshKind, ProcessesToUpdate,
    RefreshKind, System,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use self::probes::{
    DeviceProbePlan, LinuxProbeScriptOptions, ParsedDeviceProbes, SEC_CPUINFO, SEC_DISKS,
    SEC_DISKS_RC, SEC_HOSTNAME, SEC_IDENTITY, SEC_LOADAVG, SEC_LOADAVG_RC, SEC_MEMINFO,
    SEC_MEMINFO_RC, SEC_NET_DEV, SEC_NET_DEV_AFTER, SEC_NET_DEV_AFTER_RC, SEC_NET_DEV_BEFORE,
    SEC_NET_DEV_RC, SEC_OS, SEC_PROCESSES, SEC_PROCESSES_RC, SEC_STAT, SEC_STAT_AFTER,
    SEC_STAT_AFTER_RC, SEC_STAT_BEFORE, SEC_STAT_BEFORE_RC, SEC_STAT_RC, SEC_UPTIME,
    SEC_UPTIME_AFTER, SEC_UPTIME_BEFORE, build_container_detail_script,
    build_linux_cpu_recovery_script, build_linux_probe_script, failure_status, parse_lspci_gpus,
    parse_npu_smi_info, parse_nvidia_smi_csv, parse_script_device_probes, parse_script_sections,
    probe_exit_status, section_exit_code,
};

const REMOTE_COMMAND_LIMIT: usize = 2 * 1024 * 1024;
const CONTAINER_COMMAND_LIMIT: usize = 256 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(6);
const REMOTE_SCRIPT_TIMEOUT: Duration = Duration::from_secs(12);
const REMOTE_STREAM_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
const LEASE_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const LOCAL_CPU_INIT_INTERVAL: Duration = Duration::from_millis(200);
const CPU_BASELINE_TTL: Duration = Duration::from_secs(60);
const MAX_CPU_BASELINE_ENTRIES: usize = 32;
const NEGATIVE_DEVICE_PROBE_TTL: Duration = Duration::from_secs(300);
const MAX_DEVICE_PROBE_CACHE_ENTRIES: usize = 32;
const MAX_MONITOR_LEASE_ENTRIES: usize = 6;
const MONITOR_LEASE_IDLE_TTL: Duration = Duration::from_secs(60);
const MIN_FIRST_FRAME_NET_WINDOW_SECS: f64 = 0.05;
const MAX_FIRST_FRAME_NET_WINDOW_SECS: f64 = 30.0;

/// 绑定容器命令所需身份，避免采样 helper 的参数在调用链上分离。
struct ContainerCommandContext<'a> {
    host_id: Option<HostId>,
    runtime_program: &'a str,
    container_id: &'a str,
}

/// 缓存单主机上次 `/proc/stat` 原始 tick 计数，支持非首帧跨帧差分零 sleep。
///
/// @author kongweiguang
#[derive(Clone)]
struct CpuStatBaseline {
    sampled_at: Instant,
    counters: Vec<Vec<u64>>,
}

/// 按目标维护有界 `/proc/stat` tick 基线表，超过 TTL 自动失效。
///
/// @author kongweiguang
struct CpuStatBaselineCache {
    entries: StdMutex<HashMap<ServerInfoTarget, CpuStatBaseline>>,
    ttl: Duration,
    max_entries: usize,
}

impl CpuStatBaselineCache {
    /// 创建带固定容量和有效期的 CPU 基线缓存，防止历史目标无限驻留内存。
    ///
    /// @author kongweiguang
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            ttl,
            max_entries,
        }
    }

    /// 读取仍在有效期内的上一帧 CPU tick；若已过期则顺带清理。
    ///
    /// @author kongweiguang
    fn get_valid(&self, target: &ServerInfoTarget) -> Option<Vec<Vec<u64>>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match entries.get(target) {
            Some(entry) if entry.sampled_at.elapsed() <= self.ttl => Some(entry.counters.clone()),
            Some(_) => {
                entries.remove(target);
                None
            }
            None => None,
        }
    }

    /// 写入最新帧 CPU tick 并淘汰超出容量上限的最旧基线。
    ///
    /// @author kongweiguang
    fn insert(&self, target: ServerInfoTarget, counters: Vec<Vec<u64>>) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.insert(
            target,
            CpuStatBaseline {
                sampled_at: Instant::now(),
                counters,
            },
        );
        while entries.len() > self.max_entries {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.sampled_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// 检测到 tick 倒退（如远端主机重启）时立刻清除过期基线。
    ///
    /// @author kongweiguang
    fn remove(&self, target: &ServerInfoTarget) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(target);
    }
}

/// 记录单目标上明确观测到的硬件命令缺失（NotFound / 127）有效期。
///
/// @author kongweiguang
#[derive(Clone, Default)]
struct DeviceProbeCacheEntry {
    nvidia_not_found_until: Option<Instant>,
    lspci_not_found_until: Option<Instant>,
    npu_not_found_until: Option<Instant>,
    last_updated: Option<Instant>,
}

/// 缓存无 GPU/NPU 工具主机的负探针结果，避免 Slow 刷新每 15s 重复失败探测。
///
/// @author kongweiguang
struct DeviceProbeCache {
    entries: StdMutex<HashMap<ServerInfoTarget, DeviceProbeCacheEntry>>,
    negative_ttl: Duration,
    max_entries: usize,
}

impl DeviceProbeCache {
    /// 创建有界负探针缓存，仅对确定的 NotFound 结果生效，不影响权限或超时重试。
    ///
    /// @author kongweiguang
    fn new(negative_ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
            negative_ttl,
            max_entries,
        }
    }

    /// 计算当前目标的硬件探测计划，未过期的 NotFound 项直接跳过。
    ///
    /// @author kongweiguang
    fn plan_for(&self, target: &ServerInfoTarget) -> DeviceProbePlan {
        let now = Instant::now();
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = entries.get(target) else {
            return DeviceProbePlan::default();
        };
        DeviceProbePlan {
            probe_nvidia: !entry
                .nvidia_not_found_until
                .is_some_and(|until| until > now),
            probe_lspci: !entry.lspci_not_found_until.is_some_and(|until| until > now),
            probe_npu: !entry.npu_not_found_until.is_some_and(|until| until > now),
        }
    }

    /// 依据本次实际执行过的硬件探针结果刷新或清除负缓存。
    ///
    /// @author kongweiguang
    fn record(&self, target: &ServerInfoTarget, parsed: &ParsedDeviceProbes) {
        if parsed.nvidia_not_found.is_none()
            && parsed.lspci_not_found.is_none()
            && parsed.npu_not_found.is_none()
        {
            return;
        }
        let now = Instant::now();
        let until = now + self.negative_ttl;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.entry(target.clone()).or_default();
        if let Some(not_found) = parsed.nvidia_not_found {
            entry.nvidia_not_found_until = not_found.then_some(until);
        }
        if let Some(not_found) = parsed.lspci_not_found {
            entry.lspci_not_found_until = not_found.then_some(until);
        }
        if let Some(not_found) = parsed.npu_not_found {
            entry.npu_not_found_until = not_found.then_some(until);
        }
        entry.last_updated = Some(now);
        while entries.len() > self.max_entries {
            let oldest = entries
                .iter()
                .min_by_key(|(_, candidate)| candidate.last_updated)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
    /// 显式刷新某目标时清除其硬件负探针缓存，使新安装驱动或挂载设备立即生效。
    ///
    /// @author kongweiguang
    fn remove(&self, target: &ServerInfoTarget) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(target);
    }
}

/// 池中缓存的单条空闲 SSH 监控租约及其最后活跃时间。
struct CachedMonitorLease {
    lease: RemoteConnectionLease,
    last_used_at: Instant,
}

/// 单个主机在监控连接池中的独占可重入槽位句柄。
///
/// @author kongweiguang
type MonitorLeaseSlot = Arc<AsyncMutex<Option<CachedMonitorLease>>>;

/// 按 HostId 组织的独占租约槽位，使同主机首屏并发 Tier 共享单次 SSH 握手。
struct MonitorLeaseSlotEntry {
    slot: MonitorLeaseSlot,
    last_touched: Instant,
}

/// 监控专用有界 SSH 连接保活复用池，支持空闲超时淘汰、容量 LRU 驱逐、关闭门禁与统一 deadline 优雅关闭。
///
/// @author kongweiguang
struct MonitorLeasePool {
    slots: StdMutex<HashMap<HostId, MonitorLeaseSlotEntry>>,
    shutting_down: std::sync::atomic::AtomicBool,
    max_entries: usize,
    idle_ttl: Duration,
}

impl MonitorLeasePool {
    /// 创建固定上限与空闲 TTL 的监控租约池。
    ///
    /// @author kongweiguang
    fn new(max_entries: usize, idle_ttl: Duration) -> Self {
        Self {
            slots: StdMutex::new(HashMap::new()),
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            max_entries,
            idle_ttl,
        }
    }

    /// 退出门禁开启后禁止再向池中写回或创建新槽位，确保在途采样直接关闭 lease 而不阻塞退出。
    ///
    /// @author kongweiguang
    fn is_shutting_down(&self) -> bool {
        self.shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// 获取目标主机槽位并顺带驱逐过期或超容量的空闲租约，驱逐出的 lease 由调用方在锁外关闭。
    ///
    /// 若已进入关闭态或池中所有槽位恰好都处于忙碌状态，返回 `None` 让调用方使用临时 lease 而不突破池上限。
    ///
    /// @author kongweiguang
    fn slot_for(&self, host_id: &HostId) -> (Option<MonitorLeaseSlot>, Vec<RemoteConnectionLease>) {
        let now = Instant::now();
        let mut evicted = Vec::new();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_shutting_down() || self.max_entries == 0 {
            return (None, evicted);
        }

        let expired_hosts: Vec<HostId> = slots
            .iter()
            .filter_map(|(candidate_id, entry)| {
                let Ok(mut guard) = entry.slot.try_lock() else {
                    return None;
                };
                if let Some(cached) = guard.as_ref() {
                    if cached.last_used_at.elapsed() > self.idle_ttl {
                        if let Some(stale) = guard.take() {
                            evicted.push(stale.lease);
                        }
                        return (Arc::strong_count(&entry.slot) == 1 && candidate_id != host_id)
                            .then(|| candidate_id.clone());
                    }
                    return None;
                }
                (Arc::strong_count(&entry.slot) == 1
                    && candidate_id != host_id
                    && now.saturating_duration_since(entry.last_touched) > self.idle_ttl)
                    .then(|| candidate_id.clone())
            })
            .collect();
        for expired in expired_hosts {
            slots.remove(&expired);
        }

        if let Some(entry) = slots.get_mut(host_id) {
            entry.last_touched = now;
            return (Some(Arc::clone(&entry.slot)), evicted);
        }

        while slots.len() >= self.max_entries {
            let victim = slots
                .iter()
                .filter(|(_, entry)| {
                    Arc::strong_count(&entry.slot) == 1 && entry.slot.try_lock().is_ok()
                })
                .min_by_key(|(_, entry)| entry.last_touched)
                .map(|(candidate_id, _)| candidate_id.clone());
            let Some(victim) = victim else {
                return (None, evicted);
            };
            if let Some(removed) = slots.remove(&victim)
                && let Ok(mut guard) = removed.slot.try_lock()
                && let Some(stale) = guard.take()
            {
                evicted.push(stale.lease);
            }
        }

        let slot = Arc::new(AsyncMutex::new(None));
        slots.insert(
            host_id.clone(),
            MonitorLeaseSlotEntry {
                slot: Arc::clone(&slot),
                last_touched: now,
            },
        );
        (Some(slot), evicted)
    }

    /// 在持锁期间先置关闭门禁再取出全部缓存槽位，防止并发采样把新租约放回或新建槽位。
    ///
    /// @author kongweiguang
    fn drain_slots(&self) -> Vec<MonitorLeaseSlot> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::Release);
        slots.drain().map(|(_, entry)| entry.slot).collect()
    }

    /// 在 Drop 路径中同步释放空闲租约引用，让底层 RusshPeerLifetimeOwner 将会话交回清理队列。
    ///
    /// @author kongweiguang
    fn clear_idle_sync(&self) {
        let drained = self.drain_slots();
        for slot in drained {
            if let Ok(mut guard) = slot.try_lock() {
                drop(guard.take());
            }
        }
    }
}

/// 持久本机 sysinfo 采样器；复用 System/Disks/Networks 状态，使非首帧 CPU 采样零 sleep。
///
/// @author kongweiguang
#[derive(Default)]
struct LocalSystemSampler {
    system: Option<System>,
    disks: Option<Disks>,
    networks: Option<Networks>,
    cpu_initialized: bool,
    last_cpu_refresh: Option<Instant>,
    processes_initialized: bool,
}

impl LocalSystemSampler {
    /// 按采样层级增量刷新本机指标，仅在首次或基线过期时保留极短 CPU 初始化窗口。
    ///
    /// @author kongweiguang
    fn collect(&mut self, tier: ServerInfoTier) -> AppResult<ServerInfoSnapshot> {
        let collect_fast = matches!(tier, ServerInfoTier::Fast | ServerInfoTier::Full);
        let collect_slow = matches!(tier, ServerInfoTier::Slow | ServerInfoTier::Full);
        let collect_static = matches!(tier, ServerInfoTier::Static | ServerInfoTier::Full);
        let cpu_refresh = CpuRefreshKind::nothing().with_usage();
        let process_refresh = ProcessRefreshKind::nothing().with_cpu().with_memory();

        if self.system.is_none() {
            let system = System::new_with_specifics(RefreshKind::nothing()).map_err(|error| {
                AppError::infrastructure_with_source("读取本机系统状态失败", error)
            })?;
            self.system = Some(system);
        }
        let system = self.system.as_mut().expect("local system initialized");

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
                std::thread::sleep(LOCAL_CPU_INIT_INTERVAL);
                system.refresh_cpu_usage();
                self.cpu_initialized = true;
            } else {
                system.refresh_cpu_usage();
            }
            self.last_cpu_refresh = Some(Instant::now());
        } else if collect_slow {
            system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        }

        if collect_slow {
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh);
            self.processes_initialized = true;
        }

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

/// 资源采样器复用唯一命令执行器和 SSH 连接服务，内建连接复用池、跨帧 CPU 基线、硬件负缓存与持久本机采样器。
///
/// @author kongweiguang
pub struct SystemServerInfoCollector {
    commands: Arc<dyn OperationsCommandExecutor>,
    remote_connections: Arc<dyn RemoteConnectionService>,
    lease_pool: MonitorLeasePool,
    cpu_baselines: CpuStatBaselineCache,
    device_probe_cache: DeviceProbeCache,
    local_sampler: Arc<StdMutex<LocalSystemSampler>>,
}

impl Drop for SystemServerInfoCollector {
    /// 销毁时同步释放空闲 SSH 监控租约引用，由底层连接生命周期 owner 回收底层会话。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.lease_pool.clear_idle_sync();
    }
}

impl SystemServerInfoCollector {
    /// 显式注入命令和连接端口，便于桌面 composition 与隔离 SSH fixture 共用同一路径。
    ///
    /// @author kongweiguang
    pub fn new(
        commands: Arc<dyn OperationsCommandExecutor>,
        remote_connections: Arc<dyn RemoteConnectionService>,
    ) -> Self {
        Self::with_limits(
            commands,
            remote_connections,
            MAX_MONITOR_LEASE_ENTRIES,
            MONITOR_LEASE_IDLE_TTL,
            CPU_BASELINE_TTL,
            NEGATIVE_DEVICE_PROBE_TTL,
        )
    }

    /// 供已接入全局 `PooledRemoteConnectionService` 的组合根关闭本地二层租约缓存，
    /// 避免持续监控绕过外层连接池的主机配置变更淘汰并长期占用租约。
    ///
    /// @author kongweiguang
    pub fn without_local_lease_pool(
        commands: Arc<dyn OperationsCommandExecutor>,
        remote_connections: Arc<dyn RemoteConnectionService>,
    ) -> Self {
        Self::with_limits(
            commands,
            remote_connections,
            0,
            MONITOR_LEASE_IDLE_TTL,
            CPU_BASELINE_TTL,
            NEGATIVE_DEVICE_PROBE_TTL,
        )
    }

    /// 内部构造方法，允许单元测试注入更短的 TTL 和容量上限以确定性覆盖边界路径。
    ///
    /// @author kongweiguang
    fn with_limits(
        commands: Arc<dyn OperationsCommandExecutor>,
        remote_connections: Arc<dyn RemoteConnectionService>,
        max_leases: usize,
        lease_idle_ttl: Duration,
        cpu_baseline_ttl: Duration,
        device_negative_ttl: Duration,
    ) -> Self {
        Self {
            commands,
            remote_connections,
            lease_pool: MonitorLeasePool::new(max_leases, lease_idle_ttl),
            cpu_baselines: CpuStatBaselineCache::new(cpu_baseline_ttl, MAX_CPU_BASELINE_ENTRIES),
            device_probe_cache: DeviceProbeCache::new(
                device_negative_ttl,
                MAX_DEVICE_PROBE_CACHE_ENTRIES,
            ),
            local_sampler: Arc::new(StdMutex::new(LocalSystemSampler::default())),
        }
    }

    /// 在统一的绝对截止时间内优雅关闭池中缓存的全部监控 SSH 租约，并对持锁等待同样受 `deadline` 约束。
    ///
    /// @author kongweiguang
    pub async fn close_cached_leases(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let slots = self.lease_pool.drain_slots();
        let mut first_error = None;
        for slot in slots {
            let Ok(mut guard) = tokio::time::timeout_at(deadline, slot.lock()).await else {
                if first_error.is_none() {
                    first_error = Some(AppError::infrastructure("监控 SSH 连接池关闭超过截止时间"));
                }
                continue;
            };
            if let Some(cached) = guard.take()
                && let Err(error) = cached
                    .lease
                    .close_until(deadline, "server info collector shutdown")
                    .await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl ServerInfoCollector for SystemServerInfoCollector {
    /// 退出时在统一截止时间内释放监控 SSH 保活池，避免活跃租约拖慢应用退出。
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.close_cached_leases(deadline).await
    }

    /// 显式刷新/失效指定目标时清理硬件负探针缓存，允许重新发现新装驱动或设备。
    ///
    /// @author kongweiguang
    async fn invalidate_target(&self, target: &ServerInfoTarget) {
        self.device_probe_cache.remove(target);
    }
    /// 本机采样复用持久 sysinfo 状态并放入阻塞线程；SSH 复用保活租约与单命令合并脚本；容器优先合并 exec。
    ///
    /// @author kongweiguang
    async fn collect(
        &self,
        target: ServerInfoTarget,
        tier: ServerInfoTier,
        cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("资源采样已取消"));
        }
        match target {
            ServerInfoTarget::Local => {
                let collect_devices = matches!(tier, ServerInfoTier::Slow | ServerInfoTier::Full);
                let local_sampler = Arc::clone(&self.local_sampler);
                let worker = tokio::task::spawn_blocking(move || {
                    let mut sampler = local_sampler
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    sampler.collect(tier)
                });
                let mut snapshot = worker.await.map_err(|source| {
                    AppError::infrastructure_with_source("本机资源采样线程失败", source)
                })??;
                if collect_devices {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("资源采样已取消"));
                    }
                    let gpu_result = crate::diagnostics::gpu::probe_local_gpus(
                        self.commands.as_ref(),
                        cancel.clone(),
                    )
                    .await;
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("资源采样已取消"));
                    }
                    snapshot.sample_times.gpu_at_unix_ms = Some(unix_time_ms());
                    match gpu_result {
                        Ok(gpus) => {
                            snapshot.gpus = runtime_gpus_to_snapshots(gpus);
                            snapshot.gpu_probe_status = ServerInfoProbeStatus::Available;
                        }
                        Err(reason) => {
                            snapshot.gpu_probe_status = unavailable_gpu_status(reason);
                        }
                    }
                }
                if cancel.is_cancelled() {
                    return Err(AppError::cancelled("资源采样已取消"));
                }
                Ok(snapshot)
            }
            ServerInfoTarget::Ssh { host_id } => self.collect_remote(host_id, tier, cancel).await,
            ServerInfoTarget::Container {
                host_id,
                runtime,
                container_id,
            } => {
                self.collect_container(host_id, runtime, container_id, tier, cancel)
                    .await
            }
        }
    }
}

impl SystemServerInfoCollector {
    /// 复用监控专用有界 SSH 租约池执行单命令采样；复用连接失效时淘汰关闭并透明重建重试一次。
    ///
    /// @author kongweiguang
    async fn collect_remote(
        &self,
        host_id: HostId,
        tier: ServerInfoTier,
        cancel: CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        let (slot, evicted) = self.lease_pool.slot_for(&host_id);
        close_leases_best_effort(evicted, "server info idle monitor lease evicted").await;

        let target = ServerInfoTarget::Ssh {
            host_id: host_id.clone(),
        };

        let Some(slot) = slot else {
            // 未启用本地二层池或全部槽位繁忙时，直接借用外层连接池（或临时 lease），
            // 遇传输断开或过期租约关闭时透明重建重试一次（监控采样完全只读幂等）。
            let lease = self
                .remote_connections
                .connect(host_id.clone(), ConnectionIntent::Exec, cancel.clone())
                .await?;
            let sampled = self
                .collect_linux_snapshot(&lease, target.clone(), tier, &cancel)
                .await;
            let closed = lease.close("server information sample complete").await;
            match sampled {
                Ok(snapshot) => {
                    return match closed {
                        Ok(()) => Ok(snapshot),
                        Err(error) => Err(error),
                    };
                }
                Err(error)
                    if !cancel.is_cancelled()
                        && !self.lease_pool.is_shutting_down()
                        && should_retry_on_fresh_lease(&error) =>
                {
                    let fresh_lease = self
                        .remote_connections
                        .connect(host_id, ConnectionIntent::Exec, cancel.clone())
                        .await?;
                    let retry_sampled = self
                        .collect_linux_snapshot(&fresh_lease, target, tier, &cancel)
                        .await;
                    let retry_closed = fresh_lease
                        .close("server information retry sample complete")
                        .await;
                    return match (retry_sampled, retry_closed) {
                        (Ok(snapshot), Ok(())) => Ok(snapshot),
                        (Err(retry_error), Ok(())) | (Ok(_), Err(retry_error)) => Err(retry_error),
                        (Err(operation), Err(cleanup)) => Err(operation.with_source(cleanup)),
                    };
                }
                Err(error) => {
                    return match closed {
                        Ok(()) => Err(error),
                        Err(cleanup) => Err(error.with_source(cleanup)),
                    };
                }
            }
        };

        let mut slot_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::cancelled("资源采样已取消")),
            guard = slot.lock() => guard,
        };

        let mut reused = false;
        let lease = match slot_guard.take() {
            Some(cached)
                if cached.last_used_at.elapsed() <= self.lease_pool.idle_ttl
                    && cached.lease.is_alive() =>
            {
                reused = true;
                cached.lease
            }
            Some(stale) => {
                close_lease_best_effort(&stale.lease, "server info stale monitor lease expired")
                    .await;
                self.remote_connections
                    .connect(host_id.clone(), ConnectionIntent::Exec, cancel.clone())
                    .await?
            }
            None => {
                self.remote_connections
                    .connect(host_id.clone(), ConnectionIntent::Exec, cancel.clone())
                    .await?
            }
        };

        match self
            .collect_linux_snapshot(&lease, target.clone(), tier, &cancel)
            .await
        {
            Ok(snapshot) => {
                if self.lease_pool.is_shutting_down() {
                    close_lease_best_effort(&lease, "server info collector shutting down").await;
                } else {
                    *slot_guard = Some(CachedMonitorLease {
                        lease,
                        last_used_at: Instant::now(),
                    });
                }
                Ok(snapshot)
            }
            Err(error) => {
                close_lease_best_effort(&lease, "server information monitor lease retired").await;
                if reused
                    && !cancel.is_cancelled()
                    && !self.lease_pool.is_shutting_down()
                    && should_retry_on_fresh_lease(&error)
                {
                    let fresh_lease = self
                        .remote_connections
                        .connect(host_id, ConnectionIntent::Exec, cancel.clone())
                        .await?;
                    match self
                        .collect_linux_snapshot(&fresh_lease, target, tier, &cancel)
                        .await
                    {
                        Ok(snapshot) => {
                            if self.lease_pool.is_shutting_down() {
                                close_lease_best_effort(
                                    &fresh_lease,
                                    "server info collector shutting down",
                                )
                                .await;
                            } else {
                                *slot_guard = Some(CachedMonitorLease {
                                    lease: fresh_lease,
                                    last_used_at: Instant::now(),
                                });
                            }
                            Ok(snapshot)
                        }
                        Err(retry_error) => {
                            close_lease_best_effort(
                                &fresh_lease,
                                "server information retry lease failed",
                            )
                            .await;
                            Err(retry_error)
                        }
                    }
                } else {
                    Err(error)
                }
            }
        }
    }

    /// 通过单条 POSIX `sh -c` 合并脚本采集指定层级 Linux 主机指标；非首帧零 sleep，首帧脚本内短窗双采。
    ///
    /// @author kongweiguang
    async fn collect_linux_snapshot(
        &self,
        lease: &RemoteConnectionLease,
        target: ServerInfoTarget,
        tier: ServerInfoTier,
        cancel: &CancellationToken,
    ) -> AppResult<ServerInfoSnapshot> {
        if !matches!(
            lease.shell_dialect(),
            RemoteShellDialect::Posix | RemoteShellDialect::Fish
        ) {
            return Err(AppError::unsupported(
                "远程资源采样需要已识别的 POSIX 或 Fish shell",
            ));
        }

        let collect_fast = matches!(tier, ServerInfoTier::Fast | ServerInfoTier::Full);
        let collect_slow = matches!(tier, ServerInfoTier::Slow | ServerInfoTier::Full);
        let collect_static = matches!(tier, ServerInfoTier::Static | ServerInfoTier::Full);

        let previous_cpu_counters = if collect_fast {
            self.cpu_baselines.get_valid(&target)
        } else {
            None
        };
        let inline_cpu_delta = collect_fast && previous_cpu_counters.is_none();
        let device_plan = if collect_slow {
            self.device_probe_cache.plan_for(&target)
        } else {
            DeviceProbePlan {
                probe_nvidia: false,
                probe_lspci: false,
                probe_npu: false,
            }
        };

        let script = build_linux_probe_script(LinuxProbeScriptOptions {
            collect_static,
            collect_fast,
            collect_slow,
            inline_cpu_delta,
            device_plan,
        });
        let output = run_remote(lease, "sh", vec!["-c".into(), script], cancel).await?;
        let sections = parse_script_sections(&output);

        let platform = sections.get(SEC_OS).cloned().and_then(nonempty);
        let Some(platform) = platform else {
            return Err(AppError::unsupported("无法识别远程 Linux 主机"));
        };
        if !platform.eq_ignore_ascii_case("linux") {
            return Err(AppError::unsupported("远程资源采样当前仅实现 Linux 主机"));
        }

        let (operating_system, architecture, kernel, hostname, cpuinfo) = if collect_static {
            let identity_raw = sections.get(SEC_IDENTITY).map(String::as_str).unwrap_or("");
            let (id_os, distribution, architecture, kernel) =
                parse_linux_identity_output(identity_raw);
            let verified_os = id_os.unwrap_or(platform);
            if !verified_os.eq_ignore_ascii_case("linux") {
                return Err(AppError::unsupported("远程资源采样当前仅实现 Linux 主机"));
            }
            let operating_system = distribution.unwrap_or(verified_os);
            let hostname = sections.get(SEC_HOSTNAME).cloned().and_then(nonempty);
            let cpuinfo = sections.get(SEC_CPUINFO).cloned().unwrap_or_default();
            (operating_system, architecture, kernel, hostname, cpuinfo)
        } else {
            (platform, None, None, None, String::new())
        };

        let (mut cpu, memory, network_counters, network_rates, uptime_seconds) = if collect_fast {
            ensure_section_succeeded(&sections, SEC_LOADAVG_RC)?;
            ensure_section_succeeded(&sections, SEC_MEMINFO_RC)?;
            let load_text = sections.get(SEC_LOADAVG).map(String::as_str).unwrap_or("");
            let mem_text = sections.get(SEC_MEMINFO).map(String::as_str).unwrap_or("");
            let memory = parse_linux_memory(mem_text)?;

            if inline_cpu_delta {
                ensure_section_succeeded(&sections, SEC_STAT_BEFORE_RC)?;
                ensure_section_succeeded(&sections, SEC_STAT_AFTER_RC)?;
                ensure_section_succeeded(&sections, SEC_NET_DEV_AFTER_RC)?;

                let before_stat = sections
                    .get(SEC_STAT_BEFORE)
                    .map(String::as_str)
                    .unwrap_or("");
                let after_stat = sections
                    .get(SEC_STAT_AFTER)
                    .map(String::as_str)
                    .unwrap_or("");
                let before_counters = parse_cpu_counters(before_stat)?;
                let after_counters = parse_cpu_counters(after_stat)?;
                let cpu = compute_linux_cpu(&before_counters, &after_counters, load_text, &cpuinfo);
                self.cpu_baselines.insert(target.clone(), after_counters);

                let uptime_before = sections
                    .get(SEC_UPTIME_BEFORE)
                    .and_then(|text| parse_linux_uptime_f64(text));
                let uptime_after_raw = sections.get(SEC_UPTIME_AFTER).map(String::as_str);
                let uptime_after = uptime_after_raw.and_then(parse_linux_uptime_f64);
                let uptime_seconds = uptime_after_raw.and_then(parse_linux_uptime);

                let net_before = sections
                    .get(SEC_NET_DEV_BEFORE)
                    .map(|text| parse_linux_network(text))
                    .unwrap_or_default();
                let net_after_text = sections
                    .get(SEC_NET_DEV_AFTER)
                    .map(String::as_str)
                    .unwrap_or("");
                let net_after = parse_linux_network(net_after_text);
                let rates = derive_first_frame_network_rates(
                    &net_before,
                    &net_after,
                    uptime_before,
                    uptime_after,
                );
                (cpu, memory, net_after, rates, uptime_seconds)
            } else {
                ensure_section_succeeded(&sections, SEC_STAT_RC)?;
                ensure_section_succeeded(&sections, SEC_NET_DEV_RC)?;

                let stat_text = sections.get(SEC_STAT).map(String::as_str).unwrap_or("");
                let current_counters = parse_cpu_counters(stat_text)?;
                let previous = previous_cpu_counters.as_deref().unwrap_or(&[]);

                let cpu = if cpu_counters_regressed(previous, &current_counters) {
                    // 检测到远端 tick 倒退（例如主机重启）：清空旧基线并立刻执行轻量双采恢复 CPU%。
                    self.cpu_baselines.remove(&target);
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("资源采样已取消"));
                    }
                    let recovery_script = build_linux_cpu_recovery_script();
                    let recovery_output =
                        run_remote(lease, "sh", vec!["-c".into(), recovery_script], cancel).await?;
                    let recovery_sections = parse_script_sections(&recovery_output);
                    ensure_section_succeeded(&recovery_sections, SEC_STAT_BEFORE_RC)?;
                    ensure_section_succeeded(&recovery_sections, SEC_STAT_AFTER_RC)?;
                    let recovered_before = parse_cpu_counters(
                        recovery_sections
                            .get(SEC_STAT_BEFORE)
                            .map(String::as_str)
                            .unwrap_or(""),
                    )?;
                    let recovered_after = parse_cpu_counters(
                        recovery_sections
                            .get(SEC_STAT_AFTER)
                            .map(String::as_str)
                            .unwrap_or(""),
                    )?;
                    let cpu =
                        compute_linux_cpu(&recovered_before, &recovered_after, load_text, &cpuinfo);
                    self.cpu_baselines.insert(target.clone(), recovered_after);
                    cpu
                } else {
                    let cpu = compute_linux_cpu(previous, &current_counters, load_text, &cpuinfo);
                    self.cpu_baselines.insert(target.clone(), current_counters);
                    cpu
                };

                let uptime_seconds = sections
                    .get(SEC_UPTIME)
                    .and_then(|text| parse_linux_uptime(text));
                let net_text = sections.get(SEC_NET_DEV).map(String::as_str).unwrap_or("");
                let net_counters = parse_linux_network(net_text);
                let rates = unknown_network_rates(&net_counters);
                (cpu, memory, net_counters, rates, uptime_seconds)
            }
        } else {
            (
                CpuSnapshot::default(),
                MemorySnapshot::default(),
                Vec::new(),
                Vec::new(),
                None,
            )
        };

        if collect_static && cpu.model.is_none() {
            cpu.model = parse_cpu_model(&cpuinfo);
        }

        let (
            disks,
            process_count,
            running_process_count,
            processes,
            gpus,
            gpu_probe_status,
            npus,
            npu_probe_status,
        ) = if collect_slow {
            ensure_section_succeeded(&sections, SEC_DISKS_RC)?;
            ensure_section_succeeded(&sections, SEC_PROCESSES_RC)?;
            let disks_text = sections.get(SEC_DISKS).map(String::as_str).unwrap_or("");
            let processes_text = sections
                .get(SEC_PROCESSES)
                .map(String::as_str)
                .unwrap_or("");
            let disks = parse_linux_disks(disks_text);
            let (process_count, running_process_count, processes) =
                parse_linux_processes(processes_text);
            let parsed_devices = parse_script_device_probes(&sections, device_plan);
            self.device_probe_cache.record(&target, &parsed_devices);
            (
                disks,
                process_count,
                running_process_count,
                processes,
                parsed_devices.gpus,
                parsed_devices
                    .gpu_status
                    .unwrap_or(ServerInfoProbeStatus::NotSampled),
                parsed_devices.npus,
                parsed_devices
                    .npu_status
                    .unwrap_or(ServerInfoProbeStatus::NotSampled),
            )
        } else {
            (
                Vec::new(),
                None,
                None,
                Vec::new(),
                Vec::new(),
                ServerInfoProbeStatus::NotSampled,
                Vec::new(),
                ServerInfoProbeStatus::NotSampled,
            )
        };

        let captured_at = unix_time_ms();
        Ok(ServerInfoSnapshot {
            target,
            captured_at_unix_ms: captured_at,
            sample_times: ServerInfoSampleTimes {
                static_info_at_unix_ms: collect_static.then_some(captured_at),
                fast_at_unix_ms: collect_fast.then_some(captured_at),
                slow_at_unix_ms: collect_slow.then_some(captured_at),
                gpu_at_unix_ms: collect_slow.then_some(captured_at),
                npu_at_unix_ms: collect_slow.then_some(captured_at),
            },
            uptime_seconds,
            hostname,
            operating_system: collect_static.then(|| operating_system.trim().to_owned()),
            architecture,
            kernel,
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
            gpu_probe_status,
            gpus,
            npu_probe_status,
            npus,
        })
    }

    /// stats 与容器内慢探针分层读取；可选探针失败不会遮蔽其他资源状态。
    ///
    /// @author kongweiguang
    async fn collect_container(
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

    /// 优先通过单次 `sh -c` 合并脚本采集容器静态与慢速详情；若容器不含 `sh`（NotFound），
    /// 自动回退至逐命令 `runtime exec` 探测，保持单探针失败不影响其余字段的容错语义。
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

            // 磁盘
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

            // 网络计数器（容器内 /proc/net/dev 优先，读失败时保留 stats 提供的 container 汇总计数）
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

            // 进程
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

        // 无 `sh` 的 distroless/极简容器（127 NotFound 或部分 runc 返回 126 PermissionDenied）：
        // 降级为逐命令固定 argv 探测，尽力读取可用字段。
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

    /// 针对不含 `/bin/sh` 的容器逐项尝试固定 argv 探针，保证容错不退化。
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

    /// 容器探针用固定 argv 调用 runtime exec，避免 shell 拼接容器名或内部路径。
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

    /// 可选容器命令失败时只投影脱敏状态，取消则仍终止当前快照请求。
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

/// 判断复用 SSH lease 上的采样错误是否应触发淘汰重建并透明重试一次。
///
/// 仅在底层连接或通道明确断开（`Infrastructure`）时重建一次；认证失败、超时、远端命令非零退出、
/// 能力不支持与取消都不应透明重撞，避免在故障或限流窗口把建连次数翻倍。
///
/// @author kongweiguang
fn should_retry_on_fresh_lease(error: &AppError) -> bool {
    matches!(
        error.public_code(),
        PublicErrorCode::Infrastructure | PublicErrorCode::Conflict
    )
}

/// 以有界短超时关闭被驱逐或出错的监控租约，避免半死连接拖住新的采样周期。
///
/// @author kongweiguang
async fn close_lease_best_effort(lease: &RemoteConnectionLease, reason: &str) {
    let deadline = tokio::time::Instant::now() + LEASE_CLOSE_TIMEOUT;
    let _ = lease.close_until(deadline, reason).await;
}

/// 批量关闭从租约池驱逐出来的多个空闲连接。
///
/// @author kongweiguang
async fn close_leases_best_effort(leases: Vec<RemoteConnectionLease>, reason: &str) {
    for lease in leases {
        close_lease_best_effort(&lease, reason).await;
    }
}

/// 校验合并脚本中的必需命令退出码；非零退出按 `RemoteExit` 传播以保留既有错误契约。
///
/// @author kongweiguang
fn ensure_section_succeeded(sections: &HashMap<&str, String>, rc_key: &str) -> AppResult<()> {
    match section_exit_code(sections, rc_key) {
        Some(0) => Ok(()),
        Some(code) => Err(AppError::remote_exit(Some(code))),
        None => Err(AppError::infrastructure("远程资源探针缺少分段状态码")),
    }
}

/// 为当前网卡列表构造占位未知速率（None），绝不伪造零速率。
///
/// @author kongweiguang
fn unknown_network_rates(counters: &[NetworkCounterSnapshot]) -> Vec<NetworkRateSnapshot> {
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
fn derive_first_frame_network_rates(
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
fn cpu_counters_regressed(previous: &[Vec<u64>], current: &[Vec<u64>]) -> bool {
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
fn probe_status_for_tier(sampled: bool) -> ServerInfoProbeStatus {
    if sampled {
        ServerInfoProbeStatus::Available
    } else {
        ServerInfoProbeStatus::NotSampled
    }
}

/// 把诊断 GPU 契约投影到运维快照，保留平台共有字段且不伪造功耗数据。
fn runtime_gpus_to_snapshots(gpus: Vec<RuntimeGpuHealth>) -> Vec<GpuSnapshot> {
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
fn unavailable_gpu_status(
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
fn empty_snapshot(target: ServerInfoTarget) -> ServerInfoSnapshot {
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
fn parse_linux_identity_output(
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
fn parse_linux_uptime_f64(output: &str) -> Option<f64> {
    let seconds = output.split_whitespace().next()?.parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

/// Linux `/proc/uptime` 首列允许小数秒；拒绝负数、非有限值和损坏文本，避免把未知伪装成零。
///
/// @author kongweiguang
fn parse_linux_uptime(output: &str) -> Option<u64> {
    parse_linux_uptime_f64(output).map(|seconds| seconds.floor() as u64)
}

/// 在受控超时与取消窗口内执行单条 SSH exec 并 drain stdout/stderr 到 EOF，防止半开连接永久挂起。
///
/// @author kongweiguang
async fn run_remote(
    lease: &RemoteConnectionLease,
    program: &str,
    args: Vec<String>,
    cancel: &CancellationToken,
) -> AppResult<String> {
    let operation_cancel = cancel.child_token();
    let mut stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::cancelled("资源采样已取消")),
        result = tokio::time::timeout(
            REMOTE_SCRIPT_TIMEOUT,
            lease.exec_stream(
                ExecRequest {
                    program: program.to_owned(),
                    args,
                    environment: Default::default(),
                    working_directory: None,
                },
                operation_cancel.clone(),
            ),
        ) => match result {
            Ok(result) => result?,
            Err(_) => {
                operation_cancel.cancel();
                return Err(AppError::timeout("远程资源采样"));
            }
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = None;
    let deadline = tokio::time::sleep(REMOTE_SCRIPT_TIMEOUT);
    tokio::pin!(deadline);

    let operation = async {
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    operation_cancel.cancel();
                    return Err(AppError::cancelled("资源采样已取消"));
                }
                _ = &mut deadline => {
                    operation_cancel.cancel();
                    return Err(AppError::timeout("远程资源采样"));
                }
                event = stream.next_event() => event?,
            };
            let Some(event) = event else { break };
            match event {
                CommandEvent::Stdout(bytes) => append_limited(&mut stdout, bytes)?,
                CommandEvent::Stderr(bytes) => append_limited(&mut stderr, bytes)?,
                CommandEvent::Exited { code, signal } => {
                    if signal.is_some() {
                        return Err(AppError::infrastructure("远程资源探针被信号中断"));
                    }
                    exit_code = code.and_then(|code| i32::try_from(code).ok());
                }
            }
        }
        if exit_code != Some(0) {
            return Err(AppError::remote_exit(exit_code));
        }
        String::from_utf8(stdout)
            .map_err(|_| AppError::infrastructure("远程资源探针输出不是 UTF-8"))
    }
    .await;

    let closed = tokio::time::timeout(REMOTE_STREAM_CLEANUP_TIMEOUT, stream.close()).await;
    let closed = match closed {
        Ok(result) => result,
        Err(_) => Err(AppError::timeout("关闭远程资源采样通道")),
    };
    match (operation, closed) {
        (Ok(output), Ok(())) => Ok(output),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(cleanup)) => Err(operation.with_source(cleanup)),
    }
}

/// 单条命令输出设有上限，资源列表过大时返回错误而不是解析截断内容。
fn append_limited(output: &mut Vec<u8>, bytes: Vec<u8>) -> AppResult<()> {
    if output.len().saturating_add(bytes.len()) > REMOTE_COMMAND_LIMIT {
        return Err(AppError::infrastructure("远程资源探针输出超过读取上限"));
    }
    output.extend_from_slice(&bytes);
    Ok(())
}

/// 从轻量 `/proc/cpuinfo` 片段提取 CPU 型号，兼容 x86(`model name`) 与 ARM(`Hardware`/`Processor`)。
///
/// @author kongweiguang
fn parse_cpu_model(cpuinfo: &str) -> Option<String> {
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
fn compute_linux_cpu(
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
fn parse_cpu_counters(output: &str) -> AppResult<Vec<Vec<u64>>> {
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
fn cpu_usage(previous: &[u64], current: &[u64]) -> Option<f64> {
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
fn parse_linux_memory(output: &str) -> AppResult<MemorySnapshot> {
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
fn parse_linux_disks(output: &str) -> Vec<DiskSnapshot> {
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
fn parse_linux_network(output: &str) -> Vec<NetworkCounterSnapshot> {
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
fn parse_linux_processes(output: &str) -> (Option<u64>, Option<u64>, Vec<ProcessSnapshot>) {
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
fn parse_percent(value: &str) -> Option<f64> {
    let percent = value.trim().trim_end_matches('%').parse::<f64>().ok()?;
    (percent.is_finite() && (0.0..=100.0).contains(&percent)).then_some(percent)
}

/// Docker 的人类可读内存值转为字节；单位缺失或格式不明时返回空值。
fn parse_memory_usage(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (used, total) = value.split_once('/')?;
    Some((parse_size(used.trim()), parse_size(total.trim())))
}

/// Docker/Podman 的 NetIO 顺序为接收和发送累计字节；只在两项单位都能解析时输出。
fn parse_network_io(value: &str) -> Option<(u64, u64)> {
    let (received, sent) = value.split_once('/')?;
    Some((parse_size(received.trim())?, parse_size(sent.trim())?))
}

/// 转换常见 SI/IEC 单位，避免把未识别单位猜成字节。
fn parse_size(value: &str) -> Option<u64> {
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
fn json_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    })
}

/// sysinfo 的数值统一为 finite 可用值，零内存容量表示 unavailable 而非伪精确数据。
fn finite_percent(value: f32) -> Option<f64> {
    (value.is_finite() && (0.0..=100.0).contains(&value)).then_some(value as f64)
}

/// 无法区分的零容量保持 None，避免 UI 将无 swap 或不可读容量显示成真实零。
fn positive(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

/// 空白命令输出不作为主机名或系统信息写入快照。
fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// 领域时间以 Unix 毫秒保存，系统时钟早于 epoch 时明确使用零基线。
fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "../../tests/unit/linux_identity.rs"]
mod linux_identity_tests;

#[cfg(test)]
#[path = "../../tests/unit/server_info.rs"]
mod tests;

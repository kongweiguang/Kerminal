//! 本机、Linux SSH 主机与容器资源采样适配。
//!
//! 通过单命令合并 POSIX 脚本、跨帧 CPU tick 差分、硬件负探针 TTL 缓存、有界 SSH 监控连接复用池
//! 与持久本机 sysinfo 采样器消除串行 exec 和重复握手开销，同时保持既有取消、超时与错误语义。
//!
//! @author kongweiguang

mod caches;
mod container;
mod local;
mod parsers;
mod probes;

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        CommandEvent, ConnectionIntent, ExecRequest, RemoteConnectionLease,
        RemoteConnectionService, RemoteShellDialect,
    },
    operations::{OperationsCommandExecutor, ServerInfoCollector, ServerInfoTier},
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        CpuSnapshot, MemorySnapshot, ServerInfoProbeStatus, ServerInfoSampleTimes,
        ServerInfoSnapshot, ServerInfoTarget,
    },
};
use tokio_util::sync::CancellationToken;

use self::caches::{CachedMonitorLease, CpuStatBaselineCache, DeviceProbeCache, MonitorLeasePool};
use self::local::{LocalSystemSampler, collect_local_snapshot};
use self::parsers::{
    append_limited, compute_linux_cpu, cpu_counters_regressed, derive_first_frame_network_rates,
    ensure_section_succeeded, nonempty, parse_cpu_counters, parse_cpu_model, parse_linux_disks,
    parse_linux_identity_output, parse_linux_memory, parse_linux_network, parse_linux_processes,
    parse_linux_uptime, parse_linux_uptime_f64, probe_status_for_tier, runtime_gpus_to_snapshots,
    unavailable_gpu_status, unix_time_ms, unknown_network_rates,
};
use self::probes::{
    DeviceProbePlan, LinuxProbeScriptOptions, SEC_CPUINFO, SEC_DISKS, SEC_DISKS_RC, SEC_HOSTNAME,
    SEC_IDENTITY, SEC_LOADAVG, SEC_LOADAVG_RC, SEC_MEMINFO, SEC_MEMINFO_RC, SEC_NET_DEV,
    SEC_NET_DEV_AFTER, SEC_NET_DEV_AFTER_RC, SEC_NET_DEV_BEFORE, SEC_NET_DEV_RC, SEC_OS,
    SEC_PROCESSES, SEC_PROCESSES_RC, SEC_STAT, SEC_STAT_AFTER, SEC_STAT_AFTER_RC, SEC_STAT_BEFORE,
    SEC_STAT_BEFORE_RC, SEC_STAT_RC, SEC_UPTIME, SEC_UPTIME_AFTER, SEC_UPTIME_BEFORE,
    build_linux_cpu_recovery_script, build_linux_probe_script, parse_script_device_probes,
    parse_script_sections,
};

const REMOTE_SCRIPT_TIMEOUT: Duration = Duration::from_secs(12);
const REMOTE_STREAM_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
const LEASE_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const CPU_BASELINE_TTL: Duration = Duration::from_secs(60);
const MAX_CPU_BASELINE_ENTRIES: usize = 32;
const NEGATIVE_DEVICE_PROBE_TTL: Duration = Duration::from_secs(300);
const MAX_DEVICE_PROBE_CACHE_ENTRIES: usize = 32;
const MAX_MONITOR_LEASE_ENTRIES: usize = 6;
const MONITOR_LEASE_IDLE_TTL: Duration = Duration::from_secs(60);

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
                let mut snapshot =
                    collect_local_snapshot(Arc::clone(&self.local_sampler), tier, &cancel).await?;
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

#[cfg(test)]
#[path = "../../tests/unit/linux_identity.rs"]
mod linux_identity_tests;

#[cfg(test)]
#[path = "../../tests/unit/server_info.rs"]
mod tests;

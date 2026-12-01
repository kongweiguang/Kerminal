//! 系统资源采样 adapter 的平台隔离测试：覆盖容器合并探针、降级容错与 SSH 合并脚本/租约复用池。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        CommandEvent, CommandInputHandle, CommandStreamHandle, ConnectionIntent, ExecRequest,
        OpenSftpRequest, RemoteCommandInput, RemoteCommandStream, RemoteConnectionHandle,
        RemoteConnectionLease, RemoteConnectionService, RemoteForwardHandle, RemoteForwardRequest,
        RemoteShellDialect, SftpChannelHandle, ShellScriptRequest, TerminalOpenRequest,
        TunnelChannelHandle, TunnelRequest,
    },
    operations::{
        CommandExecutionLimits, CommandExecutionResult, CommandExecutionTarget, CommandInvocation,
        ContainerStageCleanupCapability, ContainerStageCleanupRequest, OperationsCommandExecutor,
        OperationsCommandStream, ServerInfoCollector, ServerInfoTier,
    },
    sessions::SessionTransport,
};
use kerminal_domain::{
    connections::ConnectionCapabilities,
    files::ContainerRuntime,
    identity::HostId,
    operations::{ServerInfoProbeFailure, ServerInfoProbeStatus, ServerInfoTarget},
};
use kerminal_infrastructure::operations::SystemServerInfoCollector;
use tokio_util::sync::CancellationToken;

/// 收拢脚本化命令响应队列的共享类型，避免测试替身字段重复暴露同步容器细节。
///
/// @author kongweiguang
type CommandResponseQueue =
    Arc<Mutex<VecDeque<(Option<String>, AppResult<CommandExecutionResult>)>>>;

#[derive(Clone)]
struct CommandResponse {
    responses: CommandResponseQueue,
    calls: Arc<Mutex<Vec<(CommandExecutionTarget, CommandInvocation)>>>,
}

impl CommandResponse {
    /// 一次性返回结构化命令结果并记录 argv，禁止测试通过启动真实容器服务。
    fn new(result: AppResult<CommandExecutionResult>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(VecDeque::from([(None, result)]))),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 按固定程序顺序回放结果；容器 exec 项以 argv 中的内层命令名标识。
    ///
    /// @author kongweiguang
    fn scripted(responses: Vec<(&str, AppResult<CommandExecutionResult>)>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(
                responses
                    .into_iter()
                    .map(|(program, response)| (Some(program.to_owned()), response))
                    .collect(),
            )),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

/// 仅将 Docker/Podman `exec --` 的内层命令名用于脚本匹配，保留外层 stats 的 runtime 名。
///
/// @author kongweiguang
fn container_exec_program(invocation: &CommandInvocation) -> Option<&str> {
    if !matches!(invocation.program.as_str(), "docker" | "podman")
        || invocation.arguments.first().map(String::as_str) != Some("exec")
        || invocation.arguments.get(1).map(String::as_str) != Some("--")
    {
        return None;
    }

    invocation.arguments.get(3).map(String::as_str)
}

#[async_trait]
impl OperationsCommandExecutor for CommandResponse {
    /// 按调用边界匹配回放结果：runtime 命令匹配外层程序，exec 探针匹配固定 argv 的内层命令。
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        let program = invocation.program.clone();
        let scripted_program = container_exec_program(&invocation)
            .unwrap_or(program.as_str())
            .to_owned();
        self.calls
            .lock()
            .expect("call mutex poisoned")
            .push((target, invocation));
        let (expected_program, response) = self
            .responses
            .lock()
            .expect("result mutex poisoned")
            .pop_front()
            .ok_or_else(|| AppError::infrastructure("test command result was already consumed"))?;
        if expected_program
            .as_deref()
            .is_some_and(|expected| expected != scripted_program.as_str())
        {
            return Err(AppError::infrastructure(
                "test command program did not match the scripted response",
            ));
        }
        response
    }

    /// 采样不写 stdin，测试执行器明确拒绝未规划的输入型命令。
    async fn execute_with_input(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _input: Vec<u8>,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        Err(AppError::unsupported("test executor has no stdin"))
    }

    /// 采样 fixture 仅回放有限 JSON，不创建长期双向命令流资源。
    async fn execute_stream(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<OperationsCommandStream> {
        Err(AppError::unsupported("test executor has no command stream"))
    }

    /// 只读采样 fixture 不拥有容器 staging 资源，显式拒绝签发清理能力。
    fn reserve_container_stage_cleanup(
        &self,
        _request: ContainerStageCleanupRequest,
    ) -> AppResult<Arc<dyn ContainerStageCleanupCapability>> {
        Err(AppError::unsupported(
            "test executor does not create container staging resources",
        ))
    }

    /// 该 fixture 没有后台资源，退出前 quiesce 无额外动作。
    fn begin_shutdown(&self, _deadline: tokio::time::Instant) {}

    /// 此 fixture 不创建后台任务，因此其绝对截止清理没有资源需要 join。
    async fn shutdown_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

struct NoRemoteConnections;

#[async_trait]
impl RemoteConnectionService for NoRemoteConnections {
    /// 当前场景仅测试本机和容器采样，不允许 fixture 意外建立真实 SSH 连接。
    async fn connect(
        &self,
        _host_id: HostId,
        _intent: ConnectionIntent,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        Err(AppError::unsupported("test SSH connection is disabled"))
    }
}

/// 隔离测试用 SSH exec 回放条目，可模拟脚本 stdout 输出或底层连接错误。
///
/// @author kongweiguang
enum FakeExecOutcome {
    Stdout(String),
    Error(AppError),
}

/// 记录 SSH 连接建立/关闭次数与全部 exec 脚本调用，隔离验证连接复用、重建和零 sleep 行为。
///
/// @author kongweiguang
#[derive(Clone)]
struct FakeRemoteConnections {
    outcomes: Arc<Mutex<VecDeque<FakeExecOutcome>>>,
    exec_calls: Arc<Mutex<Vec<(usize, ExecRequest)>>>,
    connect_count: Arc<AtomicUsize>,
    close_count: Arc<AtomicUsize>,
    closed_lease_ids: Arc<Mutex<Vec<usize>>>,
}

impl FakeRemoteConnections {
    /// 以有序响应队列构造 Fake SSH 连接服务。
    ///
    /// @author kongweiguang
    fn new(outcomes: Vec<FakeExecOutcome>) -> Self {
        Self {
            outcomes: Arc::new(Mutex::new(outcomes.into_iter().collect())),
            exec_calls: Arc::new(Mutex::new(Vec::new())),
            connect_count: Arc::new(AtomicUsize::new(0)),
            close_count: Arc::new(AtomicUsize::new(0)),
            closed_lease_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn connects(&self) -> usize {
        self.connect_count.load(Ordering::SeqCst)
    }

    fn closes(&self) -> usize {
        self.close_count.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RemoteConnectionService for FakeRemoteConnections {
    /// 每次 connect 分配递增 lease_id 以便断言复用与断线重建。
    ///
    /// @author kongweiguang
    async fn connect(
        &self,
        host_id: HostId,
        _intent: ConnectionIntent,
        cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("test connect cancelled"));
        }
        let lease_id = self.connect_count.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(RemoteConnectionLease::new(Arc::new(FakeRemoteHandle {
            lease_id,
            host_id,
            service: self.clone(),
        })))
    }
}

struct FakeRemoteHandle {
    lease_id: usize,
    host_id: HostId,
    service: FakeRemoteConnections,
}

#[async_trait]
impl RemoteConnectionHandle for FakeRemoteHandle {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities {
            terminal: false,
            exec: true,
            sftp: false,
            tunnel: false,
            launch_rdp: false,
        }
    }

    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Posix
    }

    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported("fake handle has no terminal"))
    }

    /// 记录脚本内容并按队列回放 stdout 或注入故障错误。
    ///
    /// @author kongweiguang
    async fn exec_stream(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("fake exec cancelled"));
        }
        self.service
            .exec_calls
            .lock()
            .expect("exec calls mutex poisoned")
            .push((self.lease_id, request));
        let outcome = self
            .service
            .outcomes
            .lock()
            .expect("outcomes mutex poisoned")
            .pop_front()
            .ok_or_else(|| AppError::infrastructure("no fake SSH exec outcome remaining"))?;
        match outcome {
            FakeExecOutcome::Stdout(stdout) => Ok(CommandStreamHandle::new(Box::new(
                FakeCommandStream::with_stdout(stdout),
            ))),
            FakeExecOutcome::Error(error) => Err(error),
        }
    }

    async fn exec_shell(
        &self,
        _request: ShellScriptRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("fake handle uses exec_stream"))
    }

    async fn open_sftp(
        &self,
        _request: OpenSftpRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        Err(AppError::unsupported("fake handle has no sftp"))
    }

    async fn open_tunnel(
        &self,
        _request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("fake handle has no tunnel"))
    }

    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("fake handle has no remote forward"))
    }

    /// 记录被关闭的 lease_id，验证淘汰、故障和 shutdown 收口都显式关闭了连接。
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: tokio::time::Instant, _reason: &str) -> AppResult<()> {
        self.service.close_count.fetch_add(1, Ordering::SeqCst);
        self.service
            .closed_lease_ids
            .lock()
            .expect("closed lease ids poisoned")
            .push(self.lease_id);
        Ok(())
    }
}

struct FakeCommandInput;

#[async_trait]
impl RemoteCommandInput for FakeCommandInput {
    async fn write_stdin(&self, _bytes: Vec<u8>) -> AppResult<()> {
        Ok(())
    }

    async fn close_stdin(&self) -> AppResult<()> {
        Ok(())
    }
}

struct FakeCommandStream {
    events: VecDeque<CommandEvent>,
}

impl FakeCommandStream {
    fn with_stdout(stdout: String) -> Self {
        Self {
            events: VecDeque::from([
                CommandEvent::Stdout(stdout.into_bytes()),
                CommandEvent::Exited {
                    code: Some(0),
                    signal: None,
                },
            ]),
        }
    }
}

#[async_trait]
impl RemoteCommandStream for FakeCommandStream {
    async fn next_event(&mut self) -> AppResult<Option<CommandEvent>> {
        Ok(self.events.pop_front())
    }

    fn input_handle(&self) -> CommandInputHandle {
        CommandInputHandle::new(Arc::new(FakeCommandInput))
    }

    async fn close_until(&mut self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

/// 构造标准 Linux 首帧 Fast 合并脚本输出，含双帧 `/proc/stat` 与 `/proc/net/dev`。
///
/// @author kongweiguang
fn sample_first_frame_fast_output() -> String {
    concat!(
        "===KERMINAL_SI_OS===\nLinux\n",
        "===KERMINAL_SI_LOADAVG===\n0.40 0.30 0.20 1/120 42\n",
        "===KERMINAL_SI_LOADAVG_RC===\n0\n",
        "===KERMINAL_SI_MEMINFO===\nMemTotal: 16384 kB\nMemAvailable: 8192 kB\nCached: 2048 kB\n",
        "===KERMINAL_SI_MEMINFO_RC===\n0\n",
        "===KERMINAL_SI_UPTIME_BEFORE===\n1000.00 500.00\n",
        "===KERMINAL_SI_STAT_BEFORE===\ncpu  100 0 100 800 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0\ncpu1 50 0 50 400 0 0 0 0\n",
        "===KERMINAL_SI_STAT_BEFORE_RC===\n0\n",
        "===KERMINAL_SI_NET_DEV_BEFORE===\nInter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n",
        "===KERMINAL_SI_NET_DEV_BEFORE_RC===\n0\n",
        "===KERMINAL_SI_UPTIME_AFTER===\n1000.25 500.20\n",
        "===KERMINAL_SI_STAT_AFTER===\ncpu  150 0 150 900 0 0 0 0\ncpu0 75 0 75 450 0 0 0 0\ncpu1 75 0 75 450 0 0 0 0\n",
        "===KERMINAL_SI_STAT_AFTER_RC===\n0\n",
        "===KERMINAL_SI_NET_DEV_AFTER===\nInter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 1500 0 0 0 0 0 0 0 3000 0 0 0 0 0 0 0\n",
        "===KERMINAL_SI_NET_DEV_AFTER_RC===\n0\n",
    )
    .to_owned()
}

/// 构造稳态零 sleep Fast 合并脚本输出，用于验证与上一帧 `/proc/stat` 基线直接差分。
///
/// @author kongweiguang
fn sample_steady_fast_output(cpu_line: &str, cpu0_line: &str, cpu1_line: &str) -> String {
    format!(
        concat!(
            "===KERMINAL_SI_OS===\nLinux\n",
            "===KERMINAL_SI_LOADAVG===\n0.60 0.45 0.30 2/120 43\n",
            "===KERMINAL_SI_LOADAVG_RC===\n0\n",
            "===KERMINAL_SI_MEMINFO===\nMemTotal: 16384 kB\nMemAvailable: 4096 kB\n",
            "===KERMINAL_SI_MEMINFO_RC===\n0\n",
            "===KERMINAL_SI_UPTIME===\n1002.25 501.00\n",
            "===KERMINAL_SI_STAT===\n{}\n{}\n{}\n",
            "===KERMINAL_SI_STAT_RC===\n0\n",
            "===KERMINAL_SI_NET_DEV===\nInter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 3500 0 0 0 0 0 0 0 7000 0 0 0 0 0 0 0\n",
            "===KERMINAL_SI_NET_DEV_RC===\n0\n",
        ),
        cpu_line, cpu0_line, cpu1_line
    )
}

/// 构造 Slow 合并脚本输出，模拟无显卡主机与命中负缓存跳过硬件探测。
///
/// @author kongweiguang
fn sample_slow_output(include_missing_devices: bool) -> String {
    let mut output = concat!(
        "===KERMINAL_SI_OS===\nLinux\n",
        "===KERMINAL_SI_DISKS===\nFilesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 1024 256 768 25% /\n",
        "===KERMINAL_SI_DISKS_RC===\n0\n",
        "===KERMINAL_SI_PROCESSES===\n101 R 1.5 2.0 64 bash\n102 S 0.0 0.5 32 sshd\n",
        "===KERMINAL_SI_PROCESSES_RC===\n0\n",
    )
    .to_owned();
    if include_missing_devices {
        output.push_str(concat!(
            "===KERMINAL_SI_GPU_NVIDIA===\n\n",
            "===KERMINAL_SI_GPU_NVIDIA_RC===\n127\n",
            "===KERMINAL_SI_GPU_LSPCI===\n",
            "===KERMINAL_SI_GPU_LSPCI_RC===\n127\n",
            "===KERMINAL_SI_NPU===\n",
            "===KERMINAL_SI_NPU_RC===\n127\n",
        ));
    }
    output
}

/// Docker stats 的人类可读单位应转为字节，并保留计数缺失时的空值语义。
#[tokio::test]
async fn container_stats_are_parsed_without_opening_a_terminal() {
    let commands = CommandResponse::new(Ok(CommandExecutionResult {
        stdout: br#"{"ID":"abc123","CPUPerc":"12.50%","MemPerc":"25.00%","MemUsage":"256MiB / 1GiB","PIDs":"4","NetIO":"10kB / 12kB"}"#.to_vec(),
        stderr: Vec::new(),
        exit_code: Some(0),
        truncated: false,
        input_complete: true,
    }));
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands.clone()), Arc::new(NoRemoteConnections));
    let snapshot = collector
        .collect(
            ServerInfoTarget::Container {
                host_id: None,
                runtime: ContainerRuntime::Docker,
                container_id: "abc123".to_owned(),
            },
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await
        .expect("container sample should parse");

    assert_eq!(snapshot.cpu.usage_percent, Some(12.5));
    assert_eq!(snapshot.memory.total_bytes, Some(1024 * 1024 * 1024));
    assert_eq!(snapshot.memory.used_bytes, Some(256 * 1024 * 1024));
    assert_eq!(snapshot.process_count, Some(4));
    assert_eq!(snapshot.running_process_count, None);
    assert!(snapshot.sample_times.fast_at_unix_ms.is_some());
    assert!(snapshot.sample_times.slow_at_unix_ms.is_none());
    assert_eq!(snapshot.network_counters.len(), 1);
    assert_eq!(snapshot.network_counters[0].rx_bytes, 10 * 1024);
    assert_eq!(snapshot.network_counters[0].tx_bytes, 12 * 1024);
    assert_eq!(
        snapshot.network_probe_status,
        ServerInfoProbeStatus::Available
    );
    let calls = commands.calls.lock().expect("call mutex poisoned");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1.program, "docker");
    assert!(calls[0].1.arguments.contains(&"--no-stream".to_owned()));
}

/// 静态层通过单次合并 `sh -c` 读取带标签的 Linux 身份与 hostname，不触发 stats 或慢速探针。
///
/// @author kongweiguang
#[tokio::test]
async fn container_static_tier_does_not_issue_runtime_stats_probe() {
    let commands = CommandResponse::scripted(vec![(
        "sh",
        Ok(CommandExecutionResult {
            stdout: concat!(
                "===KERMINAL_SI_IDENTITY===\n",
                "os=Linux\narchitecture=x86_64\nkernel=6.1.0\n",
                "===KERMINAL_SI_HOSTNAME===\n",
                "demo-container\n",
            )
            .as_bytes()
            .to_vec(),
            stderr: Vec::new(),
            exit_code: Some(0),
            truncated: false,
            input_complete: true,
        }),
    )]);
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands.clone()), Arc::new(NoRemoteConnections));
    let snapshot = collector
        .collect(
            ServerInfoTarget::Container {
                host_id: None,
                runtime: ContainerRuntime::Docker,
                container_id: "abc123".to_owned(),
            },
            ServerInfoTier::Static,
            CancellationToken::new(),
        )
        .await
        .expect("static container projection should be available");

    assert!(snapshot.sample_times.fast_at_unix_ms.is_none());
    assert!(snapshot.sample_times.static_info_at_unix_ms.is_some());
    assert_eq!(snapshot.hostname.as_deref(), Some("demo-container"));
    assert_eq!(snapshot.operating_system.as_deref(), Some("Linux"));
    assert_eq!(snapshot.architecture.as_deref(), Some("x86_64"));
    assert_eq!(snapshot.kernel.as_deref(), Some("6.1.0"));
    assert_eq!(
        snapshot.network_probe_status,
        ServerInfoProbeStatus::NotSampled
    );
    let calls = commands.calls.lock().expect("call mutex poisoned");
    assert_eq!(calls.len(), 1);
    assert_eq!(container_exec_program(&calls[0].1), Some("sh"));
    assert_eq!(calls[0].1.arguments.get(4).map(String::as_str), Some("-c"));
    let script = calls[0]
        .1
        .arguments
        .get(5)
        .expect("identity probe should pass merged script to sh -c");
    assert!(script.contains("os="));
    assert!(script.contains("architecture="));
    assert!(script.contains("kernel="));
    assert!(script.contains("/etc/os-release"));
    assert!(script.contains("===KERMINAL_SI_HOSTNAME==="));
    assert!(!script.contains("df -Pk"));
    assert!(calls.iter().all(|(_, invocation)| {
        invocation.program == "docker" && !invocation.arguments.iter().any(|arg| arg == "stats")
    }));
}

/// sh 命令匹配成功但未返回带标签的 Linux 标识时，静态采样仍必须拒绝。
///
/// @author kongweiguang
#[tokio::test]
async fn container_static_tier_rejects_unparseable_system_identity() {
    let commands = CommandResponse::scripted(vec![(
        "sh",
        Ok(CommandExecutionResult {
            stdout: br#"{"ID":"abc123"}"#.to_vec(),
            stderr: Vec::new(),
            exit_code: Some(0),
            truncated: false,
            input_complete: true,
        }),
    )]);
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands.clone()), Arc::new(NoRemoteConnections));

    let result = collector
        .collect(
            ServerInfoTarget::Container {
                host_id: None,
                runtime: ContainerRuntime::Docker,
                container_id: "abc123".to_owned(),
            },
            ServerInfoTier::Static,
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(
        result,
        Err(error) if error.public_code() == PublicErrorCode::Unsupported
    ));
    let calls = commands.calls.lock().expect("call mutex poisoned");
    assert_eq!(calls.len(), 1);
    assert_eq!(container_exec_program(&calls[0].1), Some("sh"));
}

/// 容器 Full 层仅通过 1 次 stats + 1 次合并 `sh -c` 采集静态、磁盘、网卡、进程与设备详情。
///
/// @author kongweiguang
#[tokio::test]
async fn container_full_tier_collects_static_slow_and_device_details() {
    let commands = CommandResponse::scripted(vec![
        (
            "docker",
            Ok(CommandExecutionResult {
                stdout: br#"{"CPUPerc":"12.50%","MemUsage":"256MiB / 1GiB","MemPerc":"25.00%","PIDs":"4","NetIO":"10kB / 12kB"}"#.to_vec(),
                stderr: Vec::new(),
                exit_code: Some(0),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "sh",
            Ok(CommandExecutionResult {
                stdout: concat!(
                    "===KERMINAL_SI_IDENTITY===\n",
                    "os=Linux\ndistribution=\"Ubuntu 22.04.5 LTS\"\narchitecture=x86_64\nkernel=6.1.0\n",
                    "===KERMINAL_SI_HOSTNAME===\n",
                    "demo-container\n",
                    "===KERMINAL_SI_DISKS===\n",
                    "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 1024 256 768 25% /\n",
                    "===KERMINAL_SI_DISKS_RC===\n0\n",
                    "===KERMINAL_SI_NET_DEV===\n",
                    "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 100 0 0 0 0 0 0 0 200 0 0 0 0 0 0 0\n",
                    "===KERMINAL_SI_NET_DEV_RC===\n0\n",
                    "===KERMINAL_SI_PROCESSES===\n",
                    "101 R 1.5 2.0 64 bash\n102 S 0.0 0.5 32 sshd\n",
                    "===KERMINAL_SI_PROCESSES_RC===\n0\n",
                    "===KERMINAL_SI_GPU_NVIDIA===\n",
                    "NVIDIA RTX 4090, 555.42, 24576, 6144, 36.5, 54, 220.1\n",
                    "===KERMINAL_SI_GPU_NVIDIA_RC===\n0\n",
                    "===KERMINAL_SI_NPU===\n",
                    "| 2 910B4 | OK | 84 W 44 C |\n| 0 | 0000:06:00.0 | 0 %, 4 / 8 MB, 2657 / 32768 MB |\n",
                    "===KERMINAL_SI_NPU_RC===\n0\n",
                )
                .as_bytes()
                .to_vec(),
                stderr: Vec::new(),
                exit_code: Some(0),
                truncated: false,
                input_complete: true,
            }),
        ),
    ]);
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands.clone()), Arc::new(NoRemoteConnections));
    let snapshot = collector
        .collect(
            ServerInfoTarget::Container {
                host_id: None,
                runtime: ContainerRuntime::Docker,
                container_id: "abc123".to_owned(),
            },
            ServerInfoTier::Full,
            CancellationToken::new(),
        )
        .await
        .expect("full container sample should retain supported data");

    assert_eq!(snapshot.hostname.as_deref(), Some("demo-container"));
    assert_eq!(
        snapshot.operating_system.as_deref(),
        Some("Ubuntu 22.04.5 LTS")
    );
    assert_eq!(snapshot.architecture.as_deref(), Some("x86_64"));
    assert_eq!(snapshot.kernel.as_deref(), Some("6.1.0"));
    assert_eq!(snapshot.disks.len(), 1);
    assert_eq!(snapshot.disks[0].total_bytes, Some(1024 * 1024));
    assert_eq!(snapshot.network_counters[0].name, "eth0");
    assert_eq!(snapshot.network_counters[0].rx_bytes, 100);
    assert_eq!(snapshot.process_count, Some(2));
    assert_eq!(snapshot.running_process_count, Some(1));
    assert_eq!(snapshot.gpus[0].vendor.as_deref(), Some("NVIDIA"));
    assert_eq!(snapshot.npus[0].chip_id, Some(0));
    assert_eq!(snapshot.gpu_probe_status, ServerInfoProbeStatus::Available);
    assert_eq!(snapshot.npu_probe_status, ServerInfoProbeStatus::Available);
    assert!(snapshot.sample_times.static_info_at_unix_ms.is_some());
    assert!(snapshot.sample_times.slow_at_unix_ms.is_some());
    assert!(snapshot.sample_times.gpu_at_unix_ms.is_some());
    assert!(snapshot.sample_times.npu_at_unix_ms.is_some());
    let calls = commands.calls.lock().expect("call mutex poisoned");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1.program, "docker");
    assert_eq!(
        calls[0].1.arguments.first().map(String::as_str),
        Some("stats")
    );
    assert_eq!(container_exec_program(&calls[1].1), Some("sh"));
}

/// 容器单探针失败（如缺失 ps、GPU/NPU）不得遮蔽磁盘与网卡数据，并命中负探针缓存。
///
/// @author kongweiguang
#[tokio::test]
async fn container_slow_tier_isolates_single_probe_failure_and_caches_negative_devices() {
    let commands = CommandResponse::scripted(vec![
        (
            "sh",
            Ok(CommandExecutionResult {
                stdout: concat!(
                    "===KERMINAL_SI_DISKS===\n",
                    "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 1024 256 768 25% /\n",
                    "===KERMINAL_SI_DISKS_RC===\n0\n",
                    "===KERMINAL_SI_NET_DEV===\n",
                    "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 500 0 0 0 0 0 0 0 600 0 0 0 0 0 0 0\n",
                    "===KERMINAL_SI_NET_DEV_RC===\n0\n",
                    "===KERMINAL_SI_PROCESSES===\n",
                    "===KERMINAL_SI_PROCESSES_RC===\n127\n",
                    "===KERMINAL_SI_GPU_NVIDIA===\n\n",
                    "===KERMINAL_SI_GPU_NVIDIA_RC===\n127\n",
                    "===KERMINAL_SI_GPU_LSPCI===\n",
                    "===KERMINAL_SI_GPU_LSPCI_RC===\n127\n",
                    "===KERMINAL_SI_NPU===\n",
                    "===KERMINAL_SI_NPU_RC===\n127\n",
                )
                .as_bytes()
                .to_vec(),
                stderr: Vec::new(),
                exit_code: Some(0),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "sh",
            Ok(CommandExecutionResult {
                stdout: concat!(
                    "===KERMINAL_SI_DISKS===\n",
                    "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 1024 300 724 30% /\n",
                    "===KERMINAL_SI_DISKS_RC===\n0\n",
                    "===KERMINAL_SI_NET_DEV===\n",
                    "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 700 0 0 0 0 0 0 0 800 0 0 0 0 0 0 0\n",
                    "===KERMINAL_SI_NET_DEV_RC===\n0\n",
                    "===KERMINAL_SI_PROCESSES===\n",
                    "===KERMINAL_SI_PROCESSES_RC===\n127\n",
                )
                .as_bytes()
                .to_vec(),
                stderr: Vec::new(),
                exit_code: Some(0),
                truncated: false,
                input_complete: true,
            }),
        ),
    ]);
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands.clone()), Arc::new(NoRemoteConnections));
    let target = ServerInfoTarget::Container {
        host_id: None,
        runtime: ContainerRuntime::Docker,
        container_id: "partial-box".to_owned(),
    };

    let first = collector
        .collect(
            target.clone(),
            ServerInfoTier::Slow,
            CancellationToken::new(),
        )
        .await
        .expect("partial slow sample should succeed");
    assert_eq!(first.disk_probe_status, ServerInfoProbeStatus::Available);
    assert_eq!(first.network_probe_status, ServerInfoProbeStatus::Available);
    assert_eq!(
        first.process_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
    assert_eq!(
        first.gpu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
    assert_eq!(
        first.npu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );

    let second = collector
        .collect(target, ServerInfoTier::Slow, CancellationToken::new())
        .await
        .expect("second slow sample should skip cached negative devices");
    assert_eq!(
        second.gpu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
    assert_eq!(
        second.npu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
    let calls = commands.calls.lock().expect("call mutex poisoned");
    let second_script = calls[1].1.arguments.get(5).expect("second sh script");
    assert!(!second_script.contains("nvidia-smi"));
    assert!(!second_script.contains("lspci"));
    assert!(!second_script.contains("npu-smi"));
}

/// 当容器不含 `sh`（退出码 127）时，应自动降级至逐命令固定 argv 探针并保留可用资源数据。
///
/// @author kongweiguang
#[tokio::test]
async fn container_details_falls_back_to_direct_exec_when_sh_is_missing() {
    let commands = CommandResponse::scripted(vec![
        (
            "sh",
            Ok(CommandExecutionResult {
                stdout: Vec::new(),
                stderr: b"exec: sh: executable file not found".to_vec(),
                exit_code: Some(127),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "df",
            Ok(CommandExecutionResult {
                stdout: b"Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 2048 512 1536 25% /\n".to_vec(),
                stderr: Vec::new(),
                exit_code: Some(0),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "cat",
            Ok(CommandExecutionResult {
                stdout: b"Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n eth0: 120 0 0 0 0 0 0 0 240 0 0 0 0 0 0 0\n".to_vec(),
                stderr: Vec::new(),
                exit_code: Some(0),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "ps",
            Ok(CommandExecutionResult {
                stdout: Vec::new(),
                stderr: Vec::new(),
                exit_code: Some(127),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "nvidia-smi",
            Ok(CommandExecutionResult {
                stdout: Vec::new(),
                stderr: Vec::new(),
                exit_code: Some(127),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "lspci",
            Ok(CommandExecutionResult {
                stdout: Vec::new(),
                stderr: Vec::new(),
                exit_code: Some(127),
                truncated: false,
                input_complete: true,
            }),
        ),
        (
            "npu-smi",
            Ok(CommandExecutionResult {
                stdout: Vec::new(),
                stderr: Vec::new(),
                exit_code: Some(127),
                truncated: false,
                input_complete: true,
            }),
        ),
    ]);
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands), Arc::new(NoRemoteConnections));
    let snapshot = collector
        .collect(
            ServerInfoTarget::Container {
                host_id: None,
                runtime: ContainerRuntime::Docker,
                container_id: "distroless-1".to_owned(),
            },
            ServerInfoTier::Slow,
            CancellationToken::new(),
        )
        .await
        .expect("fallback container probes should preserve available metrics");

    assert_eq!(snapshot.disks.len(), 1);
    assert_eq!(snapshot.disk_probe_status, ServerInfoProbeStatus::Available);
    assert_eq!(snapshot.network_counters[0].rx_bytes, 120);
    assert_eq!(
        snapshot.process_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
}

/// 非零 Docker/Podman 退出应作为真实失败传播，不以空 metrics 冒充采样成功。
#[tokio::test]
async fn failed_container_stats_remain_a_typed_error() {
    let commands = CommandResponse::new(Ok(CommandExecutionResult {
        stdout: Vec::new(),
        stderr: b"container not found".to_vec(),
        exit_code: Some(1),
        truncated: false,
        input_complete: true,
    }));
    let collector =
        SystemServerInfoCollector::new(Arc::new(commands), Arc::new(NoRemoteConnections));
    let result = collector
        .collect(
            ServerInfoTarget::Container {
                host_id: None,
                runtime: ContainerRuntime::Podman,
                container_id: "missing".to_owned(),
            },
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(error) if error.public_code() == PublicErrorCode::RemoteExit));
}

/// SSH 远程采样应复用单条保活租约、合并单条脚本、在非首帧零 sleep 差分 CPU 并跳过已缓存的负硬件探针。
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_single_script_reuses_lease_skips_sleep_after_first_frame_and_caches_negative_devices()
{
    let remote = FakeRemoteConnections::new(vec![
        FakeExecOutcome::Stdout(sample_first_frame_fast_output()),
        FakeExecOutcome::Stdout(sample_steady_fast_output(
            "cpu  250 0 250 1100 0 0 0 0",
            "cpu0 125 0 125 550 0 0 0 0",
            "cpu1 125 0 125 550 0 0 0 0",
        )),
        FakeExecOutcome::Stdout(sample_slow_output(true)),
        FakeExecOutcome::Stdout(sample_slow_output(false)),
    ]);
    let collector = SystemServerInfoCollector::new(
        Arc::new(CommandResponse::scripted(Vec::new())),
        Arc::new(remote.clone()),
    );
    let host_id = HostId::new();
    let target = ServerInfoTarget::Ssh {
        host_id: host_id.clone(),
    };

    // 第 1 帧 Fast：单条含 sleep 0.2 的合并脚本，产出 CPU% 与首帧实时网速。
    let first_fast = collector
        .collect(
            target.clone(),
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await
        .expect("first SSH fast sample should succeed");
    assert_eq!(remote.connects(), 1);
    assert_eq!(first_fast.cpu.usage_percent, Some(50.0));
    assert_eq!(
        first_fast.cpu.per_core_percent,
        vec![Some(50.0), Some(50.0)]
    );
    assert_eq!(first_fast.uptime_seconds, Some(1_000));
    assert_eq!(
        first_fast.network_rates[0].rx_bytes_per_second,
        Some(2_000.0)
    );
    assert_eq!(
        first_fast.network_rates[0].tx_bytes_per_second,
        Some(4_000.0)
    );

    // 第 2 帧 Fast：复用同一 SSH lease，零 sleep 脚本，直接与第 1 帧 `/proc/stat` 基线差分。
    let second_fast = collector
        .collect(
            target.clone(),
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await
        .expect("second SSH fast sample should reuse lease without sleep");
    assert_eq!(remote.connects(), 1);
    assert_eq!(second_fast.cpu.usage_percent, Some(50.0));
    assert_eq!(
        second_fast.cpu.per_core_percent,
        vec![Some(50.0), Some(50.0)]
    );

    // 第 1 次 Slow：无 GPU/NPU，记录负缓存；第 2 次 Slow：脚本不再探测 nvidia-smi/lspci/npu-smi。
    let first_slow = collector
        .collect(
            target.clone(),
            ServerInfoTier::Slow,
            CancellationToken::new(),
        )
        .await
        .expect("first SSH slow sample should succeed");
    assert_eq!(remote.connects(), 1);
    assert_eq!(
        first_slow.gpu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
    assert_eq!(
        first_slow.npu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );

    let second_slow = collector
        .collect(target, ServerInfoTier::Slow, CancellationToken::new())
        .await
        .expect("second SSH slow sample should reuse negative cache");
    assert_eq!(remote.connects(), 1);
    assert_eq!(
        second_slow.gpu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );
    assert_eq!(
        second_slow.npu_probe_status,
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound)
    );

    {
        let calls = remote.exec_calls.lock().expect("exec calls poisoned");
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().all(|(lease_id, _)| *lease_id == 1));
        assert!(calls[0].1.args[1].contains("sleep 0.2"));
        assert!(!calls[1].1.args[1].contains("sleep 0.2"));
        assert!(calls[2].1.args[1].contains("nvidia-smi"));
        assert!(calls[2].1.args[1].contains("npu-smi"));
        assert!(!calls[3].1.args[1].contains("nvidia-smi"));
        assert!(!calls[3].1.args[1].contains("lspci"));
        assert!(!calls[3].1.args[1].contains("npu-smi"));
    }

    collector
        .close_cached_leases(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("explicit shutdown should close cached monitor leases");
    assert_eq!(remote.closes(), 1);
}

/// 复用 SSH lease 遇到断线时必须立刻淘汰并关闭旧 lease，透明新建连接重试一次；取消时不得重试。
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_lease_disconnect_evicts_and_reconnects_once_and_respects_cancel() {
    let remote = FakeRemoteConnections::new(vec![
        FakeExecOutcome::Stdout(sample_first_frame_fast_output()),
        FakeExecOutcome::Error(AppError::infrastructure("ssh transport closed by peer")),
        FakeExecOutcome::Stdout(sample_steady_fast_output(
            "cpu  250 0 250 1100 0 0 0 0",
            "cpu0 125 0 125 550 0 0 0 0",
            "cpu1 125 0 125 550 0 0 0 0",
        )),
    ]);
    let collector = SystemServerInfoCollector::new(
        Arc::new(CommandResponse::scripted(Vec::new())),
        Arc::new(remote.clone()),
    );
    let target = ServerInfoTarget::Ssh {
        host_id: HostId::new(),
    };

    collector
        .collect(
            target.clone(),
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await
        .expect("initial sample should establish lease #1");
    assert_eq!(remote.connects(), 1);
    assert_eq!(remote.closes(), 0);

    // lease #1 断线 -> 淘汰并关闭 lease #1 -> 透明重建 lease #2 重试成功。
    let recovered = collector
        .collect(
            target.clone(),
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await
        .expect("disconnected reused lease should reconnect once transparently");
    assert_eq!(recovered.cpu.usage_percent, Some(50.0));
    assert_eq!(remote.connects(), 2);
    assert_eq!(remote.closes(), 1);
    assert_eq!(
        *remote
            .closed_lease_ids
            .lock()
            .expect("closed lease ids poisoned"),
        vec![1]
    );

    // 已取消的请求直接返回 Cancelled，不新建连接也不触发重试。
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_result = collector
        .collect(target, ServerInfoTier::Fast, cancelled)
        .await;
    assert!(matches!(
        cancel_result,
        Err(error) if error.public_code() == PublicErrorCode::Cancelled
    ));
    assert_eq!(remote.connects(), 2);
}

/// 非 Linux 远程主机在单次脚本判定后立即返回 Unsupported 且关闭租约，不触发无效重连重试。
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_non_linux_host_returns_unsupported_without_retrying() {
    let remote = FakeRemoteConnections::new(vec![FakeExecOutcome::Stdout(
        "===KERMINAL_SI_OS===\nDarwin\n".to_owned(),
    )]);
    let collector = SystemServerInfoCollector::new(
        Arc::new(CommandResponse::scripted(Vec::new())),
        Arc::new(remote.clone()),
    );
    let result = collector
        .collect(
            ServerInfoTarget::Ssh {
                host_id: HostId::new(),
            },
            ServerInfoTier::Static,
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        result,
        Err(error) if error.public_code() == PublicErrorCode::Unsupported
    ));
    assert_eq!(remote.connects(), 1);
    assert_eq!(remote.closes(), 1);
}

/// 零 sleep 路径检测到 `/proc/stat` tick 倒退（如远端主机重启）时自动触发一次轻量双采恢复。
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_cpu_tick_regression_triggers_recovery_and_updates_baseline() {
    let remote = FakeRemoteConnections::new(vec![
        FakeExecOutcome::Stdout(sample_first_frame_fast_output()),
        // 模拟主机重启，tick 从 1200 倒退到 100。
        FakeExecOutcome::Stdout(sample_steady_fast_output(
            "cpu  10 0 10 80 0 0 0 0",
            "cpu0 5 0 5 40 0 0 0 0",
            "cpu1 5 0 5 40 0 0 0 0",
        )),
        // 轻量恢复脚本返回重启后的有效双帧。
        FakeExecOutcome::Stdout(
            concat!(
                "===KERMINAL_SI_STAT_BEFORE===\ncpu  20 0 20 160 0 0 0 0\ncpu0 10 0 10 80 0 0 0 0\ncpu1 10 0 10 80 0 0 0 0\n",
                "===KERMINAL_SI_STAT_BEFORE_RC===\n0\n",
                "===KERMINAL_SI_STAT_AFTER===\ncpu  45 0 45 210 0 0 0 0\ncpu0 20 0 25 105 0 0 0 0\ncpu1 25 0 20 105 0 0 0 0\n",
                "===KERMINAL_SI_STAT_AFTER_RC===\n0\n",
            )
            .to_owned(),
        ),
    ]);
    let collector = SystemServerInfoCollector::new(
        Arc::new(CommandResponse::scripted(Vec::new())),
        Arc::new(remote.clone()),
    );
    let target = ServerInfoTarget::Ssh {
        host_id: HostId::new(),
    };

    collector
        .collect(
            target.clone(),
            ServerInfoTier::Fast,
            CancellationToken::new(),
        )
        .await
        .expect("first sample should populate baseline");

    let recovered = collector
        .collect(target, ServerInfoTier::Fast, CancellationToken::new())
        .await
        .expect("regressed tick sample should recover via inline delta");
    assert_eq!(recovered.cpu.usage_percent, Some(50.0));
    assert_eq!(remote.connects(), 1);
    let calls = remote.exec_calls.lock().expect("exec calls poisoned");
    assert_eq!(calls.len(), 3);
    assert!(calls[2].1.args[1].contains("sleep 0.2"));
}

/// 监控连接池达到 6 台主机上限后，第 7 台主机接入必须驱逐并显式关闭最久未使用的租约。
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_lease_pool_evicts_lru_beyond_capacity_and_closes_evicted_leases() {
    let outcomes = (0..7)
        .map(|_| FakeExecOutcome::Stdout(sample_first_frame_fast_output()))
        .collect();
    let remote = FakeRemoteConnections::new(outcomes);
    let collector = SystemServerInfoCollector::new(
        Arc::new(CommandResponse::scripted(Vec::new())),
        Arc::new(remote.clone()),
    );

    for _ in 0..7 {
        collector
            .collect(
                ServerInfoTarget::Ssh {
                    host_id: HostId::new(),
                },
                ServerInfoTier::Fast,
                CancellationToken::new(),
            )
            .await
            .expect("host sample should succeed");
    }

    assert_eq!(remote.connects(), 7);
    assert_eq!(remote.closes(), 1);
    assert_eq!(
        *remote
            .closed_lease_ids
            .lock()
            .expect("closed lease ids poisoned"),
        vec![1]
    );

    collector
        .close_cached_leases(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown should close remaining 6 leases");
    assert_eq!(remote.closes(), 7);
}

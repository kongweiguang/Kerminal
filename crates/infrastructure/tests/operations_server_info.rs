//! System resource sampling adapter platform isolation testing: covers container merging probes, degraded fault tolerance, and SSH merging scripts/reuse pools.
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

/// Closes the shared queue for scripted command responses, preventing duplicate exposure of synchronization container details through test proxy fields.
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
    /// Returns the structured command results in one go, and records the argv values. It is prohibited to use this method to start actual container services through testing.
    fn new(result: AppResult<CommandExecutionResult>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(VecDeque::from([(None, result)]))),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The results are played back according to a fixed sequence of operations. The container’s “exec” item is identified by the inner command names in the argv array.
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

/// Only the inner command names of Docker/Podman `exec --` are used for script matching. The runtime names of the outer commands remain unchanged.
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
    /// Match playback results based on call boundaries: The runtime command matches the outer programs, while the exec probe matches the inner commands with fixed argv values.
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

    /// Sampling does not write to stdin. The testing executor explicitly rejects any input commands that are not properly formatted.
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

    /// The sampling fixture only plays back a limited amount of JSON data, and does not create long-term bidirectional command-stream resources.
    async fn execute_stream(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<OperationsCommandStream> {
        Err(AppError::unsupported("test executor has no command stream"))
    }

    /// The read-only sampling fixture does not have access to container staging resources, thereby explicitly refusing to grant any cleanup capabilities.
    fn reserve_container_stage_cleanup(
        &self,
        _request: ContainerStageCleanupRequest,
    ) -> AppResult<Arc<dyn ContainerStageCleanupCapability>> {
        Err(AppError::unsupported(
            "test executor does not create container staging resources",
        ))
    }

    /// This fixture doesn’t have any backend resources. There is no additional action taken during the quiesce process when it exits.
    fn begin_shutdown(&self, _deadline: tokio::time::Instant) {}

    /// This fixture does not create any background tasks. Therefore, there are no resources that need to be handled during the cleanup process.
    async fn shutdown_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

struct NoRemoteConnections;

#[async_trait]
impl RemoteConnectionService for NoRemoteConnections {
    /// In this scenario, only local and container samples are tested. It is not allowed for the fixture to establish actual SSH connections unexpectedly.
    async fn connect(
        &self,
        _host_id: HostId,
        _intent: ConnectionIntent,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        Err(AppError::unsupported("test SSH connection is disabled"))
    }
}

/// For isolation testing, use the SSH exec feature to replay the events. This allows simulating scenarios where the script produces stdout outputs or encounters underlying connection errors.
///
/// @author kongweiguang
enum FakeExecOutcome {
    Stdout(String),
    Error(AppError),
}

/// Records the number of times SSH connections are established or terminated, as well as the total number of exec scripts called. Ensures that connection reuse, reconnection processes, and zero-sleep behavior are properly verified.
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
    /// Use the Ordered Response Queue to create a fake SSH connection service.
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
    /// Each connection assignment assigns an increasing lease_id to ensure reuse of the assertion after disconnection and reconnection.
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

    /// Record the content of the script and replay it in the queue, either by displaying the output or causing errors to be reported.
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

    /// The ID of the lease that has been closed is recorded. It can be verified that connections were explicitly terminated due to failures, shutdowns, etc.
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

/// Constructs the output of the Fast merge script for the first frame of standard Linux images. The output includes two frames: `/proc/stat` and `/proc/net/dev`.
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

/// Construct a script for generating stable output, with minimal sleep time, to verify direct differences compared to the baseline of the previous frame `/proc/stat`.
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

/// Constructing the output of the Slow merge script, simulating scenarios where no graphics card is available, or where hardware detection is skipped due to negative cache hits.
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

/// The human-readable units in Docker stats should be converted to bytes, and the empty value semantics should be maintained in cases where counts are missing.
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

/// The static layer reads the labeled Linux identity and hostname through a single merge of `sh -c`, without triggering any stats or slow-probe operations.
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

/// When the sh command successfully matches results, but no Linux identifier with the specified tag is returned, static sampling still must be rejected.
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

/// The Full layer of the container only requires collecting static data, information about disks and network interfaces, details about processes and devices, through one instance of collecting statistics and one instance of merging `sh -c` data.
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

/// If a single probe in the container fails (e.g., due to the absence of PS, GPU/NPU), it is not allowed to conceal data from disks and network cards. Instead, negative probe cache should be utilized.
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

/// When the container does not contain `sh` (exit code 127), it should automatically downgrade to a fixed argv probe per command and retain available resource data.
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

/// Non-zero Docker/Podman exit codes should be reported as actual failures, rather than being disguised as successful samples through empty metrics.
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

/// For SSH remote sampling, it is recommended to reuse a single keep-alive lease, combine multiple scripts into one, avoid sleeping at zero in the first frame, and skip the cached negative hardware probes.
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

    // First frame: A single merge script with a sleep time of 0.2 seconds. It produces results related to CPU utilization and real-time network speed at that moment.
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

    // Second frame: Uses the same SSH lease; no sleep period required. Directly compares with the baseline of the first frame `/proc/stat`.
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

    // First Slow instance: No GPU/NPU available; negative cache values are recorded. Second Slow instance: The script no longer checks for nvidia-smi/lspci/npu-smi.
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

/// When the SSH lease is reused and a disconnection occurs, the old lease must be immediately terminated and closed. A new connection should be established transparently, and the process should be retried once. However, no retrying is allowed during the cancellation process.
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

    // Lease #1 is no longer functional. Therefore, Lease #1 should be eliminated and closed down. Now, let’s attempt to rebuild Lease #2 again. The operation was successful.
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

    // Canceled requests are directly returned as “Cancelled”. No new connections are established, and no retries are triggered.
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

/// Non-Linux remote hosts will immediately return an error message indicating "Unsupported" and terminate the lease after a single script evaluation. This will not trigger any retries for invalid reconnections.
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

/// When the zero-sleep path detects a `/proc/stat` tick rollback (such as due to a restart of the remote host), it automatically triggers a lightweight double-connection recovery process.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_cpu_tick_regression_triggers_recovery_and_updates_baseline() {
    let remote = FakeRemoteConnections::new(vec![
        FakeExecOutcome::Stdout(sample_first_frame_fast_output()),
        // The simulation host has been restarted. The value of tick has decreased from 1200 to 100.
        FakeExecOutcome::Stdout(sample_steady_fast_output(
            "cpu  10 0 10 80 0 0 0 0",
            "cpu0 5 0 5 40 0 0 0 0",
            "cpu1 5 0 5 40 0 0 0 0",
        )),
        // The lightweight recovery script returns valid frames after restart.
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

/// When the connected hosts in the connection pool reach a maximum of 6 units, the 7th host must be removed from the pool, and any leases that have not been used for a long time should be explicitly terminated.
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

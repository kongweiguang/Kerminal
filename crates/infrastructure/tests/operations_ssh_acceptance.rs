//! Isolation of operation and maintenance capabilities: End-to-end acceptance for OpenSSH: server snapshots, four types of tunnels, and tmux lifecycle.
//!
//! Only the private `127.0.0.1:22661` fixture is connected; environment variables are
//! `KERM_ACCEPT_SSH_TARGET`, `KERM_ACCEPT_SSH_USERNAME`, `KERM_ACCEPT_SSH_PRIVATE_KEY_FILE`, and
//! `KERM_ACCEPT_SSH_KNOWN_HOSTS_FILE`. Normal acceptance:
//! `cargo +1.98.0 test --locked -p kerminal-infrastructure --test operations_ssh_acceptance operations_server_info_forwarding_and_tmux_lifecycle -- --ignored --nocapture`.
//! Disconnection acceptance runs separately:
//! `cargo +1.98.0 test --locked -p kerminal-infrastructure --test operations_ssh_acceptance operations_forwarding_reports_fixture_disconnect_and_releases_listener -- --ignored --nocapture`.
//! After encountering `OPERATIONS_SSH_FAULT_READY`, the external controller only stops the private
//! fixture's `target`, reads the state, and then writes `stopped:<RUN_ID>` to `signal.txt` in the
//! marker directory. After the use case ends, the external system restarts and reads the fixture
//! again; this test does not start or stop sshd itself.
//!
//! @author kongweiguang

mod support;

use std::{
    error::Error,
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use kerminal_application::{
    connections::{CredentialResolver, RemoteConnectionService},
    operations::{
        CommandExecutionLimits, CommandExecutionResult, CommandExecutionTarget, CommandInvocation,
        ContainerStageCleanupCapability, ContainerStageCleanupRequest, OperationsCommandExecutor,
        OperationsCommandStream, OperationsService, ServerInfoQuery, ServerInfoTier,
        TmuxCreateRequest,
    },
    preferences::ProfileRepository,
    sessions::{SessionService, SessionTransportFactory},
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshRoute,
    },
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForwardConfig, ProxyApplyScope,
        ProxyProtocol, RemoteAccessScope, ServerInfoTarget, TmuxTarget,
    },
    sessions::{SessionOwner, TerminalSize},
};
use kerminal_infrastructure::{
    configuration::ConfigurationStore,
    connections::KnownHostsStore,
    local_pty::LocalPtySessionTransportFactory,
    operations::{
        SshPortForwardRuntime, StructuredOperationsCommandExecutor, SystemServerInfoCollector,
    },
    sessions::{SessionManager, SessionRuntimeConfig},
    storage::StorageCoordinator,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
    time::{Instant, sleep},
};
use tokio_socks::tcp::socks5::Socks5Stream;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use support::ssh_harness::{TestCredentialResolver, connection_service};

const SSH_FIXTURE_TARGET: &str = "127.0.0.1:22661";
const SSH_FIXTURE_KEY_REFERENCE: &str = "acceptance:operations-ssh-key";
const MAX_REMOTE_OUTPUT_BYTES: usize = 16 * 1024;
const OPERATIONS_COMMAND_TIMEOUT: Duration = Duration::from_secs(12);

/// Only the connection points and temporary file locations related to the task’s private SSH fixtures are saved.
struct OpenSshFixtureConfig {
    target: SocketAddr,
    username: String,
    private_key_file: PathBuf,
    known_hosts_file: PathBuf,
}

impl OpenSshFixtureConfig {
    /// Only accepts tasks that specify the use of loopback SSHD and its temporary credentials. This prevents accidental connection to legitimate hosts during testing.
    fn from_environment() -> Result<Self, Box<dyn Error>> {
        let target: SocketAddr = std::env::var("KERM_ACCEPT_SSH_TARGET")?.parse()?;
        let username = std::env::var("KERM_ACCEPT_SSH_USERNAME")?;
        let private_key_file = required_path("KERM_ACCEPT_SSH_PRIVATE_KEY_FILE")?;
        let known_hosts_file = required_path("KERM_ACCEPT_SSH_KNOWN_HOSTS_FILE")?;
        let expected: SocketAddr = SSH_FIXTURE_TARGET.parse()?;
        if target != expected || !target.ip().is_loopback() {
            return Err(io_error(
                "operations acceptance requires the task-private loopback SSH fixture",
            )
            .into());
        }
        if username.trim().is_empty() {
            return Err(io_error("the isolated SSH fixture username is empty").into());
        }
        Ok(Self {
            target,
            username,
            private_key_file,
            known_hosts_file,
        })
    }

    /// The configuration only includes loopback addresses and the user’s connection endpoints. It does not read any system SSH configurations.
    fn endpoint(&self) -> HostEndpoint {
        HostEndpoint {
            host: self.target.ip().to_string(),
            port: self.target.port(),
            username: self.username.clone(),
        }
    }
}

/// Reading the fixture path; error messages do not include the values of environment variables or credentials.
fn required_path(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    std::env::var_os(name).map(PathBuf::from).ok_or_else(|| {
        io_error(&format!(
            "required isolated SSH fixture path {name} is missing"
        ))
        .into()
    })
}

/// Convert fixed security messages into test errors, so that they can be ignored during acceptance checks. This ensures that failures are clearly indicated when there are no preconditions met.
fn io_error(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.to_owned())
}

/// Use temporary known_hosts, credentials resolver, configuration root, and unique SessionManager to create real operation scenarios.
struct OperationsFixture {
    operations: OperationsService,
    commands: Arc<StructuredOperationsCommandExecutor>,
    tmux_observer: Arc<TmuxCommandObserver>,
    sessions: Arc<SessionManager>,
    host_id: HostId,
    _known_hosts_root: tempfile::TempDir,
    _configuration_root: tempfile::TempDir,
}

impl OperationsFixture {
    /// Copy the trusted host records to the test private root directory, and ensure that the actual tmux use cases are executed through the same observable port.
    fn new(config: &OpenSshFixtureConfig) -> Result<Self, Box<dyn Error>> {
        let private_key = Zeroizing::new(std::fs::read(&config.private_key_file)?);
        if private_key.is_empty() {
            return Err(io_error("the isolated SSH fixture private key is empty").into());
        }
        let resolver = Arc::new(TestCredentialResolver::default());
        resolver.insert_private_key(SSH_FIXTURE_KEY_REFERENCE, &private_key);
        let credentials: Arc<dyn CredentialResolver> = resolver;

        let known_hosts_root = tempfile::tempdir()?;
        std::fs::copy(
            &config.known_hosts_file,
            known_hosts_root.path().join("known_hosts"),
        )?;
        let known_hosts = Arc::new(KnownHostsStore::new(
            StorageCoordinator::new(known_hosts_root.path()),
            false,
        ));

        let reference = CredentialRef::new(SSH_FIXTURE_KEY_REFERENCE)?;
        let authentication = SshAuthentication::PrivateKey {
            path: None,
            secret: Some(reference),
            passphrase: None,
        };
        let profile = HostConnectionProfile {
            host_id: HostId::new(),
            protocol: RemoteProtocol::Ssh,
            endpoint: config.endpoint(),
            authentication: Some(authentication),
            rdp_password: None,
            route: SshRoute {
                proxy: None,
                jump_hosts: Vec::new(),
            },
            shell_dialect: RemoteShellDialect::Posix,
            connect_timeout_ms: 20_000,
            keepalive_interval_ms: None,
            forward_agent: false,
            host_key_policy: Default::default(),
        };
        let host_id = profile.host_id.clone();
        let remote = connection_service(profile, credentials, known_hosts);
        let remote: Arc<dyn RemoteConnectionService> = remote;

        let commands = Arc::new(StructuredOperationsCommandExecutor::new(Arc::clone(
            &remote,
        )));
        let tmux_observer = Arc::new(TmuxCommandObserver::new(host_id.clone()));
        let command_port: Arc<dyn OperationsCommandExecutor> = Arc::new(TmuxObservingExecutor {
            inner: commands.clone(),
            observer: tmux_observer.clone(),
        });
        let local_transport: Arc<dyn SessionTransportFactory> =
            Arc::new(LocalPtySessionTransportFactory::new());
        let sessions = Arc::new(SessionManager::new(
            local_transport,
            Handle::current(),
            SessionRuntimeConfig::default(),
        ));
        let session_port: Arc<dyn SessionService> = sessions.clone();
        let configuration_root = tempfile::tempdir()?;
        let configuration = ConfigurationStore::initialize(configuration_root.path())?;
        let profiles: Arc<dyn ProfileRepository> = Arc::new(configuration);
        let collector = Arc::new(SystemServerInfoCollector::new(
            command_port.clone(),
            Arc::clone(&remote),
        ));
        let runtime = Arc::new(SshPortForwardRuntime::new(remote.clone()));
        let operations = OperationsService::new(
            command_port,
            session_port,
            remote,
            profiles,
            collector,
            runtime,
        );

        Ok(Self {
            operations,
            commands,
            tmux_observer,
            sessions,
            host_id,
            _known_hosts_root: known_hosts_root,
            _configuration_root: configuration_root,
        })
    }
}

/// Only records the metadata related to tmux’s stdout on the specific host and task-specific `-L` socket.
struct TmuxCommandObserver {
    host_id: HostId,
    socket_name: Mutex<Option<String>>,
    format_argument: Mutex<Option<String>>,
}

impl TmuxCommandObserver {
    /// First, bind the fixture’s HostId. The socket will be set after a unique test target is generated.
    ///
    /// @author kongweiguang
    fn new(host_id: HostId) -> Self {
        Self {
            host_id,
            socket_name: Mutex::new(None),
            format_argument: Mutex::new(None),
        }
    }

    /// Record the unique socket for this use case; do not print the name to avoid expanding the log and reducing test resources.
    fn bind_socket(&self, target: &TmuxTarget) -> Result<(), Box<dyn Error>> {
        if target.host_id.as_ref() != Some(&self.host_id) {
            return Err(
                io_error("tmux observer target does not match the isolated SSH host").into(),
            );
        }
        let socket = target
            .socket_name
            .as_ref()
            .ok_or_else(|| io_error("tmux observer requires the isolated -L socket"))?;
        let mut current = self
            .socket_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.is_some() {
            return Err(io_error("tmux observer socket was already bound").into());
        }
        *current = Some(socket.clone());
        Ok(())
    }

    /// It only matches the argv elements with the exact `-L <socket>` value, regardless of the relative order of the elements. It does not rely on the global options’ order.
    ///
    /// @author kongweiguang
    fn matches(&self, target: &CommandExecutionTarget, invocation: &CommandInvocation) -> bool {
        let CommandExecutionTarget::Host(host_id) = target else {
            return false;
        };
        if host_id != &self.host_id || invocation.program != "tmux" {
            return false;
        }
        let socket = self
            .socket_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(socket) = socket.as_ref() else {
            return false;
        };
        invocation
            .arguments
            .windows(2)
            .any(|arguments| arguments[0] == "-L" && arguments[1] == *socket)
    }

    /// Only the parameters in the fixed TMUX format related to the specific socket used by the task are saved. This value does not include any data returned by the host.
    ///
    /// @author kongweiguang
    fn capture_format_argument(&self, invocation: &CommandInvocation) -> Option<String> {
        let format = invocation
            .arguments
            .windows(2)
            .find(|arguments| arguments[0] == "-F")
            .map(|arguments| arguments[1].clone());
        if let Some(format) = &format {
            *self
                .format_argument
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(format.clone());
            eprintln!(
                "OPERATIONS_TMUX_FORMAT_ARGV bytes={} unit_separators={} hex={}",
                format.len(),
                format.bytes().filter(|byte| *byte == 0x1f).count(),
                bytes_hex(format.as_bytes()),
            );
        }
        format
    }

    /// Returns a copy of the `-F` parameter from the last actual TmuxService call.
    ///
    /// @author kongweiguang
    fn captured_format_argument(&self) -> Option<String> {
        self.format_argument
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The cleanup command can only be used for targets that are actually bound to the observer. Socket names cannot be used as a substitute for valid targets.
    fn authorizes_cleanup_target(&self, target: &TmuxTarget) -> bool {
        if target.host_id.as_ref() != Some(&self.host_id)
            || target.socket_path.is_some()
            || target.profile_id.is_some()
            || target.tmux_path.as_deref() != Some("tmux")
        {
            return false;
        }
        let socket = self
            .socket_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        socket.as_ref() == target.socket_name.as_ref()
    }

    /// Output status, byte structure, and finite hexadecimal prefix; does not print stderr or decode any session/path fields.
    fn record(&self, result: &kerminal_application::AppResult<CommandExecutionResult>) {
        const HEX_PREFIX_BYTES: usize = 96;
        match result {
            Ok(result) => {
                let field_counts = result
                    .stdout
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| 1 + line.iter().filter(|byte| **byte == 0x1f).count())
                    .collect::<Vec<_>>();
                let mut hex = String::new();
                for byte in result.stdout.iter().take(HEX_PREFIX_BYTES) {
                    let _ = write!(&mut hex, "{byte:02x}");
                }
                let clipped = result.stdout.len() > HEX_PREFIX_BYTES;
                eprintln!(
                    "OPERATIONS_TMUX_BYTES status=exit:{:?} truncated={} stdout_len={} unit_separators={} line_feeds={} fields_per_line={field_counts:?} hex_prefix={hex} hex_clipped={clipped}",
                    result.exit_code,
                    result.truncated,
                    result.stdout.len(),
                    result.stdout.iter().filter(|byte| **byte == 0x1f).count(),
                    result.stdout.iter().filter(|byte| **byte == b'\n').count(),
                );
            }
            Err(_) => eprintln!(
                "OPERATIONS_TMUX_BYTES status=execution_error stdout_len=0 unit_separators=0 line_feeds=0 fields_per_line=[] hex_prefix= hex_clipped=false"
            ),
        }
    }
}

/// It wraps the actual executor without modifying argv, returning values, or canceling semantics. It simply records the masking bytes as evidence for the unique tmux socket.
struct TmuxObservingExecutor {
    inner: Arc<StructuredOperationsCommandExecutor>,
    observer: Arc<TmuxCommandObserver>,
}

#[async_trait::async_trait]
impl OperationsCommandExecutor for TmuxObservingExecutor {
    /// Delegate the task to a legitimate executor. Any incorrect commands will only generate static result logs, without revealing any details of the actual diagnostic process.
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> kerminal_application::AppResult<CommandExecutionResult> {
        let observe = self.observer.matches(&target, &invocation);
        if observe {
            self.observer.capture_format_argument(&invocation);
        }
        let result = self.inner.execute(target, invocation, limits, cancel).await;
        if observe {
            self.observer.record(&result);
        }
        result
    }

    /// Calls to stdin are handled transparently. The tmux service does not output any data through this interface.
    async fn execute_with_input(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        input: Vec<u8>,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> kerminal_application::AppResult<CommandExecutionResult> {
        let observe = self.observer.matches(&target, &invocation);
        let result = self
            .inner
            .execute_with_input(target, invocation, input, limits, cancel)
            .await;
        if observe {
            self.observer.record(&result);
        }
        result
    }

    /// Pass through-style calls; tmux queries are bounded-buffer commands, so no stream is copied or consumed here.
    async fn execute_stream(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> kerminal_application::AppResult<OperationsCommandStream> {
        self.inner
            .execute_stream(target, invocation, limits, cancel)
            .await
    }

    /// The staging cleanup capabilities are still issued and held by the original actual executor.
    fn reserve_container_stage_cleanup(
        &self,
        request: ContainerStageCleanupRequest,
    ) -> kerminal_application::AppResult<Arc<dyn ContainerStageCleanupCapability>> {
        self.inner.reserve_container_stage_cleanup(request)
    }

    /// The semantics related to shutdown, such as “intake” and “cancel”, are completely handed over to the actual executor that was used for the operation.
    fn begin_shutdown(&self, deadline: Instant) {
        self.inner.begin_shutdown(deadline);
    }

    /// During shutdown, we still need to wait for tasks that are currently in progress and those involving the staging owner, all of which use the actual executor.
    async fn shutdown_until(&self, deadline: Instant) -> kerminal_application::AppResult<()> {
        self.inner.shutdown_until(deadline).await
    }
}

/// Reclaim the candidate identity used to maintain the tmux session, in case it fails to be parsed and needs to be reclaimed through the isolated socket.
struct TmuxCleanupTarget {
    target: TmuxTarget,
    expected_names: Vec<String>,
    session_id: Option<String>,
}

/// The execution of the actual OpenSSH validation process was ignored. Resource cleanup is performed after the main verification steps are completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the task-private OpenSSH fixture; see this file's environment contract"]
async fn operations_server_info_forwarding_and_tmux_lifecycle() -> Result<(), Box<dyn Error>> {
    let config = OpenSshFixtureConfig::from_environment()?;
    let fixture = OperationsFixture::new(&config)?;
    let mut tmux_cleanup_target: Option<TmuxCleanupTarget> = None;
    let exercise = exercise_operations(&fixture, &config, &mut tmux_cleanup_target).await;

    let deadline = Instant::now() + Duration::from_secs(30);
    let session_cleanup = fixture.sessions.close_all_until(deadline).await;
    let tmux_cleanup = cleanup_tmux(&fixture, tmux_cleanup_target).await;
    let operations_cleanup = fixture.operations.shutdown_until(deadline).await;

    finish_acceptance(
        exercise,
        vec![
            ("sessions", session_cleanup.map_err(box_error)),
            ("tmux", tmux_cleanup),
            ("operations", operations_cleanup.map_err(box_error)),
        ],
    )
}

/// Wait for the H/P to stop the task-specific target sshd. Confirm that active forwarding failed asynchronously, close the data channel, and release the listener.
///
/// This use case does not control the shared fixture; after observing the ready marker, it is controlled by an external script to execute the stop command, followed by writing the signal file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the task-private OpenSSH fixture and an external stop/signal step"]
async fn operations_forwarding_reports_fixture_disconnect_and_releases_listener()
-> Result<(), Box<dyn Error>> {
    let config = OpenSshFixtureConfig::from_environment()?;
    let fixture = OperationsFixture::new(&config)?;
    let marker_directory = tempfile::tempdir()?;
    let mut forward_id = None;
    let exercise = verify_external_ssh_disconnect(
        &fixture,
        &config.target,
        marker_directory.path(),
        &mut forward_id,
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(30);
    let session_cleanup = fixture.sessions.close_all_until(deadline).await;
    let forward_cleanup = match forward_id.as_deref() {
        Some(id) if fixture.operations.port_forwards.get(id).await.is_some() => fixture
            .operations
            .port_forwards
            .stop(id)
            .await
            .map_err(box_error),
        _ => {
            eprintln!("OPERATIONS_ACCEPTANCE_CLEANUP_END=forward outcome=skipped");
            Ok(())
        }
    };
    let operations_cleanup = fixture.operations.shutdown_until(deadline).await;

    finish_acceptance(
        exercise,
        vec![
            ("sessions", session_cleanup.map_err(box_error)),
            ("forward", forward_cleanup),
            ("operations", operations_cleanup.map_err(box_error)),
        ],
    )
}

/// After establishing and verifying the real data surface, publish the external fault injection marker. Finally, retrieve the Failed status and resource reclaim results.
async fn verify_external_ssh_disconnect(
    fixture: &OperationsFixture,
    target: &SocketAddr,
    marker_directory: &std::path::Path,
    forward_id: &mut Option<String>,
) -> Result<(), Box<dyn Error>> {
    let bind = available_local_endpoint().await?;
    let snapshot = fixture
        .operations
        .port_forwards
        .start(
            forward_config(
                &fixture.host_id,
                &unique_name("fault-forward"),
                ForwardKind::Local,
                bind,
                Some(loopback_target(target.port())),
                None,
            ),
            CancellationToken::new(),
        )
        .await?;
    *forward_id = Some(snapshot.forward.id.clone());
    let address = socket_address(&snapshot.actual_bind)?;
    let mut client = TcpStream::connect(address).await?;
    verify_ssh_banner(&mut client).await?;

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    tokio::fs::write(marker_directory.join("ready.txt"), &run_id).await?;
    println!(
        "OPERATIONS_SSH_FAULT_READY={} RUN_ID={run_id} FORWARD_ID={}",
        marker_directory.display(),
        snapshot.forward.id
    );
    wait_for_external_fault_signal(marker_directory, &run_id).await?;

    let failed_before = Instant::now() + Duration::from_secs(25);
    loop {
        let current = fixture
            .operations
            .port_forwards
            .get(&snapshot.forward.id)
            .await
            .ok_or_else(|| io_error("forward disappeared before failure could be observed"))?;
        if current.forward.state == ForwardState::Failed {
            if current.failure_code.is_none() {
                return Err(io_error("failed forward did not preserve an error code").into());
            }
            break;
        }
        if Instant::now() >= failed_before {
            return Err(
                io_error("SSH disconnect did not transition active forward to Failed").into(),
            );
        }
        sleep(Duration::from_millis(100)).await;
    }

    verify_stream_closed(&mut client).await?;
    wait_local_port_released(address, Instant::now() + Duration::from_secs(8)).await?;
    Ok(())
}

/// For bounded waiting scenarios, P/H writes the exact run ID after stopping the target sshd. This prevents the system from processing incorrect or expired fault signals.
async fn wait_for_external_fault_signal(
    directory: &std::path::Path,
    run_id: &str,
) -> Result<(), Box<dyn Error>> {
    let signal_path = directory.join("signal.txt");
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        match tokio::fs::read_to_string(&signal_path).await {
            Ok(signal) if signal.trim() == format!("stopped:{run_id}") => return Ok(()),
            Ok(_) => {
                return Err(io_error("external SSH fault signal did not match this run").into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if Instant::now() >= deadline {
            return Err(
                io_error("timed out waiting for the external SSH fixture stop signal").into(),
            );
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// Use the static phase tag to locate the first failed use case of the actual fixture; the tag does not record command parameters, path information, or connection details.
///
/// @author kongweiguang
async fn exercise_operations(
    fixture: &OperationsFixture,
    config: &OpenSshFixtureConfig,
    tmux_cleanup_target: &mut Option<TmuxCleanupTarget>,
) -> Result<(), Box<dyn Error>> {
    run_acceptance_stage(
        "python_preflight",
        ensure_remote_python(&fixture.commands, &fixture.host_id),
    )
    .await?;
    let tmux_target = tmux_target(&fixture.host_id, &unique_name("socket"));
    fixture.tmux_observer.bind_socket(&tmux_target)?;
    run_acceptance_stage("tmux_probe", async {
        let capability = fixture
            .operations
            .tmux
            .probe(tmux_target.clone(), CancellationToken::new())
            .await?;
        if !capability.available {
            return Err(io_error(
                "the isolated SSH fixture requires tmux; probe reported unavailable",
            )
            .into());
        }
        Ok(capability)
    })
    .await?;

    run_acceptance_stage(
        "server_info_snapshot",
        verify_server_info(&fixture.operations, &fixture.commands, &fixture.host_id),
    )
    .await?;
    run_acceptance_stage(
        "forward_local",
        verify_local_forward(fixture, &config.target),
    )
    .await?;
    run_acceptance_stage(
        "forward_dynamic",
        verify_local_dynamic_forward(fixture, &config.target),
    )
    .await?;
    run_acceptance_stage(
        "forward_remote",
        verify_remote_forward(fixture, &config.target),
    )
    .await?;
    run_acceptance_stage(
        "forward_remote_dynamic",
        verify_remote_dynamic_forward(fixture),
    )
    .await?;
    run_acceptance_stage(
        "tmux_lifecycle",
        verify_tmux_lifecycle(fixture, tmux_target, tmux_cleanup_target),
    )
    .await?;
    Ok(())
}

/// Record the start and outcome of the static phase, afin to avoid general errors that occur after masking being mistaken for errors occurring at certain invocation points.
///
/// @author kongweiguang
async fn run_acceptance_stage<T, StageFuture>(
    name: &'static str,
    stage: StageFuture,
) -> Result<T, Box<dyn Error>>
where
    StageFuture: std::future::Future<Output = Result<T, Box<dyn Error>>>,
{
    eprintln!("OPERATIONS_ACCEPTANCE_STAGE_BEGIN={name}");
    match stage.await {
        Ok(value) => {
            eprintln!("OPERATIONS_ACCEPTANCE_STAGE_END={name} outcome=ok");
            Ok(value)
        }
        Err(error) => {
            eprintln!("OPERATIONS_ACCEPTANCE_STAGE_END={name} outcome=error");
            Err(error)
        }
    }
}

/// The stage name and cleanup results must be entered in pairs for summarization. It’s not possible to keep only the feedback from the last closure operation.
type AcceptanceCleanup = (&'static str, Result<(), Box<dyn Error>>);

/// The error related to the retained entity has been identified, and cleanup notifications have been generated for each item. This prevents `?` from being returned prematurely, which could lead to failed resource closure operations.
///
/// @author kongweiguang
fn finish_acceptance(
    exercise: Result<(), Box<dyn Error>>,
    cleanups: Vec<AcceptanceCleanup>,
) -> Result<(), Box<dyn Error>> {
    let primary = exercise.err();
    eprintln!(
        "OPERATIONS_ACCEPTANCE_EXERCISE_END=outcome={}",
        if primary.is_some() { "error" } else { "ok" }
    );
    let mut cleanup_errors = Vec::new();
    for (name, result) in cleanups {
        match result {
            Ok(()) => eprintln!("OPERATIONS_ACCEPTANCE_CLEANUP_END={name} outcome=ok"),
            Err(error) => {
                eprintln!("OPERATIONS_ACCEPTANCE_CLEANUP_END={name} outcome=error");
                cleanup_errors.push((name, error.to_string()));
            }
        }
    }
    if primary.is_none() && cleanup_errors.is_empty() {
        return Ok(());
    }
    Err(Box::new(AcceptanceFailure {
        primary,
        cleanup_errors,
    }))
}

/// Error messages from the application layer are incorporated into a unified summary at the acceptance level, without changing the classification of runtime errors.
fn box_error(error: impl Error + 'static) -> Box<dyn Error> {
    Box::new(error)
}

#[derive(Debug)]
struct AcceptanceFailure {
    primary: Option<Box<dyn Error>>,
    cleanup_errors: Vec<(&'static str, String)>,
}

impl std::fmt::Display for AcceptanceFailure {
    /// The main task failed, and each cleanup step also failed. It helps to confirm that the error path still executes all the necessary cleanup steps.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(primary) = &self.primary {
            write!(formatter, "exercise failed: {primary}")?;
        }
        for (name, error) in &self.cleanup_errors {
            if self.primary.is_some()
                || *name != self.cleanup_errors.first().map_or("", |item| item.0)
            {
                write!(formatter, "; ")?;
            }
            write!(formatter, "cleanup {name} failed: {error}")?;
        }
        Ok(())
    }
}

impl Error for AcceptanceFailure {
    /// Main errors can still be detected through the error chain generated by the testing runner; secondary cleanup errors are recorded in the Display section.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.primary.as_deref()
    }
}

/// Verify the identity fields by comparing the output of the uname command for the same SSH target. This helps to avoid any regression in the order of architecture/release.
///
/// @author kongweiguang
async fn verify_server_info(
    operations: &OperationsService,
    commands: &StructuredOperationsCommandExecutor,
    host_id: &HostId,
) -> Result<(), Box<dyn Error>> {
    let snapshot = operations
        .server_info
        .snapshot(
            ServerInfoQuery {
                target: ServerInfoTarget::Ssh {
                    host_id: host_id.clone(),
                },
                tier: ServerInfoTier::Full,
            },
            CancellationToken::new(),
        )
        .await?;
    if snapshot.hostname.as_deref().is_none_or(str::is_empty)
        || snapshot
            .operating_system
            .as_deref()
            .is_none_or(str::is_empty)
        || snapshot.memory.total_bytes.is_none_or(|total| total == 0)
    {
        return Err(
            io_error("read-only server-info snapshot omitted Linux identity or memory").into(),
        );
    }

    let architecture = run_remote(commands, host_id, "uname", vec!["-m".to_owned()]).await?;
    ensure_remote_success(&architecture, "Linux architecture")?;
    let architecture = std::str::from_utf8(&architecture.stdout)?.trim();
    let kernel = run_remote(commands, host_id, "uname", vec!["-r".to_owned()]).await?;
    ensure_remote_success(&kernel, "Linux kernel release")?;
    let kernel = std::str::from_utf8(&kernel.stdout)?.trim();
    if snapshot.architecture.as_deref() != Some(architecture)
        || snapshot.kernel.as_deref() != Some(kernel)
    {
        return Err(io_error("server-info architecture/kernel fields differed from uname").into());
    }
    Ok(())
}

/// The check task sshd can use Python 3 as a secure, structured remote probe and remote forwarding client.
async fn ensure_remote_python(
    commands: &StructuredOperationsCommandExecutor,
    host_id: &HostId,
) -> Result<(), Box<dyn Error>> {
    let result = run_remote(
        commands,
        host_id,
        "python3",
        vec![
            "-c".to_owned(),
            "import sys; print(sys.version_info[0])".to_owned(),
        ],
    )
    .await?;
    if result.exit_code != Some(0) {
        return Err(io_error("the isolated Linux SSH fixture requires python3").into());
    }
    Ok(())
}

/// Verified the local forwarding mechanism using actual TCP payloads. After stopping the process, ensured that the listening port is no longer occupied.
async fn verify_local_forward(
    fixture: &OperationsFixture,
    target: &SocketAddr,
) -> Result<(), Box<dyn Error>> {
    let bind = available_local_endpoint().await?;
    let snapshot = fixture
        .operations
        .port_forwards
        .start(
            forward_config(
                &fixture.host_id,
                &unique_name("local-forward"),
                ForwardKind::Local,
                bind,
                Some(loopback_target(target.port())),
                None,
            ),
            CancellationToken::new(),
        )
        .await?;
    let address = socket_address(&snapshot.actual_bind)?;
    let mut client = TcpStream::connect(address).await?;
    verify_ssh_banner(&mut client).await?;
    fixture
        .operations
        .port_forwards
        .stop(&snapshot.forward.id)
        .await?;
    verify_stream_closed(&mut client).await?;
    verify_local_port_released(address).await?;
    Ok(())
}

/// Use a mature SOCKS5 client to establish an SSH connection to the sshd process through local dynamic forwarding. Then, verify that the listening service is indeed disabled.
async fn verify_local_dynamic_forward(
    fixture: &OperationsFixture,
    target: &SocketAddr,
) -> Result<(), Box<dyn Error>> {
    let bind = available_local_endpoint().await?;
    let snapshot = fixture
        .operations
        .port_forwards
        .start(
            forward_config(
                &fixture.host_id,
                &unique_name("dynamic-forward"),
                ForwardKind::Dynamic,
                bind,
                None,
                Some(ProxyProtocol::Socks5),
            ),
            CancellationToken::new(),
        )
        .await?;
    let proxy_address = socket_address(&snapshot.actual_bind)?;
    if snapshot.proxy_url.is_none() {
        return Err(io_error("dynamic forward did not expose its actual proxy URL").into());
    }
    let stream = TcpStream::connect(proxy_address).await?;
    let destination_host = Ipv4Addr::LOCALHOST.to_string();
    let mut socks =
        Socks5Stream::connect_with_socket(stream, (destination_host.as_str(), target.port()))
            .await?;
    verify_ssh_banner(&mut socks).await?;
    fixture
        .operations
        .port_forwards
        .stop(&snapshot.forward.id)
        .await?;
    verify_stream_closed(&mut socks).await?;
    verify_local_port_released(proxy_address).await?;
    Ok(())
}

/// Use the remote loopback client to verify the TCP payload of the remote forward operation, and to cancel the server listener configuration.
async fn verify_remote_forward(
    fixture: &OperationsFixture,
    target: &SocketAddr,
) -> Result<(), Box<dyn Error>> {
    let remote_port = remote_ephemeral_port(&fixture.commands, &fixture.host_id).await?;
    let bind = ForwardEndpoint::new("127.0.0.1", remote_port)
        .map_err(|_| io_error("SSH fixture returned an invalid remote-forward port"))?;
    let snapshot = fixture
        .operations
        .port_forwards
        .start(
            forward_config(
                &fixture.host_id,
                &unique_name("remote-forward"),
                ForwardKind::Remote,
                bind,
                Some(loopback_target(target.port())),
                None,
            ),
            CancellationToken::new(),
        )
        .await?;
    let actual = snapshot.actual_bind.clone();
    let result = run_remote(
        &fixture.commands,
        &fixture.host_id,
        "python3",
        vec![
            "-c".to_owned(),
            REMOTE_READ_BANNER.to_owned(),
            actual.host.clone(),
            actual.port.get().to_string(),
        ],
    )
    .await?;
    ensure_ssh_banner(&result.stdout)?;
    fixture
        .operations
        .port_forwards
        .stop(&snapshot.forward.id)
        .await?;
    verify_remote_port_released(&fixture.commands, &fixture.host_id, &actual).await?;
    Ok(())
}

/// The remote SOCKS server must be located on the side where the SSH connection is established, and it cannot be directly accessed from outside. This ensures that the data is transmitted in the correct direction and through the proper servers.
///
/// @author kongweiguang
async fn verify_remote_dynamic_forward(fixture: &OperationsFixture) -> Result<(), Box<dyn Error>> {
    let local_listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let local_port = local_listener.local_addr()?.port();
    let isolation = run_remote(
        &fixture.commands,
        &fixture.host_id,
        "python3",
        vec![
            "-c".to_owned(),
            REMOTE_ASSERT_CLIENT_FIXTURE_UNREACHABLE.to_owned(),
            local_port.to_string(),
        ],
    )
    .await?;
    ensure_remote_success(&isolation, "client fixture isolation")?;
    let snapshot = run_acceptance_stage("forward_remote_dynamic_start", async {
        let remote_port = remote_ephemeral_port(&fixture.commands, &fixture.host_id).await?;
        let bind = ForwardEndpoint::new("127.0.0.1", remote_port)
            .map_err(|_| io_error("SSH fixture returned an invalid remote-dynamic port"))?;
        fixture
            .operations
            .port_forwards
            .start(
                forward_config(
                    &fixture.host_id,
                    &unique_name("remote-dynamic"),
                    ForwardKind::RemoteDynamic,
                    bind,
                    None,
                    Some(ProxyProtocol::Socks5),
                ),
                CancellationToken::new(),
            )
            .await
            .map_err(box_error)
    })
    .await?;
    let actual = snapshot.actual_bind.clone();
    let probe_result: Result<(), Box<dyn Error>> = async {
        let result = run_acceptance_stage("forward_remote_dynamic_data", async {
            let (result, served) = tokio::join!(
                run_remote(
                    &fixture.commands,
                    &fixture.host_id,
                    "python3",
                    vec![
                        "-c".to_owned(),
                        REMOTE_SOCKS_READ_LINE.to_owned(),
                        actual.host.clone(),
                        actual.port.get().to_string(),
                        local_port.to_string(),
                    ],
                ),
                async {
                    let (mut stream, _) =
                        tokio::time::timeout(Duration::from_secs(6), local_listener.accept())
                            .await
                            .map_err(|_| io_error("client SOCKS fixture was not reached"))??;
                    stream.write_all(b"KERM_CLIENT_SOCKS_EGRESS\n").await?;
                    Ok::<(), std::io::Error>(())
                },
            );
            served?;
            let result = result?;
            ensure_remote_success(&result, "remote dynamic SOCKS data")?;
            Ok(result)
        })
        .await?;
        run_acceptance_stage("forward_remote_dynamic_client_egress", async {
            if result.stdout != b"KERM_CLIENT_SOCKS_EGRESS\n" {
                return Err(
                    io_error("remote SOCKS did not return the client fixture response").into(),
                );
            }
            Ok(())
        })
        .await
    }
    .await;
    let stopped = run_acceptance_stage("forward_remote_dynamic_stop", async {
        fixture
            .operations
            .port_forwards
            .stop(&snapshot.forward.id)
            .await
            .map_err(box_error)
    })
    .await;
    let released = run_acceptance_stage("forward_remote_dynamic_release", async {
        verify_remote_port_released(&fixture.commands, &fixture.host_id, &actual).await
    })
    .await;
    let primary = probe_result.err();
    let mut cleanup_errors = Vec::new();
    if let Err(error) = stopped {
        cleanup_errors.push(("remote_dynamic_stop", error.to_string()));
    }
    if let Err(error) = released {
        cleanup_errors.push(("remote_dynamic_release", error.to_string()));
    }
    if primary.is_none() && cleanup_errors.is_empty() {
        Ok(())
    } else {
        Err(Box::new(AcceptanceFailure {
            primary,
            cleanup_errors,
        }))
    }
}

/// For each actual tmux use case, record the static sub-steps and retain the creation receipts for
/// precise cleanup in case of parsing failures. The diagnostics only run when the captured format
/// fails to be created properly. If the diagnostics fail, the original error cannot be replaced.
///
/// @author kongweiguang
async fn verify_tmux_lifecycle(
    fixture: &OperationsFixture,
    target: TmuxTarget,
    tmux_cleanup_target: &mut Option<TmuxCleanupTarget>,
) -> Result<(), Box<dyn Error>> {
    let session_name = unique_name("session");
    let renamed_name = unique_name("session-renamed");
    *tmux_cleanup_target = Some(TmuxCleanupTarget {
        target: target.clone(),
        expected_names: vec![session_name.clone(), renamed_name.clone()],
        session_id: None,
    });
    let create_result = run_acceptance_stage("tmux_create", async {
        fixture
            .operations
            .tmux
            .create_session(
                TmuxCreateRequest {
                    target: target.clone(),
                    name: session_name.clone(),
                    working_directory: Some("/tmp".to_owned()),
                },
                CancellationToken::new(),
            )
            .await
            .map_err(box_error)
    })
    .await;
    if let Err(primary) = create_result {
        if let Some(format) = fixture.tmux_observer.captured_format_argument()
            && run_acceptance_stage(
                "tmux_format_transport_diagnostic",
                verify_tmux_format_transport(fixture, &target, &format),
            )
            .await
            .is_err()
        {
            eprintln!("OPERATIONS_TMUX_FORMAT_DIAGNOSTIC_END=error");
        }
        return Err(primary);
    }
    let created = create_result.expect("create result was checked above");

    let format = fixture
        .tmux_observer
        .captured_format_argument()
        .ok_or_else(|| io_error("tmux create did not expose its fixed -F format"))?;
    run_acceptance_stage(
        "tmux_format_transport",
        verify_tmux_format_transport(fixture, &target, &format),
    )
    .await?;
    if let Some(cleanup) = tmux_cleanup_target.as_mut() {
        cleanup.session_id = Some(created.session.id.clone());
    }

    run_acceptance_stage("tmux_list_after_create", async {
        let sessions = fixture
            .operations
            .tmux
            .list_sessions(target.clone(), CancellationToken::new())
            .await
            .map_err(box_error)?;
        if !sessions
            .iter()
            .any(|session| session.id == created.session.id && session.name == session_name)
        {
            return Err(io_error("new tmux session was absent from its isolated socket").into());
        }
        Ok(())
    })
    .await?;

    let rename_receipt = run_acceptance_stage("tmux_rename", async {
        fixture
            .operations
            .tmux
            .rename_session(
                target.clone(),
                created.session.id.clone(),
                renamed_name.clone(),
                CancellationToken::new(),
            )
            .await
            .map_err(box_error)
    })
    .await?;
    if rename_receipt.session.name != renamed_name {
        return Err(io_error("tmux rename receipt did not return the new session name").into());
    }
    run_acceptance_stage("tmux_list_after_rename", async {
        let sessions = fixture
            .operations
            .tmux
            .list_sessions(target.clone(), CancellationToken::new())
            .await
            .map_err(box_error)?;
        if !sessions
            .iter()
            .any(|session| session.id == created.session.id && session.name == renamed_name)
        {
            return Err(
                io_error("tmux rename was not visible in the refreshed session list").into(),
            );
        }
        Ok(())
    })
    .await?;

    run_acceptance_stage(
        "tmux_attach_cancel",
        verify_cancelled_tmux_attach(fixture, &target, &created.session.id),
    )
    .await?;

    let attached = run_acceptance_stage("tmux_attach", async {
        fixture
            .operations
            .tmux
            .attach_session(
                target.clone(),
                created.session.id.clone(),
                SessionOwner::Service {
                    name: "operations-ssh-acceptance".to_owned(),
                },
                TerminalSize::default(),
                CancellationToken::new(),
            )
            .await
            .map_err(box_error)
    })
    .await?;

    run_acceptance_stage("tmux_list_after_attach", async {
        let attach_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let sessions = fixture
                .operations
                .tmux
                .list_sessions(target.clone(), CancellationToken::new())
                .await
                .map_err(box_error)?;
            if sessions
                .iter()
                .any(|session| session.id == created.session.id && session.attached)
            {
                return Ok(());
            }
            if Instant::now() >= attach_deadline {
                return Err(io_error("tmux did not report the Kerminal attach client").into());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;

    run_acceptance_stage("tmux_detach", async {
        fixture
            .sessions
            .close_until(
                attached.session_id,
                Instant::now() + Duration::from_secs(12),
            )
            .await
            .map_err(box_error)
    })
    .await?;

    run_acceptance_stage("tmux_list_after_detach", async {
        let detach_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let remaining = fixture
                .operations
                .tmux
                .list_sessions(target.clone(), CancellationToken::new())
                .await
                .map_err(box_error)?;
            match remaining
                .iter()
                .find(|session| session.id == created.session.id)
            {
                Some(session) if !session.attached => return Ok(()),
                None => {
                    return Err(io_error(
                        "tmux session disappeared when its Kerminal attach closed",
                    )
                    .into());
                }
                _ if Instant::now() < detach_deadline => sleep(Duration::from_millis(100)).await,
                _ => {
                    return Err(
                        io_error("closing the Kerminal attach did not detach tmux client").into(),
                    );
                }
            }
        }
    })
    .await?;

    run_acceptance_stage("tmux_kill", async {
        let killed = fixture
            .operations
            .tmux
            .kill_session(
                target.clone(),
                created.session.id.clone(),
                CancellationToken::new(),
            )
            .await
            .map_err(box_error)?;
        if !killed {
            return Err(io_error("tmux kill did not return a successful deletion receipt").into());
        }
        Ok(())
    })
    .await?;
    run_acceptance_stage("tmux_list_after_kill", async {
        let remaining = fixture
            .operations
            .tmux
            .list_sessions(target, CancellationToken::new())
            .await
            .map_err(box_error)?;
        if remaining
            .iter()
            .any(|session| session.id == created.session.id)
        {
            return Err(io_error(
                "tmux kill-session returned before the target session disappeared",
            )
            .into());
        }
        Ok(())
    })
    .await?;
    *tmux_cleanup_target = None;
    Ok(())
}

/// Through the same SSH executor, it receives arguments, generates outputs in non-UTF-8 format by default, and also produces explicit `-u` outputs.
///
/// @author kongweiguang
async fn verify_tmux_format_transport(
    fixture: &OperationsFixture,
    target: &TmuxTarget,
    format: &str,
) -> Result<(), Box<dyn Error>> {
    let host_id = target
        .host_id
        .clone()
        .ok_or_else(|| io_error("tmux format probe requires the isolated SSH host"))?;
    let expected_hex = bytes_hex(format.as_bytes());
    let mut python = CommandInvocation::new(
        "python3",
        vec![
            "-c".to_owned(),
            "import sys;sys.stdout.write(sys.argv[1].encode().hex())".to_owned(),
            format.to_owned(),
        ],
    );
    python
        .environment
        .insert("LC_ALL".to_owned(), "C".to_owned());
    let probe = fixture
        .commands
        .execute(
            CommandExecutionTarget::Host(host_id),
            python,
            CommandExecutionLimits {
                timeout: OPERATIONS_COMMAND_TIMEOUT,
                max_output_bytes: MAX_REMOTE_OUTPUT_BYTES,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(box_error)?;
    if probe.exit_code != Some(0) || probe.truncated || probe.stdout != expected_hex.as_bytes() {
        return Err(
            io_error("remote shell did not preserve the synthetic tmux format argv").into(),
        );
    }

    let plain = run_tmux_format_list(fixture, target, format, false).await?;
    let utf8 = run_tmux_format_list(fixture, target, format, true).await?;
    if plain.exit_code != Some(0) || utf8.exit_code != Some(0) || plain.truncated || utf8.truncated
    {
        return Err(io_error("tmux format output mode probe did not complete").into());
    }
    let expected_separators = format.bytes().filter(|byte| *byte == 0x1f).count();
    let plain_separators = plain.stdout.iter().filter(|byte| **byte == 0x1f).count();
    let utf8_separators = utf8.stdout.iter().filter(|byte| **byte == 0x1f).count();
    eprintln!(
        "OPERATIONS_TMUX_FORMAT_MODES plain_len={} plain_us={} plain_underscores={} plain_hex_prefix={} utf8_len={} utf8_us={} utf8_hex_prefix={}",
        plain.stdout.len(),
        plain_separators,
        plain.stdout.iter().filter(|byte| **byte == b'_').count(),
        bytes_hex(&plain.stdout[..plain.stdout.len().min(96)]),
        utf8.stdout.len(),
        utf8_separators,
        bytes_hex(&utf8.stdout[..utf8.stdout.len().min(96)]),
    );
    if plain_separators != 0 || utf8_separators != expected_separators {
        return Err(io_error("tmux UTF-8 output flag did not preserve format separators").into());
    }
    Ok(())
}

/// Querying sessions on the same isolated socket. Only the UTF-8 output setting of the tmux client is changed.
///
/// @author kongweiguang
async fn run_tmux_format_list(
    fixture: &OperationsFixture,
    target: &TmuxTarget,
    format: &str,
    force_utf8: bool,
) -> Result<CommandExecutionResult, Box<dyn Error>> {
    let host_id = target
        .host_id
        .clone()
        .ok_or_else(|| io_error("tmux format probe requires the isolated SSH host"))?;
    let socket = target
        .socket_name
        .as_ref()
        .ok_or_else(|| io_error("tmux format probe requires the isolated -L socket"))?;
    let mut arguments = Vec::new();
    if force_utf8 {
        arguments.push("-u".to_owned());
    }
    arguments.extend([
        "-L".to_owned(),
        socket.clone(),
        "list-sessions".to_owned(),
        "-F".to_owned(),
        format.to_owned(),
    ]);
    let mut invocation = CommandInvocation::new(
        target
            .tmux_path
            .clone()
            .unwrap_or_else(|| "tmux".to_owned()),
        arguments,
    );
    invocation
        .environment
        .insert("LC_ALL".to_owned(), "C".to_owned());
    fixture
        .commands
        .execute(
            CommandExecutionTarget::Host(host_id),
            invocation,
            CommandExecutionLimits {
                timeout: OPERATIONS_COMMAND_TIMEOUT,
                max_output_bytes: MAX_REMOTE_OUTPUT_BYTES,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(box_error)
}

/// Convert all bytes that contain only templates in the fixed tmux format or data related to synthesis verification into lowercase hexadecimal notation.
///
/// @author kongweiguang
fn bytes_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

/// After canceling the actual SSH attach attempt, read-back the tmux client status to ensure that no unissued attach remains after cancellation.
async fn verify_cancelled_tmux_attach(
    fixture: &OperationsFixture,
    target: &TmuxTarget,
    session_id: &str,
) -> Result<(), Box<dyn Error>> {
    let cancellation = CancellationToken::new();
    let cancel_after = cancellation.clone();
    let tmux = fixture.operations.tmux.clone();
    let target_for_attach = target.clone();
    let session_id_for_attach = session_id.to_owned();
    let attach = tokio::spawn(async move {
        tmux.attach_session(
            target_for_attach,
            session_id_for_attach,
            SessionOwner::Service {
                name: "operations-ssh-cancel-acceptance".to_owned(),
            },
            TerminalSize::default(),
            cancellation,
        )
        .await
    });
    sleep(Duration::from_millis(30)).await;
    cancel_after.cancel();
    let result = tokio::time::timeout(Duration::from_secs(12), attach)
        .await
        .map_err(|_| io_error("cancelled tmux attach did not return before the deadline"))??;
    match result {
        Ok(session) => {
            fixture
                .sessions
                .close_until(session.session_id, Instant::now() + Duration::from_secs(12))
                .await?;
        }
        Err(error) if error.public_code() == kerminal_application::PublicErrorCode::Cancelled => {}
        Err(error) => return Err(error.into()),
    }

    let detached_by = Instant::now() + Duration::from_secs(8);
    loop {
        let sessions = fixture
            .operations
            .tmux
            .list_sessions(target.clone(), CancellationToken::new())
            .await?;
        match sessions.iter().find(|session| session.id == session_id) {
            Some(session) if !session.attached => return Ok(()),
            None => {
                return Err(io_error("tmux session disappeared during attach cancellation").into());
            }
            _ if Instant::now() < detached_by => sleep(Duration::from_millis(100)).await,
            _ => return Err(io_error("cancelled tmux attach left a persistent client").into()),
        }
    }
}

/// Do not call the session parser that is prone to failure. Reclaim and verify the unique test socket based on the known ID and composite name.
async fn cleanup_tmux(
    fixture: &OperationsFixture,
    cleanup_target: Option<TmuxCleanupTarget>,
) -> Result<(), Box<dyn Error>> {
    let Some(cleanup_target) = cleanup_target else {
        return Ok(());
    };
    let mut identities = Vec::new();
    if let Some(session_id) = cleanup_target.session_id {
        identities.push(session_id);
    }
    for name in cleanup_target.expected_names {
        if !identities.contains(&name) {
            identities.push(name);
        }
    }

    let mut failures = Vec::new();
    for (index, identity) in identities.iter().enumerate() {
        let exists = match tmux_session_exists(fixture, &cleanup_target.target, identity).await {
            Ok(exists) => exists,
            Err(error) => {
                failures.push(format!("identity_check[{index}]: {error}"));
                continue;
            }
        };
        if !exists {
            continue;
        }

        let kill_result = tmux_cli(
            fixture,
            &cleanup_target.target,
            vec!["kill-session".to_owned(), "-t".to_owned(), identity.clone()],
        )
        .await;
        let still_exists = tmux_session_exists(fixture, &cleanup_target.target, identity).await;
        match still_exists {
            Ok(false) => {
                if let Err(error) = kill_result {
                    eprintln!(
                        "OPERATIONS_ACCEPTANCE_CLEANUP_END=tmux_identity[{index}] outcome=removed_after_error public_code={:?}",
                        error.public_code()
                    );
                }
            }
            Ok(true) => {
                let detail = match kill_result {
                    Ok(result) => format!("kill_exit={:?}", result.exit_code),
                    Err(error) => format!("kill_error={}", error),
                };
                failures.push(format!(
                    "identity_check[{index}]: identity remains ({detail})"
                ));
            }
            Err(error) => failures.push(format!("readback[{index}]: {error}")),
        }
    }
    if !failures.is_empty() {
        return Err(io_error(&format!(
            "tmux isolated-socket cleanup left {} unresolved action(s): {}",
            failures.len(),
            failures.join("; ")
        ))
        .into());
    }
    Ok(())
}

/// Directly executing the structured argv requires that the target match exactly with the host/socket captured by this fixture.
async fn tmux_cli(
    fixture: &OperationsFixture,
    target: &TmuxTarget,
    arguments: Vec<String>,
) -> Result<CommandExecutionResult, kerminal_application::AppError> {
    let socket = target.socket_name.as_ref().ok_or_else(|| {
        kerminal_application::AppError::invalid("tmux cleanup requires -L socket")
    })?;
    let host_id = target.host_id.clone().ok_or_else(|| {
        kerminal_application::AppError::invalid("tmux cleanup requires SSH target")
    })?;
    if !fixture.tmux_observer.authorizes_cleanup_target(target) {
        return Err(kerminal_application::AppError::invalid(
            "tmux cleanup target does not match the captured fixture socket",
        ));
    }
    let mut scoped_arguments = vec!["-L".to_owned(), socket.clone()];
    scoped_arguments.extend(arguments);
    let mut invocation = CommandInvocation::new(
        target
            .tmux_path
            .clone()
            .unwrap_or_else(|| "tmux".to_owned()),
        scoped_arguments,
    );
    invocation
        .environment
        .insert("LC_ALL".to_owned(), "C".to_owned());
    fixture
        .commands
        .execute(
            CommandExecutionTarget::Host(host_id),
            invocation,
            CommandExecutionLimits {
                timeout: OPERATIONS_COMMAND_TIMEOUT,
                max_output_bytes: MAX_REMOTE_OUTPUT_BYTES,
            },
            CancellationToken::new(),
        )
        .await
}

/// Only those sessions reported explicitly by tmux will be considered valid. Any non-zero results that are not reported explicitly will be treated as failures in the cleanup process.
async fn tmux_session_exists(
    fixture: &OperationsFixture,
    target: &TmuxTarget,
    identity: &str,
) -> Result<bool, Box<dyn Error>> {
    let result = tmux_cli(
        fixture,
        target,
        vec![
            "has-session".to_owned(),
            "-t".to_owned(),
            identity.to_owned(),
        ],
    )
    .await
    .map_err(box_error)?;
    if result.truncated || !result.stdout.is_empty() {
        return Err(io_error("tmux has-session returned unexpected output").into());
    }
    match result.exit_code {
        Some(0) if result.stderr.is_empty() => Ok(true),
        Some(1)
            if is_known_missing_tmux_session(&result.stderr, identity)
                || target
                    .socket_name
                    .as_deref()
                    .is_some_and(|socket| is_known_no_tmux_server(&result.stderr, socket)) =>
        {
            Ok(false)
        }
        Some(0 | 1) => Err(io_error("tmux has-session returned an unrecognized diagnostic").into()),
        Some(code) => Err(io_error(&format!(
            "tmux has-session returned unexpected exit status {code}"
        ))
        .into()),
        None => Err(io_error("tmux has-session did not return an exit status").into()),
    }
}

/// Just treat the diagnosis indicating that the “server does not exist” for this specific socket as being a problem related to no session. This applies only to cases where tmux is used in a C locale environment.
fn is_known_no_tmux_server(stderr: &[u8], socket_name: &str) -> bool {
    let line = stderr.strip_suffix(b"\n").unwrap_or(stderr);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(socket_path) = line.strip_prefix(b"no server running on ") else {
        return false;
    };
    let socket_bytes = socket_name.as_bytes();
    socket_path.starts_with(b"/")
        && socket_path.ends_with(socket_bytes)
        && socket_path.get(socket_path.len().saturating_sub(socket_bytes.len() + 1)) == Some(&b'/')
        && !socket_path.contains(&b'\n')
        && !socket_path.contains(&b'\r')
}

/// Only sessions that have exactly the same `-t` parameters as this instance are accepted for diagnosis.
fn is_known_missing_tmux_session(stderr: &[u8], identity: &str) -> bool {
    let line = stderr.strip_suffix(b"\n").unwrap_or(stderr);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut expected = b"can't find session: ".to_vec();
    expected.extend_from_slice(identity.as_bytes());
    line == expected.as_slice()
}

/// Select a temporarily idle loopback port on the remote side through the business command port. No target services are created or modified during this process.
async fn remote_ephemeral_port(
    commands: &StructuredOperationsCommandExecutor,
    host_id: &HostId,
) -> Result<u16, Box<dyn Error>> {
    let result = run_remote(
        commands,
        host_id,
        "python3",
        vec![
            "-c".to_owned(),
            "import socket; s=socket.socket(); s.bind(('127.0.0.1',0)); print(s.getsockname()[1]); s.close()".to_owned(),
        ],
    )
    .await?;
    ensure_remote_success(&result, "remote ephemeral port allocation")?;
    Ok(String::from_utf8(result.stdout)?.trim().parse()?)
}

/// After the remote forward is stopped, it is necessary for the remote probe to confirm that the listener has been revoked, rather than just changing the UI state.
async fn verify_remote_port_released(
    commands: &StructuredOperationsCommandExecutor,
    host_id: &HostId,
    endpoint: &ForwardEndpoint,
) -> Result<(), Box<dyn Error>> {
    let result = run_remote(
        commands,
        host_id,
        "python3",
        vec![
            "-c".to_owned(),
            REMOTE_ASSERT_CLOSED.to_owned(),
            endpoint.host.clone(),
            endpoint.port.get().to_string(),
        ],
    )
    .await?;
    ensure_remote_success(&result, "remote listener release")
}

/// Checked the read-only banner of the target SSH service to ensure that actual network data is being transmitted.
async fn verify_ssh_banner<R>(reader: &mut R) -> Result<(), Box<dyn Error>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let banner = tokio::time::timeout(Duration::from_secs(6), read_ssh_banner(reader)).await??;
    ensure_ssh_banner(&banner)
}

/// After disabling forwarding, read the accepted channels. Ensure that data planes are stopped for reclaiming resources, rather than just releasing listening ports.
async fn verify_stream_closed<R>(reader: &mut R) -> Result<(), Box<dyn Error>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut byte = [0_u8; 1];
    match tokio::time::timeout(Duration::from_secs(6), reader.read(&mut byte)).await {
        Ok(Ok(0)) => Ok(()),
        Ok(Err(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(())
        }
        Ok(Ok(_)) => Err(io_error("stopped tunnel delivered unexpected post-stop payload").into()),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(io_error("accepted tunnel stream stayed open after stop").into()),
    }
}

/// The branch bank reads the SSH identification, which is compatible with the SSH implementation mentioned in the service description line before the banner.
async fn read_ssh_banner<R>(reader: &mut R) -> Result<Vec<u8>, Box<dyn Error>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut output = Vec::new();
    let mut byte = [0_u8; 1];
    for _ in 0..1024 {
        let count = reader.read(&mut byte).await?;
        if count == 0 {
            return Err(io_error("SSH tunnel closed before identification was received").into());
        }
        output.push(byte[0]);
        if byte[0] == b'\n' && output.windows(7).any(|window| window == b"SSH-2.0") {
            return Ok(output);
        }
    }
    Err(io_error("SSH identification exceeded the acceptance bound").into())
}

/// The assertion indicates that the payload indeed contains an SSH-2 identification. Therefore, a successful SOCKS handshake is not considered as a successful tunnel establishment.
fn ensure_ssh_banner(bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    if bytes.windows(7).any(|window| window == b"SSH-2.0") {
        Ok(())
    } else {
        Err(io_error("forwarded payload did not contain an SSH-2.0 identification").into())
    }
}

/// Execute the remote test probe using a specific HostId; the test parameters are always passed as separate argv items.
async fn run_remote(
    commands: &StructuredOperationsCommandExecutor,
    host_id: &HostId,
    program: &str,
    arguments: Vec<String>,
) -> Result<kerminal_application::operations::CommandExecutionResult, Box<dyn Error>> {
    Ok(commands
        .execute(
            CommandExecutionTarget::Host(host_id.clone()),
            CommandInvocation::new(program, arguments),
            CommandExecutionLimits {
                timeout: OPERATIONS_COMMAND_TIMEOUT,
                max_output_bytes: MAX_REMOTE_OUTPUT_BYTES,
            },
            CancellationToken::new(),
        )
        .await?)
}

/// Check the exit code of the remote probe. The error message does not include the original command output or connection configuration.
fn ensure_remote_success(
    result: &kerminal_application::operations::CommandExecutionResult,
    purpose: &str,
) -> Result<(), Box<dyn Error>> {
    if result.exit_code == Some(0) && !result.truncated {
        Ok(())
    } else {
        Err(io_error(&format!("remote acceptance probe failed: {purpose}")).into())
    }
}

/// Requesting the local IPv4 ephemeral port and releasing it immediately for use in contexts where only non-zero ports are allowed.
async fn available_local_endpoint() -> Result<ForwardEndpoint, Box<dyn Error>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let endpoint = ForwardEndpoint::new(Ipv4Addr::LOCALHOST.to_string(), port)
        .map_err(|_| io_error("the allocated local test port is invalid"))?;
    Ok(endpoint)
}

/// Use the local socket address as the domain endpoint, thereby avoiding the need for the testing client to guess the bind host again.
fn socket_address(endpoint: &ForwardEndpoint) -> Result<SocketAddr, Box<dyn Error>> {
    Ok(SocketAddr::new(
        endpoint.host.parse::<IpAddr>()?,
        endpoint.port.get(),
    ))
}

/// After stopping, rebind the same listening address. Verify that both the local socket and the received data channels have been reclaimed.
async fn verify_local_port_released(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    let listener = TcpListener::bind(address).await?;
    drop(listener);
    Ok(())
}

/// The port forwarding failure watcher first reports "Failed" and then asynchronously closes the listener. This creates a bounded window for the actual reclaim process.
async fn wait_local_port_released(
    address: SocketAddr,
    deadline: Instant,
) -> Result<(), Box<dyn Error>> {
    loop {
        match TcpListener::bind(address).await {
            Ok(listener) => {
                drop(listener);
                return Ok(());
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// The forwarding target is strictly set to the task “sshd loopback”, thereby avoiding the need for end-to-end testing involving other network addresses.
fn loopback_target(port: u16) -> ForwardEndpoint {
    ForwardEndpoint::new(Ipv4Addr::LOCALHOST.to_string(), port)
        .expect("the configured SSH fixture has a nonzero port")
}

/// Each transfer uses a new ID and socket address. All targets remain bound to the same explicit SSH host.
fn forward_config(
    host_id: &HostId,
    name: &str,
    kind: ForwardKind,
    bind: ForwardEndpoint,
    destination: Option<ForwardEndpoint>,
    proxy_protocol: Option<ProxyProtocol>,
) -> PortForwardConfig {
    let remote = matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic);
    PortForwardConfig {
        host_id: host_id.clone(),
        name: name.to_owned(),
        kind,
        bind,
        destination,
        proxy_protocol,
        remote_access_scope: remote.then_some(RemoteAccessScope::Loopback),
        proxy_apply_scope: ProxyApplyScope::None,
    }
}

/// Generate unique names for each test resource, to prevent any conflicts with other tasks or services during cleanup processes.
fn unique_name(prefix: &str) -> String {
    format!("kerminal-gpui-{prefix}-{}", uuid::Uuid::new_v4().simple())
}

/// Use a unique `-L` socket to bind the SSH host, thereby isolating the tmux server from the user’s default socket.
fn tmux_target(host_id: &HostId, socket_name: &str) -> TmuxTarget {
    TmuxTarget {
        host_id: Some(host_id.clone()),
        profile_id: None,
        socket_name: Some(socket_name.to_owned()),
        socket_path: None,
        tmux_path: Some("tmux".to_owned()),
    }
}

const REMOTE_READ_BANNER: &str = r#"import socket,sys
s=socket.create_connection((sys.argv[1],int(sys.argv[2])),timeout=6)
s.settimeout(6)
data=b''
while b'\n' not in data and len(data)<1024:
 part=s.recv(1)
 if not part: raise RuntimeError('SSH banner stream closed')
 data+=part
sys.stdout.buffer.write(data)
s.close()
"#;

const REMOTE_ASSERT_CLIENT_FIXTURE_UNREACHABLE: &str = r#"import socket,sys
s=socket.socket()
s.settimeout(3)
try:
 s.connect(('127.0.0.1',int(sys.argv[1])))
except ConnectionRefusedError:
 pass
else:
 raise RuntimeError('client fixture is directly reachable from SSH host')
finally:
 s.close()
"#;

const REMOTE_SOCKS_READ_LINE: &str = r#"import socket,struct,sys
def exact(s,n):
 data=b''
 while len(data)<n:
  part=s.recv(n-len(data))
  if not part: raise RuntimeError('SOCKS stream closed')
  data+=part
 return data
s=socket.create_connection((sys.argv[1],int(sys.argv[2])),timeout=6)
s.settimeout(6)
s.sendall(b'\x05\x01\x00')
if exact(s,2)!=b'\x05\x00': raise RuntimeError('SOCKS5 no-auth rejected')
s.sendall(b'\x05\x01\x00\x01'+socket.inet_aton('127.0.0.1')+struct.pack('!H',int(sys.argv[3])))
head=exact(s,4)
if head[1]!=0: raise RuntimeError('SOCKS5 CONNECT failed')
if head[3]==1: exact(s,6)
elif head[3]==4: exact(s,18)
elif head[3]==3: exact(s,exact(s,1)[0]+2)
else: raise RuntimeError('SOCKS5 address type invalid')
data=b''
while b'\n' not in data and len(data)<1024:
 part=s.recv(1)
  if not part: raise RuntimeError('fixture stream closed')
 data+=part
sys.stdout.buffer.write(data)
s.close()
"#;

const REMOTE_ASSERT_CLOSED: &str = r#"import socket,sys,time
for _ in range(30):
 s=socket.socket(); s.settimeout(.2); code=s.connect_ex((sys.argv[1],int(sys.argv[2]))); s.close()
 if code!=0: sys.exit(0)
 time.sleep(.1)
sys.exit(2)
"#;

//! The external unit test for the connection detection adapter has not been saved yet. No network or device access is performed during this process.
//!
//! @author kongweiguang

use super::*;
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use kerminal_core::model::{
    connections::{ConnectionCapabilities, RemoteShellDialect, SshRoute},
    files::RemotePath,
    identity::HostId,
    sessions::{SerialSessionTarget, SessionExitStatus, SessionTarget, TerminalSize},
};
use kerminal_core::{
    AppError,
    connections::{
        CommandStreamHandle, ConnectionIntent, ExecRequest, HostKeyIdentity, HostKeyStatus,
        OpenSftpRequest, RemoteConnectionHandle, RemoteConnectionLease, RemoteConnectionService,
        RemoteForwardHandle, RemoteForwardRequest, SftpChannelHandle, ShellScriptRequest,
        TerminalOpenRequest, TunnelChannelHandle, TunnelRequest,
    },
    sessions::{
        SessionOpenCleanupOwner, SessionTransport, SessionTransportControl,
        SessionTransportFactory, SessionTransportOpenError,
    },
};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

struct FixedKnownHosts {
    status: HostKeyStatus,
    trust_calls: AtomicUsize,
}

#[async_trait]
impl KnownHostsRepository for FixedKnownHosts {
    /// The testing storage returns a fixed state, preventing the use of real users’ known_hosts information or access to the network.
    async fn inspect(
        &self,
        _endpoint: &HostEndpoint,
        _identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        Ok(self.status.clone())
    }

    /// Count the number of entries in the known_hosts file. It should be noted that the probe only allows memory-based authentication.
    async fn record(&self, _endpoint: &HostEndpoint, _identity: &HostKeyIdentity) -> AppResult<()> {
        self.trust_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct UnusedCredentials;

#[async_trait]
impl CredentialResolver for UnusedCredentials {
    /// Any request for authentication materials should be initiated through SSH protocol. If the request is sent via an incorrect route, the test will fail.
    ///
    /// @author kongweiguang
    async fn resolve(
        &self,
        _reference: &kerminal_core::model::connections::CredentialRef,
        _cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::infrastructure("非 SSH 探测意外解析凭据"))
    }
}

struct ProbeControl {
    close_calls: AtomicUsize,
    failing_closes: usize,
}

#[async_trait]
impl SessionTransportControl for ProbeControl {
    /// Temporary detectors do not have their dimensions adjusted; only the interfaces are retained for reuse in the production transport contract.
    ///
    /// @author kongweiguang
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// The cleanup process can be retried if it fails due to insufficient attempts. It’s ensured that the probe mechanism will not discard any underlying control records.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant) -> AppResult<()> {
        let call = self.close_calls.fetch_add(1, Ordering::AcqRel);
        if call < self.failing_closes {
            Err(AppError::infrastructure("测试 transport cleanup 暂时失败"))
        } else {
            Ok(())
        }
    }

    /// The testing transport does not have child processes; it only provides a final exit report indicating no errors occurred.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        Ok(SessionExitStatus {
            code: Some(0),
            signal: None,
            success: true,
        })
    }
}

struct FakeTransportFactory {
    control: Arc<ProbeControl>,
    open_calls: AtomicUsize,
    last_target: StdMutex<Option<SessionTarget>>,
}

#[async_trait]
impl SessionTransportFactory for FakeTransportFactory {
    /// Only the memory stream is recorded and returned, thereby avoiding the need to perform tests related to dialing, accessing devices, or creating SessionInfo objects.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        _size: TerminalSize,
        _cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        self.open_calls.fetch_add(1, Ordering::AcqRel);
        *self.last_target.lock().expect("fake target mutex") = Some(target.clone());
        Ok(SessionTransport {
            reader: Box::pin(tokio::io::empty()),
            writer: Box::pin(tokio::io::sink()),
            control: self.control.clone(),
            shell_dialect: RemoteShellDialect::Unknown,
            process_id: None,
            shell_integration_enabled: false,
            shell_editing_nonce: None,
        })
    }
}

struct RetryableOpenCleanup {
    close_calls: AtomicUsize,
}

#[async_trait]
impl SessionOpenCleanupOwner for RetryableOpenCleanup {
    /// The first attempt to shut down the system failed. The error message indicating the reason for the failure will be retained, and will be used during the next attempt to shut down the system.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant) -> AppResult<()> {
        if self.close_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            Err(AppError::infrastructure("测试 open cleanup 暂时失败"))
        } else {
            Ok(())
        }
    }
}

struct FailedOpenFactory {
    cleanup: Arc<RetryableOpenCleanup>,
}

#[async_trait]
impl SessionTransportFactory for FailedOpenFactory {
    /// Attempt to open the resource failed after simulating the acquisition of resources. The unique identifier is now handed over to the caller.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        _cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let cleanup: Arc<dyn SessionOpenCleanupOwner> = self.cleanup.clone();
        Err(SessionTransportOpenError::with_cleanup(
            AppError::infrastructure("测试 transport open 失败"),
            cleanup,
        ))
    }
}

struct CancellationWaitingFactory {
    started: Notify,
}

#[async_trait]
impl SessionTransportFactory for CancellationWaitingFactory {
    /// Wait for the probe to shut down and issue a token. Then, terminate the worker due to resource exhaustion. The cancel operation and join order are fixed.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        cancellation: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        self.started.notify_one();
        cancellation.cancelled().await;
        Err(SessionTransportOpenError::new(AppError::cancelled(
            "测试 probe 已取消",
        )))
    }
}

struct DelayedOpenFactory {
    started: Notify,
    release: Notify,
    control: Arc<ProbeControl>,
}

#[async_trait]
impl SessionTransportFactory for DelayedOpenFactory {
    /// Deliberately not responding to the cancel request. After the shutdown verification timeout, TaskTracker still retains the cleanup future of the worker.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        _cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(SessionTransport {
            reader: Box::pin(tokio::io::empty()),
            writer: Box::pin(tokio::io::sink()),
            control: self.control.clone(),
            shell_dialect: RemoteShellDialect::Unknown,
            process_id: None,
            shell_integration_enabled: false,
            shell_editing_nonce: None,
        })
    }
}

/// Prepare a minimal target model that does not point to any actual devices or networks for protocol detection purposes.
///
/// @author kongweiguang
fn transient_target(protocol: RemoteProtocol) -> ConnectionProbeTarget {
    let serial = (protocol == RemoteProtocol::Serial)
        .then(|| SerialSessionTarget::new(std::path::PathBuf::from("probe-device")));
    ConnectionProbeTarget {
        profile: HostConnectionProfile {
            host_id: HostId::new(),
            protocol,
            endpoint: HostEndpoint {
                host: "127.0.0.1".to_owned(),
                port: 2323,
                username: String::new(),
            },
            authentication: None,
            rdp_password: None,
            route: SshRoute::default(),
            shell_dialect: RemoteShellDialect::Unknown,
            connect_timeout_ms: 1_000,
            keepalive_interval_ms: None,
            forward_agent: false,
            host_key_policy: Default::default(),
        },
        sftp_remote_start_directory: (protocol == RemoteProtocol::Sftp)
            .then(|| RemotePath::parse("/").expect("static SFTP root path")),
        check_optional_sftp: false,
        serial,
        rdp_client_mode: Default::default(),
        timeout: Duration::from_secs(5),
        transient_credentials: Vec::new(),
    }
}

/// The Telnet probe reuses the existing factory and directly closes the temporary transport, without creating application-level session records.
///
/// @author kongweiguang
#[tokio::test]
async fn telnet_probe_reuses_factory_and_closes_transient_transport() {
    let control = Arc::new(ProbeControl {
        close_calls: AtomicUsize::new(0),
        failing_closes: 0,
    });
    let factory = Arc::new(FakeTransportFactory {
        control: control.clone(),
        open_calls: AtomicUsize::new(0),
        last_target: StdMutex::new(None),
    });
    let backend = SystemConnectionProbe::new(
        Arc::new(UnusedCredentials),
        Arc::new(FixedKnownHosts {
            status: HostKeyStatus::Unknown,
            trust_calls: AtomicUsize::new(0),
        }),
        factory.clone(),
    );

    let outcome = backend
        .probe(
            transient_target(RemoteProtocol::Telnet),
            CancellationToken::new(),
        )
        .await
        .expect("fake Telnet transport should open and close");

    assert_eq!(
        outcome,
        ConnectionProbeOutcome::Verified(ProbeVerificationLevel::TelnetTransportConnected)
    );
    assert_eq!(factory.open_calls.load(Ordering::Acquire), 1);
    let target = factory
        .last_target
        .lock()
        .expect("fake target mutex")
        .clone();
    let Some(SessionTarget::Telnet(target)) = target else {
        panic!("Telnet probe must route through the injected terminal factory");
    };
    assert_eq!(target.host, "127.0.0.1");
    assert_eq!(target.port, 2323);
    assert_eq!(control.close_calls.load(Ordering::Acquire), 1);
}

/// When the serial port closure fails for the first time, keep the control settings. Use a new deadline to retry the operation, and then reclaim the resources.
///
/// @author kongweiguang
#[tokio::test]
async fn failed_transport_close_is_retained_for_shutdown_retry() {
    let control = Arc::new(ProbeControl {
        close_calls: AtomicUsize::new(0),
        failing_closes: 1,
    });
    let factory = Arc::new(FakeTransportFactory {
        control: control.clone(),
        open_calls: AtomicUsize::new(0),
        last_target: StdMutex::new(None),
    });
    let backend = SystemConnectionProbe::new(
        Arc::new(UnusedCredentials),
        Arc::new(FixedKnownHosts {
            status: HostKeyStatus::Unknown,
            trust_calls: AtomicUsize::new(0),
        }),
        factory.clone(),
    );

    assert!(
        backend
            .probe(
                transient_target(RemoteProtocol::Serial),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert_eq!(backend.pending_cleanup.owners.lock().await.len(), 1);
    let target = factory
        .last_target
        .lock()
        .expect("fake target mutex")
        .clone();
    let Some(SessionTarget::Serial(target)) = target else {
        panic!("Serial probe must route through the injected terminal factory");
    };
    assert_eq!(target.device, std::path::PathBuf::from("probe-device"));
    assert_eq!(target.baud_rate, 9600);
    assert_eq!(
        target.data_bits,
        kerminal_core::model::sessions::SerialDataBits::Eight
    );
    assert_eq!(
        target.stop_bits,
        kerminal_core::model::sessions::SerialStopBits::One
    );
    assert_eq!(
        target.parity,
        kerminal_core::model::sessions::SerialParity::None
    );
    assert_eq!(
        target.flow_control,
        kerminal_core::model::sessions::SerialFlowControl::None
    );

    backend
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown retry should release the retained control");
    assert_eq!(control.close_calls.load(Ordering::Acquire), 2);
    assert!(backend.pending_cleanup.owners.lock().await.is_empty());
}

/// When the “open” operation fails and the owner information is also lost, the resources will not be deleted during the “cleanup” process. In such cases, the system can still take over control of the same owner once again during the “shutdown” phase.
///
/// @author kongweiguang
#[tokio::test]
async fn failed_open_owner_is_retained_until_shutdown() {
    let cleanup = Arc::new(RetryableOpenCleanup {
        close_calls: AtomicUsize::new(0),
    });
    let backend = SystemConnectionProbe::new(
        Arc::new(UnusedCredentials),
        Arc::new(FixedKnownHosts {
            status: HostKeyStatus::Unknown,
            trust_calls: AtomicUsize::new(0),
        }),
        Arc::new(FailedOpenFactory {
            cleanup: cleanup.clone(),
        }),
    );

    assert!(
        backend
            .probe(
                transient_target(RemoteProtocol::Telnet),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert_eq!(cleanup.close_calls.load(Ordering::Acquire), 1);
    assert_eq!(backend.pending_cleanup.owners.lock().await.len(), 1);

    backend
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown should retry the open cleanup owner");
    assert_eq!(cleanup.close_calls.load(Ordering::Acquire), 2);
    assert!(backend.pending_cleanup.owners.lock().await.is_empty());
}

/// Clean up the closed intake, cancel the active detection, and wait for the worker to complete the cleanup. This prevents the owner from being delayed due to the shutdown.
///
/// @author kongweiguang
#[tokio::test]
async fn shutdown_cancels_and_joins_probe_workers_before_draining_cleanup() {
    let factory = Arc::new(CancellationWaitingFactory {
        started: Notify::new(),
    });
    let backend = Arc::new(SystemConnectionProbe::new(
        Arc::new(UnusedCredentials),
        Arc::new(FixedKnownHosts {
            status: HostKeyStatus::Unknown,
            trust_calls: AtomicUsize::new(0),
        }),
        factory.clone(),
    ));
    let worker = {
        let backend = backend.clone();
        tokio::spawn(async move {
            backend
                .probe(
                    transient_target(RemoteProtocol::Telnet),
                    CancellationToken::new(),
                )
                .await
        })
    };
    factory.started.notified().await;

    backend
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown should wait for cancelled probe worker");
    assert!(worker.await.expect("probe join").is_err());
    assert!(
        backend
            .probe(
                transient_target(RemoteProtocol::Telnet),
                CancellationToken::new(),
            )
            .await
            .is_err(),
        "closed intake must reject new probes"
    );
}

/// The shutdown deadline will only terminate the waiting process, without losing any tasks associated with it. After the deadline passes, the system can be reoccupied using a new deadline.
///
/// @author kongweiguang
#[tokio::test]
async fn shutdown_timeout_keeps_worker_tracked_for_a_later_drain() {
    let control = Arc::new(ProbeControl {
        close_calls: AtomicUsize::new(0),
        failing_closes: 0,
    });
    let factory = Arc::new(DelayedOpenFactory {
        started: Notify::new(),
        release: Notify::new(),
        control: control.clone(),
    });
    let backend = Arc::new(SystemConnectionProbe::new(
        Arc::new(UnusedCredentials),
        Arc::new(FixedKnownHosts {
            status: HostKeyStatus::Unknown,
            trust_calls: AtomicUsize::new(0),
        }),
        factory.clone(),
    ));
    let worker = {
        let backend = backend.clone();
        tokio::spawn(async move {
            backend
                .probe(
                    transient_target(RemoteProtocol::Telnet),
                    CancellationToken::new(),
                )
                .await
        })
    };
    factory.started.notified().await;

    assert!(
        backend.shutdown_until(Instant::now()).await.is_err(),
        "shutdown must report its expired absolute deadline"
    );
    factory.release.notify_one();
    assert!(worker.await.expect("probe join").is_err());

    backend
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect("a later shutdown call should join the still tracked worker");
    assert_eq!(control.close_calls.load(Ordering::Acquire), 1);
}

/// Perform a full detection on the loopback device. The local status and TCP status are reported separately, and the RDP client is not initiated.
///
/// @author kongweiguang
#[tokio::test]
async fn rdp_probe_reports_local_and_loopback_states_independently() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback listener");
    let endpoint = HostEndpoint {
        host: "127.0.0.1".to_owned(),
        port: listener.local_addr().expect("listener address").port(),
        username: String::new(),
    };

    let outcome = probe_rdp_connectivity(
        &endpoint,
        RdpClientMode::External,
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .expect("loopback RDP connectivity probe should complete");

    let ConnectionProbeOutcome::RdpConnectivity(result) = outcome else {
        panic!("RDP probe must return independent local and remote states");
    };
    assert!(matches!(
        result.local_availability,
        RdpLocalAvailability::ClientAvailable(_)
            | RdpLocalAvailability::SystemLauncherAvailable { .. }
            | RdpLocalAvailability::Unavailable
    ));
    assert_eq!(result.remote_port, endpoint.port);
    assert_eq!(result.remote_tcp, RdpTcpReachability::Reachable);
    drop(listener);
}

/// The built-in mode still performs real TCP scans, but the results are independent of whether the system has an external client installed or not.
/// @author kongweiguang
#[tokio::test]
async fn rdp_embedded_probe_checks_loopback_without_external_client() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("loopback");
    let endpoint = HostEndpoint {
        host: "127.0.0.1".to_owned(),
        port: listener.local_addr().expect("address").port(),
        username: String::new(),
    };
    let outcome = probe_rdp_connectivity(
        &endpoint,
        RdpClientMode::Embedded,
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .expect("probe");
    let ConnectionProbeOutcome::RdpConnectivity(result) = outcome else {
        panic!("RDP result")
    };
    assert_eq!(
        result.local_availability,
        RdpLocalAvailability::EmbeddedEngineReady
    );
    assert_eq!(result.remote_tcp, RdpTcpReachability::Reachable);
}

/// Windows Loopback failed to return the verification result within 2.05 seconds. I tried setting a separate timeout of 5 seconds, but it still resulted in a true failure message. The production deadline was not changed either.
///
/// @author kongweiguang
#[tokio::test]
async fn rdp_tcp_probe_reports_loopback_connection_refused() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("reserve loopback port");
    let port = listener.local_addr().expect("listener address").port();
    drop(listener);
    let endpoint = HostEndpoint {
        host: "127.0.0.1".to_owned(),
        port,
        username: String::new(),
    };

    let result = probe_rdp_tcp(
        &endpoint,
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(5),
    )
    .await
    .expect("connection refusal is a completed reachability result");

    assert_eq!(
        result,
        RdpTcpReachability::Unreachable(RdpTcpFailure::ConnectionRefused)
    );
}

/// The pre-cancel token takes precedence over the connection future, ensuring that cancel feedback is not misinterpreted as a network error.
///
/// @author kongweiguang
#[tokio::test]
async fn rdp_tcp_probe_preserves_cancellation() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let result = probe_rdp_tcp_with(
        std::future::pending::<std::io::Result<tokio::net::TcpStream>>(),
        &cancellation,
        Instant::now() + Duration::from_secs(1),
    )
    .await;

    assert_eq!(
        result.expect_err("cancelled probe must fail").public_code(),
        kerminal_core::PublicErrorCode::Cancelled
    );
}

/// The pending loopback test future is only used to isolate deadline-related behaviors. If a timeout occurs, the timeout error category must be retained.
///
/// @author kongweiguang
#[tokio::test]
async fn rdp_tcp_probe_reports_bounded_timeout() {
    let result = probe_rdp_tcp_with(
        std::future::pending::<std::io::Result<tokio::net::TcpStream>>(),
        &CancellationToken::new(),
        Instant::now() + Duration::from_millis(10),
    )
    .await;

    assert_eq!(
        result
            .expect_err("pending connect should hit its deadline")
            .public_code(),
        kerminal_core::PublicErrorCode::Timeout
    );
}

#[derive(Clone, Copy)]
enum SftpDirectoryFixtureMode {
    Accessible,
    Inaccessible,
    WaitForCancellation,
}

struct SftpDirectoryFixtureState {
    mode: SftpDirectoryFixtureMode,
    expected_path: String,
    requested_paths: StdMutex<Vec<String>>,
    read_directory_calls: AtomicUsize,
    read_directory_started: Notify,
    release_read_directory: Notify,
    handler_drop_count: AtomicUsize,
    handler_dropped: Notify,
    lease_close_count: AtomicUsize,
}

struct SftpDirectoryFixtureHandler {
    state: Arc<SftpDirectoryFixtureState>,
}

impl Drop for SftpDirectoryFixtureHandler {
    /// The test service notifies the waiting party after the underlying stream reaches EOF, ensuring that the SFTP channel is indeed released upon cancellation.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.state.handler_drop_count.fetch_add(1, Ordering::AcqRel);
        self.state.handler_dropped.notify_one();
    }
}

impl russh_sftp::server::Handler for SftpDirectoryFixtureHandler {
    type Error = russh_sftp::server::StatusReply;

    /// All operations that are not covered by the test protocols were successfully failed, thereby preventing the fixture from implicitly accepting any additional capabilities.
    ///
    /// @author kongweiguang
    fn unimplemented(&self) -> Self::Error {
        russh_sftp::protocol::StatusCode::OpUnsupported.into()
    }

    /// Record the exact path that the client opens, and simulate a situation where the directory does not exist or access is denied according to the use case.
    ///
    /// @author kongweiguang
    async fn opendir(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<russh_sftp::protocol::Handle, Self::Error> {
        self.state
            .requested_paths
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(path.clone());
        if path != self.state.expected_path {
            return Err(russh_sftp::protocol::StatusCode::NoSuchFile.into());
        }
        if matches!(self.state.mode, SftpDirectoryFixtureMode::Inaccessible) {
            return Err(russh_sftp::protocol::StatusCode::PermissionDenied.into());
        }
        Ok(russh_sftp::protocol::Handle {
            id,
            handle: "fixture-directory".to_owned(),
        })
    }

    /// In the SFTP READDIR phase, provide EOF, or wait for the cancel use case to release, thereby covering the timing of session cleanup.
    ///
    /// @author kongweiguang
    async fn readdir(
        &mut self,
        _id: u32,
        _handle: String,
    ) -> Result<russh_sftp::protocol::Name, Self::Error> {
        self.state
            .read_directory_calls
            .fetch_add(1, Ordering::AcqRel);
        if matches!(
            self.state.mode,
            SftpDirectoryFixtureMode::WaitForCancellation
        ) {
            self.state.read_directory_started.notify_one();
            self.state.release_read_directory.notified().await;
        }
        Err(russh_sftp::protocol::StatusCode::Eof.into())
    }

    /// The CLOSE request requires idempotent confirmation; the key verification points are channel shutdown and connection lease reclaiming.
    ///
    /// @author kongweiguang
    async fn close(
        &mut self,
        id: u32,
        _handle: String,
    ) -> Result<russh_sftp::protocol::Status, Self::Error> {
        Ok(russh_sftp::protocol::Status {
            id,
            status_code: russh_sftp::protocol::StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}

struct SftpDirectoryFixtureHandle {
    host_id: HostId,
    state: Arc<SftpDirectoryFixtureState>,
}

#[async_trait]
impl RemoteConnectionHandle for SftpDirectoryFixtureHandle {
    /// The return value is used only for testing the host ID bound to the lease.
    ///
    /// @author kongweiguang
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// The SFTP fixture only provides file transfer capabilities, preventing any misuse of terminals or tunnel interfaces during testing.
    ///
    /// @author kongweiguang
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities::for_protocol(RemoteProtocol::Sftp)
    }

    /// Fixture does not provide any shell dialects, ensuring that testing does not rely on remote command execution.
    ///
    /// @author kongweiguang
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Unknown
    }

    /// The detection fixture does not support opening the terminal.
    ///
    /// @author kongweiguang
    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported(
            "SFTP probe fixture terminal is unavailable",
        ))
    }

    /// The detection fixture does not support executing requests.
    ///
    /// @author kongweiguang
    async fn exec_stream(
        &self,
        _request: ExecRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported(
            "SFTP probe fixture exec is unavailable",
        ))
    }

    /// The detection fixture does not support processing original shell requests.
    ///
    /// @author kongweiguang
    async fn exec_shell(
        &self,
        _request: ShellScriptRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported(
            "SFTP probe fixture shell is unavailable",
        ))
    }

    /// Open a separate duplex channel for each test, and run the real-locked version of the SFTP server protocol processor.
    ///
    /// @author kongweiguang
    async fn open_sftp(
        &self,
        _request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("SFTP probe fixture open cancelled"));
        }
        let (client, server) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(
            server,
            SftpDirectoryFixtureHandler {
                state: Arc::clone(&self.state),
            },
        )
        .await;
        Ok(SftpChannelHandle::new(Box::new(client)))
    }

    /// The detection fixture does not support direct-tcpip.
    ///
    /// @author kongweiguang
    async fn open_tunnel(
        &self,
        _request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported(
            "SFTP probe fixture tunnel is unavailable",
        ))
    }

    /// The detection fixture does not support remote listening capabilities.
    ///
    /// @author kongweiguang
    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported(
            "SFTP probe fixture forwarding is unavailable",
        ))
    }

    /// Record the unique closure facts of the lease detection, to facilitate the reclaiming of failed and canceled test assertion resources.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant, _reason: &str) -> AppResult<()> {
        self.state.lease_close_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

struct SftpDirectoryFixtureService {
    handle: Arc<SftpDirectoryFixtureHandle>,
}

#[async_trait]
impl RemoteConnectionService for SftpDirectoryFixtureService {
    /// Only the SFTP leases associated with the fixture host are returned. No external connections are established.
    ///
    /// @author kongweiguang
    async fn connect(
        &self,
        _host_id: HostId,
        _intent: ConnectionIntent,
        cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("SFTP probe fixture connect cancelled"));
        }
        let handle: Arc<dyn RemoteConnectionHandle> = Arc::clone(&self.handle) as _;
        Ok(RemoteConnectionLease::new(handle))
    }
}

/// Construct an SFTP server and a lease lifecycle recorder that are used only for directory detection use cases.
///
/// @author kongweiguang
fn sftp_directory_fixture(
    mode: SftpDirectoryFixtureMode,
    expected_path: &str,
) -> (
    Arc<SftpDirectoryFixtureService>,
    Arc<SftpDirectoryFixtureState>,
) {
    let state = Arc::new(SftpDirectoryFixtureState {
        mode,
        expected_path: expected_path.to_owned(),
        requested_paths: StdMutex::new(Vec::new()),
        read_directory_calls: AtomicUsize::new(0),
        read_directory_started: Notify::new(),
        release_read_directory: Notify::new(),
        handler_drop_count: AtomicUsize::new(0),
        handler_dropped: Notify::new(),
        lease_close_count: AtomicUsize::new(0),
    });
    let handle = Arc::new(SftpDirectoryFixtureHandle {
        host_id: HostId::new(),
        state: Arc::clone(&state),
    });
    (Arc::new(SftpDirectoryFixtureService { handle }), state)
}

/// Actually execute SFTP INIT/OPENDIR/READDIR, and verify that the configured paths are read correctly before concluding the session and lease.
///
/// @author kongweiguang
#[tokio::test]
async fn sftp_probe_requires_listable_start_directory_and_releases_resources() {
    let path = RemotePath::parse("/srv/kerminal").expect("valid fixture path");
    let (service, state) =
        sftp_directory_fixture(SftpDirectoryFixtureMode::Accessible, path.as_str());
    let target = transient_target(RemoteProtocol::Sftp);
    let result = connect_and_check_sftp(
        service.as_ref(),
        &target.profile,
        Some(&path),
        false,
        &CancellationToken::new(),
        ProbeDeadlines::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("listable directory proves SFTP is ready");

    assert_eq!(
        result,
        ConnectionProbeOutcome::Verified(ProbeVerificationLevel::SftpDirectoryAccessible)
    );
    assert_eq!(
        *state
            .requested_paths
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()),
        [path.as_str()]
    );
    assert_eq!(state.read_directory_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.lease_close_count.load(Ordering::Acquire), 1);
    wait_for_sftp_fixture_channel_close(&state).await;
}

/// After the SSH primary authentication is successful, a separate SFTP result is reported. However, the additional checks still lead to the reclaiming of the session and lease.
/// @author kongweiguang
#[tokio::test]
async fn ssh_probe_reports_optional_sftp_success_separately() {
    let path = RemotePath::parse("/srv/ssh-files").expect("valid fixture path");
    let (service, state) =
        sftp_directory_fixture(SftpDirectoryFixtureMode::Accessible, path.as_str());
    let target = transient_target(RemoteProtocol::Ssh);
    let result = connect_and_check_sftp(
        service.as_ref(),
        &target.profile,
        Some(&path),
        true,
        &CancellationToken::new(),
        ProbeDeadlines::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("SSH authentication result remains successful");

    assert_eq!(
        result,
        ConnectionProbeOutcome::SshAuthenticated {
            sftp: SftpProbeStatus::Available,
        }
    );
    assert_eq!(state.read_directory_calls.load(Ordering::Acquire), 1);
    assert_eq!(state.lease_close_count.load(Ordering::Acquire), 1);
    wait_for_sftp_fixture_channel_close(&state).await;
}

/// The success of SSH authentication is still the main failure indicator. Additionally, SFTP subsystem is unavailable, resulting in all resources being terminated.
/// @author kongweiguang
#[tokio::test]
async fn ssh_probe_keeps_authentication_success_when_optional_sftp_fails() {
    let path = RemotePath::parse("/srv/private").expect("valid fixture path");
    let (service, state) =
        sftp_directory_fixture(SftpDirectoryFixtureMode::Inaccessible, path.as_str());
    let target = transient_target(RemoteProtocol::Ssh);
    let result = connect_and_check_sftp(
        service.as_ref(),
        &target.profile,
        Some(&path),
        true,
        &CancellationToken::new(),
        ProbeDeadlines::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("optional SFTP failure must not fail SSH authentication");

    assert_eq!(
        result,
        ConnectionProbeOutcome::SshAuthenticated {
            sftp: SftpProbeStatus::Failed {
                code: kerminal_core::PublicErrorCode::Conflict,
                message: "SFTP 起始目录不可访问",
            },
        }
    );
    assert_eq!(state.lease_close_count.load(Ordering::Acquire), 1);
    wait_for_sftp_fixture_channel_close(&state).await;
}

/// Failed to open the starting directory from the remote side. The SFTP session and connection are still closed.
///
/// @author kongweiguang
#[tokio::test]
async fn sftp_probe_rejects_inaccessible_start_directory_and_releases_resources() {
    let path = RemotePath::parse("/srv/private").expect("valid fixture path");
    let (service, state) =
        sftp_directory_fixture(SftpDirectoryFixtureMode::Inaccessible, path.as_str());
    let target = transient_target(RemoteProtocol::Sftp);
    let error = connect_and_check_sftp(
        service.as_ref(),
        &target.profile,
        Some(&path),
        false,
        &CancellationToken::new(),
        ProbeDeadlines::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect_err("permission denied directory must fail the probe");

    assert_eq!(
        error.public_code(),
        kerminal_core::PublicErrorCode::Conflict
    );
    assert_eq!(state.read_directory_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.lease_close_count.load(Ordering::Acquire), 1);
    wait_for_sftp_fixture_channel_close(&state).await;
}

/// After canceling the suspended READDIR, first release the session and lease, then release the fixture handler. Verify that the canceled path resources are properly ended-end-connected.
///
/// @author kongweiguang
#[tokio::test]
async fn sftp_probe_cancellation_closes_session_and_lease() {
    let path = RemotePath::parse("/srv/waiting").expect("valid fixture path");
    let (service, state) =
        sftp_directory_fixture(SftpDirectoryFixtureMode::WaitForCancellation, path.as_str());
    let target = transient_target(RemoteProtocol::Sftp);
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let worker_path = path.clone();
    let worker = tokio::spawn(async move {
        connect_and_check_sftp(
            service.as_ref(),
            &target.profile,
            Some(&worker_path),
            false,
            &worker_cancellation,
            ProbeDeadlines::from_timeout(Duration::from_secs(3)),
        )
        .await
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        state.read_directory_started.notified(),
    )
    .await
    .expect("fixture reached READDIR");
    cancellation.cancel();

    let error = tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("cancelled SFTP probe finishes cleanup")
        .expect("probe worker joins")
        .expect_err("cancellation must not report directory success");
    assert_eq!(
        error.public_code(),
        kerminal_core::PublicErrorCode::Cancelled
    );
    assert_eq!(state.lease_close_count.load(Ordering::Acquire), 1);

    assert_eq!(state.read_directory_calls.load(Ordering::Acquire), 1);
    state.release_read_directory.notify_one();
    wait_for_sftp_fixture_channel_close(&state).await;
}

/// The bounded wait feature ensures that the SFTP peer handler is released when the session closes, preventing any leakage of channels due to a single assertion of the lease count.
///
/// @author kongweiguang
async fn wait_for_sftp_fixture_channel_close(state: &SftpDirectoryFixtureState) {
    tokio::time::timeout(Duration::from_secs(2), state.handler_dropped.notified())
        .await
        .expect("closing the SFTP session releases its server-side channel");
    assert_eq!(state.handler_drop_count.load(Ordering::Acquire), 1);
}

//! Optional real-world OpenSSH interoperability tests; all fixture paths must be created separately by the testing tasks.
//!
//! Before running the command, provide `KERM_ACCEPT_SSH_TARGET`, `KERM_ACCEPT_SSH_JUMP_ENDPOINTS`,
//! `KERM_ACCEPT_SSH_USERNAME`, `KERM_ACCEPT_SSH_PRIVATE_KEY_FILE`, and
//! `KERM_ACCEPT_SSH_KNOWN_HOSTS_FILE`. Then, run
//! `cargo test -p kerminal-session --test ssh_openssh_acceptance -- --ignored`. The results
//! will be saved to the separate temporary root directory.
//!
//! @author kongweiguang

mod support;

use std::{
    collections::BTreeMap, error::Error, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CommandEvent, ConnectionIntent, CredentialResolver, HostConnectionRepository,
        KnownHostsRepository, RemoteConnectionLease, RemoteConnectionService, ResolvedCredential,
        ShellScriptRequest, TerminalOpenRequest,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshotRequest, SessionService, SessionTransport,
        SessionTransportControl, UiSessionBinding, ZmodemDecision, ZmodemPhase,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshJumpHost, SshRoute,
    },
    identity::{HostId, PaneId, TabId},
    sessions::{SessionOwner, SessionTarget, SshSessionTarget, TerminalSize},
};
use kerminal_session::{
    connections::{
        KnownHostsStore, RusshRemoteConnectionDependencies, RusshRemoteConnectionService,
        SshSessionTransportFactory,
    },
    sessions::{SessionManager, SessionRuntimeConfig},
};
use kerminal_storage::storage::StorageCoordinator;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use support::ssh_harness::StaticHostRepository;

const KEY_REFERENCE: &str = "acceptance:openssh-client-key";
const KNOWN_HOSTS_FILE: &str = "known_hosts";

/// Save the loopback address and private temporary credentials provided during the testing process. Do not read any configuration settings related to the system’s SSH access.
struct OpenSshFixtureConfig {
    target: SocketAddr,
    jumps: Vec<SocketAddr>,
    username: String,
    private_key_file: PathBuf,
    known_hosts_file: PathBuf,
}

impl OpenSshFixtureConfig {
    /// Fixture information is loaded only from explicit environment variables. Error messages do not include the contents of keys or variable values.
    fn from_environment() -> Result<Self, Box<dyn Error>> {
        let target = std::env::var("KERM_ACCEPT_SSH_TARGET")?.parse()?;
        let jumps = std::env::var("KERM_ACCEPT_SSH_JUMP_ENDPOINTS")?
            .split(',')
            .map(|endpoint| endpoint.trim().parse::<SocketAddr>())
            .collect::<Result<Vec<_>, _>>()?;
        let username = std::env::var("KERM_ACCEPT_SSH_USERNAME")?;
        let private_key_file = required_path("KERM_ACCEPT_SSH_PRIVATE_KEY_FILE")?;
        let known_hosts_file = required_path("KERM_ACCEPT_SSH_KNOWN_HOSTS_FILE")?;
        if jumps.len() < 2 {
            return Err("the isolated SSH fixture must provide at least two jump endpoints".into());
        }
        if username.trim().is_empty() {
            return Err("the isolated SSH fixture username must not be empty".into());
        }
        Ok(Self {
            target,
            jumps,
            username,
            private_key_file,
            known_hosts_file,
        })
    }

    /// Convert the loopback socket address into a target address for the application layer. No SSH commands or paths need to be concatenated.
    fn endpoint(&self, address: SocketAddr) -> HostEndpoint {
        HostEndpoint {
            host: address.ip().to_string(),
            port: address.port(),
            username: self.username.clone(),
        }
    }
}

/// The path variable must be provided by the task fixture during the reading process. Ignoring this variable would result in errors.
fn required_path(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    std::env::var_os(name).map(PathBuf::from).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("required OpenSSH fixture variable {name} is missing"),
        )
        .into()
    })
}

/// The key’s compacted version is stored in the temporary credentials resolver, and it never ends up in the host configuration or user vaults.
struct FixtureKeyResolver {
    reference: CredentialRef,
    private_key: Zeroizing<Vec<u8>>,
}

#[async_trait]
impl CredentialResolver for FixtureKeyResolver {
    /// Only returns a private key copy for known test references, and refuses to parse when canceling.
    async fn resolve(
        &self,
        reference: &CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled(
                "OpenSSH acceptance credential lookup cancelled",
            ));
        }
        if reference != &self.reference {
            return Err(AppError::not_found(
                "OpenSSH acceptance credential is unavailable",
            ));
        }
        Ok(ResolvedCredential::PrivateKey(Zeroizing::new(
            self.private_key.to_vec(),
        )))
    }
}

/// Ensure that the connection is closed asynchronously even when the assertion fails, to avoid leaving any residual resources in the Russh backend.
struct LeaseGuard {
    lease: Option<RemoteConnectionLease>,
}

impl LeaseGuard {
    /// Take over the lease, so that the test exit path can explicitly use an absolute deadline for cleanup.
    fn new(lease: RemoteConnectionLease) -> Self {
        Self { lease: Some(lease) }
    }

    /// Access to the connection leases that are still under the control of the guard.
    fn lease(&self) -> &RemoteConnectionLease {
        self.lease.as_ref().expect("lease guard is active")
    }

    /// Use the expiration date specified by the caller for shutting down the sharing mechanism. In case of failure, the lease will be retained so that Drop can arrange for further cleanup efforts.
    async fn close(&mut self, deadline: Instant, reason: &str) -> AppResult<()> {
        if let Some(lease) = &self.lease {
            lease.close_until(deadline, reason).await?;
            self.lease = None;
        }
        Ok(())
    }
}

impl Drop for LeaseGuard {
    /// If the test fails during execution, a bounded cleanup will be performed. In normal cases, it is still necessary to explicitly wait for `close` to complete.
    fn drop(&mut self) {
        let Some(lease) = self.lease.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = lease
                    .close_until(
                        Instant::now() + Duration::from_secs(10),
                        "acceptance guard drop",
                    )
                    .await;
            });
        }
    }
}

/// Ensure that PTY transport also triggers channel close when an assertion fails, rather than relying on the field drop.
struct TransportGuard {
    transport: Option<SessionTransport>,
}

impl TransportGuard {
    /// Take over the owned transport returned by the provider.
    fn new(transport: SessionTransport) -> Self {
        Self {
            transport: Some(transport),
        }
    }

    /// Access the transport reader and lifecycle controller that are still in an active state.
    fn transport(&mut self) -> &mut SessionTransport {
        self.transport.as_mut().expect("transport guard is active")
    }

    /// During the sharing period, a PTY channel can be closed, but the right to retry in case of failure is retained.
    async fn close(&mut self, deadline: Instant) -> AppResult<()> {
        if let Some(transport) = &self.transport {
            transport.control.close_until(deadline).await?;
            self.transport = None;
        }
        Ok(())
    }
}

impl Drop for TransportGuard {
    /// When the acceptance assertion is returned in advance, it still wakes up the PTY reader and waits for the independent cleanup task to take care of the channel owner.
    fn drop(&mut self) {
        let Some(transport) = self.transport.take() else {
            return;
        };
        let control: Arc<dyn SessionTransportControl> = Arc::clone(&transport.control);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = control
                    .close_until(Instant::now() + Duration::from_secs(10))
                    .await;
            });
        }
    }
}

/// Configure the production SSH service by performing one or two clicks. The known_hosts file always points to a temporary storage location.
fn connection_service(
    fixture: &OpenSshFixtureConfig,
    jump_count: usize,
    credentials: Arc<dyn CredentialResolver>,
    known_hosts: Arc<dyn KnownHostsRepository>,
) -> (Arc<dyn RemoteConnectionService>, HostId) {
    let reference = CredentialRef::new(KEY_REFERENCE).expect("static fixture ref is valid");
    let authentication = SshAuthentication::PrivateKey {
        path: None,
        secret: Some(reference),
        passphrase: None,
    };
    let jump_hosts = fixture
        .jumps
        .iter()
        .take(jump_count)
        .copied()
        .map(|address| SshJumpHost {
            endpoint: fixture.endpoint(address),
            authentication: authentication.clone(),
        })
        .collect();
    let profile = HostConnectionProfile {
        host_id: HostId::new(),
        protocol: RemoteProtocol::Ssh,
        endpoint: fixture.endpoint(fixture.target),
        authentication: Some(authentication),
        rdp_password: None,
        route: SshRoute {
            proxy: None,
            jump_hosts,
        },
        shell_dialect: RemoteShellDialect::Unknown,
        connect_timeout_ms: 20_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    };
    let host_id = profile.host_id.clone();
    let hosts: Arc<dyn HostConnectionRepository> = Arc::new(StaticHostRepository::new(profile));
    let service: Arc<dyn RemoteConnectionService> = Arc::new(RusshRemoteConnectionService::new(
        RusshRemoteConnectionDependencies {
            hosts,
            credentials,
            known_hosts,
        },
    ));
    (service, host_id)
}

/// Read the original stdout/stderr from the SSH exec process. Ensure that the server actually sends the exit status before closing the channel.
async fn collect_script(
    lease: &RemoteConnectionLease,
    script: &str,
) -> Result<(Vec<u8>, Vec<u8>, Option<u32>), Box<dyn Error>> {
    let mut stream = lease
        .exec_shell(
            ShellScriptRequest {
                script: script.to_owned(),
                environment: BTreeMap::new(),
            },
            CancellationToken::new(),
        )
        .await?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = None;
    let read_result = async {
        while let Some(event) = stream.next_event().await? {
            match event {
                CommandEvent::Stdout(bytes) => stdout.extend_from_slice(&bytes),
                CommandEvent::Stderr(bytes) => stderr.extend_from_slice(&bytes),
                CommandEvent::Exited { code, signal } => {
                    exit_code = code;
                    if signal.is_some() {
                        return Err(AppError::infrastructure(
                            "OpenSSH acceptance command exited by signal",
                        ));
                    }
                    break;
                }
            }
        }
        Ok::<(), AppError>(())
    }
    .await;
    let close_result = stream.close().await;
    read_result?;
    close_result?;
    Ok((stdout, stderr, exit_code))
}

/// Read a finite marker in the PTY stream to ensure that the output of another session with the same lease is not interrupted after it has been closed.
async fn read_until_marker(
    transport: &mut SessionTransport,
    marker: &[u8],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut output = Vec::new();
    let read_result = tokio::time::timeout(Duration::from_secs(10), async {
        let mut chunk = [0_u8; 2048];
        while !output.windows(marker.len()).any(|window| window == marker) {
            let count = transport.reader.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            output.extend_from_slice(&chunk[..count]);
        }
        Ok::<(), std::io::Error>(())
    })
    .await?;
    read_result?;
    Ok(output)
}

/// Establish real OpenSSH single-hop and double-hop SSH links, and verify the explicit cleanup after execution,PTY isolation, and cancellation.
#[tokio::test]
#[ignore = "requires the task-private OpenSSH fixture; see this file's environment contract"]
async fn openssh_routes_exec_pty_isolation_and_cancellation() -> Result<(), Box<dyn Error>> {
    let fixture = OpenSshFixtureConfig::from_environment()?;
    let key_bytes = Zeroizing::new(std::fs::read(&fixture.private_key_file)?);
    if key_bytes.is_empty() {
        return Err("the isolated SSH fixture private key is empty".into());
    }
    let credentials: Arc<dyn CredentialResolver> = Arc::new(FixtureKeyResolver {
        reference: CredentialRef::new(KEY_REFERENCE).expect("static fixture ref is valid"),
        private_key: key_bytes,
    });

    let known_hosts_root = tempfile::tempdir()?;
    std::fs::copy(
        &fixture.known_hosts_file,
        known_hosts_root.path().join(KNOWN_HOSTS_FILE),
    )?;
    let known_hosts: Arc<dyn KnownHostsRepository> = Arc::new(KnownHostsStore::new(
        StorageCoordinator::new(known_hosts_root.path()),
        false,
    ));

    for jump_count in [1, 2] {
        let (service, host_id) = connection_service(
            &fixture,
            jump_count,
            Arc::clone(&credentials),
            Arc::clone(&known_hosts),
        );
        let lease = service
            .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
            .await?;
        let mut lease = LeaseGuard::new(lease);
        let (stdout, stderr, exit_code) = collect_script(
            lease.lease(),
            "printf 'KERM_OPENSSH_STDOUT'; printf 'KERM_OPENSSH_STDERR' >&2; exit 23",
        )
        .await?;
        lease
            .close(
                Instant::now() + Duration::from_secs(20),
                "OpenSSH route exec acceptance complete",
            )
            .await
            .map_err(|error| {
                std::io::Error::other(format!(
                    "OpenSSH route {jump_count} exec lease close failed: {error:?}"
                ))
            })?;
        assert!(
            stdout
                .windows(b"KERM_OPENSSH_STDOUT".len())
                .any(|window| { window == b"KERM_OPENSSH_STDOUT" })
        );
        assert!(
            stderr
                .windows(b"KERM_OPENSSH_STDERR".len())
                .any(|window| { window == b"KERM_OPENSSH_STDERR" })
        );
        assert_eq!(exit_code, Some(23));
    }

    let (service, host_id) = connection_service(
        &fixture,
        2,
        Arc::clone(&credentials),
        Arc::clone(&known_hosts),
    );
    let lease = service
        .connect(
            host_id,
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await?;
    let mut lease = LeaseGuard::new(lease);
    let terminal_size = TerminalSize::new(80, 24, 0, 0).expect("valid terminal size");
    let terminal_a = lease
        .lease()
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: terminal_size,
                environment: BTreeMap::new(),
                command: Some("sleep 30".to_owned()),
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await?;
    let mut terminal_a = TransportGuard::new(terminal_a);
    let terminal_b = lease
        .lease()
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: terminal_size,
                environment: BTreeMap::new(),
                command: Some(
                    "printf 'KERM_PTY_B_START'; sleep 1; printf 'KERM_PTY_B_ALIVE'".to_owned(),
                ),
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await?;
    let mut terminal_b = TransportGuard::new(terminal_b);
    terminal_a
        .close(Instant::now() + Duration::from_secs(10))
        .await?;
    let terminal_output = read_until_marker(terminal_b.transport(), b"KERM_PTY_B_ALIVE").await?;
    assert!(
        terminal_output
            .windows(b"KERM_PTY_B_ALIVE".len())
            .any(|window| window == b"KERM_PTY_B_ALIVE")
    );
    terminal_b
        .close(Instant::now() + Duration::from_secs(10))
        .await?;

    let cancellation = CancellationToken::new();
    let mut command = lease
        .lease()
        .exec_shell(
            ShellScriptRequest {
                script: "sleep 30".to_owned(),
                environment: BTreeMap::new(),
            },
            cancellation.clone(),
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    cancellation.cancel();
    let event_result = tokio::time::timeout(Duration::from_secs(10), command.next_event()).await;
    let command_close = command.close().await;
    let lease_close = lease
        .close(
            Instant::now() + Duration::from_secs(20),
            "OpenSSH cancellation acceptance complete",
        )
        .await
        .map_err(|error| {
            std::io::Error::other(format!(
                "OpenSSH cancellation lease close failed: {error:?}"
            ))
        });
    assert!(
        event_result.is_ok(),
        "cancelled command reader must unblock"
    );
    command_close?;
    lease_close?;
    Ok(())
}

/// After confirming the restart and reconstruction when the foreground process occupies PTY, proceed with inputting the necessary commands. You can use KERMINAL_TEST_RZ_PATH to specify the remote rz endpoint.
///
/// @author kongweiguang
#[tokio::test]
#[ignore = "requires a task-private direct OpenSSH fixture"]
async fn openssh_active_pty_close_and_lease_retire() -> Result<(), Box<dyn Error>> {
    let fixture = OpenSshFixtureConfig {
        target: std::env::var("KERM_ACCEPT_SSH_TARGET")?.parse()?,
        jumps: Vec::new(),
        username: std::env::var("KERM_ACCEPT_SSH_USERNAME")?,
        private_key_file: required_path("KERM_ACCEPT_SSH_PRIVATE_KEY_FILE")?,
        known_hosts_file: required_path("KERM_ACCEPT_SSH_KNOWN_HOSTS_FILE")?,
    };
    let credentials: Arc<dyn CredentialResolver> = Arc::new(FixtureKeyResolver {
        reference: CredentialRef::new(KEY_REFERENCE)?,
        private_key: Zeroizing::new(std::fs::read(&fixture.private_key_file)?),
    });
    let root = tempfile::tempdir()?;
    std::fs::copy(
        &fixture.known_hosts_file,
        root.path().join(KNOWN_HOSTS_FILE),
    )?;
    let known_hosts: Arc<dyn KnownHostsRepository> = Arc::new(KnownHostsStore::new(
        StorageCoordinator::new(root.path()),
        false,
    ));
    let (service, host_id) = connection_service(&fixture, 0, credentials, known_hosts);
    let lease = service
        .connect(
            host_id.clone(),
            ConnectionIntent::Terminal,
            CancellationToken::new(),
        )
        .await?;
    let mut transport = lease
        .open_terminal(
            TerminalOpenRequest {
                term: "xterm-256color".to_owned(),
                size: TerminalSize::default(),
                environment: BTreeMap::new(),
                command: Some("yes KERMINAL_BACKPRESSURE".to_owned()),
                program: None,
                args: Vec::new(),
                working_directory: None,
            },
            CancellationToken::new(),
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    transport.writer.shutdown().await?;
    let first_close = transport
        .control
        .close_until(Instant::now() + Duration::from_millis(100))
        .await;
    assert!(
        matches!(
            first_close,
            Err(AppError::Timeout {
                operation: "SSH PTY reader shutdown"
            })
        ),
        "expected reader backpressure timeout: {first_close:?}"
    );
    let mut reader = transport.reader;
    let drain =
        tokio::spawn(async move { tokio::io::copy(&mut reader, &mut tokio::io::sink()).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    transport
        .control
        .close_until(deadline)
        .await
        .map_err(|error| format!("channel close: {error:?}"))?;
    transport
        .control
        .wait_exit()
        .await
        .map_err(|error| format!("wait exit: {error:?}"))?;
    drain.await??;
    lease
        .close_until(deadline, "acceptance")
        .await
        .map_err(|error| format!("lease close: {error:?}"))?;
    let manager = SessionManager::new(
        Arc::new(SshSessionTransportFactory::new(service)),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    );
    let owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };
    let info = manager
        .create(CreateSessionRequest {
            target: SessionTarget::Ssh(SshSessionTarget {
                host_id,
                working_directory: None,
                command: None,
            }),
            owner: owner.clone(),
            size: TerminalSize::default(),
            initial_palette: None,
        })
        .await?;
    let context = manager
        .terminal_command_context(info.session_id.clone())
        .await?;
    let binding = UiSessionBinding {
        session_id: info.session_id.clone(),
        owner,
        session_generation: context.session_generation,
    };
    let rz = std::env::var("KERMINAL_TEST_RZ_PATH").unwrap_or_else(|_| "rz".to_owned());
    if !rz
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-' | b'.'))
    {
        return Err("invalid test rz executable path".into());
    }
    manager
        .write(
            info.session_id.clone(),
            format!("{rz} -b; sleep 30\n").into_bytes(),
        )
        .await?;
    let start = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(status) = manager.zmodem_status(binding.clone()).await?
                && status.phase == ZmodemPhase::WaitingForSelection
            {
                break Ok::<_, AppError>(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    manager
        .respond_zmodem(binding.clone(), start.id, ZmodemDecision::Cancel)
        .await?;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = manager.zmodem_status(binding.clone()).await?
                && status.phase == ZmodemPhase::NeedsReconnect
            {
                break Ok::<_, AppError>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    manager
        .restart_cancellable(info.session_id.clone(), CancellationToken::new())
        .await
        .map_err(|error| match error {
            AppError::Timeout { operation } => format!("manager reconnect timeout: {operation}"),
            AppError::TimeoutDetail { operation } => {
                format!("manager reconnect timeout detail: {operation}")
            }
            AppError::DiagnosticSource { source, .. } => match source.downcast_ref::<AppError>() {
                Some(AppError::Timeout { operation }) => {
                    format!("manager reconnect secondary timeout: {operation}")
                }
                Some(AppError::TimeoutDetail { operation }) => {
                    format!("manager reconnect secondary timeout detail: {operation}")
                }
                _ => format!("manager reconnect source: {source}"),
            },
            other => format!("manager reconnect: {other:?}"),
        })?;
    manager
        .write(
            info.session_id.clone(),
            b"printf 'RECON%s\\n' NECTED_OK\n".to_vec(),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = manager
                .plaintext_snapshot(info.session_id.clone(), PlainTextSnapshotRequest::default())
                .await?;
            if snapshot.text.contains("RECONNECTED_OK") {
                break Ok::<_, AppError>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    manager.close(info.session_id).await?;
    Ok(())
}

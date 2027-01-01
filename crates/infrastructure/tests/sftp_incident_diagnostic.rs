//! Backend accident diagnosis interface: Reuses GPUI to save host information, vault data, and real SSH adapter settings. Does not require the launch of any desktop or MCP components.
//!
//! Required fields: KERMINAL_INCIDENT_CONFIG_ROOT, KERMINAL_INCIDENT_HOST_ID,
//! KERMINAL_INCIDENT_COMMAND. The configuration root must be a prepared isolated copy; the commands
//! used for execution must be explicitly provided by the caller. Please also specify
//! KERMINAL_INCIDENT_UPLOAD_SOURCE, and set
//! KERMINAL_INCIDENT_UPLOAD_REMOTE_DIRECTORY=/tmp/kerminal-incident-<unique_task_suffix> as
//! required. The optional KERMINAL_INCIDENT_PAUSE_AFTER_BYTES parameter allows for pausing and
//! resuming operations at specified byte intervals, twice in total. For directory-related
//! operations, you can use the saved_host_directory Upload Probe; the isolated source directory
//! will be automatically generated. The remote directory should follow the same rules. The
//! KERMINAL_INCIDENT_DIRECTORY_TIMEOUT_SECONDS parameter determines the upload duration (default:
//! 900 seconds, maximum: 3600 seconds). You can also set
//! KERMINAL_INCIDENT_PROXY_URL=socks5h://127.0.0.1:49371, which only applies to the proxy server
//! stored in memory. Finally, the KERMINAL_INCIDENT_TIMEOUT_SECONDS parameter sets the output size
//! limit, with a maximum of 4 MiB.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CommandEvent, ConnectionIntent, HostConnectionRepository, RemoteConnectionLease,
        RemoteConnectionService, ShellScriptRequest, management::HostManagementService,
    },
    files::FileService,
    preferences::SettingsRepository,
    transfers::{SftpTransferPolicyStore, TransferQueueOptions, TransferService},
};
use kerminal_domain::{
    connections::{HostConnectionProfile, HostEndpoint, ProxyProfile, ProxyProtocol},
    files::{
        ConflictPolicy, FileEndpoint, FileEntryKind, TransferKind, TransferRequest, TransferStatus,
    },
    identity::HostId,
};
use kerminal_infrastructure::{
    configuration::ConfigurationStore,
    connections::{
        KnownHostsStore, RusshRemoteConnectionDependencies, RusshRemoteConnectionService,
        management::HostConfigurationRepository,
    },
    files::{
        JsonFileBookmarkRepository, JsonTransferRecoveryRepository, LocalFileProvider,
        SftpFileProvider, SftpTransferBackend,
    },
    vault::VaultStore,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

struct IncidentHostRepository {
    profile: HostConnectionProfile,
    loads: Arc<AtomicUsize>,
}

#[async_trait]
impl HostConnectionRepository for IncidentHostRepository {
    /// The single-target snapshot only covers the proxy, while retaining the host's endpoint,
    /// authentication, and jump server settings. Guessing other targets is prohibited. Each load
    /// corresponds to a new connection attempt for this harness, and the count should not be
    /// interpreted as the number of successful authentications.
    ///
    /// @author kongweiguang
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        if host_id != &self.profile.host_id {
            return Err(AppError::not_found("事故诊断没有该主机快照"));
        }
        let count = self.loads.fetch_add(1, Ordering::AcqRel) + 1;
        eprintln!("[incident] event=ssh-host-load fresh_connect_attempts={count}");
        Ok(self.profile.clone())
    }
}

/// Only the publicly accessible and secure fields are retained, to prevent the test framework from capturing information related to the `anyhow` source chain or internal state of the system.
///
/// @author kongweiguang
fn safe_error(error: AppError) -> anyhow::Error {
    anyhow!(
        "{}: {}",
        error.public_code().as_str(),
        error.public_message()
    )
}

/// The isolated root must exist in advance, and must not be located within any real Kerminal data
/// roots belonging to the current user. The one-time private key path fixture does not utilize a
/// vault; real credential references are still strictly read by VaultStore according to its own
/// format.
///
/// @author kongweiguang
fn isolated_root() -> Result<PathBuf> {
    let supplied = PathBuf::from(
        std::env::var_os("KERMINAL_INCIDENT_CONFIG_ROOT")
            .context("missing KERMINAL_INCIDENT_CONFIG_ROOT")?,
    );
    if !supplied.is_absolute() {
        bail!("incident config root must be absolute");
    }
    let root = supplied
        .canonicalize()
        .context("incident config root must exist")?;
    if !root.is_dir() {
        bail!("incident config root must be a directory");
    }
    let user_directory = dirs::home_dir().context("cannot locate user directory")?;
    for name in [".kerminal", ".kerminal-gpui"] {
        if let Ok(real_root) = user_directory.join(name).canonicalize()
            && (root.starts_with(&real_root) || real_root.starts_with(&root))
        {
            bail!("incident config root must be isolated from live Kerminal data");
        }
    }
    if !root.join("known_hosts").is_file() {
        bail!("isolated config is missing known_hosts");
    }
    Ok(root)
}

/// Only unauthenticated loopback SOCKS5 addresses are accepted. The target domain name is transmitted via the SOCKS protocol, and SOCKS5h semantics are supported.
///
/// @author kongweiguang
fn proxy_override() -> Result<Option<ProxyProfile>> {
    let Ok(value) = std::env::var("KERMINAL_INCIDENT_PROXY_URL") else {
        return Ok(None);
    };
    let address = value
        .strip_prefix("socks5h://")
        .or_else(|| value.strip_prefix("socks5://"))
        .context("incident proxy must use socks5h:// or socks5://")?;
    let address: SocketAddr = address
        .parse()
        .context("incident proxy must be an IP:port")?;
    if !address.ip().is_loopback() || address.port() == 0 {
        bail!("incident proxy must be a loopback listener with a nonzero port");
    }
    Ok(Some(ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: address.ip().to_string(),
            port: address.port(),
            username: String::new(),
        },
        password: None,
    }))
}

/// The number of readers is limited by a total quota and time limit. Commands, host configurations, or credentials are not displayed. If there is a failure, the channel will still be explicitly closed.
///
/// @author kongweiguang
async fn run_command(
    lease: &RemoteConnectionLease,
    command: String,
    cancellation: &CancellationToken,
    operation_timeout: Duration,
) -> Result<()> {
    let mut stream = timeout(
        operation_timeout,
        lease.exec_shell(
            ShellScriptRequest {
                script: command,
                environment: BTreeMap::new(),
            },
            cancellation.clone(),
        ),
    )
    .await
    .context("incident exec open timed out")?
    .map_err(safe_error)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let read = timeout(operation_timeout, async {
        while let Some(event) = stream.next_event().await.map_err(safe_error)? {
            match event {
                CommandEvent::Stdout(bytes) => {
                    if stdout.len() + stderr.len() + bytes.len() > OUTPUT_LIMIT {
                        bail!("incident output exceeded 4 MiB");
                    }
                    stdout.extend(bytes);
                }
                CommandEvent::Stderr(bytes) => {
                    if stdout.len() + stderr.len() + bytes.len() > OUTPUT_LIMIT {
                        bail!("incident output exceeded 4 MiB");
                    }
                    stderr.extend(bytes);
                }
                CommandEvent::Exited { code, signal } => {
                    eprintln!(
                        "[incident] event=exit code={code:?} signalled={}",
                        signal.is_some()
                    );
                    if signal.is_some() || code != Some(0) {
                        bail!("incident command did not exit successfully");
                    }
                    return Ok(());
                }
            }
        }
        bail!("incident exec ended without an exit-status");
    })
    .await
    .context("incident exec read timed out")
    .and_then(|result| result);
    if read.is_err() {
        cancellation.cancel();
    }
    let close = stream
        .close_until(Instant::now() + Duration::from_secs(10))
        .await;
    println!(
        "[incident] stdout-begin\n{}\n[incident] stdout-end",
        String::from_utf8_lossy(&stdout)
    );
    eprintln!(
        "[incident] stderr-begin\n{}\n[incident] stderr-end",
        String::from_utf8_lossy(&stderr)
    );
    if let Err(error) = close {
        eprintln!(
            "[incident] event=channel-close-failed code={}",
            error.public_code().as_str()
        );
        read?;
        return Err(safe_error(error));
    }
    read
}

/// Only those explicitly ignored calls will be connected to the network; configuration
/// initialization, vault parsing, and known_hosts are all bound to isolated copies. Operations,
/// leases, and services are managed in a layered manner. If an operation fails, the connections
/// that have not been reclaimed will not be reported as successful.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an explicit isolated GPUI config copy, host ID and read-only incident command"]
async fn saved_host_read_only_exec() -> Result<()> {
    let root = isolated_root()?;
    let host_text =
        std::env::var("KERMINAL_INCIDENT_HOST_ID").context("missing incident host ID")?;
    let host_id = HostId::parse(&host_text).map_err(|_| anyhow!("invalid incident host ID"))?;
    let command = std::env::var("KERMINAL_INCIDENT_COMMAND").context("missing incident command")?;
    if command.trim().is_empty() || command.len() > 64 * 1024 {
        bail!("incident command must contain 1..65536 bytes");
    }
    let seconds = std::env::var("KERMINAL_INCIDENT_TIMEOUT_SECONDS")
        .map(|value| value.parse::<u64>())
        .unwrap_or(Ok(60))
        .context("invalid incident timeout")?;
    if !(1..=300).contains(&seconds) {
        bail!("incident timeout must be within 1..300 seconds");
    }
    let operation_timeout = Duration::from_secs(seconds);
    let configuration = ConfigurationStore::initialize(&root)
        .map_err(|_| anyhow!("isolated configuration initialization failed"))?;
    let storage = configuration.storage_coordinator();
    let saved_hosts = HostConfigurationRepository::new(configuration);
    let mut profile = saved_hosts.load(&host_id).await.map_err(safe_error)?;
    let proxy = proxy_override()?;
    let overridden = proxy.is_some();
    if let Some(proxy) = proxy {
        profile.route.proxy = Some(proxy);
    }
    let connections = Arc::new(RusshRemoteConnectionService::new(
        RusshRemoteConnectionDependencies {
            hosts: Arc::new(IncidentHostRepository {
                profile,
                loads: Arc::new(AtomicUsize::new(0)),
            }),
            credentials: Arc::new(VaultStore::open(storage.clone())),
            known_hosts: Arc::new(KnownHostsStore::new(storage, false)),
        },
    ));
    let cancellation = CancellationToken::new();
    eprintln!("[incident] event=connect-start proxy_override={overridden}");
    let connected = timeout(
        operation_timeout,
        connections.connect(host_id, ConnectionIntent::Exec, cancellation.clone()),
    )
    .await
    .context("incident SSH connect timed out")
    .and_then(|result| result.map_err(safe_error));
    let result = match connected {
        Ok(lease) => {
            eprintln!("[incident] event=connected");
            let command_result =
                run_command(&lease, command, &cancellation, operation_timeout).await;
            cancellation.cancel();
            let close = lease
                .close_until(
                    Instant::now() + Duration::from_secs(10),
                    "incident finished",
                )
                .await;
            if let Err(error) = close {
                eprintln!(
                    "[incident] event=lease-close-failed code={}",
                    error.public_code().as_str()
                );
                command_result.and(Err(safe_error(error)))
            } else {
                command_result
            }
        }
        Err(error) => Err(error),
    };
    cancellation.cancel();
    let shutdown = connections
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await;
    if let Err(error) = shutdown {
        eprintln!(
            "[incident] event=service-close-failed code={}",
            error.public_code().as_str()
        );
        return result.and(Err(safe_error(error)));
    }
    result
}

struct UploadEvidence {
    file: Mutex<std::fs::File>,
}

impl UploadEvidence {
    /// Evidence is immediately added at each stage. Even after test failures or cleanup failures, the data can still be read-back. Authentication references or host documents are not recorded.
    ///
    /// @author kongweiguang
    fn record(&self, mut event: Value) -> Result<()> {
        event["unix_ms"] = json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis());
        let line = serde_json::to_string(&event)?;
        let mut file = self
            .file
            .lock()
            .map_err(|_| anyhow!("incident evidence lock poisoned"))?;
        writeln!(file, "{line}")?;
        file.flush()?;
        eprintln!("[incident-upload] {line}");
        Ok(())
    }
}

/// A single-file probe only reads the explicitly specified regular files, avoiding the mistake of treating directories as additional samples.
///
/// @author kongweiguang
fn upload_inputs() -> Result<(PathBuf, String)> {
    let source = PathBuf::from(
        std::env::var_os("KERMINAL_INCIDENT_UPLOAD_SOURCE")
            .context("missing KERMINAL_INCIDENT_UPLOAD_SOURCE")?,
    );
    if !source.is_absolute() {
        bail!("incident upload source must be absolute");
    }
    let source = source
        .canonicalize()
        .context("incident upload source must exist")?;
    if !source.is_file() {
        bail!("incident upload source must be a regular file");
    }
    Ok((source, upload_remote_directory()?))
}

/// Only accepts a single private directory located in /tmp, which can be safely reused by both types of probes for executing shell commands.
///
/// @author kongweiguang
fn upload_remote_directory() -> Result<String> {
    let directory = std::env::var("KERMINAL_INCIDENT_UPLOAD_REMOTE_DIRECTORY")
        .context("missing KERMINAL_INCIDENT_UPLOAD_REMOTE_DIRECTORY")?;
    let suffix = directory
        .strip_prefix("/tmp/kerminal-incident-")
        .context("incident upload directory must start with /tmp/kerminal-incident-")?;
    if suffix.is_empty()
        || suffix.len() > 100
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        bail!("incident upload directory must be one private /tmp component");
    }
    Ok(directory)
}

/// Read the source summary independently as a basis for end-to-end verification. The source file remains unchanged, and the local hash values are not used to determine the upload progress.
///
/// @author kongweiguang
async fn source_digest(source: &std::path::Path) -> Result<(u64, String)> {
    let mut file = tokio::fs::File::open(source).await?;
    let mut hasher = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        bytes += read as u64;
    }
    Ok((
        bytes,
        kerminal_infrastructure::encode_lower_hex(&hasher.finalize()),
    ))
}

/// Small control commands have a short retention period, to avoid being affected by directory verification budgets in case of heartbeat notifications or single-file probes.
///
/// @author kongweiguang
async fn capture_upload_command(lease: &RemoteConnectionLease, script: String) -> Result<Vec<u8>> {
    capture_upload_command_with_timeout(lease, script, Duration::from_secs(12)).await
}

/// In the original lease agreement, a channel is opened, and the caller specifies a timeout period for waiting for the actual exit status and a signal indicating that the connection should be closed.
///
/// @author kongweiguang
async fn capture_upload_command_with_timeout(
    lease: &RemoteConnectionLease,
    script: String,
    read_timeout: Duration,
) -> Result<Vec<u8>> {
    let cancellation = CancellationToken::new();
    let opened = timeout(
        Duration::from_secs(8),
        lease.exec_shell(
            ShellScriptRequest {
                script,
                environment: BTreeMap::new(),
            },
            cancellation.clone(),
        ),
    )
    .await;
    let mut stream = match opened {
        Ok(result) => result.map_err(safe_error)?,
        Err(_) => {
            cancellation.cancel();
            bail!("upload probe exec open timed out");
        }
    };
    let mut output = Vec::new();
    let read = timeout(read_timeout, async {
        while let Some(event) = stream.next_event().await.map_err(safe_error)? {
            match event {
                CommandEvent::Stdout(bytes) => {
                    if output.len() + bytes.len() > 64 * 1024 {
                        bail!("upload probe output too large");
                    }
                    output.extend(bytes);
                }
                CommandEvent::Stderr(bytes) => {
                    if bytes.len() > 64 * 1024 {
                        bail!("upload probe stderr too large");
                    }
                }
                CommandEvent::Exited {
                    code: Some(0),
                    signal: None,
                } => return Ok(()),
                CommandEvent::Exited { code, signal } => bail!(
                    "upload probe command failed: exit={code:?}, signalled={}",
                    signal.is_some()
                ),
            }
        }
        bail!("upload probe command had no exit-status");
    })
    .await
    .context("upload probe exec read timed out")
    .and_then(|result| result);
    if read.is_err() {
        cancellation.cancel();
    }
    let close = stream
        .close_until(Instant::now() + Duration::from_secs(5))
        .await;
    if let Err(error) = close {
        eprintln!(
            "[incident-upload] event=exec-close-failed code={}",
            error.public_code().as_str()
        );
        read?;
        return Err(safe_error(error));
    }
    read?;
    Ok(output)
}

/// The heartbeat mechanism uses the exec channel provided by the independent lease. It sends acknowledgments every two seconds, without requiring repeated SSH login attempts to generate load.
///
/// @author kongweiguang
async fn upload_heartbeat(
    lease: RemoteConnectionLease,
    stop: CancellationToken,
    evidence: Arc<UploadEvidence>,
    loads: Arc<AtomicUsize>,
) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
        let started = Instant::now();
        let result =
            capture_upload_command(&lease, "printf 'kerminal-incident-heartbeat\\n'".to_owned())
                .await;
        let okay = result
            .as_ref()
            .is_ok_and(|bytes| bytes == b"kerminal-incident-heartbeat\n");
        evidence.record(json!({"event":"heartbeat", "ok":okay,
            "elapsed_ms":started.elapsed().as_millis(), "fresh_connect_attempts":loads.load(Ordering::Acquire)}))?;
        result?;
        if !okay {
            bail!("upload heartbeat response mismatch");
        }
    }
}

/// The exact payload will only be deleted if the directory was created by the caller, and the
/// random owner still matches the original value. Other items remaining after deletion will be
/// rejected by the rmdir command. If the marker is not successfully written, only empty directories
/// will be attempted to be deleted. No recursive cleanup or deletion of files belonging to unknown
/// categories or engines will occur.
///
/// @author kongweiguang
async fn cleanup_upload_directory(
    lease: &RemoteConnectionLease,
    directory: &str,
    owner: &str,
) -> Result<()> {
    capture_upload_command(lease, format!(
        "test ! -L '{directory}' && test -d '{directory}' || exit 71; \
         if test -f '{directory}/.incident-owner' && test ! -L '{directory}/.incident-owner' \
         && test \"$(cat '{directory}/.incident-owner')\" = '{owner}'; then \
         rm -f -- '{directory}/payload.bin' && rm -- '{directory}/.incident-owner' || exit 72; \
         elif test -e '{directory}/.incident-owner' || test -L '{directory}/.incident-owner'; then exit 73; fi; \
         rmdir -- '{directory}'"
    )).await?;
    Ok(())
}

/// The explicit upload only creates a new private directory /tmp; the real queue and file service
/// share GPUI settings, vaults, and SSH adapters. If the total transfer period of 120 seconds is
/// exceeded, the upload will be canceled and the process will be resumed. If the cleanup fails, the
/// local JSONL files will be retained, and the facts as well as the remote owner will be provided
/// for verification. After the upload, the data is downloaded back to the root of this isolation
/// process. Both directions allow optional two pauses for verification before resuming, along with
/// information about the time taken for the first new write operation.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated GPUI config plus explicit source and new private /tmp upload directory"]
async fn saved_host_upload_probe() -> Result<()> {
    let root = isolated_root()?;
    let (source, directory) = upload_inputs()?;
    let pause_interval = std::env::var("KERMINAL_INCIDENT_PAUSE_AFTER_BYTES")
        .ok()
        .map(|value| value.parse::<u64>().context("invalid pause byte interval"))
        .transpose()?;
    if pause_interval == Some(0) {
        bail!("pause byte interval must be positive");
    }
    let host_text =
        std::env::var("KERMINAL_INCIDENT_HOST_ID").context("missing incident host ID")?;
    let host_id = HostId::parse(&host_text).map_err(|_| anyhow!("invalid incident host ID"))?;
    let owner = uuid::Uuid::new_v4().simple().to_string();
    let evidence_path = root.join(format!("incident-upload-{owner}.jsonl"));
    let evidence = Arc::new(UploadEvidence {
        file: Mutex::new(
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&evidence_path)?,
        ),
    });
    eprintln!("[incident-upload] evidence={}", evidence_path.display());
    let (expected_size, expected_sha256) = source_digest(&source).await?;
    evidence.record(
        json!({"event":"source-hashed", "bytes":expected_size, "sha256":expected_sha256,
        "remote_directory":directory, "owner":owner}),
    )?;
    let configuration = ConfigurationStore::initialize(&root)
        .map_err(|_| anyhow!("isolated configuration initialization failed"))?;
    let policy = configuration
        .load_settings()
        .await
        .map_err(safe_error)?
        .settings
        .sftp;
    let storage = configuration.storage_coordinator();
    let saved_hosts = Arc::new(HostConfigurationRepository::new(configuration));
    let mut profile = saved_hosts.load(&host_id).await.map_err(safe_error)?;
    if let Some(proxy) = proxy_override()? {
        profile.route.proxy = Some(proxy);
    }
    let loads = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(RusshRemoteConnectionService::new(
        RusshRemoteConnectionDependencies {
            hosts: Arc::new(IncidentHostRepository {
                profile,
                loads: loads.clone(),
            }),
            credentials: Arc::new(VaultStore::open(storage.clone())),
            known_hosts: Arc::new(KnownHostsStore::new(storage.clone(), false)),
        },
    ));
    let remote: Arc<dyn RemoteConnectionService> = connections.clone();
    let files = FileService::new(
        vec![
            Arc::new(LocalFileProvider),
            Arc::new(SftpFileProvider::new(remote.clone())),
        ],
        Arc::new(JsonFileBookmarkRepository::new(root.clone())),
    )
    .map_err(safe_error)?;
    let transfers = TransferService::new_with_recovery_repository(
        vec![Arc::new(SftpTransferBackend::new(remote))],
        tokio::runtime::Handle::current(),
        TransferQueueOptions::default(),
        SftpTransferPolicyStore::new(policy).map_err(safe_error)?,
        Arc::new(JsonTransferRecoveryRepository::with_storage_coordinator(
            storage,
        )),
        Some(Arc::new(HostManagementService::new(saved_hosts))),
    )
    .map_err(safe_error)?;
    let directory_endpoint = FileEndpoint::remote(host_id.clone(), &directory)
        .map_err(|_| anyhow!("invalid incident remote directory"))?;
    let destination = FileEndpoint::remote(host_id.clone(), &format!("{directory}/payload.bin"))
        .map_err(|_| anyhow!("invalid incident remote payload"))?;
    let connection_cancel = CancellationToken::new();
    let mut created_directory = false;
    let mut lease: Option<RemoteConnectionLease> = None;
    let mut transfer_id = None;
    let stop_heartbeat = CancellationToken::new();
    let mut heartbeat = None;
    let exercise = async {
        let opened = timeout(Duration::from_secs(20), connections.connect(host_id,
            ConnectionIntent::Exec, connection_cancel.clone())).await
            .context("upload probe SSH connect timed out")?.map_err(safe_error)?;
        lease = Some(opened);
        let probe_lease = lease.as_ref().context("upload probe lease missing")?;
        // The create_directory function is used for creating a new single-level directory. Existing directories cannot be merged with the newly created one. If the creation fails, the function does not grant any permission to delete the newly created directory.
        let creation_cancel = CancellationToken::new();
        let created = timeout(Duration::from_secs(20), files.create_directory(
            creation_cancel.clone(), directory_endpoint.clone())).await;
        if created.is_err() { creation_cancel.cancel(); }
        created.context("incident directory creation timed out")?.map_err(safe_error)?;
        created_directory = true;
        capture_upload_command(probe_lease, format!(
            "umask 077; (set -C; printf '%s' '{owner}' > '{directory}/.incident-owner')"
        )).await?;
        evidence.record(json!({"event":"directory-owned", "fresh_connect_attempts":loads.load(Ordering::Acquire)}))?;
        heartbeat = Some(tokio::spawn(upload_heartbeat(probe_lease.clone(), stop_heartbeat.clone(),
            evidence.clone(), loads.clone())));
        let downloaded = root.join(format!("incident-download-{owner}.bin"));
        for (direction, request) in [
            ("upload", TransferRequest { source: FileEndpoint::Local { path: source.clone() },
                destination: destination.clone(), kind: TransferKind::File,
                conflict_policy: ConflictPolicy::Rename, idle_timeout_seconds: Some(120) }),
            ("download", TransferRequest { source: destination.clone(),
                destination: FileEndpoint::Local { path: downloaded.clone() }, kind: TransferKind::File,
                conflict_policy: ConflictPolicy::Rename, idle_timeout_seconds: Some(120) }),
        ] {
        let expected_destination = request.destination.clone();
        let started = Instant::now();
        let upload = timeout(Duration::from_secs(120), async {
            let initial = transfers.enqueue(request).await.map_err(safe_error)?;
            transfer_id = Some(initial.id.clone());
            let mut next_report = Instant::now();
            let mut pauses = 0_u64;
            let mut resume_started: Option<(Instant, u64)> = None;
            loop {
                let summary = transfers.get(&initial.id).await.map_err(safe_error)?;
                if summary.phase == Some(kerminal_application::transfers::TransferPhase::Verifying) {
                    bail!("ordinary transfer/resume unexpectedly entered prefix verification");
                }
                if let Some((resumed_at, offset)) = resume_started
                    && summary.phase == Some(kerminal_application::transfers::TransferPhase::Transferring)
                    && summary.bytes_transferred > offset
                {
                        evidence.record(json!({"event":"resume-writing", "direction":direction, "resume_number":pauses,
                            "resume_to_write_ms":resumed_at.elapsed().as_millis(),
                            "confirmed_bytes":summary.bytes_transferred, "same_id":summary.id == initial.id}))?;
                        resume_started = None;
                }
                if pauses < 2 && pause_interval.is_some_and(|interval| {
                    summary.phase == Some(kerminal_application::transfers::TransferPhase::Transferring)
                        && summary.bytes_transferred >= interval.saturating_mul(pauses + 1)
                        && summary.bytes_transferred < expected_size
                }) {
                    transfers.cancel(&initial.id).await.map_err(safe_error)?;
                    let paused = timeout(Duration::from_secs(15), async {
                        loop {
                            if let Some(paused) = transfers.get_settled(&initial.id).await.map_err(safe_error)? {
                                break Ok::<_, anyhow::Error>(paused);
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.context("paused transfer did not settle")??;
                    if paused.status != TransferStatus::Cancelled || !paused.resumable || paused.cleanup_pending {
                        bail!("pause did not retain a usable checkpoint with released resources");
                    }
                    evidence.record(json!({"event":"paused", "direction":direction, "pause_number":pauses + 1,
                        "id":paused.id.to_string(), "confirmed_bytes":paused.bytes_transferred}))?;
                    let resumed_at = Instant::now();
                    let resumed = transfers.resume(&initial.id).await.map_err(safe_error)?;
                    let rows = transfers.list().await;
                    if resumed.id != initial.id || rows.len() != if direction == "upload" { 1 } else { 2 }
                        || rows.iter().filter(|row| row.id == initial.id).count() != 1 {
                        bail!("resume changed the task identity or created an extra queue record");
                    }
                    pauses += 1;
                    resume_started = Some((resumed_at, resumed.bytes_transferred));
                    evidence.record(json!({"event":"resumed", "direction":direction, "resume_number":pauses,
                        "id":resumed.id.to_string(), "queue_rows":rows.len(),
                        "confirmed_bytes":resumed.bytes_transferred}))?;
                    continue;
                }
                if Instant::now() >= next_report {
                    evidence.record(json!({"event":"progress", "direction":direction, "elapsed_ms":started.elapsed().as_millis(),
                        "status":format!("{:?}", summary.status), "phase":format!("{:?}", summary.phase),
                        "confirmed_bytes":summary.bytes_transferred, "total_bytes":summary.total_bytes,
                        "cleanup_pending":summary.cleanup_pending, "fresh_connect_attempts":loads.load(Ordering::Acquire)}))?;
                    next_report = Instant::now() + Duration::from_secs(2);
                }
                if let Some(summary) = transfers.get_settled(&initial.id).await.map_err(safe_error)? {
                    evidence.record(json!({"event":"transfer-settled", "direction":direction, "status":format!("{:?}",summary.status),
                        "confirmed_bytes":summary.bytes_transferred, "cleanup_pending":summary.cleanup_pending,
                        "failure_kind":format!("{:?}",summary.failure_kind)}))?;
                    if summary.status != TransferStatus::Succeeded || summary.actual_destination.as_ref() != Some(&expected_destination) {
                        bail!("incident upload did not succeed at the exact reserved destination");
                    }
                    if pause_interval.is_some() && (pauses != 2 || resume_started.is_some()) {
                        bail!("transfer completed without observing both requested resumes writing new bytes");
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok::<(), anyhow::Error>(())
        }).await.context("incident upload exceeded 120 seconds").and_then(|result| result);
        if upload.is_err() && let Some(id) = &transfer_id {
            transfers.cancel(id).await.map_err(safe_error)?;
        }
        upload?;
        }
        let (downloaded_size, downloaded_digest) = source_digest(&downloaded).await?;
        if downloaded_size != expected_size || downloaded_digest != expected_sha256 {
            bail!("resumed download size or SHA-256 mismatch");
        }
        evidence.record(json!({"event":"download-verified", "bytes":downloaded_size,
            "observed_sha256":downloaded_digest}))?;
        let listing = timeout(Duration::from_secs(20), files.list_directory(
            CancellationToken::new(), directory_endpoint.clone())).await.context("incident size read timed out")?.map_err(safe_error)?;
        let entry = listing.entries.iter().find(|entry| entry.endpoint == destination)
            .context("incident uploaded file missing from SFTP listing")?;
        if entry.kind != FileEntryKind::File || entry.size != Some(expected_size) {
            bail!("incident remote file kind or size mismatch");
        }
        let digest = capture_upload_command(probe_lease,
            format!("sha256sum -- '{directory}/payload.bin'" )).await?;
        let observed = std::str::from_utf8(&digest)?.split_whitespace().next().context("remote digest missing")?;
        evidence.record(json!({"event":"verified", "bytes":entry.size, "expected_sha256":expected_sha256,
            "observed_sha256":observed, "fresh_connect_attempts":loads.load(Ordering::Acquire)}))?;
        if observed != expected_sha256 { bail!("incident remote SHA-256 mismatch"); }
        Ok::<(), anyhow::Error>(())
    }.await;
    let mut failures = Vec::new();
    if let Err(error) = evidence.record(json!({"event":"exercise-finished", "ok":exercise.is_ok(),
        "error":exercise.as_ref().err().map(ToString::to_string)}))
    {
        failures.push(format!("evidence write: {error}"));
    }
    stop_heartbeat.cancel();
    if let Some(worker) = heartbeat {
        match worker.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(format!("heartbeat: {error}")),
            Err(_) => failures.push("heartbeat task failed".to_owned()),
        }
    }
    if let Some(id) = &transfer_id
        && let Err(error) = transfers.cancel(id).await
    {
        failures.push(format!("cancel: {}", safe_error(error)));
    }
    let queue_closed = transfers
        .shutdown_until(Instant::now() + Duration::from_secs(20))
        .await;
    let can_clean = queue_closed.is_ok();
    if let Err(error) = queue_closed {
        failures.push(format!("queue shutdown: {}", safe_error(error)));
    }
    if created_directory && can_clean {
        if let Some(probe_lease) = &lease
            && let Err(error) = cleanup_upload_directory(probe_lease, &directory, &owner).await
        {
            failures.push(format!("owned remote cleanup: {error}"));
        }
    } else if created_directory {
        failures.push(
            "remote owner retained because worker/resource shutdown is unconfirmed".to_owned(),
        );
    }
    connection_cancel.cancel();
    if let Some(probe_lease) = lease
        && let Err(error) = probe_lease
            .close_until(
                Instant::now() + Duration::from_secs(10),
                "incident upload finished",
            )
            .await
    {
        failures.push(format!("probe lease close: {}", safe_error(error)));
    }
    if let Err(error) = connections
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await
    {
        failures.push(format!("SSH service shutdown: {}", safe_error(error)));
    }
    evidence.record(
        json!({"event":"cleanup-finished", "ok":failures.is_empty(), "failures":failures,
        "fresh_connect_attempts":loads.load(Ordering::Acquire)}),
    )?;
    exercise?;
    if !failures.is_empty() {
        bail!("incident probe cleanup/heartbeat failed; see retained JSONL evidence");
    }
    Ok(())
}

const DIRECTORY_PROBE_FILES: usize = 1057;

/// The names of the fixtures are sorted by byte order, which is consistent with the order of items in the C locale environment variables. This ensures that both the summary and the actual content of each fixture are properly displayed.
///
/// @author kongweiguang
fn directory_probe_fixture() -> Result<(tempfile::TempDir, String)> {
    let source = tempfile::tempdir().context("create isolated directory fixture")?;
    let mut manifest = Sha256::new();
    for index in 0..DIRECTORY_PROBE_FILES {
        let name = format!("item-{index:04}.bin");
        let content = format!("kerminal-directory-fixture-{index:04}\n");
        std::fs::write(source.path().join(&name), content.as_bytes())?;
        let digest = kerminal_infrastructure::encode_lower_hex(&Sha256::digest(content.as_bytes()));
        let entry = format!("{digest}  {name}\n");
        manifest.update(entry.as_bytes());
    }
    Ok((
        source,
        kerminal_infrastructure::encode_lower_hex(&manifest.finalize()),
    ))
}

/// Only those names that are clearly associated with this fixture in the newly created private directory will be deleted. Any additional entries will remain intact, causing the cleanup process to fail.
///
/// @author kongweiguang
async fn cleanup_directory_probe(
    lease: &RemoteConnectionLease,
    directory: &str,
    owner: &str,
) -> Result<()> {
    let names = (0..DIRECTORY_PROBE_FILES)
        .map(|index| format!("item-{index:04}.bin"))
        .collect::<Vec<_>>()
        .join(" ");
    capture_upload_command_with_timeout(
        lease,
        format!(
            "test ! -L '{directory}' && test -d '{directory}' || exit 71; \
             test ! -L '{directory}/.incident-owner' && test -f '{directory}/.incident-owner' \
             && test \"$(cat '{directory}/.incident-owner')\" = '{owner}' || exit 72; \
             test ! -L '{directory}/payload' && test -d '{directory}/payload' || exit 73; \
             (cd -- '{directory}/payload' && rm -f -- {names}) || exit 74; \
             rmdir -- '{directory}/payload' || exit 75; \
             test -z \"$(find '{directory}' -mindepth 1 -maxdepth 1 ! -name .incident-owner -print -quit)\" || exit 76; \
             rm -- '{directory}/.incident-owner' && rmdir -- '{directory}'"
        ),
        Duration::from_secs(120),
    )
    .await?;
    Ok(())
}

/// Reclaim handle that exceeds the common upper limit of server-side handles. If the process fails,
/// retain the private environment. Upon success, it is necessary to verify all file names,
/// quantities, and contents. After the queue is closed, reclaim the handle by using the owner.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated GPUI config and a new private /tmp upload directory"]
async fn saved_host_directory_upload_probe() -> Result<()> {
    let root = isolated_root()?;
    let directory = upload_remote_directory()?;
    let seconds = std::env::var("KERMINAL_INCIDENT_DIRECTORY_TIMEOUT_SECONDS")
        .map(|value| value.parse::<u64>())
        .unwrap_or(Ok(900))
        .context("invalid directory upload timeout")?;
    if !(1..=3600).contains(&seconds) {
        bail!("directory upload timeout must be within 1..3600 seconds");
    }
    let host_text =
        std::env::var("KERMINAL_INCIDENT_HOST_ID").context("missing incident host ID")?;
    let host_id = HostId::parse(&host_text).map_err(|_| anyhow!("invalid incident host ID"))?;
    let (source, expected_manifest) = directory_probe_fixture()?;
    let owner = uuid::Uuid::new_v4().simple().to_string();
    let evidence_path = root.join(format!("incident-directory-upload-{owner}.jsonl"));
    let evidence = UploadEvidence {
        file: Mutex::new(
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&evidence_path)?,
        ),
    };
    eprintln!("[incident-directory] evidence={}", evidence_path.display());
    evidence.record(
        json!({"event":"source-created", "files":DIRECTORY_PROBE_FILES,
        "manifest_sha256":expected_manifest, "remote_directory":directory, "owner":owner}),
    )?;

    let configuration = ConfigurationStore::initialize(&root)
        .map_err(|_| anyhow!("isolated configuration initialization failed"))?;
    let policy = configuration
        .load_settings()
        .await
        .map_err(safe_error)?
        .settings
        .sftp;
    let storage = configuration.storage_coordinator();
    let saved_hosts = Arc::new(HostConfigurationRepository::new(configuration));
    let mut profile = saved_hosts.load(&host_id).await.map_err(safe_error)?;
    if let Some(proxy) = proxy_override()? {
        profile.route.proxy = Some(proxy);
    }
    let loads = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(RusshRemoteConnectionService::new(
        RusshRemoteConnectionDependencies {
            hosts: Arc::new(IncidentHostRepository {
                profile,
                loads: loads.clone(),
            }),
            credentials: Arc::new(VaultStore::open(storage.clone())),
            known_hosts: Arc::new(KnownHostsStore::new(storage.clone(), false)),
        },
    ));
    let remote: Arc<dyn RemoteConnectionService> = connections.clone();
    let files = FileService::new(
        vec![
            Arc::new(LocalFileProvider),
            Arc::new(SftpFileProvider::new(remote.clone())),
        ],
        Arc::new(JsonFileBookmarkRepository::new(root.clone())),
    )
    .map_err(safe_error)?;
    let transfers = TransferService::new_with_recovery_repository(
        vec![Arc::new(SftpTransferBackend::new(remote))],
        tokio::runtime::Handle::current(),
        TransferQueueOptions::default(),
        SftpTransferPolicyStore::new(policy).map_err(safe_error)?,
        Arc::new(JsonTransferRecoveryRepository::with_storage_coordinator(
            storage,
        )),
        Some(Arc::new(HostManagementService::new(saved_hosts))),
    )
    .map_err(safe_error)?;
    let directory_endpoint = FileEndpoint::remote(host_id.clone(), &directory)
        .map_err(|_| anyhow!("invalid incident remote directory"))?;
    let destination = FileEndpoint::remote(host_id.clone(), &format!("{directory}/payload"))
        .map_err(|_| anyhow!("invalid incident remote payload"))?;
    let connection_cancel = CancellationToken::new();
    let mut created_directory = false;
    let mut lease: Option<RemoteConnectionLease> = None;
    let mut transfer_id = None;
    let exercise = async {
        let opened = timeout(
            Duration::from_secs(20),
            connections.connect(host_id, ConnectionIntent::Exec, connection_cancel.clone()),
        )
        .await
        .context("directory probe SSH connect timed out")?
        .map_err(safe_error)?;
        lease = Some(opened);
        let probe_lease = lease.as_ref().context("directory probe lease missing")?;
        let creation_cancel = CancellationToken::new();
        let created = timeout(
            Duration::from_secs(20),
            files.create_directory(creation_cancel.clone(), directory_endpoint.clone()),
        )
        .await;
        if created.is_err() {
            creation_cancel.cancel();
        }
        created
            .context("directory probe creation timed out")?
            .map_err(safe_error)?;
        created_directory = true;
        capture_upload_command(
            probe_lease,
            format!("umask 077; (set -C; printf '%s' '{owner}' > '{directory}/.incident-owner')"),
        )
        .await?;
        evidence.record(json!({"event":"directory-owned"}))?;

        let request = TransferRequest {
            source: FileEndpoint::Local {
                path: source.path().to_path_buf(),
            },
            destination: destination.clone(),
            kind: TransferKind::Directory,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: Some(120),
        };
        let started = Instant::now();
        timeout(Duration::from_secs(seconds), async {
            let initial = transfers.enqueue(request).await.map_err(safe_error)?;
            transfer_id = Some(initial.id.clone());
            let mut next_report = Instant::now();
            loop {
                if let Some(summary) = transfers.get_settled(&initial.id).await.map_err(safe_error)? {
                    evidence.record(json!({"event":"transfer-settled", "status":format!("{:?}", summary.status),
                        "confirmed_bytes":summary.bytes_transferred, "cleanup_pending":summary.cleanup_pending,
                        "failure_kind":format!("{:?}", summary.failure_kind)}))?;
                    if summary.status != TransferStatus::Succeeded
                        || summary.cleanup_pending
                        || summary.actual_destination.as_ref() != Some(&destination)
                    {
                        bail!("directory upload did not settle successfully at its reserved destination");
                    }
                    break;
                }
                if Instant::now() >= next_report {
                    let summary = transfers.get(&initial.id).await.map_err(safe_error)?;
                    evidence.record(json!({"event":"progress", "elapsed_ms":started.elapsed().as_millis(),
                        "status":format!("{:?}", summary.status), "phase":format!("{:?}", summary.phase),
                        "confirmed_bytes":summary.bytes_transferred, "cleanup_pending":summary.cleanup_pending}))?;
                    next_report = Instant::now() + Duration::from_secs(10);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("directory upload exceeded its deadline")??;

        let verification = capture_upload_command_with_timeout(
            probe_lease,
            format!(
                "set -eu; test ! -L '{directory}/payload'; cd -- '{directory}/payload'; \
                 total=$(find . -mindepth 1 -maxdepth 1 -print | wc -l); \
                 regular=$(find . -mindepth 1 -maxdepth 1 -type f -name 'item-[0-9][0-9][0-9][0-9].bin' -print | wc -l); \
                 test \"$total\" -eq {DIRECTORY_PROBE_FILES} || exit 74; \
                 test \"$regular\" -eq {DIRECTORY_PROBE_FILES} || exit 75; \
                 LC_ALL=C; export LC_ALL; sha256sum -- item-*.bin | sha256sum"
            ),
            Duration::from_secs(120),
        )
        .await?;
        let observed = std::str::from_utf8(&verification)?
            .split_whitespace()
            .next()
            .context("directory manifest digest missing")?;
        evidence.record(json!({"event":"verified", "files":DIRECTORY_PROBE_FILES,
            "expected_manifest_sha256":expected_manifest, "observed_manifest_sha256":observed,
            "fresh_connect_attempts":loads.load(Ordering::Acquire)}))?;
        if observed != expected_manifest {
            bail!("directory upload names or contents do not match the source manifest");
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    let mut failures = Vec::new();
    if let Err(error) = evidence.record(json!({"event":"exercise-finished", "ok":exercise.is_ok(),
        "error":exercise.as_ref().err().map(ToString::to_string)}))
    {
        failures.push(format!("evidence write: {error}"));
    }
    if exercise.is_err()
        && let Some(id) = &transfer_id
        && let Err(error) = transfers.cancel(id).await
    {
        failures.push(format!("cancel: {}", safe_error(error)));
    }
    let queue_closed = transfers
        .shutdown_until(Instant::now() + Duration::from_secs(60))
        .await;
    let can_clean = queue_closed.is_ok() && exercise.is_ok();
    if let Err(error) = queue_closed {
        let retained_source = source.keep();
        eprintln!(
            "[incident-directory] source-retained={}",
            retained_source.display()
        );
        if let Err(record_error) = evidence.record(json!({"event":"source-retained",
            "path":retained_source}))
        {
            failures.push(format!("evidence write: {record_error}"));
        }
        failures.push(format!("queue shutdown: {}", safe_error(error)));
    }
    if created_directory && can_clean {
        if let Some(probe_lease) = &lease
            && let Err(error) = cleanup_directory_probe(probe_lease, &directory, &owner).await
        {
            failures.push(format!("owned remote cleanup: {error}"));
        }
    } else if created_directory {
        failures.push("private remote fixture retained for inspection".to_owned());
    }
    connection_cancel.cancel();
    if let Some(probe_lease) = lease
        && let Err(error) = probe_lease
            .close_until(
                Instant::now() + Duration::from_secs(10),
                "directory probe finished",
            )
            .await
    {
        failures.push(format!("probe lease close: {}", safe_error(error)));
    }
    if let Err(error) = connections
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await
    {
        failures.push(format!("SSH service shutdown: {}", safe_error(error)));
    }
    evidence.record(json!({"event":"cleanup-finished", "ok":failures.is_empty(),
        "failures":failures, "fresh_connect_attempts":loads.load(Ordering::Acquire)}))?;
    exercise?;
    if !failures.is_empty() {
        bail!("directory probe cleanup failed; see retained JSONL evidence");
    }
    Ok(())
}

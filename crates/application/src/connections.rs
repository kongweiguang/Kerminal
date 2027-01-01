//! Remote connection port. All channels have independent lifecycle, preventing interference between terminals, commands, and transmissions.
//!
//! @author kongweiguang

pub mod credentials;
pub mod host_types;
pub mod leased_session_transport;
pub mod management;
pub mod probe;
pub mod rdp_launch_status;
pub mod rdp_session;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use async_trait::async_trait;
use kerminal_domain::{
    connections::{
        ConnectionCapabilities, CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol,
        TunnelEndpoint,
    },
    identity::HostId,
    sessions::TerminalSize,
};

pub use kerminal_domain::connections::{ChannelLane, RemoteShellDialect};
pub use leased_session_transport::LeasedSessionTransportControl;
pub use rdp_launch_status::{
    RdpLaunchId, RdpLaunchStatus, RdpLaunchStatusMessage, RdpLaunchStatusService,
    RdpLaunchStatusSubscription,
};
pub use rdp_session::{
    RdpCloseReason, RdpCursorUpdate, RdpDirtyTile, RdpHostSnapshot, RdpInputCommand,
    RdpMouseButton, RdpScancodeKind, RdpSessionEvent, RdpSessionEventStream, RdpSessionFactory,
    RdpSessionHandle, RdpSessionMetadata, RdpSessionOpenRequest, RdpSessionPhase,
    RdpSessionService, RdpSessionTarget, RdpSpecialKeyCombo,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{AppError, AppResult, sessions::SessionTransport};

/// Hide the specific socket type, to prevent the application layer from binding to a particular network implementation.
pub trait AsyncDuplex: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> AsyncDuplex for T {}

/// The capabilities required during connection; services must verify the target protocol before reading credentials or establishing network connections.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionIntent {
    Terminal,
    Exec,
    Sftp,
    Tunnel,
}

/// It indicates the type of shell implementation that has been authenticated. Such implementations undergo read-only nonce checks during authentication processes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteShellKind {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Other,
    Unknown,
}

/// Server-side public key identity; it serves as a publicly verifiable credential, not an authentication key. The text content remains hidden to reduce noise in the logs.
#[derive(Clone, Eq, PartialEq)]
pub struct HostKeyIdentity {
    pub algorithm: String,
    pub fingerprint_sha256: String,
    /// The complete OpenSSH public key field is obtained during the SSH handshake process. This field is used to create valid `known_hosts` records.
    pub public_key_openssh: String,
}

impl std::fmt::Debug for HostKeyIdentity {
    /// Although the host’s public key is not secret, its digest and actual content are identical, and it doesn’t make sense to include it in error logs.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostKeyIdentity")
            .field("algorithm", &self.algorithm)
            .field("fingerprint_sha256", &self.fingerprint_sha256)
            .field("public_key_openssh", &"[omitted]")
            .finish()
    }
}

/// The status of the known_hosts file is determined by the connection policy: In automatic trust mode, changes are automatically recorded; in strict mode, only valid hosts are accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostKeyStatus {
    Unknown,
    Changed { previous_fingerprint_sha256: String },
    Known,
}

/// The public key that requires user verification in strict mode. The complete public key is used only for confirmation purposes before actual writing. The details of the public key are not displayed in the Debug mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownHostKey {
    pub endpoint: HostEndpoint,
    pub identity: HostKeyIdentity,
}

impl std::fmt::Display for UnknownHostKey {
    /// By presenting both the handshake identifier and the fixed security prompts, the caller still needs to verify the fingerprint through a separate channel.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "SSH 主机 {}:{} 的 {} 公钥指纹 {} 未受信任；请独立核对后确认",
            self.endpoint.host,
            self.endpoint.port,
            self.identity.algorithm,
            self.identity.fingerprint_sha256
        )
    }
}

impl std::error::Error for UnknownHostKey {}

/// A changed key cannot be used in the initial trust process. It is necessary to verify the identity of the server first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangedHostKey {
    pub endpoint: HostEndpoint,
    pub identity: HostKeyIdentity,
    pub previous_fingerprint_sha256: String,
}

impl std::fmt::Display for ChangedHostKey {
    /// Only the public key digest and address are displayed. The key text or authentication materials are not shown.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "SSH 主机 {}:{} 的 {} 公钥指纹 {} 已变化，连接已拒绝；请核查服务端身份",
            self.endpoint.host,
            self.endpoint.port,
            self.identity.algorithm,
            self.identity.fingerprint_sha256
        )
    }
}

impl std::error::Error for ChangedHostKey {}

/// The import process only saves the path to the key file, and never includes any private keys or credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshConfigImportJump {
    pub endpoint: HostEndpoint,
    pub identity_file: Option<PathBuf>,
}

/// The configuration of the independent SSH host after previewing is as follows: the order of the jump servers matches the connection order defined in OpenSSH.
///
/// If `keepalive_interval_ms` is equal to `None`, it means that the keep-alive feature is
/// explicitly disabled (e.g., `ServerAliveInterval 0`). This prevents the loss of the user’s
/// original keep-alive settings during previewing of DTOs on the desktop interface.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshConfigImportEntry {
    pub name: String,
    pub endpoint: HostEndpoint,
    pub identity_file: Option<PathBuf>,
    pub jump_hosts: Vec<SshConfigImportJump>,
    pub forward_agent: bool,
    pub keepalive_interval_ms: Option<u64>,
}

/// The conflict is retained as a complete candidate, allowing the caller to decide whether to skip it or not.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshConfigImportConflict {
    pub entry: SshConfigImportEntry,
    pub reason: String,
}

/// It is necessary to clearly indicate which source items cannot be reliably converted. They cannot be falsely claimed to be already imported.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshConfigImportSkipped {
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SshConfigImportPreview {
    pub candidates: Vec<SshConfigImportEntry>,
    pub conflicts: Vec<SshConfigImportConflict>,
    pub skipped: Vec<SshConfigImportSkipped>,
}

/// The saved results retain the original typographical errors. When the results are unknown, the caller must first perform a read-back operation.
#[derive(Clone, Debug)]
pub struct SshConfigImportFailure {
    pub name: String,
    /// An identity allocated before writing is initiated, used for read-back when the result is unknown.
    pub host_id: Option<HostId>,
    pub error: AppError,
}

#[derive(Clone, Debug, Default)]
pub struct SshConfigImportReport {
    pub imported: Vec<management::ManagedHost>,
    pub skipped: Vec<SshConfigImportSkipped>,
    pub failed: Vec<SshConfigImportFailure>,
}

/// File parsing and host-related transactions are handled by the infrastructure. The caller only needs to provide those items that they have explicitly selected.
#[async_trait]
pub trait SshConfigImportService: Send + Sync {
    /// Do not modify the source file or read the private key. “None” indicates that the system uses the default configuration path set by the user.
    async fn preview(
        &self,
        path: Option<&Path>,
        existing_hosts: &[management::ManagedHost],
    ) -> AppResult<SshConfigImportPreview>;
    /// Submit each item individually; stop further writing when the results are unknown, and retain the errors required for read-back.
    async fn import(
        &self,
        entries: Vec<SshConfigImportEntry>,
        hosts: &management::HostManagementService,
        group_id: Option<String>,
    ) -> AppResult<SshConfigImportReport>;
}

/// The credential resolver only delivers credentials that require short-lived operation in the form of SSH adapters.
pub enum ResolvedCredential {
    Password(Zeroizing<String>),
    PrivateKey(Zeroizing<Vec<u8>>),
    KeyPassphrase(Zeroizing<String>),
}

/// The host profile is retrieved from the current configuration database, based on the stability of the host.
#[async_trait]
pub trait HostConnectionRepository: Send + Sync {
    /// Read connection settings using the stable host ID, to avoid relying on UI or runtime dependencies on file paths.
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile>;

    /// The built-in RDP requires the same name and shared directory as in the configuration
    /// snapshot. Un-supported storage must be explicitly rejected, and no empty directories or
    /// endpoints should be used to replace the read settings.
    async fn load_rdp_host(&self, _host_id: &HostId) -> AppResult<rdp_session::RdpHostSnapshot> {
        Err(AppError::capability_not_supported("RDP host snapshot"))
    }
}

/// Credentials are parsed from the encrypted vault only when needed, and are not copied to the host configuration.
#[async_trait]
pub trait CredentialResolver: Send + Sync {
    /// It represents a secret that is resolved from the secrets repository only during connection processes, and returned by Zeroizing.
    async fn resolve(
        &self,
        reference: &CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential>;
}

/// The access to known_hosts is controlled through specific ports, ensuring that desktop applications can reuse stored data while tests are conducted in a isolated environment.
#[async_trait]
pub trait KnownHostsRepository: Send + Sync {
    /// Read the current fingerprint status; the connection layer decides whether to allow access based on automatic trust or strict policies.
    async fn inspect(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus>;
    /// The strict policy requires additional checks to be performed on the revoked records. By default, the existing classification-based porting mechanism is used for implementation.
    async fn inspect_strict(
        &self,
        endpoint: &HostEndpoint,
        identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        self.inspect(endpoint, identity).await
    }
    /// The automatic trust mode allows for upsert operations on keys that have changed over time. In contrast, the strict mode does not allow such automatic calls to be made.
    async fn record(&self, endpoint: &HostEndpoint, identity: &HostKeyIdentity) -> AppResult<()>;
    /// Explicit confirmation only allows the addition of new keys or the reuse of existing keys. Any attempts to use different keys simultaneously will be rejected atomically.
    async fn record_unknown(
        &self,
        _endpoint: &HostEndpoint,
        _identity: &HostKeyIdentity,
    ) -> AppResult<()> {
        Err(AppError::unsupported(
            "此 known_hosts 仓储不支持安全的首次信任写入",
        ))
    }
}

/// It is an RDP startup adapter for desktop platforms. The password should be passed to the platform’s credentials/DPAPI mechanism, and must not be stored in the argv array.
#[async_trait]
pub trait RdpPlatformLauncher: Send + Sync {
    /// Only using the “cancel” constraint to initiate processes and manage resource registration. After successful execution, the platform’s adapter will pass control of the process to the application’s lifecycle manager.
    async fn launch(
        &self,
        target: RdpLaunchTarget,
        cancel: CancellationToken,
    ) -> AppResult<RdpLaunchReceipt>;
}

/// When the desktop or MCP initiates a RDP connection, only the stable host identity is transmitted, not including the host credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpLaunchRequest {
    pub host_id: HostId,
}

/// Input for the short lifecycle of the platform adapter; the password does not support debugging functions, thereby reducing the risk of unauthorized data recording and leakage.
pub struct RdpLaunchTarget {
    pub endpoint: HostEndpoint,
    pub password: Option<Zeroizing<String>>,
    pub display: management::RdpDisplayOptions,
}

/// It is a security confirmation email sent back only after the startup process has been successfully completed on the platform client side.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpLaunchReceipt {
    /// It represents an opaque startup identity, corresponding to state query/subscription mechanisms. This identity does not reveal any information about the host machine.
    pub launch_id: RdpLaunchId,
    pub endpoint: HostEndpoint,
    pub process_id: Option<u32>,
    /// It differentiates between clients supervised by this process, and those that are handed over to the system’s opener. This helps prevent the mistake of treating startup notifications as legitimate management processes.
    pub lifecycle: RdpClientLifecycle,
}

/// It indicates the actual owner of the RDP client resources, allowing the UI and exit processes to select the appropriate state semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpClientLifecycle {
    /// Kerminal starts and oversees the sub-processes. When it exits, it is responsible for stopping and reclaiming temporary resources.
    ManagedProcess,
    /// The system launcher takes over control of the client. Kerminal does not possess any control over the client’s process lifecycle.
    DelegatedToSystem,
}

/// Parse the references between the RDP host and the vault, and then use the platform launcher to securely create client sessions.
pub struct RdpLaunchService {
    hosts: Arc<dyn HostConnectionRepository>,
    host_management: Option<management::HostManagementService>,
    credentials: Arc<dyn CredentialResolver>,
    launcher: Arc<dyn RdpPlatformLauncher>,
}

impl RdpLaunchService {
    /// Explicitly inject the host directory, credentials vault, and platform launcher to prevent this use case from accessing disks or keychains on its own.
    pub fn new(
        hosts: Arc<dyn HostConnectionRepository>,
        credentials: Arc<dyn CredentialResolver>,
        launcher: Arc<dyn RdpPlatformLauncher>,
    ) -> Self {
        Self {
            hosts,
            host_management: None,
            credentials,
            launcher,
        }
    }

    /// You can choose the source of options to be injected, which can be shared with the host editor. This ensures compatibility with the existing factory-based configuration methods.
    ///
    /// @author kongweiguang
    pub fn with_host_management(mut self, hosts: management::HostManagementService) -> Self {
        self.host_management = Some(hosts);
        self
    }

    /// Verifies the target protocol and reads the settings displayed by the same host. The acknowledgment is only generated after the launcher successfully starts.
    ///
    /// @author kongweiguang
    pub async fn launch(
        &self,
        request: RdpLaunchRequest,
        cancel: CancellationToken,
    ) -> AppResult<RdpLaunchReceipt> {
        let profile = self.hosts.load(&request.host_id).await?;
        let display = if let Some(hosts) = &self.host_management {
            let host = hosts
                .load_host(&request.host_id)
                .await?
                .ok_or_else(|| AppError::not_found("RDP 主机配置已不存在"))?;
            if host.protocol != profile.protocol
                || host.endpoint != profile.endpoint
                || host.rdp_password != profile.rdp_password
            {
                return Err(AppError::conflict("RDP 主机配置在启动前发生变化，请重试"));
            }
            host.rdp_display
        } else {
            management::RdpDisplayOptions::default()
        };
        display.validate()?;
        if profile.protocol != RemoteProtocol::Rdp {
            return Err(AppError::capability_not_supported("RDP launch"));
        }
        if profile.endpoint.host.trim().is_empty()
            || profile.endpoint.port == 0
            || profile
                .endpoint
                .host
                .chars()
                .chain(profile.endpoint.username.chars())
                .any(char::is_control)
        {
            return Err(AppError::invalid("RDP endpoint 无效"));
        }
        let password = if let Some(reference) = &profile.rdp_password {
            match self.credentials.resolve(reference, &cancel).await? {
                ResolvedCredential::Password(password) => Some(password),
                _ => {
                    return Err(AppError::invalid(
                        "RDP password credential has the wrong type",
                    ));
                }
            }
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("RDP launch was cancelled"));
        }
        self.launcher
            .launch(
                RdpLaunchTarget {
                    endpoint: profile.endpoint,
                    password,
                    display,
                },
                cancel,
            )
            .await
    }
}

/// Serial port enumeration is decoupled from platform APIs; the UI does not depend on the specific type of serialport/tokio-serial.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialPortDescriptor {
    pub name: String,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
}

/// Provides a read-only directory that can be connected to serial ports. If the enumeration fails, it will be reported as a valid error.
#[async_trait]
pub trait SerialPortRepository: Send + Sync {
    /// List the currently visible serial ports; cancel to end this enumeration request.
    async fn list(&self, cancel: CancellationToken) -> AppResult<Vec<SerialPortDescriptor>>;
}

/// By using use cases, you can access the serial port directories available on the current platform, avoiding direct reliance on device driver crates in the UI.
#[derive(Clone)]
pub struct SerialPortService {
    repository: Arc<dyn SerialPortRepository>,
}

impl SerialPortService {
    /// The adapter is injected into the platform directory selected for the composition root; forms can securely share the same read-only services.
    ///
    /// @author kongweiguang
    pub fn new(repository: Arc<dyn SerialPortRepository>) -> Self {
        Self { repository }
    }

    /// Transfer the single, cancelable device enumeration to the platform directory, and prevent canceled UI requests from continuing to access the device API.
    ///
    /// @author kongweiguang
    pub async fn list(&self, cancel: CancellationToken) -> AppResult<Vec<SerialPortDescriptor>> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("串口设备枚举已取消"));
        }
        let ports = self.repository.list(cancel.clone()).await?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("串口设备枚举已取消"));
        }
        Ok(ports)
    }
}

/// The total number of connections includes both those that have been established and those that are waiting to be reclaimed. Generation is used to detect cases where the numbers of connections are the same, but the connections themselves have been replaced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoteConnectionActivity {
    pub routes: usize,
    pub generation: u64,
}

/// The SSH connection port shared by terminals, files, and operation and maintenance adapters.
#[async_trait]
pub trait RemoteConnectionService: Send + Sync {
    /// Rejection of restart attempts when real statistics are unavailable, to prevent misidentifying unknown connections as idle.
    fn activity(&self) -> AppResult<RemoteConnectionActivity> {
        Err(AppError::unsupported("SSH 连接状态不可用"))
    }
    /// First, verify the capabilities of the protocol. Then, parse the credentials and establish a connection. This ensures that the SFTP-only target never attempts to access the network and thus avoids launching any shells unintentionally.
    async fn connect(
        &self,
        host_id: HostId,
        intent: ConnectionIntent,
        cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease>;
}

/// It represents an authenticated connection with a specific tenant identity. Each operation involves opening a channel over the shared transport layer.
#[derive(Clone)]
pub struct RemoteConnectionLease {
    inner: Arc<dyn RemoteConnectionHandle>,
}

impl RemoteConnectionLease {
    /// The application ports are designed for use by infrastructure adapters only. Callers should obtain leases from the service itself.
    pub fn new(inner: Arc<dyn RemoteConnectionHandle>) -> Self {
        Self { inner }
    }
    /// Return the stable host ID, which is used to bind the target with terminal sessions and running resources.
    pub fn host_id(&self) -> &HostId {
        self.inner.host_id()
    }
    /// Returns verified protocol capabilities, ensuring consistency between the UI and business layer.
    pub fn capabilities(&self) -> ConnectionCapabilities {
        self.inner.capabilities()
    }
    /// Returns the trusted shell dialect used by the host profile. The caller cannot override this value to control the command encoding.
    pub fn shell_dialect(&self) -> RemoteShellDialect {
        self.inner.shell_dialect()
    }

    /// Returns the detection results based on the shell implementation of the current lease. The Posix dialect alone is not sufficient to accurately determine the status of Bash environments.
    pub fn shell_kind(&self) -> RemoteShellKind {
        self.inner.shell_kind()
    }

    /// Check whether the underlying SSH transmission mechanism is still available. Before releasing connections from the pool, any old contracts that have become disconnected should be terminated using this mechanism.
    ///
    /// @author kongweiguang
    pub fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }

    /// The process is sent to SessionService via the proprietary shell transport mechanism. The connection layer does not maintain a separate PTY/session registry for this purpose.
    pub async fn open_terminal(
        &self,
        request: TerminalOpenRequest,
        cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        self.require(ConnectionIntent::Terminal)?;
        self.inner.open_terminal(request, cancel).await
    }

    /// Open a separate exec channel on the authenticated SSH connection to avoid competing for byte streams with the interactive terminal.
    pub async fn exec_stream(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        self.require(ConnectionIntent::Exec)?;
        self.inner.exec_stream(request, cancel).await
    }

    /// The command executes the original shell script provided by the caller, as intended through SSH. Environmental variables are still managed by the adapter, using secure encoding methods.
    pub async fn exec_shell(
        &self,
        request: ShellScriptRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        self.require(ConnectionIntent::Exec)?;
        self.inner.exec_shell(request, cancel).await
    }

    /// The independent SFTP subsystem handles its own backpressure, ensuring that batch transfers do not block the terminal input.
    pub async fn open_sftp(
        &self,
        request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        self.require(ConnectionIntent::Sftp)?;
        self.inner.open_sftp(request, cancel).await
    }

    /// Open the direct-tcpip channel; the listening socket is used for port forwarding to apply services in SOCKS orchestration.
    pub async fn open_tunnel(
        &self,
        request: TunnelRequest,
        cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        self.require(ConnectionIntent::Tunnel)?;
        self.inner.open_tunnel(request, cancel).await
    }

    /// Apply for a listening port remotely, so that Remote and RemoteDynamic can reuse the same authentication connection.
    pub async fn request_remote_forward(
        &self,
        request: RemoteForwardRequest,
        cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        self.require(ConnectionIntent::Tunnel)?;
        self.inner.request_remote_forward(request, cancel).await
    }

    /// The sharing of the SSH transport is terminated only by the owner of the connection. Release of a single channel does not affect the other capabilities of the same connection.
    pub async fn close(&self, reason: &str) -> AppResult<()> {
        self.close_until(
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            reason,
        )
        .await
    }

    /// The absolute close period of the caller is directly handed over to the transport owner, avoiding resetting the relative timeout during the lease cleanup process.
    pub async fn close_until(&self, deadline: tokio::time::Instant, reason: &str) -> AppResult<()> {
        self.inner.close_until(deadline, reason).await
    }

    /// Execute the gate function before making any touch connections, to ensure that the SFTP-only target is properly closed.
    fn require(&self, intent: ConnectionIntent) -> AppResult<()> {
        let c = self.capabilities();
        let allowed = match intent {
            ConnectionIntent::Terminal => c.terminal,
            ConnectionIntent::Exec => c.exec,
            ConnectionIntent::Sftp => c.sftp,
            ConnectionIntent::Tunnel => c.tunnel,
        };
        if allowed {
            Ok(())
        } else {
            let capability = match intent {
                ConnectionIntent::Terminal => "terminal",
                ConnectionIntent::Exec => "exec",
                ConnectionIntent::Sftp => "sftp",
                ConnectionIntent::Tunnel => "tunnel",
            };
            Err(AppError::capability_not_supported(capability))
        }
    }
}

/// The Russh adapter implements dynamic port allocation. All operations return results through the designated channel, ensuring proper management of resources over their entire lifespan.
#[async_trait]
pub trait RemoteConnectionHandle: Send + Sync {
    /// Returns the host to which the resource belongs, allowing the service caller to verify the target binding.
    fn host_id(&self) -> &HostId;
    /// Returns the target capabilities that were verified during the connection establishment process.
    fn capabilities(&self) -> ConnectionCapabilities;
    /// Returns the dialect resolved through the host repository, which can be used by operations to display or record the source of the execution.
    fn shell_dialect(&self) -> RemoteShellDialect;
    /// Returns the shell type confirmed through the nonce response for this authenticated connection. If it cannot be determined, it is set to “Unknown”.
    fn shell_kind(&self) -> RemoteShellKind {
        RemoteShellKind::Unknown
    }
    /// Check whether the underlying transmission mechanism can still be reused. By default, true is returned to ensure compatibility with existing testing fixtures.
    ///
    /// @author kongweiguang
    fn is_alive(&self) -> bool {
        true
    }
    /// Open the shell channel and convert it into the transport format used by SessionService.
    async fn open_terminal(
        &self,
        request: TerminalOpenRequest,
        cancel: CancellationToken,
    ) -> AppResult<SessionTransport>;
    /// Open an independent exec channel; canceling this command will only close the current session, without terminating the shared SSH lease.
    async fn exec_stream(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle>;
    /// Executes the shell script explicitly provided by the caller. It cannot be reinterpreted as argv or combined with any additional user input.
    async fn exec_shell(
        &self,
        request: ShellScriptRequest,
        cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle>;
    /// Open a separate SFTP subsystem channel. Batch channels can be isolated from interactive channels.
    async fn open_sftp(
        &self,
        request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle>;
    /// By opening a single direct-tcpip channel, the ownership of the forwarding listener is transferred to the forwarding service.
    async fn open_tunnel(
        &self,
        request: TunnelRequest,
        cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle>;
    /// Request the SSH server to listen on the remote port. Each connection received will still be considered as a separate channel.
    async fn request_remote_forward(
        &self,
        request: RemoteForwardRequest,
        cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle>;
    /// Close the connection and keep any still-attached channels open within the unified absolute time limit provided by the caller.
    async fn close_until(&self, deadline: tokio::time::Instant, reason: &str) -> AppResult<()>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalOpenRequest {
    pub term: String,
    pub size: TerminalSize,
    pub environment: BTreeMap<String, String>,
    /// It refers to the initially specified shell command, which is explicitly defined by humans. Structured operation commands are still encoded using `ExecRequest`.
    pub command: Option<String>,
    /// It’s an explicit program that needs to be initiated through the interactive PTY interface. It operates in contrast to the original shell command.
    pub program: Option<String>,
    /// The parameter paired with `program` is encoded as a single SSH exec payload according to the profile shell dialect.
    pub args: Vec<String>,
    /// The working directory used before the structured program starts.
    pub working_directory: Option<String>,
}

/// Structured programs and parameters must be properly quoted according to the target shell’s conventions, even before being sent to the SSH exec wire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecRequest {
    pub program: String,
    pub args: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub working_directory: Option<String>,
}

/// The original script request is used solely for enabling the ability to understand shell semantics clearly. The values in the environment variables must be encoded securely by the adapter.
#[derive(Clone, Eq, PartialEq)]
pub struct ShellScriptRequest {
    pub script: String,
    pub environment: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exited {
        code: Option<u32>,
        signal: Option<String>,
    },
}

#[async_trait]
pub trait RemoteCommandInput: Send + Sync {
    /// Concurrently write the current command to stdin; it is necessary to serialize the write operations of a single channel and respond to close/cancel commands.
    async fn write_stdin(&self, bytes: Vec<u8>) -> AppResult<()>;
    /// Half-closed stdin; repeated closures must be idempotent, and the consumption of stdout/stderr should not be terminated.
    async fn close_stdin(&self) -> AppResult<()>;
}

/// An independent input handle that can be driven concurrently with the command output reader.
#[derive(Clone)]
pub struct CommandInputHandle {
    inner: Arc<dyn RemoteCommandInput>,
}

impl CommandInputHandle {
    /// The packaging supports concurrent sharing of transport writers, without revealing any details about the implementation methods used (e.g., Russh or PTY).
    pub fn new(inner: Arc<dyn RemoteCommandInput>) -> Self {
        Self { inner }
    }

    /// Write the ownership bytes to the remote stdin to avoid the caller's temporary buffer being borrowed across asynchronous awaits.
    pub async fn write_stdin(&self, bytes: impl Into<Vec<u8>>) -> AppResult<()> {
        self.inner.write_stdin(bytes.into()).await
    }

    /// Send EOF from stdin, while keeping the output channel that is currently being read.
    pub async fn close_stdin(&self) -> AppResult<()> {
        self.inner.close_stdin().await
    }
}

#[async_trait]
pub trait RemoteCommandStream: Send + Sync {
    /// Read the stdout/stderr messages or exit immediately. The bytes remain unchanged and are decoded by the calling layer.
    async fn next_event(&mut self) -> AppResult<Option<CommandEvent>>;
    /// Returns a stdin writer that can be used concurrently, independently of next_event.
    fn input_handle(&self) -> CommandInputHandle;
    /// End this command channel with a unified absolute deadline. If the timeout occurs, it is necessary to retain the internal cleanup owner for subsequent retries.
    async fn close_until(&mut self, deadline: tokio::time::Instant) -> AppResult<()>;
    /// Use the limited default budget to close this channel. If it is necessary to share the budget with other channels, you must call close_until.
    async fn close(&mut self) -> AppResult<()> {
        self.close_until(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
            .await
    }
}

pub struct CommandStreamHandle {
    inner: Box<dyn RemoteCommandStream>,
    input: CommandInputHandle,
}
impl CommandStreamHandle {
    /// The packaging adapter stream hides the specific type of reader/channel used for processing the data.
    pub fn new(inner: Box<dyn RemoteCommandStream>) -> Self {
        let input = inner.input_handle();
        Self { inner, input }
    }
    /// Read the next ordered command event.
    pub async fn next_event(&mut self) -> AppResult<Option<CommandEvent>> {
        self.inner.next_event().await
    }
    /// Data is written to the stdin of the interactive exec child process.
    pub async fn write_stdin(&mut self, bytes: &[u8]) -> AppResult<()> {
        self.input.write_stdin(bytes.to_vec()).await
    }
    /// It represents a semi-closed command for stdin, while still allowing reading from stdout/stderr.
    pub async fn close_stdin(&mut self) -> AppResult<()> {
        self.input.close_stdin().await
    }
    /// Create input ports that can be used concurrently with the reader, to avoid borrowing the same handle during bidirectional communication.
    pub fn input_handle(&self) -> CommandInputHandle {
        self.input.clone()
    }
    /// End the command sequence and release the independent channel.
    pub async fn close(&mut self) -> AppResult<()> {
        self.inner.close().await
    }
    /// Pass the same absolute shutdown deadline to the adapter. This prevents the outer layer from discarding shutdown futures that have read pumps.
    pub async fn close_until(&mut self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.inner.close_until(deadline).await
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenSftpRequest {
    pub lane: ChannelLane,
}

pub trait RemoteSftpChannelIo: AsyncDuplex {}
impl<T: AsyncDuplex> RemoteSftpChannelIo for T {}

/// A proprietary SSH SFTP subsystem byte stream; the SSH lease remains active even after being handed over to the SFTP client.
pub struct SftpChannelHandle {
    inner: Pin<Box<dyn RemoteSftpChannelIo>>,
}
impl SftpChannelHandle {
    /// The subsystem streams that are referenced by the underlying SSH sessions are transformed into inputs for a higher-level SFTP client.
    pub fn new(inner: Box<dyn RemoteSftpChannelIo>) -> Self {
        Self {
            inner: Box::into_pin(inner),
        }
    }
}
impl AsyncRead for SftpChannelHandle {
    /// Directly polling the underlying channel readers, maintaining the semantics of asynchronous backpressure.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_read(cx, buf)
    }
}
impl AsyncWrite for SftpChannelHandle {
    /// Directly polling the underlying writers, avoiding the need to copy entire file contents at the transport layer.
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.inner.as_mut().poll_write(cx, buf)
    }
    /// Pass the flush to the channel writer, and wait for the queued data to be sent out.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_flush(cx)
    }
    /// End the current subsystem channel, but do not close other session channels within the lease.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_shutdown(cx)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelRequest {
    pub destination: TunnelEndpoint,
}

/// Request the SSH server to create a remote listener. When the port value is 0, the server is allowed to assign any available port.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteForwardRequest {
    pub bind_host: String,
    pub bind_port: u16,
}

#[async_trait]
pub trait RemoteForwardListener: Send + Sync {
    /// The process is blocked until the next forwarded-tcpip channel arrives, or the token is canceled.
    async fn accept(&mut self, cancel: CancellationToken)
    -> AppResult<Option<TunnelChannelHandle>>;
    /// The remote listener is disabled, but this does not affect any other channels that share the same SSH lease.
    async fn close(&mut self) -> AppResult<()>;
    /// Returns the bind endpoint confirmed by the server, including the dynamically assigned port number.
    fn bind_endpoint(&self) -> (&str, u16);
}

/// A remote listener that can be canceled independently; ownership is separate from the connection lease, preventing reconnection of SSH when forwarding is canceled.
pub struct RemoteForwardHandle {
    inner: Box<dyn RemoteForwardListener>,
}
impl RemoteForwardHandle {
    /// A packaging infrastructure listener, ensuring that operations on services do not depend on the Russh type.
    pub fn new(inner: Box<dyn RemoteForwardListener>) -> Self {
        Self { inner }
    }
    /// Returns the actual binding address confirmed by the remote party.
    pub fn bind_endpoint(&self) -> (&str, u16) {
        self.inner.bind_endpoint()
    }
    /// Accept a new connection from the remote end; cancel and only end the current accept.
    pub async fn accept(
        &mut self,
        cancel: CancellationToken,
    ) -> AppResult<Option<TunnelChannelHandle>> {
        self.inner.accept(cancel).await
    }
    /// Explicitly cancels the server listener.
    pub async fn close(&mut self) -> AppResult<()> {
        self.inner.close().await
    }
}
pub trait RemoteTunnelIo: AsyncDuplex {}
impl<T: AsyncDuplex> RemoteTunnelIo for T {}

/// Own direct-tcpip channel; releasing this value only closes the current tunnel, without closing any other channels under the same lease.
pub struct TunnelChannelHandle {
    inner: Pin<Box<dyn RemoteTunnelIo>>,
}
impl TunnelChannelHandle {
    /// It packages individual tunnel streams, allowing the reader/writer to share the same lifecycle of that channel.
    pub fn new(inner: Box<dyn RemoteTunnelIo>) -> Self {
        Self {
            inner: Box::into_pin(inner),
        }
    }
}
impl AsyncRead for TunnelChannelHandle {
    /// Read the data received through this tunnel and retain the Tokio poll/backpressure contract.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_read(cx, buf)
    }
}
impl AsyncWrite for TunnelChannelHandle {
    /// Data is written to the target TCP forwarding channel.
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.inner.as_mut().poll_write(cx, buf)
    }
    /// Refresh the forwarding data to prevent the copy buffer from becoming unbounded and causing issues at the application layer.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_flush(cx)
    }
    /// Close the current tunnel direction and release the local data channel.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_shutdown(cx)
    }
}

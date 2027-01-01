//! Use cases for secure routing of external protocols and third-party clients.
//!
//! Parsing only generates typed intentions; actual connections are explicitly initiated by the workspace. Unknown inputs will not trigger any network-side effects.
//!
//! @author kongweiguang

mod parser;

use std::{
    fmt,
    path::PathBuf,
    sync::{Arc, RwLock},
};

use crate::preferences::settings::{ExternalLaunchSettings, ExternalLaunchToolSetting};
use async_trait::async_trait;
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
};
use zeroize::Zeroizing;

use crate::{AppError, AppResult};

/// Unify the initial startup parameters and single-instance forwarding into bounded data, to avoid having the host write parsers for both entries separately.
#[derive(Clone, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalActivation {
    pub arguments: Vec<String>,
    pub working_directory: Option<String>,
}

impl ExternalActivation {
    /// After deserialization in the single-instance IPC mechanism, resource consumption is limited before reaching the parser. Additionally, attempts to perform NUL injections are rejected.
    pub fn validate(&self) -> AppResult<()> {
        const MAX_ARGUMENTS: usize = 128;
        const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
        const MAX_TOTAL_BYTES: usize = 64 * 1024;
        const MAX_DIRECTORY_BYTES: usize = 4096;

        if self.arguments.len() > MAX_ARGUMENTS
            || self
                .arguments
                .iter()
                .any(|argument| argument.len() > MAX_ARGUMENT_BYTES || argument.contains('\0'))
            || self.working_directory.as_ref().is_some_and(|directory| {
                directory.len() > MAX_DIRECTORY_BYTES || directory.contains('\0')
            })
        {
            return Err(AppError::invalid("外部启动参数超出安全限制"));
        }

        let total_bytes = self.arguments.iter().map(String::len).sum::<usize>()
            + self.working_directory.as_ref().map_or(0, String::len);
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(AppError::invalid("外部启动参数超出安全限制"));
        }
        Ok(())
    }
}

impl fmt::Debug for ExternalActivation {
    /// The argv and working directory may contain credentials or user paths. Diagnostic output only retains structural information.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalActivation")
            .field("argument_count", &self.arguments.len())
            .field(
                "working_directory_present",
                &self.working_directory.is_some(),
            )
            .finish()
    }
}

/// The identified sources are used only for displaying relevant tags and facilitating access by existing external clients.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalLaunchSource {
    Kerminal,
    OpenSsh,
    Putty,
    MobaXterm,
    Xshell,
    SecureCrt,
    SftpClient,
}

/// It contains the connection parameters between the jump route and the target. This structure does not include any authentication credentials.
#[derive(Clone, Eq, PartialEq)]
pub struct ExternalTargetIdentity {
    pub protocol: RemoteProtocol,
    pub endpoint: HostEndpoint,
    pub jump_hosts: Vec<HostEndpoint>,
}

impl fmt::Debug for ExternalTargetIdentity {
    /// The host name and username are part of the user’s connection context, and should not be exposed in regular debugging logs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalTargetIdentity")
            .field("protocol", &self.protocol)
            .field("jump_count", &self.jump_hosts.len())
            .field("endpoint", &"[redacted]")
            .finish()
    }
}

/// The authentication methods submitted to the short-term connection storage layer by applications do not contain any sensitive information.
#[derive(Clone, Eq, PartialEq)]
pub enum ExternalAuthenticationHint {
    Agent,
    PrivateKey { path: PathBuf },
    PasswordPrompt,
}

impl fmt::Debug for ExternalAuthenticationHint {
    /// The private key path exposes the user’s directory. During standard diagnostics, only the authentication method is displayed.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent => formatter.write_str("Agent"),
            Self::PrivateKey { .. } => formatter.write_str("PrivateKey([path omitted])"),
            Self::PasswordPrompt => formatter.write_str("PasswordPrompt"),
        }
    }
}

/// Targets that have not been saved can only exist in the runtime memory. Configuration data should not be written to the host TOML file.
#[derive(Clone, Eq, PartialEq)]
pub struct ExternalTemporaryTargetSpec {
    pub identity: ExternalTargetIdentity,
    pub display_name: Option<String>,
    pub authentication: ExternalAuthenticationHint,
}

impl fmt::Debug for ExternalTemporaryTargetSpec {
    /// Isolates the display name and user path, preventing external URLs from being included in the structured logs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalTemporaryTargetSpec")
            .field("protocol", &self.identity.protocol)
            .field("authentication", &self.authentication)
            .field("display_name_present", &self.display_name.is_some())
            .finish()
    }
}

/// It serves as a read-only lookup port for targeting purposes. Results that match the criteria are used to display information related to older “Known” security categories.
#[async_trait]
pub trait SavedExternalTargetLookup: Send + Sync + 'static {
    /// Saves targets based on complete endpoints and ordered proxy chains. No vault credentials are returned or accessed during this process.
    async fn find_exact(&self, target: &ExternalTargetIdentity) -> AppResult<Option<HostId>>;
}

/// Each temporarily connected consumer has its own independent lifecycle. The release process must be short, synchronous, and must not fail.
pub trait ExternalTargetLeaseOwner: Send + Sync + 'static {
    /// When the target is still valid, increment the reference count for the independent consumer. After exiting the cleanup process, refuse to continue retaining the consumer.
    fn retain_scope(&self, host_id: &HostId) -> AppResult<()>;

    /// Released one consumer instance. This mode only involves updates to the memory state, without any access to disk or network resources.
    fn release_scope(&self, host_id: &HostId);
}

struct ExternalTargetLeaseScope {
    host_id: HostId,
    owner: Arc<dyn ExternalTargetLeaseOwner>,
}

impl Drop for ExternalTargetLeaseScope {
    /// When the last instance of the lease clone is eliminated, a synchronization notification will be sent to the storage system. This ensures that both the password and profile are properly cleared, preventing any potential issues due to accidental deletion.
    fn drop(&mut self) {
        self.owner.release_scope(&self.host_id);
    }
}

/// It manages the ownership of temporary connections to consumers using RAII principles. The standard cloning mechanism allows for shared scopes, while maintaining the ability to create independent scopes.
#[derive(Clone)]
pub struct ExternalTargetLease {
    scope: Arc<ExternalTargetLeaseScope>,
}

impl ExternalTargetLease {
    /// When registration is successful, the infrastructure will create an initial scope. If an invalid ID is used, the registered count will be immediately released.
    pub fn new_registered(
        host_id: HostId,
        owner: Arc<dyn ExternalTargetLeaseOwner>,
    ) -> AppResult<Self> {
        if !host_id.as_str().starts_with("external:") || host_id.as_str().len() <= 9 {
            owner.release_scope(&host_id);
            return Err(AppError::infrastructure("临时外部目标标识无效"));
        }
        Ok(Self {
            scope: Arc::new(ExternalTargetLeaseScope { host_id, owner }),
        })
    }

    /// Read the temporary host identifier from the lease file, thereby avoiding the need for the caller to save a copy of the information—since such copies might not retain the proper ownership status.
    pub fn host_id(&self) -> &HostId {
        &self.scope.host_id
    }

    /// Create a separate owner scope for another terminal or file panel, to prevent the deletion of other consumers’ targets in case one consumer closes down unexpectedly.
    pub fn retain(&self) -> AppResult<Self> {
        self.scope.owner.retain_scope(&self.scope.host_id)?;
        Ok(Self {
            scope: Arc::new(ExternalTargetLeaseScope {
                host_id: self.scope.host_id.clone(),
                owner: self.scope.owner.clone(),
            }),
        })
    }
}

impl fmt::Debug for ExternalTargetLease {
    /// The Debug option only displays opaque IDs, which do not contain any authentication information. This helps prevent the printing of sensitive profiles or credentials.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalTargetLease")
            .field("host_id", self.host_id())
            .finish()
    }
}

impl PartialEq for ExternalTargetLease {
    /// The lifecycle scope does not participate in business equality checks. Temporary targets are identified by their host IDs.
    fn eq(&self, other: &Self) -> bool {
        self.host_id() == other.host_id()
    }
}

impl Eq for ExternalTargetLease {}

/// The memory lifecycle port for external temporary targets is managed by the connection infrastructure, using combined storage mechanisms to achieve efficient management.
#[async_trait]
pub trait ExternalTemporaryTargetRegistry: ExternalTargetLeaseOwner {
    /// Create profiles and initial leases within the process. Writing data to the host TOML file or persisting historical data is prohibited.
    async fn register(&self, target: ExternalTemporaryTargetSpec)
    -> AppResult<ExternalTargetLease>;

    /// The password entered by the user in the Kerminal prompt box is temporarily stored in the memory credentials resolver.
    async fn set_password(&self, host_id: &HostId, password: Zeroizing<String>) -> AppResult<()>;

    /// When a process exits, all related targets and credentials are forcibly cleared. Subsequent releases of old leases will be handled according to the rules for expired targets.
    async fn clear_all(&self) -> AppResult<()>;
}

/// If the target fields are not yet complete, the parsed intent information should be retained. The system will wait for the UI to provide the username properly.
#[derive(Clone, Eq, PartialEq)]
pub struct ExternalLaunchRequest {
    pub source: ExternalLaunchSource,
    pub target: ExternalTargetDraft,
    pub intent: ExternalLaunchIntent,
    pub display_name: Option<String>,
    pub identity_file: Option<PathBuf>,
    /// This request explicitly requires that SFTP be enabled after the SSH connection is established. This does not alter the underlying protocol used for the connection, nor does it change any of the original intentions behind this connection.
    pub open_sftp_after_connect: bool,
}

impl fmt::Debug for ExternalLaunchRequest {
    /// Commands, host names, and local key paths mentioned in external requests should not be logged in the default debug output.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalLaunchRequest")
            .field("source", &self.source)
            .field("protocol", &self.target.protocol)
            .field("username_present", &self.target.username.is_some())
            .field("identity_file_present", &self.identity_file.is_some())
            .field("open_sftp_after_connect", &self.open_sftp_after_connect)
            .field("intent", &self.intent)
            .finish()
    }
}

/// The target draft for the username has not been completed yet. It can only be converted into a connected identity after the route verification is successful.
#[derive(Clone, Eq, PartialEq)]
pub struct ExternalTargetDraft {
    pub protocol: RemoteProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub jump_hosts: Vec<ExternalJumpHostDraft>,
}

impl fmt::Debug for ExternalTargetDraft {
    /// The “Draft” may come from any external link. The standard “Debug” mode only checks whether all required fields are present.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalTargetDraft")
            .field("protocol", &self.protocol)
            .field("host_present", &!self.host.is_empty())
            .field("port", &self.port)
            .field("username_present", &self.username.is_some())
            .field("jump_count", &self.jump_hosts.len())
            .finish()
    }
}

/// It’s a draft version of a jump-starter endpoint. The default username will be inherited once the target username is determined.
#[derive(Clone, Eq, PartialEq)]
pub struct ExternalJumpHostDraft {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
}

impl fmt::Debug for ExternalJumpHostDraft {
    /// Bootstrap login credentials may reveal internal network topology information. The Debug mode does not display specific connection details.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalJumpHostDraft")
            .field("host_present", &!self.host.is_empty())
            .field("port", &self.port)
            .field("username_present", &self.username.is_some())
            .finish()
    }
}

/// The workspace actions required for external calls; remote commands maintain the argv structure and are not allowed to be concatenated into shell text.
#[derive(Clone, Eq, PartialEq)]
pub enum ExternalLaunchIntent {
    SshTerminal { remote_command: Vec<String> },
    SftpTransfer { remote_path: String },
}

impl fmt::Debug for ExternalLaunchIntent {
    /// Remote commands and SFTP paths are provided by untrusted processes. Logs only record the type of actions performed and the number of parameters involved.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SshTerminal { remote_command } => formatter
                .debug_struct("SshTerminal")
                .field("remote_command_argument_count", &remote_command.len())
                .finish(),
            Self::SftpTransfer { .. } => formatter
                .debug_struct("SftpTransfer")
                .field("remote_path", &"[redacted]")
                .finish(),
        }
    }
}

/// The exact match indicates that the target configuration is identical to the saved configuration. However, it does not guarantee that the authentication credentials can be used for authorization purposes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExternalTargetClassification {
    Known { saved_host_id: HostId },
    RestrictedUnknown,
    LookupUnavailable,
}

/// The registered external targets can be accessed via the UI, either through terminal or SFTP workspace.
#[derive(Clone, Eq, PartialEq)]
pub struct ExternalRoutedTarget {
    pub lease: ExternalTargetLease,
    pub identity: ExternalTargetIdentity,
    pub classification: ExternalTargetClassification,
    pub intent: ExternalLaunchIntent,
    pub display_name: Option<String>,
    pub authentication_required: bool,
    /// Users who are using the SSH agent for the first time can choose to retried the one-time password.
    pub password_retry_available: bool,
    /// After the SSH connection is established successfully, an additional SFTP connection to the same target is opened. This does not alter the main purpose of the SSH connection.
    pub open_sftp_after_connect: bool,
}

impl ExternalRoutedTarget {
    /// It provides compatibility and convenience in reading data. When a consumer holds this structure, they also hold access to the corresponding owner scope.
    pub fn host_id(&self) -> &HostId {
        self.lease.host_id()
    }
}

impl fmt::Debug for ExternalRoutedTarget {
    /// The routing results include information about the user's host. Diagnostics only displays security categories and session actions.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExternalRoutedTarget")
            .field("lease", &self.lease)
            .field("classification", &self.classification)
            .field("authentication_required", &self.authentication_required)
            .field("password_retry_available", &self.password_retry_available)
            .field("open_sftp_after_connect", &self.open_sftp_after_connect)
            .field("intent", &self.intent)
            .finish()
    }
}

/// The routing results after parsing external inputs are processed by the UI. All branches are handled accordingly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExternalLaunchOutcome {
    Ignored,
    UsernameRequired { request: ExternalLaunchRequest },
    PasswordRequired { target: ExternalRoutedTarget },
    Ready { target: ExternalRoutedTarget },
}

/// Coordinate the parsing of allowlists, save target security categories, and register temporary connections to targets.
#[derive(Clone)]
pub struct ExternalLaunchService {
    saved_targets: Arc<dyn SavedExternalTargetLookup>,
    temporary_targets: Arc<dyn ExternalTemporaryTargetRegistry>,
    settings: Arc<RwLock<ExternalLaunchSettings>>,
}

impl ExternalLaunchService {
    /// By defining dependency injection points, temporary targets, and initial strategies, it’s possible to prevent business services from directly accessing UI or disk settings.
    pub fn new(
        saved_targets: Arc<dyn SavedExternalTargetLookup>,
        temporary_targets: Arc<dyn ExternalTemporaryTargetRegistry>,
        settings: ExternalLaunchSettings,
    ) -> Self {
        Self {
            saved_targets,
            temporary_targets,
            settings: Arc::new(RwLock::new(settings)),
        }
    }

    /// Set the snapshot to update the sharing policy after saving, so that the next startup request will be executed immediately according to the new settings.
    pub fn update_settings(&self, settings: ExternalLaunchSettings) -> AppResult<()> {
        *self
            .settings
            .write()
            .map_err(|_| AppError::infrastructure("外部启动策略不可用"))? = settings;
        Ok(())
    }

    /// First, execute the global and source policies, then perform the allowlist parsing. Parameters that are not allowed or disabled will not be used to create connection targets.
    pub async fn handle_activation(
        &self,
        activation: ExternalActivation,
    ) -> AppResult<ExternalLaunchOutcome> {
        self.ensure_launch_enabled()?;
        activation.validate()?;
        if let Some(source) = parser::source_hint(&activation) {
            self.ensure_source_enabled(source)?;
        }
        let Some(request) = parser::parse_activation(&activation)? else {
            return Ok(ExternalLaunchOutcome::Ignored);
        };
        self.ensure_source_enabled(request.source)?;
        self.route_request(request).await
    }

    /// After completing the username entry, the user can reuse the same request parsing results. There is no need to re-evaluate or reassemble the original argv.
    pub async fn supply_username(
        &self,
        mut request: ExternalLaunchRequest,
        username: String,
    ) -> AppResult<ExternalLaunchOutcome> {
        let username = username.trim();
        if username.is_empty() || username.chars().any(char::is_control) {
            return Err(AppError::invalid("外部连接用户名无效"));
        }
        request.target.username = Some(username.to_owned());
        self.route_request(request).await
    }

    /// Convert the parsed request into a one-time host object. Explicitly combine the subsequent
    /// SFTP actions with existing preferences, but do not change the main intention of the SSH
    /// command. This precise storage mechanism only affects the security classification; it does
    /// not inherit any credentials from the vault.
    ///
    /// @author kongweiguang
    pub async fn route_request(
        &self,
        request: ExternalLaunchRequest,
    ) -> AppResult<ExternalLaunchOutcome> {
        self.ensure_source_enabled(request.source)?;
        let Some(username) = request
            .target
            .username
            .as_deref()
            .map(str::trim)
            .filter(|username| !username.is_empty())
        else {
            return Ok(ExternalLaunchOutcome::UsernameRequired { request });
        };

        let identity = build_identity(&request.target, username)?;
        let classification = match self.saved_targets.find_exact(&identity).await {
            Ok(Some(saved_host_id)) => ExternalTargetClassification::Known { saved_host_id },
            Ok(None) => ExternalTargetClassification::RestrictedUnknown,
            Err(_) => ExternalTargetClassification::LookupUnavailable,
        };
        // Check for potential delays due to disk or cache issues. The re-reading strategy can prevent requests from being disabled during waiting periods, thereby avoiding the creation of temporary targets.
        self.ensure_source_enabled(request.source)?;
        let open_sftp_after_connect = self.open_sftp_after_connect(&request.intent)?
            || (request.open_sftp_after_connect
                && matches!(&request.intent, ExternalLaunchIntent::SshTerminal { .. }));
        let authentication = authentication_hint(&request);
        let authentication_required = authentication == ExternalAuthenticationHint::PasswordPrompt;
        let password_retry_available = authentication == ExternalAuthenticationHint::Agent
            && matches!(&request.intent, ExternalLaunchIntent::SshTerminal { .. })
            && identity.jump_hosts.is_empty();
        let lease = self
            .temporary_targets
            .register(ExternalTemporaryTargetSpec {
                identity: identity.clone(),
                display_name: request.display_name.clone(),
                authentication,
            })
            .await?;
        if !lease.host_id().as_str().starts_with("external:") {
            drop(lease);
            return Err(AppError::infrastructure("临时外部目标标识无效"));
        }

        let target = ExternalRoutedTarget {
            lease,
            identity,
            classification,
            intent: request.intent,
            display_name: request.display_name,
            authentication_required,
            password_retry_available,
            open_sftp_after_connect,
        };
        if authentication_required {
            Ok(ExternalLaunchOutcome::PasswordRequired { target })
        } else {
            Ok(ExternalLaunchOutcome::Ready { target })
        }
    }

    /// Only the UI password prompt can be provided to this temporary profile. The credentials are not stored in the argv or persisted as configuration settings.
    pub async fn provide_password(
        &self,
        lease: &ExternalTargetLease,
        password: String,
    ) -> AppResult<()> {
        let password = Zeroizing::new(password);
        let host_id = lease.host_id();
        if !host_id.as_str().starts_with("external:") {
            return Err(AppError::invalid("外部认证只允许用于临时连接"));
        }
        if password.is_empty() || password.chars().any(char::is_control) {
            return Err(AppError::invalid("外部连接密码无效"));
        }
        self.temporary_targets.set_password(host_id, password).await
    }

    /// When the process exits, the temporary profile and zeroization password are cleared. For ordinary sessions, they are automatically reclaimed through their respective leases when they are closed.
    pub async fn clear_temporary_targets_on_shutdown(&self) -> AppResult<()> {
        self.temporary_targets.clear_all().await
    }

    /// When the service is disabled, all external connections are rejected before any parameters are parsed. This ensures that disabling the service does not cause any unintended side effects.
    fn ensure_launch_enabled(&self) -> AppResult<()> {
        let settings = self
            .settings
            .read()
            .map_err(|_| AppError::infrastructure("外部启动策略不可用"))?;
        if settings.enabled {
            Ok(())
        } else {
            Err(AppError::unsupported("外部启动已在设置中禁用"))
        }
    }

    /// For the allowlist of identified source application clients and the dynamic disallowlist, reject path calls to search or temporary target ports.
    fn ensure_source_enabled(&self, source: ExternalLaunchSource) -> AppResult<()> {
        let settings = self
            .settings
            .read()
            .map_err(|_| AppError::infrastructure("外部启动策略不可用"))?;
        if !settings.enabled {
            return Err(AppError::unsupported("外部启动已在设置中禁用"));
        }
        if source != ExternalLaunchSource::Kerminal && !settings.accept_vendor_args {
            return Err(AppError::unsupported("第三方客户端参数接收已在设置中禁用"));
        }
        if settings
            .disabled_tools
            .contains(&external_tool_setting(source))
        {
            return Err(AppError::unsupported("此外部客户端已在设置中禁用"));
        }
        Ok(())
    }

    /// Keep the old version of the automatic startup preference as an additional action after successful SSH connection. This does not override the original intentions related to SFTP or SSH operations.
    fn open_sftp_after_connect(&self, intent: &ExternalLaunchIntent) -> AppResult<bool> {
        let settings = self
            .settings
            .read()
            .map_err(|_| AppError::infrastructure("外部启动策略不可用"))?;
        Ok(matches!(intent, ExternalLaunchIntent::SshTerminal { .. }) && settings.auto_open_sftp)
    }
}

/// Map the source of the parser to the stable client ID in the preferences, thereby avoiding the need to maintain separate strings for both locations.
fn external_tool_setting(source: ExternalLaunchSource) -> ExternalLaunchToolSetting {
    match source {
        ExternalLaunchSource::Kerminal => ExternalLaunchToolSetting::KerminalNative,
        ExternalLaunchSource::OpenSsh => ExternalLaunchToolSetting::Openssh,
        ExternalLaunchSource::Putty => ExternalLaunchToolSetting::Putty,
        ExternalLaunchSource::MobaXterm => ExternalLaunchToolSetting::Mobaxterm,
        ExternalLaunchSource::Xshell => ExternalLaunchToolSetting::Xshell,
        ExternalLaunchSource::SecureCrt => ExternalLaunchToolSetting::Securecrt,
        ExternalLaunchSource::SftpClient => ExternalLaunchToolSetting::SftpClient,
    }
}

/// Convert the target draft into a complete username. Also, assign the final target username to each jump server that does not have a specified username.
fn build_identity(
    target: &ExternalTargetDraft,
    username: &str,
) -> AppResult<ExternalTargetIdentity> {
    let endpoint = HostEndpoint {
        host: canonical_host(&target.host),
        port: target.port,
        username: username.to_owned(),
    };
    endpoint
        .validate()
        .map_err(|_| AppError::invalid("外部连接目标无效"))?;

    let mut jump_hosts = Vec::with_capacity(target.jump_hosts.len());
    for jump in &target.jump_hosts {
        let endpoint = HostEndpoint {
            host: canonical_host(&jump.host),
            port: jump.port,
            username: jump
                .username
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(username)
                .to_owned(),
        };
        endpoint
            .validate()
            .map_err(|_| AppError::invalid("外部跳板目标无效"))?;
        jump_hosts.push(endpoint);
    }
    Ok(ExternalTargetIdentity {
        protocol: target.protocol,
        endpoint,
        jump_hosts,
    })
}

/// Only the host name equivalence rules required by older versions of security matching mechanisms are applied. No changes are made to the values entered by users or any DNS queries are performed.
fn canonical_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// The default authentication method still uses the external SSH agent. When SFTP is used without a key, the system explicitly requires the user to enter a password via the UI.
fn authentication_hint(request: &ExternalLaunchRequest) -> ExternalAuthenticationHint {
    if let Some(path) = &request.identity_file {
        ExternalAuthenticationHint::PrivateKey { path: path.clone() }
    } else if request.target.protocol == RemoteProtocol::Sftp {
        ExternalAuthenticationHint::PasswordPrompt
    } else {
        ExternalAuthenticationHint::Agent
    }
}

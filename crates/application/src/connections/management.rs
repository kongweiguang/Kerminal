//! Host directory management use case; only exposes typed connection metadata and vault references.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use async_trait::async_trait;
use kerminal_domain::{
    connections::credentials::{
        CredentialKind, CredentialMaterial, CredentialReference, CredentialScope,
    },
    connections::{
        CredentialRef, HostEndpoint, ProxyProfile, RemoteProtocol, SshAuthentication,
        SshHostKeyPolicy,
    },
    identity::HostId,
    preferences::{ConfigDocumentPath, ConfigRevision},
    sessions::SerialSessionTarget,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    AppError, AppResult,
    connections::{
        CredentialResolver, ResolvedCredential,
        credentials::{CredentialService, SaveCredentialRequest, SecretValue},
        host_types::{PluginHost, PluginHostDraft, valid_host_type_id},
    },
    plugins::PluginRegistry,
};

mod local_hosts;
pub use local_hosts::validate_local_environment_reference;

/// The limit for host remarks is based on the number of characters, rather than the number of UTF-8 bytes. This makes it easier to maintain an intuitive boundary between Chinese texts and multi-line remarks.
pub const HOST_NOTE_MAX_CHARS: usize = 4096;

/// Only notes without any content should be set to “None” to avoid keeping empty fields. If there is some content, the user’s line breaks should be preserved exactly as they are.
///
/// @author kongweiguang
pub fn normalize_host_note(note: Option<String>) -> Option<String> {
    note.filter(|value| !value.trim().is_empty())
}

/// Notes support common text formatting techniques such as line breaks and tabs. However, other control characters are not allowed to prevent issues with terminal outputs and diagnostic reports.
///
/// @author kongweiguang
pub fn host_note_is_valid(note: &str) -> bool {
    note.chars().count() <= HOST_NOTE_MAX_CHARS
        && note
            .chars()
            .all(|character| !character.is_control() || matches!(character, '\n' | '\r' | '\t'))
}

/// The SSH bootstrap fields in the directory can be edited; passwords and private key contents can only be specified using references to the vault.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedJumpHost {
    pub name: String,
    pub endpoint: HostEndpoint,
    pub authentication: Option<SshAuthentication>,
    pub authentication_mode: HostAuthenticationMode,
}

/// Easily configurable routes for SSH/SFTP connections. Terminal and transmission settings are modeled independently, without any mixing of credentials ownership with those of the jump server.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostRouteSettings {
    pub proxy: Option<ProxyProfile>,
    pub jump_hosts: Vec<ManagedJumpHost>,
}

/// Default host for SSH interactive terminals. Explicit startup requests still take precedence. Setting this value to empty allows the provider to use the platform’s default settings.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostTerminalOptions {
    pub term: Option<String>,
    pub initial_working_directory: Option<String>,
    pub forward_agent: bool,
    pub host_key_policy: SshHostKeyPolicy,
}

/// The single host SFTP settings are shared between the initial file workspace and queue policies, preventing the UI and executor from caching configurations separately.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSftpOptions {
    pub enabled: bool,
    pub local_start_directory: Option<PathBuf>,
    pub remote_start_directory: Option<String>,
    pub preserve_mtime: bool,
    pub follow_source_symlinks: bool,
    pub concurrency: Option<u16>,
}

impl Default for HostSftpOptions {
    /// The new host retains the existing SFTP capabilities and supports modification of time semantics. The number of concurrent connections can be determined by global policies.
    fn default() -> Self {
        Self {
            enabled: true,
            local_start_directory: None,
            remote_start_directory: None,
            preserve_mtime: true,
            follow_source_symlinks: false,
            concurrency: None,
        }
    }
}

impl HostSftpOptions {
    /// A SFTP-only host provides unlimited file access capabilities. This option only affects the optional subsystems under SSH connection.
    /// @author kongweiguang
    pub const fn enabled_for(protocol: RemoteProtocol, configured: bool) -> bool {
        match protocol {
            RemoteProtocol::Sftp => true,
            RemoteProtocol::Ssh => configured,
            RemoteProtocol::Rdp | RemoteProtocol::Telnet | RemoteProtocol::Serial => false,
        }
    }
}

/// The old configuration defaults to using external clients. For new forms, you can choose to use the built-in mode instead.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RdpClientMode {
    Embedded,
    #[default]
    External,
}

/// The local shared directory only stores configurations, and does not indicate that the directory is authorized or accessible from outside.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpSharedFolder {
    pub name: String,
    pub path: PathBuf,
    pub read_only: bool,
}

/// The RDP displays configuration snapshots shared with client options, preventing different entrances from guessing users' choices.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpDisplayOptions {
    pub client_mode: RdpClientMode,
    pub shared_folders: Vec<RdpSharedFolder>,
    pub fullscreen: bool,
    pub width: Option<u16>,
    pub height: Option<u16>,
}

impl Default for RdpDisplayOptions {
    /// The old hosts are automatically configured to function as external full-screen clients. For new forms, you can choose to use the built-in mode instead.
    fn default() -> Self {
        Self {
            client_mode: RdpClientMode::External,
            shared_folders: Vec::new(),
            fullscreen: true,
            width: None,
            height: None,
        }
    }
}

impl RdpDisplayOptions {
    /// Both the dimensions and the shared directories follow unified rules, which facilitate efficient storage, file verification, and reuse of client interfaces.
    /// @author kongweiguang
    pub fn validate(&self) -> AppResult<()> {
        self.validate_dimensions()?;
        Self::validate_shared_folders(&self.shared_folders)
    }

    /// When the application is hidden in full screen mode, the dimensions can be checked and corrected individually. It’s important to avoid mistaking shared directories for incorrect dimension values.
    /// @author kongweiguang
    pub fn validate_dimensions(&self) -> AppResult<()> {
        if self.width.is_some() != self.height.is_some()
            || self
                .width
                .is_some_and(|width| !(640..=8192).contains(&width))
            || self
                .height
                .is_some_and(|height| !(480..=8192).contains(&height))
        {
            return Err(AppError::invalid("RDP 窗口尺寸必须成对填写且在支持范围内"));
        }
        Ok(())
    }

    /// The shared name is deduplicated in a way that ignores case differences, based on the text after removing any leading or trailing spaces. The path must be able to be written to TOML without any loss of data.
    /// @author kongweiguang
    pub fn validate_shared_folders(folders: &[RdpSharedFolder]) -> AppResult<()> {
        if folders.len() > 16 {
            return Err(AppError::invalid("RDP 共享目录最多允许 16 个"));
        }
        let mut names = HashSet::new();
        for folder in folders {
            let name = folder.name.trim();
            if name.is_empty()
                || folder.name.chars().count() > 64
                || folder.name.chars().any(char::is_control)
                || folder.name.contains(['/', '\\', ':'])
                || folder.name.contains("..")
                || !names.insert(name.to_lowercase())
            {
                return Err(AppError::invalid("RDP 共享目录名称无效或重复"));
            }
            if !folder.path.is_absolute()
                || folder
                    .path
                    .to_str()
                    .is_none_or(|path| path.trim().is_empty() || path.chars().any(char::is_control))
            {
                return Err(AppError::invalid("RDP 共享目录必须是有效的本地绝对路径"));
            }
        }
        Ok(())
    }
}

/// Host directory entries; connection configurations and UI states share the same revision, ensuring that old forms do not overwrite changes made by others.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedHost {
    pub id: HostId,
    pub group_id: Option<String>,
    pub name: String,
    /// Multiple lines of instructions provided by the user. These instructions do not involve any connection management or credential resolution processes.
    pub note: Option<String>,
    pub protocol: RemoteProtocol,
    pub endpoint: HostEndpoint,
    pub authentication: Option<SshAuthentication>,
    pub authentication_mode: HostAuthenticationMode,
    pub rdp_password: Option<CredentialRef>,
    pub route: HostRouteSettings,
    pub serial: Option<SerialSessionTarget>,
    pub tags: Vec<String>,
    pub sort_order: i64,
    pub connect_timeout_ms: u64,
    pub keepalive_interval_ms: Option<u64>,
    pub terminal_options: HostTerminalOptions,
    pub sftp_options: HostSftpOptions,
    pub rdp_display: RdpDisplayOptions,
    pub created_at: String,
    pub updated_at: String,
    pub revision: ConfigRevision,
}

/// The local host is stored independently of the terminal template. The list does not decrypt environment variables, ensuring that directory access does not depend on available keys.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedLocalHost {
    pub id: HostId,
    pub group_id: Option<String>,
    pub name: String,
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub environment_ref: Option<CredentialRef>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
    pub revision: ConfigRevision,
    pub migration_origin: Option<String>,
}

/// Pre-sorted, immutable zero-clone host directory snapshots, which are sorted and cached once during the construction of the warehouse index.
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub struct HostCatalogSnapshot {
    pub hosts: Arc<[ManagedHost]>,
    pub plugin_hosts: Arc<[PluginHost]>,
    pub local_hosts: Arc<[ManagedLocalHost]>,
}

impl HostCatalogSnapshot {
    /// During the construction process, all three types of hosts are sorted and frozen into shared slices in one go. This ensures that there is no need for cloning or rearrangement during read operations.
    ///
    /// @author kongweiguang
    pub fn from_parts(
        mut hosts: Vec<ManagedHost>,
        mut plugin_hosts: Vec<PluginHost>,
        mut local_hosts: Vec<ManagedLocalHost>,
    ) -> Self {
        sort_managed_hosts(&mut hosts);
        sort_plugin_hosts(&mut plugin_hosts);
        sort_local_hosts(&mut local_hosts);
        Self {
            hosts: Arc::from(hosts),
            plugin_hosts: Arc::from(plugin_hosts),
            local_hosts: Arc::from(local_hosts),
        }
    }

    /// Determine whether there is any remote, extended, or local host in the directory.
    ///
    /// @author kongweiguang
    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.plugin_hosts.is_empty() && self.local_hosts.is_empty()
    }
}

/// It’s better to keep the old aliases for ease of transition during the phased migration process, thereby avoiding the need to maintain two separate systems.
pub type HostCatalog = HostCatalogSnapshot;

/// The editor submits a complete environment snapshot; debugging output does not disclose environment variables or their contents.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct LocalHostDraft {
    pub id: Option<HostId>,
    pub group_id: Option<String>,
    pub name: String,
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub sort_order: i64,
}

impl std::fmt::Debug for LocalHostDraft {
    /// The environment may contain sensitive values. Logs only record the presence of certain fields, without copying the names of variables or their contents.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalHostDraft")
            .field("id", &self.id)
            .field("group_id", &self.group_id)
            .field("name", &self.name)
            .field("shell", &self.shell)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &"[redacted]")
            .field("sort_order", &self.sort_order)
            .finish()
    }
}

/// When the saved result is unknown, retain the old and new encrypted credentials for confirmation after the host snapshot is cleared.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct LocalHostSaveRecoveryToken {
    operation_id: String,
    host_id: HostId,
    baseline_revision: Option<ConfigRevision>,
    old_reference: Option<CredentialRef>,
    new_reference: Option<CredentialRef>,
}

impl LocalHostSaveRecoveryToken {
    /// It only accepts references that are exclusive to the local host. Make sure that the recovery logs cannot be used to clean other credentials.
    ///
    /// @author kongweiguang
    pub fn from_parts(
        operation_id: String,
        host_id: HostId,
        baseline_revision: Option<ConfigRevision>,
        old_reference: Option<CredentialRef>,
        new_reference: Option<CredentialRef>,
    ) -> AppResult<Self> {
        Uuid::parse_str(&operation_id).map_err(|_| AppError::invalid("本地主机恢复标识无效"))?;
        ConfigDocumentPath::Host(host_id.as_str().to_owned())
            .relative_path()
            .map_err(|_| AppError::invalid("本地主机恢复目标无效"))?;
        if baseline_revision.as_ref().is_some_and(|revision| {
            revision.as_str().len() != 64
                || !revision
                    .as_str()
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err(AppError::invalid("本地主机恢复 revision 无效"));
        }
        for reference in old_reference.iter().chain(new_reference.iter()) {
            validate_local_environment_reference(&host_id, reference)?;
        }
        Ok(Self {
            operation_id,
            host_id,
            baseline_revision,
            old_reference,
            new_reference,
        })
    }

    /// Persistent logs are stored separately using random operation IDs, thereby avoiding the need to clean up outdated transactions.
    ///
    /// @author kongweiguang
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// Bind the recovery actions to the original host, thereby avoiding delays in reading data from other editors.
    ///
    /// @author kongweiguang
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// The original CAS baseline is retained, so that the editor can distinguish between the state before submission and the updated third-party content.
    ///
    /// @author kongweiguang
    pub fn baseline_revision(&self) -> Option<&ConfigRevision> {
        self.baseline_revision.as_ref()
    }

    /// It is used only for persistent storage purposes, and does not contain any sensitive information in the form of environment variables.
    ///
    /// @author kongweiguang
    pub fn old_reference(&self) -> Option<&CredentialRef> {
        self.old_reference.as_ref()
    }

    /// Save the candidate references so that we can decide whether to clean them up after a crash occurs.
    ///
    /// @author kongweiguang
    pub fn new_reference(&self) -> Option<&CredentialRef> {
        self.new_reference.as_ref()
    }
}

impl std::fmt::Debug for LocalHostSaveRecoveryToken {
    /// Recovery materials should not be logged, to avoid revealing information about the vault or the identity of the local host.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LocalHostSaveRecoveryToken([redacted])")
    }
}

/// It is necessary to distinguish between confirmed submissions and unknown results, afin to prevent the caller from blindly retrying potentially already submitted writes.
///
/// @author kongweiguang
pub enum RecoverableLocalHostSaveOutcome {
    Saved {
        host: ManagedLocalHost,
        credential_cleanup: CredentialCleanupStatus,
    },
    OutcomeUnknown {
        error: AppError,
        recovery: LocalHostSaveRecoveryToken,
    },
}

/// The host is used for editing drafts. It does not contain any sensitive information, and is also not responsible for generating any disk revisions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostDraft {
    pub id: Option<HostId>,
    pub group_id: Option<String>,
    pub name: String,
    /// Before saving, any empty sections or lines of text will be preserved as is. Only non-empty content will be processed during persistence.
    pub note: Option<String>,
    pub protocol: RemoteProtocol,
    pub endpoint: HostEndpoint,
    pub authentication: Option<SshAuthentication>,
    pub authentication_mode: HostAuthenticationMode,
    pub rdp_password: Option<CredentialRef>,
    pub route: HostRouteSettings,
    pub serial: Option<SerialSessionTarget>,
    pub tags: Vec<String>,
    pub sort_order: i64,
    pub connect_timeout_ms: u64,
    pub keepalive_interval_ms: Option<u64>,
    pub terminal_options: HostTerminalOptions,
    pub sftp_options: HostSftpOptions,
    pub rdp_display: RdpDisplayOptions,
}

/// It indicates the explicit editing status of the auth_type field in the current host documentation. Even when the password is missing, the authentication mode selected by the user should still be retained.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HostAuthenticationMode {
    #[default]
    Agent,
    Password,
    PrivateKey,
    /// Explicit no-authentication mode; the “draft” option can only be set to None or Some(NoAuth). No credentials slots are allowed.
    NoAuth,
}

/// The field location where credentials are stored at one time. The scope is made unique with each update, ensuring that old keys are not overwritten in case of host CAS failures.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HostCredentialSlot {
    TargetPassword,
    TargetPrivateKey,
    TargetKeyPassphrase,
    RdpPassword,
    ProxyPassword,
    JumpPassword(usize),
    JumpPrivateKey(usize),
    JumpKeyPassphrase(usize),
}

/// It is necessary to clearly indicate whether the slot will be replaced/cleared. For slots not listed in this section, use the existing vault references from the draft version.
pub enum HostCredentialChange {
    Replace {
        slot: HostCredentialSlot,
        secret: SecretValue,
    },
    Clear {
        slot: HostCredentialSlot,
    },
}

/// When editing an existing host, the saved credential snapshot is decrypted from the vault. The masking during debugging is disabled, and the data is automatically cleared upon release.
///
/// It is used only for editing the form’s password and private key fields. This helps prevent the
/// form from saving empty values or relying on additional cleanup buttons. The directory list,
/// broadcasts, and logs still only contain opaque references.
///
/// @author kongweiguang
#[derive(Default, Eq, PartialEq)]
pub struct EditableHostCredentials {
    pub target_password: Option<Zeroizing<String>>,
    pub target_private_key: Option<Zeroizing<String>>,
    pub target_passphrase: Option<Zeroizing<String>>,
    pub rdp_password: Option<Zeroizing<String>>,
    pub proxy_password: Option<Zeroizing<String>>,
    pub jump_passwords: BTreeMap<usize, Zeroizing<String>>,
    pub jump_passphrases: BTreeMap<usize, Zeroizing<String>>,
}

impl std::fmt::Debug for EditableHostCredentials {
    /// Only reporting whether each slot is available or not, to prevent accidental editing of sensitive information in debug outputs or logs.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EditableHostCredentials")
            .field("target_password", &self.target_password.is_some())
            .field("target_private_key", &self.target_private_key.is_some())
            .field("target_passphrase", &self.target_passphrase.is_some())
            .field("rdp_password", &self.rdp_password.is_some())
            .field("proxy_password", &self.proxy_password.is_some())
            .field("jump_password_count", &self.jump_passwords.len())
            .field("jump_passphrase_count", &self.jump_passphrases.len())
            .finish()
    }
}

/// Combined save receipts: The new refs and host snapshots come from the same confirmed commit. If the cleanup fails, the status will be explicitly retained.
pub struct HostSaveReceipt {
    pub host: ManagedHost,
    pub credentials: Vec<HostCredentialReceipt>,
    pub cleanup: CredentialCleanupStatus,
}

/// When the result of the host CAS operation is unknown, it can be read back explicitly for recovery purposes. The reference is only retained within the process and does not appear in any formatted output.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct HostSaveRecoveryToken {
    host_id: HostId,
    baseline_revision: Option<ConfigRevision>,
    created: Vec<HostCredentialReceipt>,
    old_references: Vec<CredentialRef>,
}

impl std::fmt::Debug for HostSaveRecoveryToken {
    /// Only the number of recovered locations and candidates are displayed. This prevents the opaque vault from accidentally referencing logs or diagnostic data.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostSaveRecoveryToken")
            .field("host_id", &self.host_id)
            .field("baseline_revision", &self.baseline_revision)
            .field("created_count", &self.created.len())
            .field("old_reference_count", &self.old_references.len())
            .finish()
    }
}

impl HostSaveRecoveryToken {
    /// Return to the host from which the restoration was performed, so that the UI can bind the token to the directed read-back operation for the same HostId.
    ///
    /// @author kongweiguang
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// Returns the baseline revision of this CAS, allowing the UI to distinguish between unsubmitted, submitted, and third types of content.
    ///
    /// @author kongweiguang
    pub fn baseline_revision(&self) -> Option<&ConfigRevision> {
        self.baseline_revision.as_ref()
    }
}

/// It retains the distinction regarding the host’s write results, and passes the recovery token containing only opaque references to the higher-level state machine.
///
/// @author kongweiguang
#[must_use = "host 写入结果未知时，调用方需保留恢复令牌并完成读回核对"]
pub enum RecoverableHostSaveOutcome {
    Saved(Box<HostSaveReceipt>),
    OutcomeUnknown {
        error: AppError,
        recovery: HostSaveRecoveryToken,
    },
}

/// It returns a sealed reference to the caller. This reference is only exposed briefly, when it’s necessary to write host metadata at the upper level.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostCredentialReceipt {
    pub slot: HostCredentialSlot,
    pub reference: CredentialRef,
}

/// If the deletion of the candidate reference fails, or it cannot be proven to have no references, the entry will be retained. The number of retries required will also be reported.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialCleanupStatus {
    Complete,
    Deferred { remaining: usize },
}

/// Summarize all the candidates that cannot be cleaned up, to prevent incorrect references from being masked by already cleaned-up entries.
///
/// @author kongweiguang
fn add_deferred(status: CredentialCleanupStatus, additional: usize) -> CredentialCleanupStatus {
    let remaining = match status {
        CredentialCleanupStatus::Complete => additional,
        CredentialCleanupStatus::Deferred { remaining } => remaining.saturating_add(additional),
    };
    if remaining == 0 {
        CredentialCleanupStatus::Complete
    } else {
        CredentialCleanupStatus::Deferred { remaining }
    }
}

/// The decision regarding which candidates will be referenced depends on whether the caller still needs to keep the recovery materials.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferencedCredentialBehavior {
    Preserve,
    Defer,
}

/// Identify and clean up credentials associated with hosts within the same storage transaction. This prevents the need for additional scans after new references are added.
///
/// @author kongweiguang
#[async_trait]
pub trait HostCredentialCleanup: Send + Sync + 'static {
    /// If it cannot prove that all references have been removed or that the results of the deletion are unknown, then it will remain in a state that requires cleanup. In this case, false successes cannot be reported.
    ///
    /// @author kongweiguang
    async fn cleanup(
        &self,
        candidates: &[CredentialRef],
        referenced: ReferencedCredentialBehavior,
    ) -> AppResult<CredentialCleanupStatus>;
}

/// Host group summary; “revision” refers to the entire `groups.toml` file, not individual groups.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGroup {
    pub id: String,
    pub name: String,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Current group collection and its CAS revision; files that are missing indicate that the user has not created any custom groups yet.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostGroupSnapshot {
    pub groups: Vec<HostGroup>,
    pub revision: Option<ConfigRevision>,
}

/// The minimum number of fields required when creating or editing a group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGroupDraft {
    pub id: Option<String>,
    pub name: String,
    pub sort_order: i64,
}

/// The revision of the host is read before deletion. Transactions use the complete set of data to detect concurrent additions, deletions, and modifications.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostDocumentRevision {
    pub host_id: HostId,
    pub revision: ConfigRevision,
}

/// Confirmation receipt for group deletion; migration count comes from the complete host snapshot submitted by the atomic commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGroupDeletionReceipt {
    pub groups: HostGroupSnapshot,
    pub reassigned_hosts: usize,
}

/// The snapshot returned after the cascading deletion of groups and hosts within the storage system; credentials are used for security cleanup after transaction confirmation.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeletedHostGroupSnapshot {
    pub groups: HostGroupSnapshot,
    pub deleted_hosts: usize,
    pub deleted_credential_references: Vec<CredentialRef>,
    pub has_unproven_plugin_credentials: bool,
}

/// Confirmation receipt for the cascading deletion of groups and hosts within a group; credentials cleanup delays do not trigger the rollback of confirmed configurations.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGroupCascadeDeletionReceipt {
    pub groups: HostGroupSnapshot,
    pub deleted_hosts: usize,
    pub credential_cleanup: CredentialCleanupStatus,
}

/// A receipt confirming the deletion of the host file has been generated. If the vault cleanup fails, the host will not be deleted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostDeletionReceipt {
    pub credential_cleanup: CredentialCleanupStatus,
}

/// Only when the storage system confirms that all references to the specified host types are valid, can the caller delete the candidate credentials.
///
/// @author kongweiguang
pub enum HostCredentialReferenceCoverage {
    Complete {
        remote_hosts: Vec<ManagedHost>,
        additional_references: Vec<CredentialRef>,
    },
    Unproven,
}

impl HostCredentialReferenceCoverage {
    /// Retain the reference type boundaries. Only respond to whether the candidate is still in use by any host when there is a full coverage.
    ///
    /// @author kongweiguang
    pub fn contains_reference(&self, reference: &CredentialRef) -> Option<bool> {
        match self {
            Self::Complete {
                remote_hosts,
                additional_references,
            } => Some(
                additional_references.contains(reference)
                    || remote_hosts
                        .iter()
                        .any(|host| collect_host_references(host).contains(reference.as_str())),
            ),
            Self::Unproven => None,
        }
    }

    /// Unifies and merges built-in routes, local environments, and plugin references, ensuring that no type of hosts are overlooked during cleanup processes.
    ///
    /// @author kongweiguang
    fn into_reference_set(self) -> Option<std::collections::HashSet<String>> {
        match self {
            Self::Complete {
                remote_hosts,
                additional_references,
            } => {
                let mut references = remote_hosts
                    .iter()
                    .flat_map(collect_host_references)
                    .collect::<std::collections::HashSet<_>>();
                references.extend(
                    additional_references
                        .into_iter()
                        .map(|reference| reference.as_str().to_owned()),
                );
                Some(references)
            }
            Self::Unproven => None,
        }
    }
}

/// Connect to the configuration storage port; the implementation layer is responsible for verifying the schema V3, handling unknown fields, and performing atomic CAS operations.
#[async_trait]
pub trait HostManagementRepository: Send + Sync + 'static {
    /// Query the host configuration before applying the special write gate; ultimately, the CAS value still needs to be verified by the adapter atomically.
    async fn ensure_host_writable(&self) -> AppResult<()>;

    /// List the supported schema v3 hosts (pre-sorted in a stable order); any damaged hosts must be explicitly marked as failed.
    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>>;

    /// Read configurations based on the stable host ID. Values marked as “None” indicate that no configuration exists; in such cases, no default host will be created.
    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>>;

    /// The independent projection expansion host lacks relevant records from the provider. It must still be listed in the directory, and cannot be disguised as part of a built-in protocol.
    async fn list_plugin_hosts(&self) -> AppResult<Arc<[PluginHost]>> {
        Ok(Arc::from([]))
    }

    /// The default implementation only ensures coverage when no plugin hosts exist. The storage for plugins must cover and explain all types of plugins.
    ///
    /// @author kongweiguang
    async fn credential_reference_coverage(&self) -> AppResult<HostCredentialReferenceCoverage> {
        if !self.list_plugin_hosts().await?.is_empty() {
            return Ok(HostCredentialReferenceCoverage::Unproven);
        }
        let remote_hosts = self.list_hosts().await?.to_vec();
        let additional_references = self
            .list_local_hosts()
            .await?
            .iter()
            .filter_map(|host| host.environment_ref.clone())
            .collect();
        Ok(HostCredentialReferenceCoverage::Complete {
            remote_hosts,
            additional_references,
        })
    }

    /// Reboot the extended host with a stable identity, to avoid using expired drafts during initialization processes.
    async fn load_plugin_host(&self, _host_id: &HostId) -> AppResult<Option<PluginHost>> {
        Ok(None)
    }

    /// The storage department is responsible for handling the codec files, original TOML files, and final revision versions of the CAS files.
    async fn save_plugin_host(
        &self,
        _host_id: HostId,
        _draft: PluginHostDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<PluginHost> {
        Err(AppError::unsupported("插件主机保存不可用"))
    }

    /// Local variants share directories with remote hosts; keep no local host if the old testing repository is not implemented.
    ///
    /// @author kongweiguang
    async fn list_local_hosts(&self) -> AppResult<Arc<[ManagedLocalHost]>> {
        Ok(Arc::from([]))
    }

    /// To obtain the three types of host pre-sorted zero-clone snapshots required for the sidebar, one needs to do so at once.
    ///
    /// By default, the implementation follows the original three-step process, with all operations
    /// being sorted and encapsulated into `Arc<HostCatalogSnapshot>`. In production scenarios, the
    /// operation is performed as a single atomic load operation, resulting in zero I/O operations,
    /// zero cloning, and zero rearrangement of data.
    ///
    /// @author kongweiguang
    async fn list_catalog(&self) -> AppResult<Arc<HostCatalogSnapshot>> {
        Ok(Arc::new(HostCatalogSnapshot::from_parts(
            self.list_hosts().await?.to_vec(),
            self.list_plugin_hosts().await?.to_vec(),
            self.list_local_hosts().await?.to_vec(),
        )))
    }

    /// If the local host is not considered a remote endpoint, it will be represented as None.
    ///
    /// @author kongweiguang
    async fn load_local_host(&self, _host_id: &HostId) -> AppResult<Option<ManagedLocalHost>> {
        Ok(None)
    }

    /// The repository only holds sealed environment references. It is not possible to write plain-text environment configurations from the draft version into the host TOML file.
    ///
    /// @author kongweiguang
    async fn save_local_host(
        &self,
        _host_id: HostId,
        _draft: LocalHostDraft,
        _environment_ref: Option<CredentialRef>,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedLocalHost> {
        Err(AppError::unsupported("本地主机保存不可用"))
    }

    /// Deletes the environment using the same host CAS. The caller only clears the encrypted data after confirming the results.
    ///
    /// @author kongweiguang
    async fn delete_local_host(
        &self,
        _host_id: &HostId,
        _expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedLocalHost> {
        Err(AppError::unsupported("本地主机删除不可用"))
    }

    /// The lease covers all asynchronous operations. The real storage is protected by independent OS locks to prevent other processes from preempting the recovery process.
    ///
    /// @author kongweiguang
    async fn acquire_local_host_operation(&self) -> AppResult<Box<dyn Send>> {
        Ok(Box::new(()))
    }

    /// Register the intention to restore the encrypted data before saving it. The actual storage location must be persistent, and the test dummy should be able to maintain memory behavior accordingly.
    ///
    /// @author kongweiguang
    async fn begin_local_host_recovery(
        &self,
        _token: &LocalHostSaveRecoveryToken,
    ) -> AppResult<()> {
        Ok(())
    }

    /// Reading the last unfinished local host intentions. If there is no entry, it means there are no operations to be recovered.
    ///
    /// @author kongweiguang
    async fn pending_local_host_recovery(&self) -> AppResult<Option<LocalHostSaveRecoveryToken>> {
        Ok(None)
    }

    /// Verify the identity of the operation before deletion; duplicate cleaning of missing logs will be processed as idempotent successes.
    ///
    /// @author kongweiguang
    async fn finish_local_host_recovery(
        &self,
        _token: &LocalHostSaveRecoveryToken,
    ) -> AppResult<()> {
        Ok(())
    }

    /// Save the host based on the read revisions; create file paths that allow only missing revisions to exist.
    async fn save_host(
        &self,
        host_id: HostId,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost>;

    /// Only the group assignment of existing hosts is modified. No changes are made to the draft version, credentials, or the local environment.
    ///
    /// @author kongweiguang
    async fn move_host_to_group(
        &self,
        _host_id: HostId,
        _group_id: Option<String>,
        _expected_revision: ConfigRevision,
    ) -> AppResult<()> {
        Err(AppError::unsupported("主机分组移动不可用"))
    }

    /// The selected revision is used to delete the single host file. If there is no submission result, it should be reported as “OutcomeUnknown”.
    async fn delete_host(
        &self,
        host_id: &HostId,
        expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedHost>;

    /// Reading groups.toml; for missing files, an empty collection and None revision are returned.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot>;

    /// Create or edit a group, so that the entire file can be protected by versioning and accessed for concurrent modification.
    async fn save_group(
        &self,
        draft: HostGroupDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot>;

    /// In a host-group journal transaction, migrate and delete referenced groups to prevent any empty group IDs from remaining after a crash.
    async fn delete_group_and_reassign(
        &self,
        group_id: String,
        destination_group_id: Option<String>,
        expected_group_revision: ConfigRevision,
        expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt>;

    /// In a host-group journal transaction, all hosts within a group are removed, and the group itself is discarded. The system then returns a collection of credential references that need to be verified.
    ///
    /// @author kongweiguang
    async fn delete_group_and_hosts(
        &self,
        _group_id: String,
        _expected_group_revision: ConfigRevision,
        _expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<DeletedHostGroupSnapshot> {
        Err(AppError::unsupported("级联删除分组内主机不可用"))
    }
}

/// Use cases for shared host/group management; data access and TOML syntax are still handled by the infrastructure.
#[derive(Clone)]
pub struct HostManagementService {
    repository: Arc<dyn HostManagementRepository>,
    credentials: Option<CredentialService>,
    credential_cleanup: Option<Arc<dyn HostCredentialCleanup>>,
    local_environment_resolver: Option<Arc<dyn CredentialResolver>>,
    local_host_gate: Arc<tokio::sync::Mutex<()>>,
    /// The plugin view is enabled after freezing, and it is only used for connecting to the gate. By default, it is assumed that all functions of the test/offline tools are available.
    plugins: Option<Arc<PluginRegistry>>,
}

/// A unified sorting rule for the host list, used together with `HostCatalogSnapshot::from_parts` and memory indexing mechanisms.
///
/// @author kongweiguang
pub fn sort_managed_hosts(hosts: &mut [ManagedHost]) {
    hosts.sort_by(|left, right| {
        left.sort_order
            .cmp(&right.sort_order)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
}

/// The extended host maintains the same visibility ranking as the remote host. Unknown providers continue to contribute to the stable ranking.
///
/// @author kongweiguang
pub fn sort_plugin_hosts(hosts: &mut [PluginHost]) {
    hosts.sort_by(|left, right| {
        left.sort_order
            .cmp(&right.sort_order)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
}

/// The sorting order of the local host remains unchanged despite the addition of new batch entries.
///
/// @author kongweiguang
pub fn sort_local_hosts(hosts: &mut [ManagedLocalHost]) {
    hosts.sort_by(|left, right| {
        left.sort_order
            .cmp(&right.sort_order)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
}

impl HostManagementService {
    /// Read-only use cases do not automatically include credential writing, to prevent testing or read-only scenarios from accessing the Vault.
    ///
    /// @author kongweiguang
    pub fn new(repository: Arc<dyn HostManagementRepository>) -> Self {
        Self {
            repository,
            credentials: None,
            credential_cleanup: None,
            local_environment_resolver: None,
            local_host_gate: Arc::new(tokio::sync::Mutex::new(())),
            plugins: None,
        }
    }

    /// By default, test paths that can be injected into the Vault are retained. Production configuration files, on the other hand, contain separate ports for atomic cleanup purposes.
    ///
    /// @author kongweiguang
    pub fn with_credentials(
        repository: Arc<dyn HostManagementRepository>,
        credentials: CredentialService,
    ) -> Self {
        Self {
            repository,
            credentials: Some(credentials),
            credential_cleanup: None,
            local_environment_resolver: None,
            local_host_gate: Arc::new(tokio::sync::Mutex::new(())),
            plugins: None,
        }
    }

    /// The combined root injection freeze feature enables shared snapshots between the host and the protocol gate. This allows both the host and the protocol gate to use the same plugin startup/shutdown snapshot.
    ///
    /// By default, queries are allowed even when no data is injected, ensuring that a large number
    /// of test scenarios and offline tools can be executed without the need for any plugin systems.
    /// However, in production environments, certain values must be injected explicitly; otherwise,
    /// even after disabling plugins like SSH/SFTP, new connections can still be established.
    ///
    /// @author kongweiguang
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// After mapping the connection protocols to the host configuration types, query the frozen/enabled views.
    ///
    /// Disabling only affects newly established connections: Existing host configurations and
    /// ongoing sessions will continue to be retained, avoiding the misconception that the status
    /// change is due to data deletion. If no changes are made to the registry, the original
    /// behavior is maintained, returning true.
    ///
    /// @author kongweiguang
    pub fn protocol_enabled(&self, protocol: RemoteProtocol) -> bool {
        let Some(plugins) = &self.plugins else {
            return true;
        };
        let configuration_type = match protocol {
            RemoteProtocol::Ssh => "ssh",
            RemoteProtocol::Sftp => "sftp",
            RemoteProtocol::Telnet => "telnet",
            RemoteProtocol::Serial => "serial",
            RemoteProtocol::Rdp => "rdp",
        };
        plugins.host_type_enabled(configuration_type)
    }

    /// Determine the host contributions based on the provided provider and type information. Then, check whether the associated unit is enabled.
    ///
    /// It also compares the `provider` and `type` values to prevent incorrect activation when
    /// external plugins reuse built-in type keys. If no value is injected into the registry, it is
    /// still considered available, allowing for lightweight configuration in testing and offline
    /// scenarios.
    ///
    /// @author kongweiguang
    pub fn plugin_host_enabled(&self, host: &PluginHost) -> bool {
        match &self.plugins {
            Some(plugins) => plugins.host_type_enabled_for(&host.provider_id, &host.type_id),
            None => true,
        }
    }

    /// Production storage systems and Vault must share the same lock domain, to avoid conflicts between configuration updates and ciphertext deletion operations.
    ///
    /// @author kongweiguang
    pub fn with_credential_cleanup(mut self, cleanup: Arc<dyn HostCredentialCleanup>) -> Self {
        self.credential_cleanup = Some(cleanup);
        self
    }

    /// The local environment and the host use the same vault resolver for sharing credentials. This means that directory access still doesn’t require any contact with secrets.
    ///
    /// @author kongweiguang
    pub fn with_local_environment_resolver(
        mut self,
        resolver: Arc<dyn CredentialResolver>,
    ) -> Self {
        self.local_environment_resolver = Some(resolver);
        self
    }

    /// Determine whether the current service is equipped with a Vault parser, afin that the UI can distinguish between production decryption scenarios and those that do not require the use of a Vault.
    ///
    /// @author kongweiguang
    pub fn can_resolve_credentials(&self) -> bool {
        self.local_environment_resolver.is_some()
    }

    /// When editing an existing host, decrypt the saved password, private key text, and password based on the current snapshot of the host for form display purposes.
    ///
    /// Hosts that have no credentials associated with them will directly return an empty snapshot,
    /// without touching the Vault. All plaintext data is encapsulated within `Zeroizing`, and is
    /// immediately cleared by the caller when the form is closed or replaced.
    ///
    /// @author kongweiguang
    pub async fn load_editable_credentials(
        &self,
        host: &ManagedHost,
        cancel: &CancellationToken,
    ) -> AppResult<EditableHostCredentials> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("凭据读取已取消"));
        }
        let target_password_ref = match host.authentication.as_ref() {
            Some(SshAuthentication::Password { secret }) => Some(secret),
            _ => None,
        };
        let (target_private_key_ref, target_passphrase_ref) = match host.authentication.as_ref() {
            Some(SshAuthentication::PrivateKey {
                secret, passphrase, ..
            }) => (secret.as_ref(), passphrase.as_ref()),
            _ => (None, None),
        };
        let rdp_password_ref = host.rdp_password.as_ref();
        let proxy_password_ref = host
            .route
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.password.as_ref());
        let jump_password_refs = host
            .route
            .jump_hosts
            .iter()
            .enumerate()
            .filter_map(|(index, jump)| match jump.authentication.as_ref() {
                Some(SshAuthentication::Password { secret }) => Some((index, secret)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let jump_passphrase_refs = host
            .route
            .jump_hosts
            .iter()
            .enumerate()
            .filter_map(|(index, jump)| match jump.authentication.as_ref() {
                Some(SshAuthentication::PrivateKey {
                    passphrase: Some(passphrase),
                    ..
                }) => Some((index, passphrase)),
                _ => None,
            })
            .collect::<Vec<_>>();

        if target_password_ref.is_none()
            && target_private_key_ref.is_none()
            && target_passphrase_ref.is_none()
            && rdp_password_ref.is_none()
            && proxy_password_ref.is_none()
            && jump_password_refs.is_empty()
            && jump_passphrase_refs.is_empty()
        {
            return Ok(EditableHostCredentials::default());
        }

        let resolver = self
            .local_environment_resolver
            .as_ref()
            .ok_or_else(|| AppError::unsupported("凭据解密不可用"))?;
        let mut credentials = EditableHostCredentials::default();

        if let Some(reference) = target_password_ref {
            credentials.target_password =
                Some(resolve_password_secret(resolver.as_ref(), reference, cancel).await?);
        }
        if let Some(reference) = target_private_key_ref {
            credentials.target_private_key =
                Some(resolve_private_key_secret(resolver.as_ref(), reference, cancel).await?);
        }
        if let Some(reference) = target_passphrase_ref {
            credentials.target_passphrase =
                Some(resolve_passphrase_secret(resolver.as_ref(), reference, cancel).await?);
        }
        if let Some(reference) = rdp_password_ref {
            credentials.rdp_password =
                Some(resolve_password_secret(resolver.as_ref(), reference, cancel).await?);
        }
        if let Some(reference) = proxy_password_ref {
            credentials.proxy_password =
                Some(resolve_password_secret(resolver.as_ref(), reference, cancel).await?);
        }
        for (index, reference) in jump_password_refs {
            credentials.jump_passwords.insert(
                index,
                resolve_password_secret(resolver.as_ref(), reference, cancel).await?,
            );
        }
        for (index, reference) in jump_passphrase_refs {
            credentials.jump_passphrases.insert(
                index,
                resolve_passphrase_secret(resolver.as_ref(), reference, cancel).await?,
            );
        }

        Ok(credentials)
    }

    /// Return a stable, pre-sorted view of the host directory, with no clones involved. If the directory is damaged, an error will be reported by the caller, rather than only some operations being successful.
    ///
    /// @author kongweiguang
    pub async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        self.repository.list_hosts().await
    }

    /// Obtain the required remote, extended, and local host pre-sorted zero-clone snapshots for the sidebar at once.
    ///
    /// @author kongweiguang
    pub async fn list_catalog(&self) -> AppResult<Arc<HostCatalogSnapshot>> {
        self.repository.list_catalog().await
    }

    /// Before editing, refresh each host by using its stable ID. This ensures that the host is updated safely after any changes are made to the external files.
    pub async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        self.repository.load_host(host_id).await
    }

    /// The extended host list is sorted based on the existing directories. The “Zero Clones” view also returns results, including those unavailable providers that retain their original status.
    ///
    /// @author kongweiguang
    pub async fn list_plugin_hosts(&self) -> AppResult<Arc<[PluginHost]>> {
        self.repository.list_plugin_hosts().await
    }

    /// Reread the instructions before execution to ensure that any changes to external configurations are not overwritten by previous settings.
    pub async fn load_plugin_host(&self, host_id: &HostId) -> AppResult<Option<PluginHost>> {
        self.repository.load_plugin_host(host_id).await
    }

    /// Public fields and groups are first checked at the use case level. The configuration of codec and the final CAS are handled by the storage system.
    pub async fn save_plugin_host(
        &self,
        mut draft: PluginHostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<PluginHost> {
        if !valid_host_type_id(&draft.provider_id)
            || !valid_host_type_id(&draft.type_id)
            || draft.provider_id == "kerminal"
            || draft.configuration_version == 0
            || draft.name.trim().is_empty()
            || draft.name.chars().any(char::is_control)
        {
            return Err(AppError::invalid("插件主机字段无效"));
        }
        draft.name = draft.name.trim().to_owned();
        let host_id = draft.id.take().unwrap_or_default();
        if ConfigDocumentPath::Host(host_id.as_str().to_owned())
            .relative_path()
            .is_err()
        {
            return Err(AppError::invalid("主机标识不能用于配置文件名"));
        }
        if let Some(group_id) = draft.group_id.as_deref() {
            let groups = self.repository.load_groups().await?;
            if !groups.groups.iter().any(|group| group.id == group_id) {
                return Err(AppError::not_found("主机所属分组不存在"));
            }
        }
        self.repository.ensure_host_writable().await?;
        self.repository
            .save_plugin_host(host_id, draft, expected_revision)
            .await
    }

    /// Secure replication only reuses non-secret connections and display options. It also copies the default values of valid hosts to prevent any unexpected changes in operating habits.
    ///
    /// @author kongweiguang
    pub async fn draft_for_copy(&self, source_id: &HostId, name: String) -> AppResult<HostDraft> {
        let source = self
            .repository
            .load_host(source_id)
            .await?
            .ok_or_else(|| AppError::not_found("待复制的主机不存在"))?;
        let mut route = source.route;
        if let Some(proxy) = route.proxy.as_mut() {
            proxy.password = None;
        }
        for jump in &mut route.jump_hosts {
            jump.authentication = authentication_without_credentials(jump.authentication.take());
        }
        Ok(HostDraft {
            id: None,
            group_id: source.group_id,
            name,
            note: source.note,
            protocol: source.protocol,
            endpoint: source.endpoint,
            authentication: authentication_without_credentials(source.authentication),
            authentication_mode: source.authentication_mode,
            rdp_password: None,
            route,
            serial: source.serial,
            tags: source.tags,
            sort_order: source.sort_order,
            connect_timeout_ms: source.connect_timeout_ms,
            keepalive_interval_ms: source.keepalive_interval_ms,
            terminal_options: source.terminal_options,
            sftp_options: source.sftp_options,
            rdp_display: source.rdp_display,
        })
    }

    /// Only after the deletion of the host files is confirmed can we check and clean up any references to those files. In cases where the results are uncertain, the vault should never be touched at all.
    pub async fn delete_host(
        &self,
        host_id: &HostId,
        expected_revision: &ConfigRevision,
    ) -> AppResult<HostDeletionReceipt> {
        self.repository.ensure_host_writable().await?;
        let deleted = self
            .repository
            .delete_host(host_id, expected_revision)
            .await?;
        let references = collect_host_references(&deleted);
        let cleanup = if references.is_empty() {
            CredentialCleanupStatus::Complete
        } else if let Some(credentials) = self.credentials.as_ref() {
            self.cleanup_old(credentials, &references, &std::collections::HashSet::new())
                .await
        } else {
            CredentialCleanupStatus::Deferred {
                remaining: references.len(),
            }
        };
        Ok(HostDeletionReceipt {
            credential_cleanup: cleanup,
        })
    }

    /// First, normalize the remarks and protocol specifications. Then, verify and execute the host CAS process. Ensure that the SFTP-only configuration is consistent with the actual operating conditions.
    ///
    /// @author kongweiguang
    pub async fn save_host(
        &self,
        mut draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        draft.note = normalize_host_note(draft.note);
        normalize_protocol_host_options(&mut draft);
        validate_host_draft(&draft)?;
        // Creating a new form allows for the assignment of stable IDs in advance, enabling the secret to be stored in the vault referenced by that ID.
        let host_id = draft.id.take().unwrap_or_default();
        if kerminal_domain::preferences::ConfigDocumentPath::Host(host_id.as_str().to_owned())
            .relative_path()
            .is_err()
        {
            return Err(AppError::invalid("主机标识不能用于配置文件名"));
        }

        if let Some(group_id) = draft.group_id.as_deref() {
            let groups = self.repository.load_groups().await?;
            if !groups.groups.iter().any(|group| group.id == group_id) {
                return Err(AppError::not_found("主机所属分组不存在"));
            }
        }
        validate_proxy_credential_association(&draft)?;

        self.repository
            .save_host(host_id, draft, expected_revision)
            .await
    }

    /// Only those existing remote or local hosts that are part of a specified group will be moved there. “None” indicates that no group is assigned to these hosts, and the final CAS value will be determined by the storage system.
    ///
    /// @author kongweiguang
    pub async fn move_host_to_group(
        &self,
        host_id: HostId,
        group_id: Option<String>,
        expected_revision: ConfigRevision,
    ) -> AppResult<()> {
        self.repository
            .move_host_to_group(host_id, group_id, expected_revision)
            .await
    }

    /// Supports returning errors in a way that is compatible with older callers. Unknown results will still be returned as “OutcomeUnknown”. However, older APIs do not provide a mechanism for retrieving recovery tokens.
    ///
    /// @author kongweiguang
    pub async fn save_host_with_credentials(
        &self,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
        changes: Vec<HostCredentialChange>,
        cancel: CancellationToken,
    ) -> AppResult<HostSaveReceipt> {
        match self
            .save_host_with_credentials_recoverable(draft, expected_revision, changes, cancel)
            .await?
        {
            RecoverableHostSaveOutcome::Saved(receipt) => Ok(*receipt),
            RecoverableHostSaveOutcome::OutcomeUnknown { error, .. } => Err(error),
        }
    }

    /// After normalizing the remarks and protocol capabilities, recheck and write the gate information, and execute the credentials CAS; for unknown results, retain the explicit read-back materials.
    ///
    /// @author kongweiguang
    pub async fn save_host_with_credentials_recoverable(
        &self,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
        changes: Vec<HostCredentialChange>,
        cancel: CancellationToken,
    ) -> AppResult<RecoverableHostSaveOutcome> {
        let credentials = self
            .credentials
            .as_ref()
            .ok_or_else(|| AppError::unsupported("连接凭据保存不可用"))?;
        let mut draft = draft;
        let host_id = draft.id.clone().unwrap_or_default();
        draft.id = Some(host_id.clone());
        draft.note = normalize_host_note(draft.note);
        normalize_protocol_host_options(&mut draft);
        validate_host_draft(&draft)?;
        if kerminal_domain::preferences::ConfigDocumentPath::Host(host_id.as_str().to_owned())
            .relative_path()
            .is_err()
        {
            return Err(AppError::invalid("主机标识不能用于配置文件名"));
        }
        if let Some(group_id) = draft.group_id.as_deref() {
            let groups = self.repository.load_groups().await?;
            if !groups.groups.iter().any(|group| group.id == group_id) {
                return Err(AppError::not_found("主机所属分组不存在"));
            }
        }
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("主机保存已取消"));
        }

        let existing = self.repository.load_host(&host_id).await?;
        match (expected_revision.as_ref(), existing.as_ref()) {
            (None, None) => {}
            (Some(expected), Some(current)) if expected == &current.revision => {}
            _ => return Err(AppError::conflict("主机已发生变化，请重新读取后再保存")),
        }
        let old_references = existing
            .as_ref()
            .map(collect_host_references)
            .unwrap_or_default();
        let old_reference_candidates = old_references
            .iter()
            .cloned()
            .map(CredentialRef::new)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AppError::invalid("主机现有凭据引用格式无效"))?;
        let mut seen = std::collections::HashSet::new();
        if changes.iter().any(|change| !seen.insert(change.slot())) {
            return Err(AppError::invalid("同一凭据字段不能在一次保存中重复修改"));
        }
        if changes.iter().any(|change| {
            matches!(
                change,
                HostCredentialChange::Replace {
                    slot: HostCredentialSlot::ProxyPassword,
                    ..
                }
            ) && draft
                .route
                .proxy
                .as_ref()
                .is_some_and(|proxy| proxy.endpoint.username.trim().is_empty())
        }) {
            return Err(AppError::invalid("代理密码必须绑定有效的代理用户名"));
        }
        let plans = changes
            .iter()
            .map(|change| credential_components(&draft, change.slot()))
            .collect::<AppResult<Vec<_>>>()?;

        // First, reject any known read-only recovery states to avoid unnecessary sealing of credentials. Finally, the decision remains up to the host CAS for final approval.
        self.repository.ensure_host_writable().await?;

        let baseline_revision = expected_revision.clone();
        let mut created = Vec::new();
        for (change, (kind, material, scope)) in changes.into_iter().zip(plans) {
            if cancel.is_cancelled() {
                self.remove_unpublished(credentials, &host_id, &created)
                    .await;
                return Err(AppError::cancelled("主机保存已取消"));
            }
            let slot = change.slot();
            match change {
                HostCredentialChange::Replace { secret, .. } => {
                    let scope = unique_scope(&scope)?;
                    let attempted_reference = match CredentialReference::new(
                        kind.clone(),
                        host_id.clone(),
                        scope.clone(),
                        material,
                    ) {
                        Ok(reference) => reference.reference().clone(),
                        Err(_) => {
                            self.remove_unpublished(credentials, &host_id, &created)
                                .await;
                            return Err(AppError::invalid("凭据引用参数无效"));
                        }
                    };
                    let reference = match credentials
                        .save(SaveCredentialRequest {
                            kind,
                            host_id: host_id.clone(),
                            scope,
                            material,
                            secret,
                        })
                        .await
                    {
                        Ok(reference) => reference,
                        Err(error) => {
                            if error.public_code() == crate::error::PublicErrorCode::OutcomeUnknown
                            {
                                created.push(HostCredentialReceipt {
                                    slot,
                                    reference: attempted_reference,
                                });
                                return Ok(RecoverableHostSaveOutcome::OutcomeUnknown {
                                    error,
                                    recovery: HostSaveRecoveryToken {
                                        host_id,
                                        baseline_revision,
                                        created,
                                        old_references: old_reference_candidates,
                                    },
                                });
                            }
                            self.remove_unpublished(credentials, &host_id, &created)
                                .await;
                            return Err(error);
                        }
                    };
                    if let Err(error) =
                        apply_credential_reference(&mut draft, slot, Some(reference.clone()))
                    {
                        self.remove_unpublished(credentials, &host_id, &created)
                            .await;
                        let current = [HostCredentialReceipt { slot, reference }];
                        self.remove_unpublished(credentials, &host_id, &current)
                            .await;
                        return Err(error);
                    }
                    created.push(HostCredentialReceipt { slot, reference });
                }
                HostCredentialChange::Clear { .. } => {
                    if let Err(error) = apply_credential_reference(&mut draft, slot, None) {
                        self.remove_unpublished(credentials, &host_id, &created)
                            .await;
                        return Err(error);
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            self.remove_unpublished(credentials, &host_id, &created)
                .await;
            return Err(AppError::cancelled("主机保存已取消"));
        }
        if let Err(error) = validate_proxy_credential_association(&draft) {
            self.remove_unpublished(credentials, &host_id, &created)
                .await;
            return Err(error);
        }
        let saved = match self
            .repository
            .save_host(host_id.clone(), draft, expected_revision)
            .await
        {
            Ok(saved) => saved,
            Err(error) => {
                if error.public_code() == crate::error::PublicErrorCode::OutcomeUnknown {
                    return Ok(RecoverableHostSaveOutcome::OutcomeUnknown {
                        error,
                        recovery: HostSaveRecoveryToken {
                            host_id,
                            baseline_revision,
                            created,
                            old_references: old_reference_candidates,
                        },
                    });
                }
                self.remove_unpublished(credentials, &host_id, &created)
                    .await;
                return Err(error);
            }
        };
        let references = collect_host_references(&saved);
        let cleanup = self
            .cleanup_old(credentials, &old_references, &references)
            .await;
        Ok(RecoverableHostSaveOutcome::Saved(Box::new(
            HostSaveReceipt {
                host: saved,
                credentials: created,
                cleanup,
            },
        )))
    }

    /// It is called only after the caller completes the explicit read-back of the same HostId. In this use case, it reads again and scans all references before clearing the candidates.
    ///
    /// @author kongweiguang
    pub async fn recover_unknown_host_save(
        &self,
        recovery: &HostSaveRecoveryToken,
    ) -> AppResult<CredentialCleanupStatus> {
        let credentials = self
            .credentials
            .as_ref()
            .ok_or_else(|| AppError::unsupported("连接凭据保存不可用"))?;
        let _readback = self.repository.load_host(&recovery.host_id).await?;

        let mut candidates = recovery.old_references.clone();
        candidates.extend(
            recovery
                .created
                .iter()
                .map(|credential| credential.reference.clone()),
        );
        Ok(self
            .cleanup_unreferenced_references(credentials, &recovery.host_id, &candidates)
            .await)
    }

    /// Try to clean up the current ref among the known unpublished failed paths. For unknown results, it is necessary to proceed with the explicit recovery use case that involves retaining tokens.
    ///
    /// @author kongweiguang
    async fn remove_unpublished(
        &self,
        credentials: &CredentialService,
        host_id: &HostId,
        created: &[HostCredentialReceipt],
    ) -> CredentialCleanupStatus {
        if created.is_empty() {
            return CredentialCleanupStatus::Complete;
        }
        let references = created
            .iter()
            .map(|credential| credential.reference.clone())
            .collect::<Vec<_>>();
        self.cleanup_unreferenced_references(credentials, host_id, &references)
            .await
    }

    /// First, read all the candidates referenced by the host. Then, only those candidates created or replaced during this process will be removed. If it’s uncertain whether a candidate should be read or removed, then report it as “Deferred”.
    ///
    /// @author kongweiguang
    async fn cleanup_unreferenced_references(
        &self,
        credentials: &CredentialService,
        host_id: &HostId,
        candidates: &[CredentialRef],
    ) -> CredentialCleanupStatus {
        let mut unique = std::collections::HashSet::new();
        let candidates = candidates
            .iter()
            .filter(|reference| unique.insert(reference.as_str().to_owned()))
            .cloned()
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return CredentialCleanupStatus::Complete;
        }
        let mut remaining = 0;
        let mut valid = Vec::new();
        for reference in candidates {
            let belongs_to_host = CredentialReference::parse(reference.clone())
                .is_ok_and(|parsed| parsed.host_id() == host_id);
            if !belongs_to_host {
                remaining += 1;
            } else {
                valid.push(reference);
            }
        }
        let cleanup = self
            .cleanup_credential_candidates(
                credentials,
                &valid,
                ReferencedCredentialBehavior::Preserve,
            )
            .await;
        add_deferred(cleanup, remaining)
    }

    /// After the CAS submission is completed, it is confirmed that all host references have been covered. In case of any failures due to unknown plugins or read operations, old credentials will be retained.
    ///
    /// @author kongweiguang
    async fn cleanup_old(
        &self,
        credentials: &CredentialService,
        old: &std::collections::HashSet<String>,
        current: &std::collections::HashSet<String>,
    ) -> CredentialCleanupStatus {
        let obsolete = old.difference(current).cloned().collect::<Vec<_>>();
        if obsolete.is_empty() {
            return CredentialCleanupStatus::Complete;
        }
        let mut remaining = 0;
        let mut valid = Vec::new();
        for reference in obsolete {
            let Ok(reference) = CredentialRef::new(reference) else {
                remaining += 1;
                continue;
            };
            if CredentialReference::parse(reference.clone()).is_err() {
                remaining += 1;
            } else {
                valid.push(reference);
            }
        }
        let cleanup = self
            .cleanup_credential_candidates(credentials, &valid, ReferencedCredentialBehavior::Defer)
            .await;
        add_deferred(cleanup, remaining)
    }

    /// Atomic ports are used for production purposes; memory and fault injection resources are stored under separate vault paths, allowing verification of failure propagation.
    ///
    /// @author kongweiguang
    async fn cleanup_credential_candidates(
        &self,
        credentials: &CredentialService,
        candidates: &[CredentialRef],
        behavior: ReferencedCredentialBehavior,
    ) -> CredentialCleanupStatus {
        if candidates.is_empty() {
            return CredentialCleanupStatus::Complete;
        }
        if let Some(cleanup) = self.credential_cleanup.as_ref() {
            return cleanup.cleanup(candidates, behavior).await.unwrap_or(
                CredentialCleanupStatus::Deferred {
                    remaining: candidates.len(),
                },
            );
        }
        let referenced = match self.repository.credential_reference_coverage().await {
            Ok(coverage) => coverage.into_reference_set(),
            Err(_) => None,
        };
        let Some(referenced) = referenced else {
            return CredentialCleanupStatus::Deferred {
                remaining: candidates.len(),
            };
        };
        let mut remaining = 0;
        for reference in candidates {
            if referenced.contains(reference.as_str()) {
                if behavior == ReferencedCredentialBehavior::Defer {
                    remaining += 1;
                }
            } else if credentials.remove(reference).await.is_err() {
                remaining += 1;
            }
        }
        add_deferred(CredentialCleanupStatus::Complete, remaining)
    }

    /// Returns the revisions for both individual groups and entire files, allowing the group windows to be saved using CAS.
    pub async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        self.repository.load_groups().await
    }

    /// Create or rename a group; delete those that are handled separately by individual migration use cases.
    pub async fn save_group(
        &self,
        mut draft: HostGroupDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        let name = draft.name.trim();
        if name.is_empty() || name.chars().any(char::is_control) || name.chars().count() > 64 {
            return Err(AppError::invalid("分组名称必须为 1 到 64 个可见字符"));
        }
        draft.name = name.to_owned();
        if let Some(id) = draft.id.as_deref() {
            if !is_safe_group_id(id) {
                return Err(AppError::invalid("分组标识无效"));
            }
        } else {
            draft.id = Some(Uuid::new_v4().to_string());
        }
        self.repository.ensure_host_writable().await?;
        self.repository.save_group(draft, expected_revision).await
    }

    /// It maintains a complete collection of revisions for both local and remote hosts, ensuring that group transactions are not affected by simultaneous edits.
    ///
    /// @author kongweiguang
    pub async fn delete_group(
        &self,
        group_id: String,
        destination_group_id: Option<String>,
        expected_group_revision: ConfigRevision,
    ) -> AppResult<HostGroupDeletionReceipt> {
        if !is_safe_group_id(&group_id) {
            return Err(AppError::invalid("分组标识无效"));
        }
        if destination_group_id
            .as_deref()
            .is_some_and(|destination| !is_safe_group_id(destination))
        {
            return Err(AppError::invalid("目标分组标识无效"));
        }
        if destination_group_id.as_deref() == Some(group_id.as_str()) {
            return Err(AppError::invalid("删除分组不能将主机迁回同一分组"));
        }

        self.repository.ensure_host_writable().await?;
        let groups = self.repository.load_groups().await?;
        if groups.revision.as_ref() != Some(&expected_group_revision) {
            return Err(AppError::conflict("主机分组已变化，请刷新后再删除"));
        }
        if !groups.groups.iter().any(|group| group.id == group_id) {
            return Err(AppError::not_found("主机分组不存在"));
        }
        if destination_group_id
            .as_ref()
            .is_some_and(|destination| !groups.groups.iter().any(|group| &group.id == destination))
        {
            return Err(AppError::not_found("主机迁移目标分组不存在"));
        }

        let mut expected_hosts = self
            .repository
            .list_hosts()
            .await?
            .iter()
            .map(|host| HostDocumentRevision {
                host_id: host.id.clone(),
                revision: host.revision.clone(),
            })
            .collect::<Vec<_>>();
        expected_hosts.extend(
            self.repository
                .list_local_hosts()
                .await?
                .iter()
                .map(|host| HostDocumentRevision {
                    host_id: host.id.clone(),
                    revision: host.revision.clone(),
                }),
        );
        expected_hosts.extend(
            self.repository
                .list_plugin_hosts()
                .await?
                .iter()
                .map(|host| HostDocumentRevision {
                    host_id: host.id.clone(),
                    revision: host.revision.clone(),
                }),
        );
        self.repository
            .delete_group_and_reassign(
                group_id,
                destination_group_id,
                expected_group_revision,
                expected_hosts,
            )
            .await
    }

    /// After fixing all host revisions, delete the group and all hosts within the group from one
    /// journal transaction. Only after the configuration transaction is confirmed can the vault
    /// credentials that are no longer referenced be cleared.
    ///
    /// @author kongweiguang
    pub async fn delete_group_and_hosts(
        &self,
        group_id: String,
        expected_group_revision: ConfigRevision,
    ) -> AppResult<HostGroupCascadeDeletionReceipt> {
        if !is_safe_group_id(&group_id) {
            return Err(AppError::invalid("分组标识无效"));
        }

        let _gate = self.local_host_gate.lock().await;
        self.repository.ensure_host_writable().await?;
        let groups = self.repository.load_groups().await?;
        if groups.revision.as_ref() != Some(&expected_group_revision) {
            return Err(AppError::conflict("主机分组已变化，请刷新后再删除"));
        }
        if !groups.groups.iter().any(|group| group.id == group_id) {
            return Err(AppError::not_found("主机分组不存在"));
        }

        let catalog = self.repository.list_catalog().await?;
        let mut expected_hosts = catalog
            .hosts
            .iter()
            .map(|host| HostDocumentRevision {
                host_id: host.id.clone(),
                revision: host.revision.clone(),
            })
            .collect::<Vec<_>>();
        expected_hosts.extend(catalog.local_hosts.iter().map(|host| HostDocumentRevision {
            host_id: host.id.clone(),
            revision: host.revision.clone(),
        }));
        expected_hosts.extend(
            catalog
                .plugin_hosts
                .iter()
                .map(|host| HostDocumentRevision {
                    host_id: host.id.clone(),
                    revision: host.revision.clone(),
                }),
        );

        let snapshot = self
            .repository
            .delete_group_and_hosts(group_id, expected_group_revision, expected_hosts)
            .await?;

        let deleted_refs = snapshot
            .deleted_credential_references
            .into_iter()
            .map(|reference| reference.as_str().to_owned())
            .collect::<std::collections::HashSet<_>>();
        let mut credential_cleanup = if deleted_refs.is_empty() {
            CredentialCleanupStatus::Complete
        } else if let Some(credentials) = self.credentials.as_ref() {
            self.cleanup_old(
                credentials,
                &deleted_refs,
                &std::collections::HashSet::new(),
            )
            .await
        } else {
            CredentialCleanupStatus::Deferred {
                remaining: deleted_refs.len(),
            }
        };
        if snapshot.has_unproven_plugin_credentials {
            credential_cleanup = add_deferred(credential_cleanup, 1);
        }

        Ok(HostGroupCascadeDeletionReceipt {
            groups: snapshot.groups,
            deleted_hosts: snapshot.deleted_hosts,
            credential_cleanup,
        })
    }
}

/// Parses password-type credentials from the Vault and verifies the type of data involved, to prevent private keys from being displayed as part of the password input.
///
/// @author kongweiguang
async fn resolve_password_secret(
    resolver: &dyn CredentialResolver,
    reference: &CredentialRef,
    cancel: &CancellationToken,
) -> AppResult<Zeroizing<String>> {
    match resolver.resolve(reference, cancel).await? {
        ResolvedCredential::Password(secret) => Ok(secret),
        _ => Err(AppError::configuration_corrupt("密码凭据材料类型无效")),
    }
}

/// Parses the private key password from the Vault, and verifies the type of material involved. Ensures that the password corresponds accurately to the entries stored in the Vault.
///
/// @author kongweiguang
async fn resolve_passphrase_secret(
    resolver: &dyn CredentialResolver,
    reference: &CredentialRef,
    cancel: &CancellationToken,
) -> AppResult<Zeroizing<String>> {
    match resolver.resolve(reference, cancel).await? {
        ResolvedCredential::KeyPassphrase(secret) => Ok(secret),
        _ => Err(AppError::configuration_corrupt("私钥口令材料类型无效")),
    }
}

/// The private key bytes in the Vault are converted to encoded text in UTF-8 format, so that they can be displayed in multi-line input fields. If the encoding fails, the original bytes will be reset immediately.
///
/// @author kongweiguang
async fn resolve_private_key_secret(
    resolver: &dyn CredentialResolver,
    reference: &CredentialRef,
    cancel: &CancellationToken,
) -> AppResult<Zeroizing<String>> {
    match resolver.resolve(reference, cancel).await? {
        ResolvedCredential::PrivateKey(bytes) => {
            let text = std::str::from_utf8(bytes.as_slice())
                .map(str::to_owned)
                .map_err(|_| AppError::configuration_corrupt("私钥凭据不是有效文本"));
            let mut raw = bytes;
            raw.zeroize();
            text.map(Zeroizing::new)
        }
        _ => Err(AppError::configuration_corrupt("私钥凭据材料类型无效")),
    }
}

/// When performing replication authentication, the mode and key path selected by the user are retained. However, any references to the source hosts are not disclosed.
fn authentication_without_credentials(
    authentication: Option<SshAuthentication>,
) -> Option<SshAuthentication> {
    match authentication {
        Some(SshAuthentication::Password { .. }) => None,
        Some(SshAuthentication::PrivateKey { path, .. }) => Some(SshAuthentication::PrivateKey {
            path,
            secret: None,
            passphrase: None,
        }),
        Some(SshAuthentication::Agent) => Some(SshAuthentication::Agent),
        Some(SshAuthentication::NoAuth) => Some(SshAuthentication::NoAuth),
        None => None,
    }
}

/// The “Hide” option retains the valid historical values. Inactive drafts are set to the default
/// value as specified by the rules, to avoid saving configurations that cannot be redone. The
/// “SFTP-only” option’s state is set to “disabled” unless explicitly specified. The full-screen
/// size of RDP connections is not considered during window validation.
/// @author kongweiguang
fn normalize_protocol_host_options(draft: &mut HostDraft) {
    if draft.protocol == RemoteProtocol::Sftp {
        draft.sftp_options.enabled = true;
    } else if draft.protocol == RemoteProtocol::Ssh
        && !draft.sftp_options.enabled
        && !sftp_options_are_valid(&draft.sftp_options)
    {
        draft.sftp_options = HostSftpOptions {
            enabled: false,
            ..HostSftpOptions::default()
        };
    }
    if draft.protocol == RemoteProtocol::Rdp
        && draft.rdp_display.fullscreen
        && draft.rdp_display.validate_dimensions().is_err()
    {
        draft.rdp_display.width = None;
        draft.rdp_display.height = None;
    } else if draft.protocol != RemoteProtocol::Rdp && draft.rdp_display.validate().is_err() {
        draft.rdp_display = RdpDisplayOptions::default();
    }
    if draft.protocol != RemoteProtocol::Ssh && !terminal_options_are_valid(&draft.terminal_options)
    {
        draft.terminal_options = HostTerminalOptions::default();
    }
}

/// Only the shape of the persistent fields in SFTP is verified. When the SSH file functionality is disabled, this method can be used to determine whether to use the old values or not.
/// @author kongweiguang
fn sftp_options_are_valid(options: &HostSftpOptions) -> bool {
    options.local_start_directory.as_ref().is_none_or(|path| {
        path.to_str().is_some_and(|value| {
            !value.trim().is_empty() && !value.chars().any(char::is_control) && path.is_absolute()
        })
    }) && options
        .remote_start_directory
        .as_deref()
        .is_none_or(valid_remote_start_directory)
        && options
            .concurrency
            .is_none_or(|concurrency| (1..=8).contains(&concurrency))
}

/// The SSH-specific terminal value is only available on SSH-enabled hosts. For hosts using other protocols, this field will be set to empty.
/// @author kongweiguang
fn terminal_options_are_valid(options: &HostTerminalOptions) -> bool {
    options.term.as_ref().is_none_or(|term| {
        !term.trim().is_empty()
            && term.trim() == term
            && term.len() <= 128
            && !term
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
    }) && options
        .initial_working_directory
        .as_ref()
        .is_none_or(|directory| {
            !directory.trim().is_empty() && !directory.chars().any(char::is_control)
        })
}

/// Verifies that the authenticated enumeration variants match the declared authentication mode. This ensures that the same rules are applied both to the target host and the jump server configurations.
///
/// @author kongweiguang
fn authentication_matches_mode(
    mode: HostAuthenticationMode,
    authentication: Option<&SshAuthentication>,
) -> bool {
    matches!(
        (mode, authentication),
        (
            HostAuthenticationMode::Agent,
            None | Some(SshAuthentication::Agent)
        ) | (
            HostAuthenticationMode::Password,
            None | Some(SshAuthentication::Password { .. })
        ) | (
            HostAuthenticationMode::PrivateKey,
            None | Some(SshAuthentication::PrivateKey { .. })
        ) | (
            HostAuthenticationMode::NoAuth,
            None | Some(SshAuthentication::NoAuth)
        )
    )
}

/// Replace the private key or password reference in the private key authentication slot. Ensure that the configuration on the target host matches that of the jump server.
///
/// @author kongweiguang
fn apply_private_key_slot(
    mode: HostAuthenticationMode,
    target: &mut Option<SshAuthentication>,
    replace_key: bool,
    reference: Option<CredentialRef>,
    mismatch_message: &'static str,
) -> AppResult<()> {
    if mode != HostAuthenticationMode::PrivateKey {
        return Err(AppError::invalid("凭据字段与认证模式不匹配"));
    }
    let (path, secret, passphrase) = match target.take() {
        Some(SshAuthentication::PrivateKey {
            path,
            secret,
            passphrase,
        }) => (path, secret, passphrase),
        None => (None, None, None),
        _ => return Err(AppError::invalid(mismatch_message)),
    };
    let (secret, passphrase) = if replace_key {
        (reference, passphrase)
    } else {
        (secret, reference)
    };
    *target = Some(SshAuthentication::PrivateKey {
        path,
        secret,
        passphrase,
    });
    Ok(())
}

/// This is a specialized advanced option for verifying connections and protocols. It helps prevent issues where configurations are saved on one platform, but interpreted differently on another platform due to inconsistent default values.
///
/// @author kongweiguang
fn validate_host_draft(draft: &HostDraft) -> AppResult<()> {
    if draft.name.trim().is_empty()
        || draft.name.chars().any(char::is_control)
        || draft.name.chars().count() > 128
    {
        return Err(AppError::invalid("主机名称必须为 1 到 128 个可见字符"));
    }
    if draft
        .note
        .as_deref()
        .is_some_and(|note| !host_note_is_valid(note))
    {
        return Err(AppError::invalid(
            "主机备注不能超过 4096 个字符或包含不支持的控制字符",
        ));
    }
    if draft.endpoint.host.trim().is_empty()
        || draft.endpoint.host.chars().any(char::is_control)
        || (draft.endpoint.port == 0 && draft.protocol != RemoteProtocol::Serial)
    {
        return Err(AppError::invalid("主机地址不能为空，网络协议需要非零端口"));
    }
    if draft.authentication_mode == HostAuthenticationMode::NoAuth
        && !matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
    {
        return Err(AppError::invalid("只有 SSH 与 SFTP 支持无认证登录"));
    }
    match draft.protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp
            if draft.endpoint.username.trim().is_empty()
                || draft.endpoint.username.chars().any(char::is_control) =>
        {
            return Err(AppError::invalid("此协议需要有效的用户名"));
        }
        RemoteProtocol::Rdp if draft.endpoint.username.chars().any(char::is_control) => {
            return Err(AppError::invalid("RDP 用户名不能包含控制字符"));
        }
        RemoteProtocol::Serial if draft.serial.is_none() => {
            return Err(AppError::invalid("串口连接必须提供完整串口参数"));
        }
        RemoteProtocol::Serial
            if draft.serial.as_ref().is_some_and(|serial| {
                serial.device.to_str().is_none_or(|device| {
                    device.trim() != device || device != draft.endpoint.host.as_str()
                }) || draft.endpoint.port != 0
                    || !draft.endpoint.username.is_empty()
            }) =>
        {
            return Err(AppError::invalid(
                "串口 endpoint 必须由设备路径投影，且不包含网络端口或用户名",
            ));
        }
        RemoteProtocol::Serial
            if draft
                .serial
                .as_ref()
                .is_some_and(|serial| serial.baud_rate == 0) =>
        {
            return Err(AppError::invalid("串口波特率必须大于零"));
        }
        RemoteProtocol::Ssh | RemoteProtocol::Sftp
            if !authentication_matches_mode(
                draft.authentication_mode,
                draft.authentication.as_ref(),
            ) =>
        {
            return Err(AppError::invalid("主机认证模式与凭据字段不匹配"));
        }
        RemoteProtocol::Rdp if draft.authentication.is_some() => {
            return Err(AppError::invalid("RDP 认证不能使用 SSH 凭据字段"));
        }
        RemoteProtocol::Telnet | RemoteProtocol::Serial
            if draft.authentication.is_some() || draft.rdp_password.is_some() =>
        {
            return Err(AppError::invalid("此协议不接受保存的连接凭据"));
        }
        _ => {}
    }
    if !matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
        && (draft.route.proxy.is_some() || !draft.route.jump_hosts.is_empty())
    {
        return Err(AppError::invalid("只有 SSH 与 SFTP 支持代理或跳板路由"));
    }
    if !(1_000..=600_000).contains(&draft.connect_timeout_ms)
        || !draft.connect_timeout_ms.is_multiple_of(1000)
        || draft.keepalive_interval_ms.is_some_and(|interval| {
            !(1_000..=600_000).contains(&interval) || !interval.is_multiple_of(1000)
        })
    {
        return Err(AppError::invalid(
            "SSH 超时和心跳间隔必须在 1 到 600 秒之间",
        ));
    }
    if draft.protocol == RemoteProtocol::Ssh && !terminal_options_are_valid(&draft.terminal_options)
    {
        return Err(AppError::invalid("SSH 终端类型或默认目录无效"));
    }
    if HostSftpOptions::enabled_for(draft.protocol, draft.sftp_options.enabled)
        && !sftp_options_are_valid(&draft.sftp_options)
    {
        return Err(AppError::invalid("SFTP 起始目录或主机并发数无效"));
    }
    if draft.protocol == RemoteProtocol::Rdp {
        draft.rdp_display.validate()?;
    }
    if let Some(proxy) = &draft.route.proxy
        && (proxy.endpoint.host.trim().is_empty()
            || proxy.endpoint.port == 0
            || proxy.endpoint.host.chars().any(char::is_control)
            || proxy.endpoint.username.chars().any(char::is_control))
    {
        return Err(AppError::invalid("代理地址或凭据配置无效"));
    }
    if draft.route.jump_hosts.iter().any(|jump| {
        jump.name.chars().any(char::is_control)
            || jump.endpoint.host.trim().is_empty()
            || jump.endpoint.username.trim().is_empty()
            || jump.endpoint.port == 0
            || !authentication_matches_mode(jump.authentication_mode, jump.authentication.as_ref())
    }) {
        return Err(AppError::invalid("跳板名称、认证模式或连接地址无效"));
    }
    if draft
        .tags
        .iter()
        .any(|tag| tag.chars().any(char::is_control))
    {
        return Err(AppError::invalid("主机标签不能包含控制字符"));
    }
    if draft
        .tags
        .iter()
        .any(|tag| is_reserved_serial_host_tag(tag))
    {
        return Err(AppError::invalid(
            "串口参数必须填写在串口设置中，不能作为主机标签",
        ));
    }
    Ok(())
}

/// It only accepts absolute POSIX directories, and rejects any attempts to navigate through parent directories. This ensures that the default path never becomes another target.
///
/// @author kongweiguang
pub(super) fn valid_remote_start_directory(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|segment| segment != "..")
}

/// Determine whether the host input tag occupies the serial port reserved key, so that use cases and infrastructure adapters can share the same rules.
///
/// @author kongweiguang
pub fn is_reserved_serial_host_tag(tag: &str) -> bool {
    let key = tag.split_once(':').map_or(tag, |(key, _)| key).trim();
    [
        "serial",
        "serial-port",
        "serial-baud",
        "serial-data-bits",
        "serial-stop-bits",
        "serial-parity",
        "serial-flow",
    ]
    .iter()
    .any(|reserved| key.eq_ignore_ascii_case(reserved))
}

/// Only for the final submission state, it is required that the saved proxy password includes both the username. It is also allowed to remove any outdated or invalid references first.
fn validate_proxy_credential_association(draft: &HostDraft) -> AppResult<()> {
    if draft
        .route
        .proxy
        .as_ref()
        .is_some_and(|proxy| proxy.password.is_some() && proxy.endpoint.username.trim().is_empty())
    {
        return Err(AppError::invalid("代理密码必须绑定有效的代理用户名"));
    }
    Ok(())
}

/// Limit the set of stable ID characters used in group files, to prevent issues where the UI cannot safely map the TOML structure after creation.
fn is_safe_group_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

impl HostCredentialChange {
    /// Expose the slot where this change occurred, ensuring that the combination of use cases completes uniqueness and protocol verification before writing to the vault.
    fn slot(&self) -> HostCredentialSlot {
        match self {
            Self::Replace { slot, .. } | Self::Clear { slot } => *slot,
        }
    }
}

/// The compatibility of the ref component is determined based on the agreement, authentication mode, and routing location. The proxy password is managed at the host-level scope.
fn credential_components(
    draft: &HostDraft,
    slot: HostCredentialSlot,
) -> AppResult<(CredentialKind, CredentialMaterial, String)> {
    if slot == HostCredentialSlot::ProxyPassword {
        if !matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
            || draft.route.proxy.is_none()
        {
            return Err(AppError::invalid("代理凭据字段与连接路由不匹配"));
        }
        return Ok((
            CredentialKind::parse("proxy-host").map_err(|_| AppError::invalid("凭据类型无效"))?,
            CredentialMaterial::Password,
            "proxy".to_owned(),
        ));
    }
    let (kind, material, base_scope, mode) = match slot {
        HostCredentialSlot::TargetPassword => (
            "ssh-host",
            CredentialMaterial::Password,
            "target".to_owned(),
            draft.authentication_mode,
        ),
        HostCredentialSlot::TargetPrivateKey => (
            "ssh-host",
            CredentialMaterial::PrivateKey,
            "target".to_owned(),
            draft.authentication_mode,
        ),
        HostCredentialSlot::TargetKeyPassphrase => (
            "ssh-host",
            CredentialMaterial::KeyPassphrase,
            "target".to_owned(),
            draft.authentication_mode,
        ),
        HostCredentialSlot::RdpPassword => (
            "rdp-host",
            CredentialMaterial::Password,
            "target".to_owned(),
            HostAuthenticationMode::Password,
        ),
        HostCredentialSlot::ProxyPassword => unreachable!("handled before ordinary auth mapping"),
        HostCredentialSlot::JumpPassword(index) => {
            jump_credential_components(draft, index, CredentialMaterial::Password)?
        }
        HostCredentialSlot::JumpPrivateKey(index) => {
            jump_credential_components(draft, index, CredentialMaterial::PrivateKey)?
        }
        HostCredentialSlot::JumpKeyPassphrase(index) => {
            jump_credential_components(draft, index, CredentialMaterial::KeyPassphrase)?
        }
    };
    let valid_target = match slot {
        HostCredentialSlot::RdpPassword => draft.protocol == RemoteProtocol::Rdp,
        HostCredentialSlot::JumpPassword(_)
        | HostCredentialSlot::JumpPrivateKey(_)
        | HostCredentialSlot::JumpKeyPassphrase(_) => {
            matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
        }
        _ => matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp),
    };
    if !valid_target {
        return Err(AppError::invalid("凭据字段与连接协议不匹配"));
    }
    let mode_matches = match material {
        CredentialMaterial::Password => mode == HostAuthenticationMode::Password,
        CredentialMaterial::PrivateKey | CredentialMaterial::KeyPassphrase => {
            mode == HostAuthenticationMode::PrivateKey
        }
    };
    if !mode_matches {
        return Err(AppError::invalid("凭据字段与认证模式不匹配"));
    }
    let kind = CredentialKind::parse(kind).map_err(|_| AppError::invalid("凭据类型无效"))?;
    Ok((kind, material, base_scope))
}

/// Read the authentication information for the target jump server, and bind it to the jump-N scope. This helps prevent errors in credentials during UI sequence adjustments.
fn jump_credential_components(
    draft: &HostDraft,
    index: usize,
    material: CredentialMaterial,
) -> AppResult<(
    &'static str,
    CredentialMaterial,
    String,
    HostAuthenticationMode,
)> {
    let jump = draft
        .route
        .jump_hosts
        .get(index)
        .ok_or_else(|| AppError::not_found("凭据所属跳板不存在"))?;
    Ok((
        "jump-host",
        material,
        format!("jump-{index}"),
        jump.authentication_mode,
    ))
}

/// Each time there is a replacement, it’s necessary to generate a unique scope that is compatible with the existing format. This ensures that any CAS failures won’t cause the existing ciphertext references to be overwritten.
fn unique_scope(base_scope: &str) -> AppResult<CredentialScope> {
    CredentialScope::parse(&format!("{base_scope}-{}", Uuid::new_v4().simple()))
        .map_err(|_| AppError::invalid("无法生成凭据引用作用域"))
}

/// Apply the new reference or cleanup operations to the target, proxy, or jumpbox drafts. The unmodified key paths/passphrases remain unchanged.
fn apply_credential_reference(
    draft: &mut HostDraft,
    slot: HostCredentialSlot,
    reference: Option<CredentialRef>,
) -> AppResult<()> {
    match slot {
        HostCredentialSlot::RdpPassword => draft.rdp_password = reference,
        HostCredentialSlot::ProxyPassword => {
            let proxy = draft
                .route
                .proxy
                .as_mut()
                .ok_or_else(|| AppError::invalid("代理凭据字段与连接路由不匹配"))?;
            proxy.password = reference;
        }
        HostCredentialSlot::TargetPassword => {
            // The target credential slot must match the current authentication mode. This ensures that NoAuth/Agent modes are not used to store passwords.
            if draft.authentication_mode != HostAuthenticationMode::Password {
                return Err(AppError::invalid("凭据字段与认证模式不匹配"));
            }
            draft.authentication = reference.map(|secret| SshAuthentication::Password { secret });
        }
        HostCredentialSlot::TargetPrivateKey | HostCredentialSlot::TargetKeyPassphrase => {
            apply_private_key_slot(
                draft.authentication_mode,
                &mut draft.authentication,
                slot == HostCredentialSlot::TargetPrivateKey,
                reference,
                "私钥凭据字段与认证模式不匹配",
            )?;
        }
        HostCredentialSlot::JumpPassword(index)
        | HostCredentialSlot::JumpPrivateKey(index)
        | HostCredentialSlot::JumpKeyPassphrase(index) => {
            let jump = draft
                .route
                .jump_hosts
                .get_mut(index)
                .ok_or_else(|| AppError::not_found("凭据所属跳板不存在"))?;
            if slot == HostCredentialSlot::JumpPassword(index) {
                // The jumpstart password also only allows writing in the Password format. This prevents NoAuth from retaining references to old credentials.
                if jump.authentication_mode != HostAuthenticationMode::Password {
                    return Err(AppError::invalid("凭据字段与认证模式不匹配"));
                }
                jump.authentication =
                    reference.map(|secret| SshAuthentication::Password { secret });
            } else {
                apply_private_key_slot(
                    jump.authentication_mode,
                    &mut jump.authentication,
                    slot == HostCredentialSlot::JumpPrivateKey(index),
                    reference,
                    "跳板私钥凭据字段与认证模式不匹配",
                )?;
            }
        }
    }
    Ok(())
}

/// Publicly collect all vault references associated with each parsed remote host. This allows the infrastructure to reuse the same references after cascading deletions.
///
/// @author kongweiguang
pub fn collect_managed_host_credential_references(host: &ManagedHost) -> Vec<CredentialRef> {
    collect_host_references(host)
        .into_iter()
        .filter_map(|reference| CredentialRef::new(reference).ok())
        .collect()
}

/// Collect all vault references related to hosts and routes. During cleanup, use full directory scanning to ensure that no shared references are lost.
fn collect_host_references(host: &ManagedHost) -> std::collections::HashSet<String> {
    let mut references = std::collections::HashSet::new();
    add_authentication_references(&mut references, &host.authentication);
    references.extend(
        host.rdp_password
            .iter()
            .map(|reference| reference.as_str().to_owned()),
    );
    references.extend(host.route.proxy.iter().filter_map(|proxy| {
        proxy
            .password
            .as_ref()
            .map(|reference| reference.as_str().to_owned())
    }));
    for jump in &host.route.jump_hosts {
        add_authentication_references(&mut references, &jump.authentication);
    }
    references
}

/// Add the opaque vault ref from a single authentication value to the collection, to prevent closures from occupying variable borrows for too long.
fn add_authentication_references(
    references: &mut std::collections::HashSet<String>,
    authentication: &Option<SshAuthentication>,
) {
    match authentication {
        Some(SshAuthentication::Password { secret }) => {
            references.insert(secret.as_str().to_owned());
        }
        Some(SshAuthentication::PrivateKey {
            secret, passphrase, ..
        }) => {
            references.extend(secret.iter().map(|reference| reference.as_str().to_owned()));
            references.extend(
                passphrase
                    .iter()
                    .map(|reference| reference.as_str().to_owned()),
            );
        }
        Some(SshAuthentication::Agent) | Some(SshAuthentication::NoAuth) | None => {}
    }
}

//! The type of contract for synchronizing end-to-end encryption configuration, masking credentials, and verification rules.
//!
//! All remote connection configurations are verified using a strongly typed model. Secrets and
//! synchronization passwords are stored in zeroized containers, and are masked in the `Debug`
//! output to prevent secrets from being disclosed through logs, snapshots, or interface
//! diagnostics.
//!
//! @author kongweiguang

use std::fmt;

use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

use crate::{AppError, AppResult};

/// Default prefix for WebDAV remote directories.
pub const DEFAULT_WEBDAV_REMOTE_PATH: &str = "/kerminal-sync";
/// The default storage object prefix is compatible with S3 standards.
pub const DEFAULT_S3_PREFIX: &str = "kerminal-sync";
/// Default S3 Region (compatible with Cloudflare R2 and self-built MinIO storage systems).
pub const DEFAULT_S3_REGION: &str = "auto";
/// Default automatic synchronization check interval (in minutes).
pub const DEFAULT_SYNC_INTERVAL_MINUTES: u32 = 15;
/// The minimum interval for automatic synchronization checks, in minutes.
pub const MIN_SYNC_INTERVAL_MINUTES: u32 = 5;
/// The maximum interval for automatic synchronization checks, in minutes.
pub const MAX_SYNC_INTERVAL_MINUTES: u32 = 1_440;
/// The shortest character length for the synchronization password (excluding leading and trailing spaces).
pub const MIN_SYNC_PASSPHRASE_CHARS: usize = 8;

/// Supported types of zero-server synchronization backends.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBackendKind {
    WebDav,
    S3,
    Folder,
}

impl SyncBackendKind {
    /// All backend services are listed in a fixed order on the interface, ensuring that the guidance page is consistent with the settings page.
    pub const ALL: [Self; 3] = [Self::WebDav, Self::S3, Self::Folder];

    /// Returns a stable identifier that is consistent with the configured serialization method.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebDav => "webdav",
            Self::S3 => "s3",
            Self::Folder => "folder",
        }
    }
}

/// Configured for WebDAV non-sensitive connections; passwords are stored locally in the credentials storage.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDavBackendConfig {
    pub endpoint_url: String,
    pub username: String,
    #[serde(default = "default_webdav_remote_path")]
    pub remote_path: String,
}

/// S3-compatible COS has non-sensitive configurations; the Secret Access Key is stored separately in the local secrets storage.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3BackendConfig {
    pub endpoint_url: String,
    pub bucket: String,
    #[serde(default = "default_s3_region")]
    pub region: String,
    pub access_key_id: String,
    #[serde(default = "default_s3_prefix")]
    pub prefix: String,
    #[serde(default = "default_true")]
    pub force_path_style: bool,
}

/// Local/dropbox synchronization folder configuration: Only encrypted data is written to the folder: The root directory during operation is never synchronized.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderBackendConfig {
    pub directory_path: String,
}

/// It represents a unified, non-sensitive synchronization configuration for the backend. This configuration can be directly persisted to the local machine `sync/config.toml`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncBackendConfig {
    WebDav(WebDavBackendConfig),
    S3(S3BackendConfig),
    Folder(FolderBackendConfig),
}

impl SyncBackendConfig {
    /// Returns the enumeration of corresponding backend categories.
    pub const fn kind(&self) -> SyncBackendKind {
        match self {
            Self::WebDav(_) => SyncBackendKind::WebDav,
            Self::S3(_) => SyncBackendKind::S3,
            Self::Folder(_) => SyncBackendKind::Folder,
        }
    }

    /// Standardize and validate connection parameters to prevent the use of dangerous URL schemes, path traversal attacks, and empty required fields.
    ///
    /// @author kongweiguang
    pub fn validated(self) -> AppResult<Self> {
        match self {
            Self::WebDav(mut config) => {
                config.endpoint_url = validate_http_endpoint(&config.endpoint_url, "WebDAV 地址")?;
                config.username = config.username.trim().to_owned();
                if config.username.is_empty() || config.username.len() > 256 {
                    return Err(AppError::invalid("请输入有效的 WebDAV 用户名"));
                }
                config.remote_path =
                    normalize_remote_path(&config.remote_path, DEFAULT_WEBDAV_REMOTE_PATH, true)?;
                Ok(Self::WebDav(config))
            }
            Self::S3(mut config) => {
                config.endpoint_url = validate_http_endpoint(&config.endpoint_url, "S3 Endpoint")?;
                config.bucket = config.bucket.trim().to_owned();
                if config.bucket.is_empty()
                    || config.bucket.len() > 128
                    || config.bucket.contains('/')
                    || config.bucket.contains('\\')
                {
                    return Err(AppError::invalid("请输入有效的 S3 Bucket 名称"));
                }
                config.region = config.region.trim().to_owned();
                if config.region.is_empty() {
                    config.region = DEFAULT_S3_REGION.to_owned();
                }
                if config.region.len() > 64 {
                    return Err(AppError::invalid("S3 Region 长度不能超过 64 个字符"));
                }
                config.access_key_id = config.access_key_id.trim().to_owned();
                if config.access_key_id.is_empty() || config.access_key_id.len() > 256 {
                    return Err(AppError::invalid("请输入有效的 S3 Access Key ID"));
                }
                config.prefix = normalize_remote_path(&config.prefix, DEFAULT_S3_PREFIX, false)?;
                Ok(Self::S3(config))
            }
            Self::Folder(mut config) => {
                config.directory_path = config.directory_path.trim().to_owned();
                if config.directory_path.is_empty() || config.directory_path.len() > 1024 {
                    return Err(AppError::invalid("请选择有效的同步文件夹路径"));
                }
                if config.directory_path.contains('\0') {
                    return Err(AppError::invalid("同步文件夹路径包含非法字符"));
                }
                Ok(Self::Folder(config))
            }
        }
    }

    /// Generate interface-oriented masking summaries, which should only include host names/buckets/path strings, and must not contain credentials.
    ///
    /// @author kongweiguang
    pub fn display_target(&self) -> String {
        match self {
            Self::WebDav(config) => {
                let host = Url::parse(&config.endpoint_url)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned))
                    .unwrap_or_else(|| config.endpoint_url.clone());
                format!("{host}{}", config.remote_path)
            }
            Self::S3(config) => {
                if config.prefix.is_empty() {
                    config.bucket.clone()
                } else {
                    format!("{}/{}", config.bucket, config.prefix)
                }
            }
            Self::Folder(config) => config.directory_path.clone(),
        }
    }
}

/// Synchronize content across devices; the local layout/background image/MCP monitoring remains isolated from those that are not synchronized.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncScopeSettings {
    #[serde(default = "default_true")]
    pub hosts_and_credentials: bool,
    #[serde(default = "default_true")]
    pub snippets_and_workflows: bool,
    #[serde(default = "default_true")]
    pub settings: bool,
    /// Local terminal templates and `[local]` local hosts contain OS-specific paths. These paths are disabled by default to prevent cross-platform conflicts.
    #[serde(default)]
    pub local_profiles_and_hosts: bool,
}

impl Default for SyncScopeSettings {
    /// By default, all cross-platform security assets are synchronized. Local hosts and templates that are vulnerable to changes in operating system paths are skipped during the synchronization process.
    fn default() -> Self {
        Self {
            hosts_and_credentials: true,
            snippets_and_workflows: true,
            settings: true,
            local_profiles_and_hosts: false,
        }
    }
}

impl SyncScopeSettings {
    /// At least one synchronization item should be retained to avoid misunderstandings caused by enabling empty sync options.
    pub const fn has_any_enabled(&self) -> bool {
        self.hosts_and_credentials
            || self.snippets_and_workflows
            || self.settings
            || self.local_profiles_and_hosts
    }
}

/// Parameters are automatically synchronized in the background.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncScheduleSettings {
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    #[serde(default = "default_sync_interval_minutes")]
    pub interval_minutes: u32,
}

impl Default for SyncScheduleSettings {
    /// When synchronization is enabled, automatic synchronization and 15-minute periodic checks are also activated by default.
    fn default() -> Self {
        Self {
            auto_sync: true,
            interval_minutes: DEFAULT_SYNC_INTERVAL_MINUTES,
        }
    }
}

impl SyncScheduleSettings {
    /// Keep the cycle within a reasonable range to avoid abnormal configurations that could lead to excessive polling or never-ending checks.
    pub fn normalized(mut self) -> Self {
        self.interval_minutes = self
            .interval_minutes
            .clamp(MIN_SYNC_INTERVAL_MINUTES, MAX_SYNC_INTERVAL_MINUTES);
        self
    }
}

/// Synchronization policy preferences and the device name displayed on this machine; only stored on this machine `sync/config.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPreferences {
    #[serde(default)]
    pub scope: SyncScopeSettings,
    #[serde(default)]
    pub schedule: SyncScheduleSettings,
    #[serde(default)]
    pub device_name: String,
}

impl SyncPreferences {
    /// Ensure that the device names are standardized, and verify that at least one of the synchronization options is enabled.
    ///
    /// @author kongweiguang
    pub fn validated(mut self) -> AppResult<Self> {
        self.schedule = self.schedule.normalized();
        self.device_name = self.device_name.trim().to_owned();
        if self.device_name.len() > 64 {
            return Err(AppError::invalid("设备名称不能超过 64 个字符"));
        }
        if !self.scope.has_any_enabled() {
            return Err(AppError::invalid("请至少选择一项需要同步的数据类型"));
        }
        Ok(self)
    }
}

/// One-time backend authentication credentials. When updating connection settings, `None` indicates that the saved local credentials will be used instead.
#[derive(Clone)]
pub enum SyncBackendCredentials {
    WebDav {
        password: Option<Zeroizing<String>>,
    },
    S3 {
        secret_access_key: Option<Zeroizing<String>>,
    },
    Folder,
}

impl fmt::Debug for SyncBackendCredentials {
    /// Prevent any diagnostic or assertion outputs from revealing backend passwords or Secret Keys.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WebDav { password } => formatter
                .debug_struct("WebDavCredentials")
                .field("has_password", &password.is_some())
                .finish(),
            Self::S3 { secret_access_key } => formatter
                .debug_struct("S3Credentials")
                .field("has_secret_access_key", &secret_access_key.is_some())
                .finish(),
            Self::Folder => formatter.write_str("FolderCredentials"),
        }
    }
}

/// Testing the connectivity of the remote connection and whether the synchronization mechanism has been properly initialized.
#[derive(Clone, Debug)]
pub struct SyncProbeRequest {
    pub backend: SyncBackendConfig,
    pub credentials: SyncBackendCredentials,
}

/// Connection detection results are displayed here. It’s necessary to distinguish between “new, empty remote sides” and “existing endpoints with end-to-end encryption synchronization capabilities”, in order to correctly enter the password.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProbeResult {
    pub reachable: bool,
    pub remote_initialized: bool,
    pub remote_revision: Option<u64>,
    pub summary: String,
}

/// A request to enable or update the synchronization connection and password.
#[derive(Clone)]
pub struct SyncSetupRequest {
    pub backend: SyncBackendConfig,
    pub credentials: SyncBackendCredentials,
    /// It is required for the first use; it can be set to `None` only when connecting parameters are modified, and the original password remains unchanged.
    pub passphrase: Option<Zeroizing<String>>,
    pub preferences: SyncPreferences,
}

impl fmt::Debug for SyncSetupRequest {
    /// The text of the synchronization password is hidden. Only information regarding non-sensitive connection settings and whether a password is required will be displayed.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SyncSetupRequest")
            .field("backend", &self.backend)
            .field("credentials", &self.credentials)
            .field("has_passphrase", &self.passphrase.is_some())
            .field("preferences", &self.preferences)
            .finish()
    }
}

/// Synchronous entity categories are used to present readable labels in both the conflict list and summary statistics.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncEntityKind {
    Host,
    LocalHost,
    HostGroups,
    Credential,
    Snippet,
    Workflow,
    Profile,
    Settings,
}

/// Summary of the number of assets that have been synchronized, used for displaying the overall status in a single row.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncEntityCounts {
    pub hosts: usize,
    pub host_groups: usize,
    pub credentials: usize,
    pub snippets: usize,
    pub workflows: usize,
    pub profiles: usize,
    pub settings: bool,
}

/// These are individual entries that require user confirmation regarding potential concurrency conflicts. These entries must never contain plaintext credentials or entire configuration details.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConflictItem {
    pub entity_id: String,
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub local_updated_at: Option<String>,
    pub remote_updated_at: Option<String>,
    pub local_deleted: bool,
    pub remote_deleted: bool,
}

/// The explicit ruling method used by users when there is a conflict between multiple entities.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncConflictResolution {
    KeepLocal,
    UseRemote,
    KeepBoth,
}

/// Synchronize the page with the authoritative state snapshot read by the automatic synchronization coordinator.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatusSnapshot {
    pub configured: bool,
    pub enabled: bool,
    pub writable: bool,
    pub backend: Option<SyncBackendConfig>,
    pub preferences: SyncPreferences,
    pub device_id: String,
    pub last_sync_at: Option<String>,
    pub last_revision: Option<u64>,
    pub entity_counts: SyncEntityCounts,
    pub conflicts: Vec<SyncConflictItem>,
    pub outcome_unknown: bool,
    pub legacy_git_notice: bool,
    pub encryption_label: String,
    pub workspace_root: String,
    pub vault_key_path: String,
}

/// The classification result of a single synchronization operation; unknown results, conflicts, cancellations, and blockings are strictly distinguished from successful operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncOutcome {
    Succeeded,
    NoChanges,
    Conflict,
    Cancelled,
    Blocked,
    OutcomeUnknown,
}

/// A structured confirmation message for handling synchronization issues or conflicts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRunReport {
    pub outcome: SyncOutcome,
    pub summary: String,
    pub uploaded_count: usize,
    pub downloaded_count: usize,
    pub deleted_count: usize,
    pub conflict_count: usize,
    pub revision: Option<u64>,
    #[serde(default)]
    pub conflicts: Vec<SyncConflictItem>,
}

impl SyncRunReport {
    /// Construct a blocking receipt, used to configure read-only states, unenabled states, or situations where checks have not been performed, resulting in failed gate operations.
    pub fn blocked(summary: impl Into<String>) -> Self {
        Self {
            outcome: SyncOutcome::Blocked,
            summary: summary.into(),
            uploaded_count: 0,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: None,
            conflicts: Vec::new(),
        }
    }

    /// Construct a cancel receipt, without claiming that the write operation has been completed either remotely or locally.
    pub fn cancelled(summary: impl Into<String>) -> Self {
        Self {
            outcome: SyncOutcome::Cancelled,
            summary: summary.into(),
            uploaded_count: 0,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: None,
            conflicts: Vec::new(),
        }
    }
}

/// Verifies the minimum length requirement for synchronization passwords, preventing weak passwords from being used in Argon2id derivation processes.
///
/// @author kongweiguang
pub fn validate_passphrase(passphrase: &str) -> AppResult<()> {
    let trimmed = passphrase.trim();
    if trimmed.chars().count() < MIN_SYNC_PASSPHRASE_CHARS {
        return Err(AppError::invalid("同步口令长度至少需要 8 个字符"));
    }
    if trimmed.len() > 512 {
        return Err(AppError::invalid("同步口令长度不能超过 512 字节"));
    }
    Ok(())
}

/// Verify the HTTP(S) endpoint URL. Embedded credentials, non-HTTP(S) protocols, and empty inputs are not allowed.
fn validate_http_endpoint(raw: &str, _field_name: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(AppError::invalid("请输入有效的同步服务地址"));
    }
    let parsed = Url::parse(trimmed).map_err(|_| AppError::invalid("同步服务地址格式无效"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(AppError::invalid(
            "同步服务地址必须使用 http:// 或 https:// 协议并包含主机地址",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::invalid(
            "同步服务地址不能内嵌用户名或密码，请在凭据栏填写",
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
}

/// Standardize the format of remote relative paths/prefixes. Prevent any variations in the path structure and unify the usage of slashes.
fn normalize_remote_path(raw: &str, default_value: &str, leading_slash: bool) -> AppResult<String> {
    let trimmed = raw.trim().replace('\\', "/");
    let effective = if trimmed.is_empty() {
        default_value
    } else {
        trimmed.as_str()
    };
    let segments: Vec<&str> = effective
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments
        .iter()
        .any(|segment| *segment == "." || *segment == ".." || segment.contains('\0'))
    {
        return Err(AppError::invalid("远端路径不能包含相对穿越段或非法字符"));
    }
    let joined = segments.join("/");
    if joined.len() > 256 {
        return Err(AppError::invalid("远端路径长度不能超过 256 个字符"));
    }
    if leading_slash {
        if joined.is_empty() {
            Ok("/".to_owned())
        } else {
            Ok(format!("/{joined}"))
        }
    } else {
        Ok(joined)
    }
}

fn default_true() -> bool {
    true
}

fn default_webdav_remote_path() -> String {
    DEFAULT_WEBDAV_REMOTE_PATH.to_owned()
}

fn default_s3_region() -> String {
    DEFAULT_S3_REGION.to_owned()
}

fn default_s3_prefix() -> String {
    DEFAULT_S3_PREFIX.to_owned()
}

fn default_sync_interval_minutes() -> u32 {
    DEFAULT_SYNC_INTERVAL_MINUTES
}

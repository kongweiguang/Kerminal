//! 端到端加密配置同步的类型化契约、脱敏凭据与校验规则。
//!
//! 所有远端连接配置均通过强类型模型校验，凭据与同步口令采用零化容器并在
//! `Debug` 输出中强制脱敏，防止日志、快照或界面诊断泄露秘密。
//!
//! @author kongweiguang

use std::fmt;

use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

use crate::{AppError, AppResult};

/// 默认 WebDAV 远端目录前缀。
pub const DEFAULT_WEBDAV_REMOTE_PATH: &str = "/kerminal-sync";
/// 默认 S3 兼容存储对象前缀。
pub const DEFAULT_S3_PREFIX: &str = "kerminal-sync";
/// 默认 S3 Region（兼容 Cloudflare R2 与自建 MinIO）。
pub const DEFAULT_S3_REGION: &str = "auto";
/// 默认自动同步检查间隔（分钟）。
pub const DEFAULT_SYNC_INTERVAL_MINUTES: u32 = 15;
/// 允许的最短自动同步检查间隔（分钟）。
pub const MIN_SYNC_INTERVAL_MINUTES: u32 = 5;
/// 允许的最长自动同步检查间隔（分钟）。
pub const MAX_SYNC_INTERVAL_MINUTES: u32 = 1_440;
/// 同步口令最短字符长度（不含首尾空白）。
pub const MIN_SYNC_PASSPHRASE_CHARS: usize = 8;

/// 支持的零服务端同步后端类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBackendKind {
    WebDav,
    S3,
    Folder,
}

impl SyncBackendKind {
    /// 按界面固定展示顺序枚举全部后端，保证引导页与设置页一致。
    pub const ALL: [Self; 3] = [Self::WebDav, Self::S3, Self::Folder];

    /// 返回与配置序列化一致的稳定标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebDav => "webdav",
            Self::S3 => "s3",
            Self::Folder => "folder",
        }
    }
}

/// WebDAV 非敏感连接配置；密码单独存放在本机凭据存储中。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDavBackendConfig {
    pub endpoint_url: String,
    pub username: String,
    #[serde(default = "default_webdav_remote_path")]
    pub remote_path: String,
}

/// S3 兼容对象存储非敏感配置；Secret Access Key 单独存放在本机凭据存储中。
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

/// 本地/网盘同步文件夹配置；仅写入加密实体包，绝不直接同步运行态根目录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderBackendConfig {
    pub directory_path: String,
}

/// 统一的非敏感同步后端配置；可直接持久化至本机 `sync/config.toml`。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncBackendConfig {
    WebDav(WebDavBackendConfig),
    S3(S3BackendConfig),
    Folder(FolderBackendConfig),
}

impl SyncBackendConfig {
    /// 返回对应的后端分类枚举。
    pub const fn kind(&self) -> SyncBackendKind {
        match self {
            Self::WebDav(_) => SyncBackendKind::WebDav,
            Self::S3(_) => SyncBackendKind::S3,
            Self::Folder(_) => SyncBackendKind::Folder,
        }
    }

    /// 规范化并校验连接参数，阻止危险 URL Scheme、路径穿越和空必填项。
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

    /// 生成面向界面的脱敏目标摘要，只包含主机/桶/路径，绝不包含凭据。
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

/// 跨设备同步内容范围；本机专属布局/背景图/MCP 监听始终隔离不同步。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncScopeSettings {
    #[serde(default = "default_true")]
    pub hosts_and_credentials: bool,
    #[serde(default = "default_true")]
    pub snippets_and_workflows: bool,
    #[serde(default = "default_true")]
    pub settings: bool,
    /// 本地终端模板与 `[local]` 本地主机含 OS 专属路径，默认关闭以避免跨平台互踩。
    #[serde(default)]
    pub local_profiles_and_hosts: bool,
}

impl Default for SyncScopeSettings {
    /// 默认同步全部跨平台安全资产，跳过易受操作系统路径影响的本地主机与模板。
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
    /// 至少保留一项同步内容，避免启用空同步造成用户误判。
    pub const fn has_any_enabled(&self) -> bool {
        self.hosts_and_credentials
            || self.snippets_and_workflows
            || self.settings
            || self.local_profiles_and_hosts
    }
}

/// 后台自动同步调度参数。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncScheduleSettings {
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    #[serde(default = "default_sync_interval_minutes")]
    pub interval_minutes: u32,
}

impl Default for SyncScheduleSettings {
    /// 启用同步后默认开启自动同步与 15 分钟周期检查。
    fn default() -> Self {
        Self {
            auto_sync: true,
            interval_minutes: DEFAULT_SYNC_INTERVAL_MINUTES,
        }
    }
}

impl SyncScheduleSettings {
    /// 将周期夹紧到合理区间，防止配置异常导致高频轮询或永不检查。
    pub fn normalized(mut self) -> Self {
        self.interval_minutes = self
            .interval_minutes
            .clamp(MIN_SYNC_INTERVAL_MINUTES, MAX_SYNC_INTERVAL_MINUTES);
        self
    }
}

/// 同步策略偏好与本机设备展示名；只保存在本机 `sync/config.toml`。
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
    /// 规范化设备名与调度周期并校验至少开启一项同步范围。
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

/// 一次性后端认证凭据；更新连接设置时 `None` 表示沿用已保存的本机凭据。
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
    /// 防止任何诊断或断言输出泄露后端密码或 Secret Key。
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

/// 测试远端连接连通性与是否已初始化同步空间的请求。
#[derive(Clone, Debug)]
pub struct SyncProbeRequest {
    pub backend: SyncBackendConfig,
    pub credentials: SyncBackendCredentials,
}

/// 连接探测结果；区分“全新空远端”和“已有端到端加密同步空间”以引导口令输入。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProbeResult {
    pub reachable: bool,
    pub remote_initialized: bool,
    pub remote_revision: Option<u64>,
    pub summary: String,
}

/// 启用或更新同步连接与口令的请求。
#[derive(Clone)]
pub struct SyncSetupRequest {
    pub backend: SyncBackendConfig,
    pub credentials: SyncBackendCredentials,
    /// 首次启用必填；仅修改连接参数且沿用原口令时允许为 `None`。
    pub passphrase: Option<Zeroizing<String>>,
    pub preferences: SyncPreferences,
}

impl fmt::Debug for SyncSetupRequest {
    /// 隐藏同步口令正文，只输出非敏感连接配置与是否提供口令。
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

/// 同步实体大类，用于在冲突列表与摘要统计中呈现可读标签。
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

/// 已同步资产的数量摘要，供状态总览单行展示。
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

/// 单条需用户确认的并发冲突条目；绝不携带明文凭据或整份配置正文。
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

/// 用户针对单条实体冲突的显式裁决方式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncConflictResolution {
    KeepLocal,
    UseRemote,
    KeepBoth,
}

/// 同步页面与自动同步协调器读取的权威状态快照。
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

/// 一次同步操作的分类结果；未知结果、冲突、取消和阻塞与成功严格区分。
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

/// 一次同步或冲突处理的结构化回执。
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
    /// 构造阻塞回执，用于配置只读、未启用或存在未核对状态等前置门禁失败。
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

    /// 构造取消回执，不宣称远端或本地已完成写入。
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

/// 校验同步口令基本长度约束，避免弱空串进入 Argon2id 派生。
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

/// 校验 HTTP(S) 端点 URL，拒绝嵌入式凭据、非 HTTP(S) 协议和空白输入。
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

/// 规范化远端相对路径/前缀，拒绝路径穿越段并统一斜杠风格。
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

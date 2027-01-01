//! Document the use cases related to port settings and configurations.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use kerminal_domain::preferences::{
    ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationRecoveryState, TerminalProfile,
};
use kerminal_domain::sessions::LocalSessionTarget;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult,
    local_shells::{LocalShellCandidate, LocalShellDiscovery, MAX_LOCAL_SHELL_CANDIDATES},
};

pub mod builtin_keyword_highlights;
pub mod color_sampler;
mod profile_scan;
pub mod settings;
pub use builtin_keyword_highlights::{
    KEYWORD_HIGHLIGHT_PRESET_GROUPS, KeywordHighlightPresetGroup, KeywordHighlightPresetGroupId,
    KeywordHighlightPresetImportOutcome, KeywordHighlightPresetImportPlan,
    KeywordHighlightPresetLanguage, KeywordHighlightPresetRule, keyword_highlight_preset_group,
    keyword_highlight_preset_groups, plan_keyword_highlight_preset_import,
    plan_keyword_highlight_preset_import_localized,
};
pub use profile_scan::{ProfileScanConflict, ProfileScanReport};
pub use settings::{
    AgentLauncherSettings, AppColorScheme, BackgroundFit, CustomAgentDefinition,
    DesktopNotificationSettings, ExternalLaunchSettings, ExternalLaunchToolSetting,
    InterfaceDensity, InterfaceLanguage, KeybindingPreference, KeybindingScope,
    MAX_KEYWORD_HIGHLIGHT_RULES, SettingsSnapshot, SftpPerformanceSettings, TerminalColorScheme,
    TerminalCommandSuggestionMenuShortcut, TerminalCommandSuggestionPresentation,
    TerminalCommandSuggestionRemoteRefresh, TerminalCursorStyle, TerminalFontWeight,
    TerminalInlineSuggestionAcceptKey, TerminalInlineSuggestionProviderSettings,
    TerminalInlineSuggestionSettings, TerminalKeywordHighlightColorPair,
    TerminalKeywordHighlightCustomColors, TerminalKeywordHighlightMatchMode,
    TerminalKeywordHighlightRule, TerminalKeywordHighlightSettings, TerminalKeywordHighlightStyle,
    TerminalRightClickBehavior, TerminalSettings, ThemeMode, ToolRailPanelPlacement,
    ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone, VersionedSettings,
    WindowBackdrop, WorkbenchActionItemId, WorkbenchLayoutSettings,
};

/// Configure the rules for sharing between the root configuration, MCP configuration guidelines, and local documents. This helps prevent conflicts when multiple entries maintain conflicting copies of the same configuration.
pub const CONFIG_GUIDE: &str = include_str!("../../kerminal-storage/resources/config-guide.md");

/// Revision number of the configuration guidelines; this file is used to distinguish managed versions from user-defined documents, along with a summary of the content.
pub const CONFIG_GUIDE_REVISION: u32 = 23;

/// The status of the guide during startup, so that the UI can clearly indicate whether the application has updated the content or retained the user’s edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum ConfigurationGuideStatus {
    Created,
    Current,
    Updated { previous_revision: u32 },
    UserModified,
    FutureRevision { revision: u32 },
    UpdateDeferred,
    Unavailable,
}

impl ConfigurationGuideStatus {
    /// Only those messages related to retention, upgrades, or failed operations that require user intervention will be displayed as prompts.
    pub const fn needs_notice(self) -> bool {
        !matches!(self, Self::Created | Self::Current)
    }
}

/// The maximum number of topics that can be imported at once is the same as that of existing parsers. Therefore, the caller must carefully manage their budgets.
pub const MAX_THEME_IMPORT_BYTES: usize = 256 * 1024;

/// The reading of theme files is handled by the infrastructure. The caller specifies a byte budget, and this process occurs during shared runtime, thereby avoiding direct access to the disk by the UI.
///
/// @author kongweiguang
#[async_trait]
pub trait ThemeImportFileLoader: Send + Sync + 'static {
    /// Read the original bytes based on the caller’s budget. The budget cannot exceed the global limit set for the topic. If the operation fails, the file will not be parsed or modified.
    ///
    /// @author kongweiguang
    async fn load_theme_file(&self, path: &Path, max_bytes: usize) -> AppResult<Vec<u8>>;
}

/// The setup of use cases only relies on typed storage; the details of disk format conversion and CAS are handled by the infrastructure adapter.
#[async_trait]
pub trait SettingsRepository: Send + Sync + 'static {
    /// Reads the settings related to projection and the original document revisions. For missing documents, returns a default value of “safe” or None for the revision information.
    async fn load_settings(&self) -> AppResult<VersionedSettings>;

    /// Update the settings based on the revision specified by the caller. This operation must be performed within the same configuration repository.
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings>;
}

/// File storage provides CAS and typed format ports for raw documents. The UI and MCP do not interpret disk formats directly.
#[async_trait]
pub trait ConfigurationRepository: SettingsRepository + Send + Sync + 'static {
    /// Returns to the recovery state determined during the process’ startup. It prevents different parties from attempting to determine whether the resource is writable or not without proper authorization.
    fn recovery_state(&self) -> ConfigurationRecoveryState;

    /// Provides a clear indication of the status of generated files, ensuring that user-defined files are not mistakenly considered as part of the application configuration that can be overwritten.
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationGuideStatus::Current
    }

    /// Read the existing configuration file. If the file is missing, it will be represented as “None”. Missing files are not assumed to be writable; instead, they are treated as default values for writable disks.
    async fn read(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>>;

    /// When enabled, revisions are saved as separate files. “None” indicates that the file is created without any specific revision numbers; such files cannot be used to overwrite existing files.
    async fn write(
        &self,
        path: ConfigDocumentPath,
        source: String,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision>;
}

/// Profile persistence port; implementations parse supported schema while retaining raw TOML separately.
#[async_trait]
pub trait ProfileRepository: Send + Sync + 'static {
    /// Return to the current profile record. The damaged file has been located using the recovery mechanism, and will not be automatically rewritten or silently repaired.
    async fn list_profiles(&self) -> AppResult<Vec<TerminalProfile>>;

    /// Returns the editable profile and the original file revision. It is necessary to retain both the fields whose schemas are unknown, as well as the CAS revision.
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>>;

    /// Read a single editable snapshot based on the opaque profile ID, without concatenating disk paths at the application layer.
    async fn get_profile(&self, id: &str) -> AppResult<Option<VersionedProfile>>;

    /// Create or update a profile. The “None” revision mode allows for only new creations; updates must be submitted and activated before they can be used as a revision.
    async fn save_profile(
        &self,
        draft: ProfileDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile>;

    /// When a revision is opened, the corresponding profile is deleted; revisions that have expired will cause conflicts, but this does not affect other profiles.
    async fn delete_profile(&self, id: &str, expected_revision: ConfigRevision) -> AppResult<bool>;

    /// In a recoverable transaction, it is necessary to switch to the desired default profile, and ensure that all the listed profile revisions are valid.
    async fn set_default_profile(
        &self,
        id: &str,
        expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile>;
}

/// The platform's default shell is parsed by the infrastructure, to prevent GPUI/UI from knowing about system environment variables and the order of fallback.
pub trait DefaultLocalShellProvider: Send + Sync + 'static {
    /// When there is no explicit default profile, the system will attempt to find a local shell that can be launched.
    fn resolve_default(&self) -> AppResult<LocalSessionTarget>;
}

/// A snapshot of the profile with a disk CAS token; the editor does not touch any unknown fields in the TOML format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedProfile {
    pub profile: TerminalProfile,
    pub revision: ConfigRevision,
}

/// Profile form fields; the ID can be omitted, as it is generated by the application. The default state is determined by independent transaction operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDraft {
    pub id: Option<String>,
    pub name: String,
    pub shell: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub sidebar_group_id: Option<String>,
    pub sort_order: i64,
}

/// During the default switch, the profile ID of the entire CAS system and the file revision are used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRevision {
    pub profile_id: String,
    pub revision: ConfigRevision,
}

/// Configure the range of validators supported. The range resolution is handled by the application, and can be used by both the UI and MCP.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigurationValidationScope {
    All,
    Settings,
    Profiles,
    Hosts,
    Snippets,
    Workflows,
}

impl ConfigurationValidationScope {
    /// The omitted or blank areas follow the old MCP contract, which is interpreted as a fully read-only verification.
    pub fn parse(value: Option<&str>) -> AppResult<Self> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("all") => Ok(Self::All),
            Some("settings") => Ok(Self::Settings),
            Some("profiles") => Ok(Self::Profiles),
            Some("hosts") => Ok(Self::Hosts),
            Some("snippets") => Ok(Self::Snippets),
            Some("workflows") => Ok(Self::Workflows),
            Some(_) => Err(AppError::invalid("配置校验 scope 无效")),
        }
    }

    /// Returns the stable lowercase version of the token used to retrieve the frozen MCP results.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Settings => "settings",
            Self::Profiles => "profiles",
            Self::Hosts => "hosts",
            Self::Snippets => "snippets",
            Self::Workflows => "workflows",
        }
    }

    /// Determine whether the current request contains any file-based configuration fields.
    pub const fn includes(self, scope: Self) -> bool {
        matches!(
            (self, scope),
            (Self::All, _)
                | (Self::Settings, Self::Settings)
                | (Self::Profiles, Self::Profiles)
                | (Self::Hosts, Self::Hosts)
                | (Self::Snippets, Self::Snippets)
                | (Self::Workflows, Self::Workflows)
        )
    }
}

/// Verifies the configuration items that have been safely enumerated. The path is always the relative root path of the configuration system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationValidationCheck {
    pub scope: ConfigurationValidationScope,
    pub path: String,
    pub message: String,
}

/// Diagnostic level for the tools and settings pages. Currently, rules only generate errors; warnings are still allowed as an extension point.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigurationValidationSeverity {
    Error,
    Warning,
}

/// Configuration issues only include security instructions and relative paths. They do not contain the original TOML values or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationValidationDiagnostic {
    pub severity: ConfigurationValidationSeverity,
    pub scope: ConfigurationValidationScope,
    pub path: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
}

/// The “freeze output shape” of the validator; validation failures are normal results, not transport errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationValidationReport {
    pub valid: bool,
    pub scope: ConfigurationValidationScope,
    pub error_count: usize,
    pub warning_count: usize,
    pub checked: Vec<ConfigurationValidationCheck>,
    pub diagnostics: Vec<ConfigurationValidationDiagnostic>,
}

impl ConfigurationValidationReport {
    /// Initialize an empty report. The validity status and count are maintained together by the recording mechanism, thereby avoiding the need for re-calculations at the MCP layer.
    pub fn new(scope: ConfigurationValidationScope) -> Self {
        Self {
            valid: true,
            scope,
            error_count: 0,
            warning_count: 0,
            checked: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Record a read-only success check item. The path must come from a fixed allowlist in the warehouse or a security directory scan.
    pub fn record_checked(
        &mut self,
        scope: ConfigurationValidationScope,
        path: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.checked.push(ConfigurationValidationCheck {
            scope,
            path: path.into(),
            message: message.into(),
        });
    }

    /// Update the report count based on the diagnosed level of the entity itself, to avoid duplicate transmission or incorrect assignment of the same set of fields by the caller.
    ///
    /// @author kongweiguang
    pub fn record(&mut self, diagnostic: ConfigurationValidationDiagnostic) {
        match diagnostic.severity {
            ConfigurationValidationSeverity::Error => {
                self.valid = false;
                self.error_count += 1;
            }
            ConfigurationValidationSeverity::Warning => self.warning_count += 1,
        }
        self.diagnostics.push(diagnostic);
    }
}

/// It is a read-only verification port. The adapter is responsible for reading and utilizing the file formatvalidator, without writing any configurations.
#[async_trait]
pub trait ConfigurationValidationRepository: Send + Sync + 'static {
    /// Successful check results and fixable issues are returned; individual faulty documents still need to be reported as diagnostic issues.
    async fn validate_configuration(
        &self,
        scope: ConfigurationValidationScope,
    ) -> AppResult<ConfigurationValidationReport>;
}

/// Configure the validation process for the application service. Only those requests that fall within the specified explicit range will be forwarded; any invalid requests will still be reported as such.
#[derive(Clone)]
pub struct ConfigurationValidationService {
    repository: Arc<dyn ConfigurationValidationRepository>,
}

impl ConfigurationValidationService {
    /// By using shared read-only repositories, it is possible to avoid the need for MCP to manually read configurations or replicate TOML rules.
    pub fn new(repository: Arc<dyn ConfigurationValidationRepository>) -> Self {
        Self { repository }
    }

    /// The execution of file-based configuration validation is carried out in a read-only manner. Any corrupted configurations are reported as errors, and will not be treated as transmission failures.
    pub async fn validate(
        &self,
        scope: ConfigurationValidationScope,
    ) -> AppResult<ConfigurationValidationReport> {
        self.repository.validate_configuration(scope).await
    }
}

/// The lightweight use case handle shared by UI and MCP is constrained by the repository to maintain configuration capabilities.
#[derive(Clone)]
pub struct PreferencesService {
    repository: Arc<dyn ConfigurationRepository>,
}

impl PreferencesService {
    /// Inject the configuration data into a unique repository associated with the same process. This prevents the UI and MCP from using separate writing strategies.
    pub fn new(repository: Arc<dyn ConfigurationRepository>) -> Self {
        Self { repository }
    }

    /// The exposed state allows for safe display of recovery status. It does not include the configuration of absolute paths or original content.
    pub fn recovery_state(&self) -> ConfigurationRecoveryState {
        self.repository.recovery_state()
    }

    /// Return to the guide for seeding or upgrading status. This will allow the desktop to display custom files and pending upgrades, without affecting the configuration stored in the gate.
    pub fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        self.repository.configuration_guide_status()
    }

    /// Read the file configuration and its CAS revision. Any missing configurations will be displayed by the caller as the initial configuration experience.
    pub async fn read(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        self.repository.read(path).await
    }

    /// Reject empty content to prevent the editor from saving empty files, which could overwrite valid configurations. More detailed validation is performed by the file validator.
    pub async fn write(
        &self,
        path: ConfigDocumentPath,
        source: String,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        if source.trim().is_empty() {
            return Err(AppError::invalid("配置文档不能为空"));
        }
        self.repository.write(path, source, expected_revision).await
    }

    /// Read the application projection from the configured port, and verify the cross-boundary return value once more.
    pub async fn load_settings(&self) -> AppResult<VersionedSettings> {
        let mut settings = self.repository.load_settings().await?;
        settings.settings = settings.settings.validated()?;
        Ok(settings)
    }

    /// First, perform layer-level verification. Then, submit the typed projections and CAS tokens to the configuration repository for merging with the disk documentation.
    pub async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        let settings = settings.validated()?;
        self.repository
            .save_settings(settings, expected_revision)
            .await
    }
}

/// The default terminal target use case. It uniformly interprets the `is_default` of the profile and delegates the task to the platform shell for fallback.
#[derive(Clone)]
pub struct ProfileService {
    repository: Arc<dyn ProfileRepository>,
    default_shell: Arc<dyn DefaultLocalShellProvider>,
    shell_discovery: Option<Arc<dyn LocalShellDiscovery>>,
}

impl ProfileService {
    /// By using a common configuration repository and platform shell resolver, the caller no longer needs to read TOML files or guess the operating system itself.
    pub fn new(
        repository: Arc<dyn ProfileRepository>,
        default_shell: Arc<dyn DefaultLocalShellProvider>,
    ) -> Self {
        Self {
            repository,
            default_shell,
            shell_discovery: None,
        }
    }

    /// By independently discovering additional capabilities for the Port Extension Profile, we ensure that existing configurations remain compatible with the MCP construction method.
    pub fn with_shell_discovery(mut self, discovery: Arc<dyn LocalShellDiscovery>) -> Self {
        self.shell_discovery = Some(discovery);
        self
    }

    /// Perform bounded file metadata detection in the blocking worker. After cancellation, late candidates will not be sent to the UI.
    pub async fn discover_local_shells(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<LocalShellCandidate>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("本地 Shell 发现已取消"));
        }
        let discovery =
            self.shell_discovery.as_ref().cloned().ok_or_else(|| {
                AppError::unsupported("本地 Shell 发现不可用，可手动填写程序路径")
            })?;
        let worker_cancellation = cancellation.clone();
        let discovery_result =
            tokio::task::spawn_blocking(move || discovery.discover(&worker_cancellation))
                .await
                .map_err(|source| {
                    AppError::infrastructure_with_source("本地 Shell 发现后台任务失败", source)
                })?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("本地 Shell 发现已取消"));
        }
        let candidates = discovery_result?;
        if candidates.len() > MAX_LOCAL_SHELL_CANDIDATES {
            return Err(AppError::invalid("本地 Shell 候选数量超出限制"));
        }
        let mut ids = std::collections::HashSet::with_capacity(candidates.len());
        if candidates
            .iter()
            .any(|candidate| !ids.insert(candidate.id().to_owned()))
        {
            return Err(AppError::invalid("本地 Shell 候选身份重复"));
        }
        Ok(candidates)
    }

    /// Use a unique default profile; multiple default profiles will cause configuration conflicts. Only zero default profiles will be used to fallback the platform shell.
    pub async fn default_local_session_target(&self) -> AppResult<LocalSessionTarget> {
        let profiles = self.repository.list_profiles().await?;
        let mut defaults = profiles.into_iter().filter(|profile| profile.is_default);
        match (defaults.next(), defaults.next()) {
            (Some(_), Some(_)) => Err(AppError::conflict("多个本地 profile 被标记为默认")),
            (Some(profile), None) => Ok(profile_target(profile)),
            (None, _) => self.default_shell.resolve_default(),
        }
    }

    /// Return a list of profiles along with their CAS tokens, enabling reliable storage and default switching of forms.
    pub async fn list_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        self.repository.list_versioned_profiles().await
    }

    /// Reading profiles by ID. The safe mapping between file paths and IDs is stored in the infrastructure repository.
    pub async fn get_profile(&self, id: &str) -> AppResult<Option<VersionedProfile>> {
        self.repository.get_profile(id).await
    }

    /// Parse the local startup target based on the profile ID stored in the workspace. This prevents the recovery process from having to re-evaluate the TOML fields repeatedly.
    pub async fn local_session_target(&self, id: &str) -> AppResult<Option<LocalSessionTarget>> {
        Ok(self
            .repository
            .get_profile(id)
            .await?
            .map(|versioned| profile_target(versioned.profile)))
    }

    /// Verify the draft before creating or updating it. If there is no revision, no action can be taken; only with a revision can an update be performed.
    pub async fn save_profile(
        &self,
        draft: ProfileDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        validate_profile_draft(&draft)?;
        self.repository.save_profile(draft, expected_revision).await
    }

    /// Only the version of the file when it was opened can be deleted. This prevents the deletion of profiles that have been modified by users or external editors.
    pub async fn delete_profile(
        &self,
        id: &str,
        expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        self.repository.delete_profile(id, expected_revision).await
    }

    /// Based on the list snapshot, the default item is switched at once; it must be ensured of uniqueness through transactions or recoverable journals.
    pub async fn set_default_profile(
        &self,
        id: &str,
        expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        self.repository
            .set_default_profile(id, expected_revisions)
            .await
    }
}

/// Convert the string field in the profile into pure data targets for transmission. Parameters, working directory, and environment settings will also be retained.
fn profile_target(profile: TerminalProfile) -> LocalSessionTarget {
    LocalSessionTarget {
        program: OsString::from(profile.shell),
        args: profile.args.into_iter().map(OsString::from).collect(),
        working_directory: profile.cwd.map(PathBuf::from),
        environment: profile
            .env
            .into_iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect::<BTreeMap<_, _>>(),
    }
}

/// The template does not contain any sidebar groups. It also rejects any commands that are meaningless, as well as files that contain overly large environment data structures.
///
/// @author kongweiguang
fn validate_profile_draft(draft: &ProfileDraft) -> AppResult<()> {
    if draft.sidebar_group_id.is_some() {
        return Err(AppError::invalid("Profile 模板不支持主机分组"));
    }
    if draft.name.trim().is_empty() || draft.name.len() > 256 || draft.name.contains('\0') {
        return Err(AppError::invalid("profile 名称不能为空或过长"));
    }
    if draft.shell.trim().is_empty() || draft.shell.len() > 1024 || draft.shell.contains('\0') {
        return Err(AppError::invalid("profile shell 路径不能为空或过长"));
    }
    if draft
        .cwd
        .as_ref()
        .is_some_and(|cwd| cwd.len() > 4096 || cwd.contains('\0'))
        || draft
            .args
            .iter()
            .any(|argument| argument.len() > 16 * 1024 || argument.contains('\0'))
        || draft.env.len() > 256
        || draft.env.iter().any(|(key, value)| {
            key.is_empty()
                || key.len() > 1024
                || key.contains('\0')
                || key.contains('=')
                || value.len() > 16 * 1024
                || value.contains('\0')
        })
    {
        return Err(AppError::invalid("profile 参数或环境变量超出限制"));
    }
    Ok(())
}

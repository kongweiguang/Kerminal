//! 0.4 User Data Format Migration Use Case and Security Result Contract.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::AppResult;

/// The reasons for blocking the root directory in the current format are described using controlled categories. Relative paths are filled in using a fixed Kerminal path, which is used only by the adapter.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DataMigrationBlocker {
    MarkerCorrupt,
    FutureDataFormat {
        data_format: u32,
    },
    UnsupportedDataFormat {
        data_format: u32,
    },
    UnknownNonEmptyRoot,
    ManagedDataInvalid {
        relative_path: String,
    },
    /// If it is determined that a certain plugin material cannot be categorized or needs to be isolated for security reasons, the original file must be retained.
    PluginLayoutUnsupportedMaterial,
    /// The status file, list, or directory IDs are inconsistent; the original state will not be overwritten.
    PluginLayoutStateInvalid {
        schema: Option<u32>,
    },
    /// Any remaining materials that cannot be identified as belonging to any specific category should not be deleted blindly.
    PluginLayoutResidualMaterial,
}

/// It only provides feedback, without actually blocking the scope of migrations. WAL ensures that the version at the head of the primary database is only used for indication purposes; the actual verification is left to apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationNotice {
    SqliteWalPresent,
}

/// The plugin layout and data format are checked separately. The desktop barrier determines whether to freeze the plugin directory based on these checks.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginLayoutReadiness {
    /// The data root directory does not exist, or it is empty.
    #[default]
    Fresh,
    /// Current plugin layout (schema 2 can be smoothly upgraded / schema 3) and no blocking of recovery materials.
    Current,
    /// If it is in an unknown, unsafe, or damaged state, it must be kept on the scene.
    Blocked,
}

impl PluginLayoutReadiness {
    /// Only the confirmed current/live layouts are allowed to be released; Fresh does not have any materials that need to be migrated.
    ///
    /// @author kongweiguang
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Fresh | Self::Current)
    }
}

/// Plugin layout inspection receipt (Maintains compatibility structure; no longer includes the schema 1 directory).
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginLayoutReport {
    pub outcome: PluginLayoutOutcome,
}

/// Distinguish between idempotent receipts in the current format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginLayoutOutcome {
    AlreadyCurrent,
}

/// There are three ways in which the startup process can be divided: UI and desktop interfaces only handle relevant decisions, while the underlying blocking mechanisms are not explained separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupDisposition {
    /// No maintenance or recovery required. Simply open the workbench.
    #[default]
    Ready,
    /// Migrations can be performed securely in the background, with features like self-healing isolation and transaction forward rolling. This ensures that user interactions with the workbench are not disrupted.
    MaintenanceRequired,
    /// The root directory is protected, and requires explicit selection through the native recovery interface due to potential format issues or serious security concerns.
    RecoveryRequired,
}

/// The severity of each issue in terms of its impact on startup capabilities and user experience. This information is used for sorting issues during recovery processes and providing notifications when the workbench needs to be downgraded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryImpact {
    /// Non-critical files have been repaired or isolated. Applications can now start normally, and there are no prompts indicating that they can be disabled.
    Notice,
    /// Certain optional features have been disabled. For example, external plugins are only available in built-in mode, or the command history function is not available.
    FeatureUnavailable,
    /// The damaged configuration for that individual device has been preserved on-site. The workbench now operates in a read-only mode for configuration restoration.
    ConfigurationReadOnly,
    /// It is not possible to automatically open or modify this root directory securely. Users must explicitly choose to do so in the recovery window.
    RootProtected,
}

impl RecoveryImpact {
    /// Provides a stable order of severity for pre-checks involving multiple issues, preventing decisions about actions being based on the insertion order of elements in the Vec.
    fn recovery_priority(self) -> u8 {
        match self {
            Self::RootProtected => 3,
            Self::ConfigurationReadOnly => 2,
            Self::FeatureUnavailable => 1,
            Self::Notice => 0,
        }
    }
}

/// The stable data subsystem within the protected root is categorized for reuse in problem identification, self-healing summaries, and degradation notifications. The same enumeration is used across all cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationSubsystem {
    Root,
    FormatMarker,
    Plugins,
    Configuration,
    Vault,
    Workspace,
    WindowState,
    OperationalState,
    Agents,
    CommandHistory,
    Sync,
}

/// The recovery window allows users to explicitly specify a set of actions to be executed. Automatic branching only processes actions related to `recommended_primary_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryAction {
    Retry,
    ResumeTransaction,
    OpenIsolatedWorkspace,
    BackupAndInitialize,
    OpenDataDirectory,
    CopyDiagnostics,
    Exit,
}

/// A safe and serializable single startup issue; relative paths can only be within the controlled data root path. Carrying absolute paths or secrets of the host is prohibited.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataMigrationIssue {
    pub code: String,
    pub subsystem: DataMigrationSubsystem,
    pub impact: RecoveryImpact,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    pub auto_recoverable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_actions: Vec<RecoveryAction>,
}

/// Describes format markers and the feasibility of migration. It does not guarantee that SQLite is completely healthy. `recovery_pending` indicates that rolling back to the original journal is possible.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataMigrationInspection {
    pub readiness: DataMigrationReadiness,
    pub data_format: Option<u32>,
    pub migration_contract: Option<u32>,
    pub blockers: Vec<DataMigrationBlocker>,
    pub notices: Vec<DataMigrationNotice>,
    pub recovery_pending: bool,
    /// The layout of plugins should be categorized separately; when old plugins are kept in the old directory, their data formats cannot be considered complete.
    #[serde(default)]
    pub plugin_layout: PluginLayoutReadiness,
    /// Structured startup routing conclusions: The default value for the old JSON format is “Ready”. For effective decision-making, upgrades will still be carried out considering the values of existing blocking fields.
    #[serde(default)]
    pub disposition: StartupDisposition,
    /// List of security classification issues; only includes controlled relative paths and stable diagnostic codes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<DataMigrationIssue>,
    /// List of actions available in the recovery window, with suggested priorities indicated by order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_actions: Vec<RecoveryAction>,
}

impl DataMigrationInspection {
    /// Calculate the actual startup load: Only the root directory’s security baseline (in future
    /// formats, protected roots/tags, and active transactions that cannot be automatically
    /// recovered) will trigger RecoveryRequired. Ordinary issues, local exceptions, and old
    /// blocking fields indicate that automatic maintenance is required. When the old JSON lacks
    /// `disposition`, conservative inferences based on readiness/blocker fields are used to avoid
    /// mistakenly allowing access to protected roots.
    ///
    /// @author kongweiguang
    pub fn effective_disposition(&self) -> StartupDisposition {
        if self.has_root_protected_signal() {
            return StartupDisposition::RecoveryRequired;
        }
        if self.disposition == StartupDisposition::MaintenanceRequired
            || self.readiness != DataMigrationReadiness::Current
            || self.recovery_pending
            || !self.blockers.is_empty()
            || self.plugin_layout == PluginLayoutReadiness::Blocked
        {
            return StartupDisposition::MaintenanceRequired;
        }
        StartupDisposition::Ready
    }

    /// Only the root directory is considered to be at risk of being blocked. Local data issues are handled automatically, and startup will not be interrupted.
    ///
    /// @author kongweiguang
    pub fn is_blocked(&self) -> bool {
        self.requires_recovery()
    }

    /// Only those protected roots that actually require explicit handling by the user should be considered for recovery. Automatic maintenance and transaction forward rolling do not count as recovery actions.
    ///
    /// @author kongweiguang
    pub fn requires_recovery(&self) -> bool {
        self.effective_disposition() == StartupDisposition::RecoveryRequired
    }

    /// Determine whether the old blocking fields or structured issues are those that cannot be automatically resolved.
    ///
    /// Large unclassified markers are represented using structured `RootProtected` formats. When
    /// the old JSON files lack information about issues, only those with the status
    /// “readiness=Blocked” and the flag “MarkerCorrupt” can be considered as protected markers that
    /// cannot be ignored in future formats.
    ///
    /// @author kongweiguang
    fn has_root_protected_signal(&self) -> bool {
        self.disposition == StartupDisposition::RecoveryRequired
            || self
                .issues
                .iter()
                .any(|issue| issue.impact == RecoveryImpact::RootProtected)
            || self.blockers.iter().any(|blocker| {
                matches!(
                    blocker,
                    DataMigrationBlocker::UnknownNonEmptyRoot
                        | DataMigrationBlocker::FutureDataFormat { .. }
                        | DataMigrationBlocker::UnsupportedDataFormat { .. }
                )
            })
            || (self.readiness == DataMigrationReadiness::Blocked
                && self
                    .blockers
                    .iter()
                    .any(|blocker| matches!(blocker, DataMigrationBlocker::MarkerCorrupt)))
    }

    /// The main button for the recovery window is determined by the pre-check fields: First, the
    /// transaction rollback is retained. Then, the action recommended for the highest severity
    /// issue is selected. Next, the available actions specified in the storage system are used.
    /// Finally, a safe fallback action is provided to avoid hard-coding strategies in the
    /// interface.
    ///
    /// @author kongweiguang
    pub fn recommended_primary_action(&self) -> RecoveryAction {
        let disposition = self.effective_disposition();
        if disposition == StartupDisposition::MaintenanceRequired && self.recovery_pending {
            return RecoveryAction::ResumeTransaction;
        }
        let mut best: Option<(u8, RecoveryAction)> = None;
        for issue in &self.issues {
            let Some(action) = issue.suggested_actions.first().copied() else {
                continue;
            };
            let priority = issue.impact.recovery_priority();
            if best.is_none_or(|(current, _)| priority > current) {
                best = Some((priority, action));
            }
        }
        if let Some((_, action)) = best {
            return action;
        }
        if let Some(action) = self.available_actions.first().copied() {
            return action;
        }
        match disposition {
            StartupDisposition::RecoveryRequired => RecoveryAction::OpenDataDirectory,
            StartupDisposition::MaintenanceRequired | StartupDisposition::Ready => {
                RecoveryAction::Retry
            }
        }
    }
}

/// Mark the current data state as either “clean new root” or requiring manual handling.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationReadiness {
    Fresh,
    Current,
    Blocked,
}

/// Records of the recovery of individual files that have been self-isolated. Only controlled relative paths and classification codes are retained, for display in the workbench summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveredItem {
    pub subsystem: DataMigrationSubsystem,
    pub original_relative_path: String,
    pub backup_relative_path: String,
    pub reason_code: String,
    pub impact: RecoveryImpact,
}

/// The self-healing summary is displayed upon entering the workbench; the same structure is used
/// for both isolation startup and backup restart operations. The `degradedSubsystems` field, which
/// has been removed from the historical JSON files, is ignored as being unknown by default. This
/// ensures that old feedback messages can still be decoded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupRecoverySummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_dir_relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<RecoveredItem>,
    #[serde(default)]
    pub isolated_workspace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_root_backup_name: Option<String>,
}

impl StartupRecoverySummary {
    /// The summary only contains the recovery information that needs to be displayed. This helps prevent empty objects from causing meaningless alerts during operation on the workbench.
    ///
    /// @author kongweiguang
    pub fn is_empty(&self) -> bool {
        self.recovery_dir_relative_path.is_none()
            && self.items.is_empty()
            && !self.isolated_workspace
            && self.previous_root_backup_name.is_none()
    }
}

/// The migration confirmation only returns the number of changes made, as well as the relative paths to the recovery files in the root directory. The actual file content or absolute paths are not returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataMigrationReport {
    pub outcome: DataMigrationOutcome,
    pub changed_file_count: usize,
    pub resumed: bool,
    pub backup_relative_path: Option<String>,
    /// When upgrading a new contract after continuously restoring old transactions, all restored directories should be retained. The path field of the old orders should continue to point to the last one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backup_relative_paths: Vec<String>,
    /// The plugin layout steps that are completed in this call; default when it's a pure data migration or idempotent read-back operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_layout: Option<PluginLayoutReport>,
    /// Self-healing isolation or the summary after user confirmation of recovery; normal migration and idempotent read-back are used by default to maintain the old JSON format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_summary: Option<StartupRecoverySummary>,
}

/// Use finite results to distinguish between initializing with an empty root and performing idempotent readbacks in the current format.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationOutcome {
    AlreadyCurrent,
    Initialized,
}

/// The security confirmation message is sent after the user selects “Backup and Reboot”. Only the names of adjacent backup directories and the initialization report are exposed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupAndInitializeReport {
    pub backup_directory_name: String,
    pub migration_report: DataMigrationReport,
}

/// After the user confirms to use the new directory for startup, a new independent private data root is created. The original root directory remains unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedWorkspaceReport {
    pub isolated_root: PathBuf,
    pub migration_report: DataMigrationReport,
}

/// There is a shared synchronization interface for both desktops and consoles. It is necessary to check and migrate data before the runtime services are deployed.
pub trait DataMigrationRepository: Send + Sync + 'static {
    /// Only the root directory and format information are read. Creating directories, locks, logs, backups, or SQLite-related files is prohibited.
    fn inspect(&self) -> AppResult<DataMigrationInspection>;

    /// Recheck the input revision within the shared root lock of the adapter, then proceed with the migration based on the journal data.
    fn migrate(&self) -> AppResult<DataMigrationReport>;

    /// The backup of the original root and the initialization of a new data root can only be performed after explicit confirmation by the user. The default port indicates that this functionality is not available.
    fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        Err(crate::AppError::unsupported(
            "当前数据仓储不支持备份并全新初始化",
        ))
    }

    /// An independent, isolated root is created only after explicit confirmation by the user. By default, the port is not specified, thereby avoiding any potential false successes.
    fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        Err(crate::AppError::unsupported(
            "当前数据仓储不支持创建隔离工作区",
        ))
    }
}

/// The use cases shared by desktop and console are implemented through a common facade. The details of disk transactions are kept in the repository adapter.
#[derive(Clone)]
pub struct DataMigrationService {
    repository: Arc<dyn DataMigrationRepository>,
}

impl DataMigrationService {
    /// Use migration adapters that rely on the same data root, to avoid direct access by the application to the file system or SQLite.
    pub fn new(repository: Arc<dyn DataMigrationRepository>) -> Self {
        Self { repository }
    }

    /// Pre-checking only returns the secure DTOs. Whether to continue the migration or enter a visible recovery state depends on the readiness status at the entry point.
    pub fn inspect(&self) -> AppResult<DataMigrationInspection> {
        self.repository.inspect()
    }

    /// Perform a migration or idempotent read operation once; when the result is unknown, the adapter retains the journal for subsequent safe forward rolling.
    pub fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.repository.migrate()
    }

    /// Forward the request for “backup and reinstallation” confirmed by the user. The unique storage system will perform the backup, verification, and initialization processes within the shared lock.
    pub fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        self.repository.backup_and_initialize()
    }

    /// Forwarding the user's confirmation to “using the new directory for startup”. Details related to isolation and initialization are kept in the infrastructure adapter.
    pub fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        self.repository.create_isolated_workspace()
    }
}

#[cfg(test)]
#[path = "../tests/unit/data_migration.rs"]
mod tests;

//! It serves as the only authoritative read-only classifier for external plugin directories, as well as providing an isolated entry point for legacy materials.
//!
//! The classifier categorizes each direct sub-item under `plugins/` as either known current layout,
//! harmless system garbage, or items that can be automatically isolated or protected. During the
//! pre-check phase, no files are written to disk. Only when explicitly calling
//! `reconcile_with_quarantine` or migrating the entry inside the lock will recoverable materials be
//! moved to `.kerminal-recovery/<timestamp>-<uuid>/originals/plugins/`.
//!
//! @author kongweiguang

use std::{
    ffi::OsStr,
    fs::{self, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use chrono::Utc;
use kerminal_application::{
    AppError, AppResult,
    data_migration::{
        DataMigrationBlocker, DataMigrationIssue, DataMigrationNotice, DataMigrationSubsystem,
        PluginLayoutReadiness, RecoveredItem, RecoveryImpact, StartupRecoverySummary,
    },
};
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId};

use super::{
    layout,
    store::{self, PluginRecoveryDisposition},
};
use kerminal_storage::storage::{AtomicCommitError, remove_file_with_parent_sync};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
const RECOVERY_ROOT: &str = ".kerminal-recovery";
const ORIGINALS_DIRECTORY: &str = "originals";
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const OS_JUNK: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
const LEGACY_RESIDUE_DIRECTORIES: [&str; 6] = [
    ".migration",
    ".backup",
    "_incoming",
    "packages",
    "staging",
    "backup",
];

/// The classification result determines whether the plugin layout can be allowed directly; protected materials are downgraded to built-in mode instead of blocking the entire application.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginLayoutClass {
    Fresh,
    Current,
    /// Retain compatible variants; the new classifier no longer uses blocking for security purposes. The protected layout enters `Current` + built-in mode.
    Recovery,
}

/// The read-only classification involves structural issues, is compatible with older blocking fields and isolation mechanisms. It does not involve any side effects related to disk writes.
///
/// @author kongweiguang
pub struct PluginLayoutInspection {
    pub class: PluginLayoutClass,
    /// Old fields are retained for those who have not been upgraded to recognize genuine blockages. Self-healing mechanisms and built-in degradation mechanisms remain inactive.
    pub blockers: Vec<DataMigrationBlocker>,
    pub notices: Vec<DataMigrationNotice>,
    /// It consists of a structured list of questions. Additionally, it provides fields and methods, enabling compatibility with both pre-checking and recovery summarization mechanisms.
    pub issues: Vec<DataMigrationIssue>,
    root: PathBuf,
    quarantine: Vec<PluginQuarantineEntry>,
    builtin_only_required: bool,
    maintenance_required: bool,
}

/// Each item to be isolated includes information about the original path, controlled relative path,
/// and classification code. `copy_before_remove` is used for restoration purposes. It is necessary
/// to fully copy the file and synchronize the restored copy before removing the original file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginQuarantineEntry {
    pub source: PathBuf,
    pub relative_path: String,
    pub reason_code: String,
    pub copy_before_remove: bool,
}

/// A single isolated entry only reveals the controlled relative path, cause code, and impact level, which are used to display in the recovery summary.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedPluginItem {
    pub original_relative_path: String,
    pub backup_relative_path: String,
    pub reason_code: String,
    pub impact: RecoveryImpact,
}

/// Isolated execution receipt; the protected layout returns `builtin_only = true` and does not create a recovery directory.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginQuarantineReport {
    pub recovery_dir_relative_path: Option<String>,
    pub items: Vec<QuarantinedPluginItem>,
    pub builtin_only: bool,
}

impl PluginQuarantineReport {
    /// Determine whether the file has been actually moved or copied. This helps prevent the creation of empty recovery directories due to no actual changes having occurred.
    ///
    /// @author kongweiguang
    pub fn is_empty(&self) -> bool {
        self.recovery_dir_relative_path.is_none() && self.items.is_empty()
    }

    /// Converted to application-level recovery records, maintaining a single, controlled relative path and reason code semantics.
    ///
    /// @author kongweiguang
    pub fn recovered_items(&self) -> Vec<RecoveredItem> {
        self.items
            .iter()
            .map(|item| RecoveredItem {
                subsystem: DataMigrationSubsystem::Plugins,
                original_relative_path: item.original_relative_path.clone(),
                backup_relative_path: item.backup_relative_path.clone(),
                reason_code: item.reason_code.clone(),
                impact: item.impact,
            })
            .collect()
    }

    /// Generating a summary of the restoration process. The "built-in mode" is represented by
    /// `PluginLayoutInspection::requires_builtin_only()`, preventing any global degradation markers
    /// from being created during the restoration process.
    ///
    /// @author kongweiguang
    pub fn recovery_summary(&self) -> StartupRecoverySummary {
        StartupRecoverySummary {
            recovery_dir_relative_path: self.recovery_dir_relative_path.clone(),
            items: self.recovered_items(),
            isolated_workspace: false,
            previous_root_backup_name: None,
        }
    }
}

impl PluginLayoutInspection {
    /// For data migration pre-checking, it is necessary to separately determine the plugin barriers. The protected layouts are allowed to operate in a degraded built-in mode instead of being completely blocked.
    ///
    /// @author kongweiguang
    pub fn readiness(&self) -> PluginLayoutReadiness {
        if !self.blockers.is_empty() {
            return PluginLayoutReadiness::Blocked;
        }
        match self.class {
            PluginLayoutClass::Fresh => PluginLayoutReadiness::Fresh,
            PluginLayoutClass::Current | PluginLayoutClass::Recovery => {
                PluginLayoutReadiness::Current
            }
        }
    }

    /// The cleaning of automatic isolation and recovery records still requires access to maintenance tasks. The protected layout remains with zero writes, thus not triggering any maintenance actions.
    ///
    /// @author kongweiguang
    pub fn requires_migration(&self) -> bool {
        self.maintenance_required
    }

    /// Return to the structured question list copy, which can be directly used for pre-checking, summarization, and distribution purposes.
    ///
    /// @author kongweiguang
    pub fn issues(&self) -> Vec<DataMigrationIssue> {
        self.issues.clone()
    }

    /// Returns the original absolute path and error code that need to be isolated. The caller only reads the information from the plan, without any attempt to write data to disk.
    ///
    /// @author kongweiguang
    pub fn quarantine_paths(&self) -> Vec<(PathBuf, String)> {
        self.quarantine
            .iter()
            .map(|entry| (entry.source.clone(), entry.reason_code.clone()))
            .collect()
    }

    /// Returns the path and reason code related to the data element that needs to be isolated. These values are used directly by the recovery plan adapter to convert the element into a controllable item.
    ///
    /// @author kongweiguang
    pub fn quarantine_relative_paths(&self) -> Vec<(PathBuf, String)> {
        self.quarantine
            .iter()
            .map(|entry| {
                (
                    PathBuf::from(entry.relative_path.clone()),
                    entry.reason_code.clone(),
                )
            })
            .collect()
    }

    /// The entire isolation plan is exposed for reuse by the recovery engine, utilizing the same source path and eliminating any semantic differences.
    ///
    /// @author kongweiguang
    pub fn quarantine_entries(&self) -> &[PluginQuarantineEntry] {
        &self.quarantine
    }

    /// In the future, schemas that involve insecure paths or recovery records that cannot be proven to be valid will require a truly native implementation. Any plugins are prohibited from writing data to the disk.
    ///
    /// @author kongweiguang
    pub fn requires_builtin_only(&self) -> bool {
        self.builtin_only_required
    }

    /// Return to the root data structure where the pre-checking operation was performed. All isolated operations must be carried out in the controlled recovery directory under the same root structure.
    ///
    /// @author kongweiguang
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Execute isolation plan: The protected layout has zero writes. The materials can be fully
    /// retained in `.kerminal-recovery/<timestamp>-<uuid>/originals/plugins/` before the original
    /// items are removed.
    ///
    /// @author kongweiguang
    pub fn reconcile_with_quarantine(&self) -> AppResult<PluginQuarantineReport> {
        if self.builtin_only_required {
            return Ok(PluginQuarantineReport {
                recovery_dir_relative_path: None,
                items: Vec::new(),
                builtin_only: true,
            });
        }
        if self.quarantine.is_empty() {
            return Ok(PluginQuarantineReport::default());
        }
        let mut batch: Option<RecoveryBatch> = None;
        let mut items = Vec::new();
        for entry in &self.quarantine {
            let metadata = match fs::symlink_metadata(&entry.source) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(AppError::infrastructure_with_source(
                        "检查待隔离插件材料失败",
                        source,
                    ));
                }
            };
            if !layout::safe_metadata(&metadata) {
                return Err(AppError::conflict("待隔离插件材料已变为链接或重解析点"));
            }
            let file_name = entry
                .source
                .file_name()
                .ok_or_else(|| AppError::invalid("待隔离插件材料路径无效"))?;
            if batch.is_none() {
                batch = Some(RecoveryBatch::create(&self.root)?);
            }
            let Some(active_batch) = batch.as_mut() else {
                return Err(AppError::infrastructure("初始化插件恢复批次失败"));
            };
            let destination = active_batch.originals_directory.join(file_name);
            if fs::symlink_metadata(&destination).is_ok() {
                return Err(AppError::conflict("插件隔离目标已存在"));
            }
            if entry.copy_before_remove {
                copy_regular_file_preserving_original(&entry.source, &destination, &metadata)?;
            } else {
                fs::rename(&entry.source, &destination).map_err(|source| {
                    AppError::infrastructure_with_source("隔离插件遗留材料失败", source)
                })?;
            }
            items.push(QuarantinedPluginItem {
                original_relative_path: entry.relative_path.clone(),
                backup_relative_path: format!(
                    "{}/{}/{}/{}",
                    active_batch.relative_directory,
                    ORIGINALS_DIRECTORY,
                    layout::PLUGINS_DIRECTORY,
                    file_name.to_string_lossy()
                ),
                reason_code: entry.reason_code.clone(),
                impact: RecoveryImpact::Notice,
            });
        }
        let recovery_dir_relative_path = batch.map(|batch| batch.relative_directory);
        Ok(PluginQuarantineReport {
            recovery_dir_relative_path,
            items,
            builtin_only: false,
        })
    }
}

/// Each isolation operation uses a separate batch of timestamps and UUIDs. The path is fixed and can be audited.
struct RecoveryBatch {
    relative_directory: String,
    originals_directory: PathBuf,
}

impl RecoveryBatch {
    /// Check and create recovery directories step by step. Any existing links, redirections, or ordinary files with the same name should be rejected.
    ///
    /// @author kongweiguang
    fn create(root: &Path) -> AppResult<Self> {
        let batch_name = format!(
            "{}-{}",
            Utc::now().format("%Y%m%dT%H%M%SZ"),
            uuid::Uuid::new_v4()
        );
        let segments = [
            RECOVERY_ROOT,
            batch_name.as_str(),
            ORIGINALS_DIRECTORY,
            layout::PLUGINS_DIRECTORY,
        ];
        let originals_directory = ensure_safe_directory_chain(root, &segments)?;
        Ok(Self {
            relative_directory: format!("{RECOVERY_ROOT}/{batch_name}"),
            originals_directory,
        })
    }
}

/// Read-only entry point: Does not create root directories, locks, logs, recovery directories, or status information. Used for pre-checking data migration and organizing directories.
///
/// @author kongweiguang
pub fn inspect(root: &Path) -> AppResult<PluginLayoutInspection> {
    let plugins = layout::plugin_root(root);
    let metadata = match fs::symlink_metadata(&plugins) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(fresh_inspection(root));
        }
        Err(source) => return Err(io_error("检查插件目录失败", source)),
    };
    if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
        return Ok(protected_inspection(
            root,
            DataMigrationIssue {
                code: "plugin_unsafe_root".to_owned(),
                subsystem: DataMigrationSubsystem::Plugins,
                impact: RecoveryImpact::FeatureUnavailable,
                relative_path: Some(layout::PLUGINS_DIRECTORY.to_owned()),
                auto_recoverable: false,
                detail: Some("插件目录不是安全普通目录".to_owned()),
                suggested_actions: Vec::new(),
            },
        ));
    }

    let entries = list_entries(&plugins)?;
    if entries.is_empty() {
        return Ok(fresh_inspection(root));
    }

    let mut state = InspectionBuilder::new(root);
    for entry in entries {
        let name = entry.name.as_str();
        if is_os_junk(name) {
            continue;
        }
        let relative_path = format!("{}/{}", layout::PLUGINS_DIRECTORY, name);

        // Links, redirection points, and files of unknown types will never be ignored or automatically isolated. The system will remain operational, but all such cases will be handled in a degraded manner.
        if !layout::safe_metadata(&entry.metadata) {
            state.protected_issue(
                "plugin_unsafe_root",
                Some(relative_path),
                Some("插件目录项包含链接或重解析点".to_owned()),
            );
            continue;
        }

        if is_legacy_residue(name) {
            state.auto_issue(&entry, &relative_path, "plugin_legacy_residue", false);
            continue;
        }
        if is_crash_temp(name) {
            state.auto_issue(&entry, &relative_path, "plugin_crash_temp", false);
            continue;
        }
        if control_name_eq(name, layout::STATE_FILE) {
            state.classify_toml_state(&entry, &relative_path)?;
            continue;
        }
        if control_name_eq(name, layout::LEGACY_STATE_JSON_FILE) {
            state.classify_json_state(&entry, &relative_path)?;
            continue;
        }
        if control_name_eq(name, layout::BOOT_MARKER_FILE) {
            state.classify_boot_marker(&entry, &relative_path)?;
            continue;
        }
        if control_name_eq(name, "dev-reload.json")
            || control_name_eq(name, "dev-reload-result.json")
        {
            if entry.metadata.is_file() {
                continue;
            }
            state.auto_issue(&entry, &relative_path, "plugin_unknown_material", false);
            continue;
        }
        if is_known_directory(name) {
            if entry.metadata.is_dir() {
                if !control_name_eq(name, layout::CATALOG_CACHE_DIRECTORY) {
                    state.only_fresh_control = false;
                }
            } else {
                state.auto_issue(&entry, &relative_path, "plugin_unknown_material", false);
            }
            continue;
        }
        if store::is_recovery_name(OsStr::new(name)) {
            state.classify_recovery(&entry, &relative_path)?;
            continue;
        }
        if PluginId::parse(name).is_ok() && entry.metadata.is_dir() {
            state.only_fresh_control = false;
            continue;
        }
        state.auto_issue(&entry, &relative_path, "plugin_unknown_material", false);
    }
    Ok(state.finish())
}

/// Persist to disk the entire read-only classification before isolating it. Ensure that the classification and persist to disk use the same rule source.
///
/// @author kongweiguang
pub fn reconcile_with_quarantine(root: &Path) -> AppResult<PluginQuarantineReport> {
    inspect(root)?.reconcile_with_quarantine()
}

struct InspectionEntry {
    name: String,
    path: PathBuf,
    metadata: Metadata,
}

struct InspectionBuilder {
    root: PathBuf,
    issues: Vec<DataMigrationIssue>,
    quarantine: Vec<PluginQuarantineEntry>,
    only_fresh_control: bool,
    builtin_only_required: bool,
}

impl InspectionBuilder {
    /// Initializes the compatible fields for this classification. All blocking semantics are represented using structured issues.
    ///
    /// @author kongweiguang
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            issues: Vec::new(),
            quarantine: Vec::new(),
            only_fresh_control: true,
            builtin_only_required: false,
        }
    }

    /// Residual issues that can be automatically isolated should be addressed through notifications and isolation plans. Copies of these issues should be retained during the migration and maintenance phase, before they are completely removed.
    ///
    /// @author kongweiguang
    fn auto_issue(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
        code: &str,
        copy_before_remove: bool,
    ) {
        self.only_fresh_control = false;
        self.issues.push(DataMigrationIssue {
            code: code.to_owned(),
            subsystem: DataMigrationSubsystem::Plugins,
            impact: RecoveryImpact::Notice,
            relative_path: Some(relative_path.to_owned()),
            auto_recoverable: true,
            detail: None,
            suggested_actions: Vec::new(),
        });
        self.quarantine.push(PluginQuarantineEntry {
            source: entry.path.clone(),
            relative_path: relative_path.to_owned(),
            reason_code: code.to_owned(),
            copy_before_remove,
        });
    }

    /// The protected status only reduces the capabilities of external plugins. It does not involve any blocking measures, nor does it trigger automatic isolation procedures.
    ///
    /// @author kongweiguang
    fn protected_issue(
        &mut self,
        code: &str,
        relative_path: Option<String>,
        detail: Option<String>,
    ) {
        self.only_fresh_control = false;
        self.builtin_only_required = true;
        self.issues.push(DataMigrationIssue {
            code: code.to_owned(),
            subsystem: DataMigrationSubsystem::Plugins,
            impact: RecoveryImpact::FeatureUnavailable,
            relative_path,
            auto_recoverable: false,
            detail,
            suggested_actions: Vec::new(),
        });
    }

    /// `.boot.toml` shares detectors with store: It can ensure that damaged markers are
    /// automatically isolated. Those that are too large or don’t match the current schema will
    /// remain as they are, and the built-in mode will be used instead.
    ///
    /// @author kongweiguang
    fn classify_boot_marker(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
    ) -> AppResult<()> {
        match store::probe_boot_marker(&entry.path)
            .map_err(|source| io_error("检查插件启动标记失败", source))?
        {
            store::BootMarkerProbe::Missing | store::BootMarkerProbe::Valid(_) => Ok(()),
            store::BootMarkerProbe::Corrupt => {
                self.auto_issue(entry, relative_path, "plugin_corrupt_boot_marker", false);
                Ok(())
            }
            store::BootMarkerProbe::Oversized => {
                self.protected_issue(
                    "plugin_boot_marker_oversized",
                    Some(relative_path.to_owned()),
                    Some("启动标记超过 64 KiB 上限".to_owned()),
                );
                Ok(())
            }
            store::BootMarkerProbe::FutureSchema => {
                self.protected_issue(
                    "plugin_future_boot_schema",
                    Some(relative_path.to_owned()),
                    Some("启动标记使用未来 schema".to_owned()),
                );
                Ok(())
            }
        }
    }

    /// Differentiate between current/old versions, damaged files, and future-compatible TOML formats. Files that exceed the allowed limit or those belonging to future-proof schemas cannot be archived as damaged files.
    ///
    /// @author kongweiguang
    fn classify_toml_state(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
    ) -> AppResult<()> {
        self.only_fresh_control = false;
        let bytes = match read_state_file(&entry.path, &entry.metadata)? {
            StateFileRead::Bytes(bytes) => bytes,
            StateFileRead::Oversized => {
                self.protected_issue(
                    "plugin_state_oversized",
                    Some(relative_path.to_owned()),
                    Some("状态文件超过 16 MiB 上限".to_owned()),
                );
                return Ok(());
            }
            StateFileRead::Invalid => {
                self.auto_issue(entry, relative_path, "plugin_corrupt_state", false);
                return Ok(());
            }
        };
        let schema = probe_toml_schema(&bytes);
        if let Some(StateSchema::Future(schema)) = schema.as_ref() {
            self.protected_issue(
                "plugin_future_schema",
                Some(relative_path.to_owned()),
                Some(format!("schema {schema}")),
            );
            return Ok(());
        }
        match store::parse_toml_state(&bytes) {
            Ok(_) => Ok(()),
            Err(_) => {
                let code = if matches!(schema, Some(StateSchema::Value(value)) if value < PLUGIN_STORE_SCHEMA)
                {
                    "plugin_legacy_state"
                } else {
                    "plugin_corrupt_state"
                };
                self.auto_issue(entry, relative_path, code, false);
                Ok(())
            }
        }
    }

    /// It is necessary to distinguish between old versions of `state.json` (including schemas
    /// 1/2/3), damaged files, files that exceed the maximum size, and future JSON formats. Files
    /// with the `state.json` format will no longer be upgraded in place; all old formats will be
    /// transferred to `.kerminal-recovery/` for preservation and subsequent isolation.
    ///
    /// @author kongweiguang
    fn classify_json_state(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
    ) -> AppResult<()> {
        self.only_fresh_control = false;
        let bytes = match read_state_file(&entry.path, &entry.metadata)? {
            StateFileRead::Bytes(bytes) => bytes,
            StateFileRead::Oversized => {
                self.protected_issue(
                    "plugin_state_oversized",
                    Some(relative_path.to_owned()),
                    Some("状态文件超过 16 MiB 上限".to_owned()),
                );
                return Ok(());
            }
            StateFileRead::Invalid => {
                self.auto_issue(entry, relative_path, "plugin_corrupt_state", false);
                return Ok(());
            }
        };
        let schema = probe_json_schema(&bytes);
        if let Some(StateSchema::Future(schema)) = schema.as_ref() {
            self.protected_issue(
                "plugin_future_schema",
                Some(relative_path.to_owned()),
                Some(format!("schema {schema}")),
            );
            return Ok(());
        }
        let code = if matches!(schema, Some(StateSchema::Value(value)) if value <= PLUGIN_STORE_SCHEMA)
        {
            "plugin_legacy_state"
        } else {
            "plugin_corrupt_state"
        };
        self.auto_issue(entry, relative_path, code, false);
        Ok(())
    }

    /// The recovery records are automatically processed or downgraded based on the read-only
    /// disposition. Only “Applied/NotApplied” can prove the resolution of the deadlock. There is no
    /// baseline evidence for forks or old formats, so they must be retained as they are.
    ///
    /// @author kongweiguang
    fn classify_recovery(&mut self, entry: &InspectionEntry, relative_path: &str) -> AppResult<()> {
        self.only_fresh_control = false;
        if !entry.metadata.is_file() {
            self.protected_issue(
                "plugin_recovery_diverged",
                Some(relative_path.to_owned()),
                Some("恢复记录不是安全普通文件".to_owned()),
            );
            return Ok(());
        }
        match store::inspect_recovery_readonly_at(&self.root, &entry.path) {
            Ok(inspection) => match inspection.disposition() {
                PluginRecoveryDisposition::Applied | PluginRecoveryDisposition::NotApplied => {
                    self.auto_issue(entry, relative_path, "plugin_recovery_resolvable", true);
                    Ok(())
                }
                PluginRecoveryDisposition::Diverged | PluginRecoveryDisposition::Indeterminate => {
                    self.protected_issue(
                        "plugin_recovery_diverged",
                        Some(relative_path.to_owned()),
                        Some("恢复记录无法证明已生效或未生效".to_owned()),
                    );
                    Ok(())
                }
            },
            Err(_) => {
                self.protected_issue(
                    "plugin_recovery_diverged",
                    Some(relative_path.to_owned()),
                    Some("恢复记录无法安全解析或当前状态不可读".to_owned()),
                );
                Ok(())
            }
        }
    }

    /// Summary of categories: The protected layout remains stable at `Current`, and the automatic isolation of remaining elements does not interrupt the maintenance process.
    ///
    /// @author kongweiguang
    fn finish(self) -> PluginLayoutInspection {
        let class = if self.builtin_only_required {
            PluginLayoutClass::Current
        } else if self.only_fresh_control {
            PluginLayoutClass::Fresh
        } else {
            PluginLayoutClass::Current
        };
        let maintenance_required = !self.builtin_only_required && !self.quarantine.is_empty();
        PluginLayoutInspection {
            class,
            blockers: Vec::new(),
            notices: Vec::new(),
            issues: self.issues,
            root: self.root,
            quarantine: self.quarantine,
            builtin_only_required: self.builtin_only_required,
            maintenance_required,
        }
    }
}

/// Pre-check results that contain only empty or invalid control items will not result in the creation of any directories.
fn fresh_inspection(root: &Path) -> PluginLayoutInspection {
    PluginLayoutInspection {
        class: PluginLayoutClass::Fresh,
        blockers: Vec::new(),
        notices: Vec::new(),
        issues: Vec::new(),
        root: root.to_path_buf(),
        quarantine: Vec::new(),
        builtin_only_required: false,
        maintenance_required: false,
    }
}

/// When the root directory itself is not secure, it’s necessary to create a single, protected entity to address the issue. The original directory should remain unchanged during this process.
fn protected_inspection(root: &Path, issue: DataMigrationIssue) -> PluginLayoutInspection {
    PluginLayoutInspection {
        class: PluginLayoutClass::Current,
        blockers: Vec::new(),
        notices: Vec::new(),
        issues: vec![issue],
        root: root.to_path_buf(),
        quarantine: Vec::new(),
        builtin_only_required: true,
        maintenance_required: false,
    }
}

/// If there is a local I/O failure in the plugin directory, only the external plugins will be
/// downgraded. It is not possible to convert the data migration pre-check error into a full-fledged
/// error. The caller retains the original error source for tracing purposes; this return value does
/// not contain any information about the path or directory details.
pub fn builtin_fallback_inspection(root: &Path) -> PluginLayoutInspection {
    protected_inspection(
        root,
        DataMigrationIssue {
            code: "plugin_inspection_unavailable".to_owned(),
            subsystem: DataMigrationSubsystem::Plugins,
            impact: RecoveryImpact::FeatureUnavailable,
            relative_path: Some(layout::PLUGINS_DIRECTORY.to_owned()),
            auto_recoverable: false,
            detail: Some("插件目录暂时不可读，本次迁移仅使用内置插件能力".to_owned()),
            suggested_actions: Vec::new(),
        },
    )
}

/// On Windows/macOS, where case-insensitivity is allowed in file naming, file names are compared
/// using ASCII characters, with case being ignored. Reading and isolating files still involves
/// using the actual path returned by the directory entries.
fn control_name_eq(actual: &str, expected: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}

/// The junk files generated automatically by the system are simply ignored, and do not undergo any classification, blocking, or isolation processes.
fn is_os_junk(name: &str) -> bool {
    OS_JUNK.iter().any(|junk| control_name_eq(name, junk))
}

/// It is known that legacy directories must take precedence over plugin-related identifications. This ensures that ordinary directories with the same name are not mistakenly identified as plugins.
fn is_legacy_residue(name: &str) -> bool {
    LEGACY_RESIDUE_DIRECTORIES
        .iter()
        .any(|legacy| control_name_eq(name, legacy))
}

/// Crash-related temporary files are only identified by their known names in the Kerminal environment. Other ordinary files are handled using isolated methods for handling unknown types of files.
fn is_crash_temp(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(".tmp")
        || lower.starts_with(".plugin-recovery-stage-")
        || (lower.starts_with(".dev-reload-result.") && lower.ends_with(".tmp"))
}

/// Current layout shares the directory list; error types are converted from classification categories to recoverable or protected branches.
fn is_known_directory(name: &str) -> bool {
    [
        layout::DATA_DIRECTORY,
        layout::LOGS_DIRECTORY,
        layout::CATALOG_CACHE_DIRECTORY,
        layout::STAGING_DIRECTORY,
        layout::TRASH_DIRECTORY,
        layout::PENDING_DIRECTORY,
    ]
    .iter()
    .any(|expected| control_name_eq(name, expected))
}

/// Sort the collected direct sub-items by name, ensuring that the order of diagnosis remains stable. Additionally, never follow links to read the directory contents.
fn list_entries(directory: &Path) -> AppResult<Vec<InspectionEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory).map_err(|source| io_error("读取插件目录失败", source))?
    {
        let entry = entry.map_err(|source| io_error("读取插件目录失败", source))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| io_error("检查插件目录项失败", source))?;
        entries.push(InspectionEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path,
            metadata,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

/// The results of the state file reading process must be distinguished between “unreadable/non-normal files” and “files that have exceeded the maximum allowed limit”. This helps prevent the mistake of archiving future files as damaged files due to exceeding the limit.
enum StateFileRead {
    Bytes(Vec<u8>),
    Oversized,
    Invalid,
}

/// The schema compares itself with the current generation before narrowing down to `u32`. It covers the future integers that will be covered by `> u32::MAX`.
enum StateSchema {
    Value(u32),
    Future(String),
}

/// For positive integers, the schema first compares `u64` with the current generation. Only values that are not greater than the current generation can be narrowed down.
fn classify_schema(value: u64) -> StateSchema {
    if value > u64::from(PLUGIN_STORE_SCHEMA) {
        StateSchema::Future(value.to_string())
    } else {
        StateSchema::Value(value as u32)
    }
}

/// Files are read in a secure manner with no-follow behavior, and the maximum size of each file is strictly enforced. Any files that exceed this limit will be returned separately, and will never enter the automatic isolation process.
fn read_state_file(path: &Path, metadata: &Metadata) -> AppResult<StateFileRead> {
    if !metadata.is_file() || !layout::safe_metadata(metadata) {
        return Ok(StateFileRead::Invalid);
    }
    if metadata.len() > MAX_STATE_BYTES {
        return Ok(StateFileRead::Oversized);
    }
    let file = layout::open_read_no_follow(path)
        .map_err(|source| io_error("打开插件状态文件失败", source))?;
    let opened = file
        .metadata()
        .map_err(|source| io_error("读取插件状态元数据失败", source))?;
    if !opened.is_file() || !layout::safe_metadata(&opened) {
        return Ok(StateFileRead::Invalid);
    }
    if opened.len() > MAX_STATE_BYTES {
        return Ok(StateFileRead::Oversized);
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error("读取插件状态文件失败", source))?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Ok(StateFileRead::Oversized);
    }
    Ok(StateFileRead::Bytes(bytes))
}

/// Make every effort to extract the top-level `schema` from `state.toml`; when the parser overflows, revert to the original integer token scanning.
fn probe_toml_schema(bytes: &[u8]) -> Option<StateSchema> {
    let text = std::str::from_utf8(bytes).ok()?;
    if let Ok(value) = toml::from_str::<toml::Value>(text)
        && let Some(schema) = value.get("schema").and_then(toml::Value::as_integer)
    {
        if schema < 0 {
            return None;
        }
        return Some(classify_schema(schema as u64));
    }
    match store::scan_top_level_toml_integer(text, "schema") {
        Some(store::TomlIntegerToken::Value(value)) => Some(classify_schema(value)),
        Some(store::TomlIntegerToken::Overflow(raw)) => Some(StateSchema::Future(raw)),
        Some(store::TomlIntegerToken::NotInteger) | None => None,
    }
}

/// Map the shared JSON digital classification to the schema classification of the plugin layout.
fn map_json_schema_number(number: store::JsonSchemaNumber) -> Option<StateSchema> {
    match number {
        store::JsonSchemaNumber::Value(value) => Some(classify_schema(value)),
        store::JsonSchemaNumber::Future(raw) => Some(StateSchema::Future(raw)),
        store::JsonSchemaNumber::Invalid => None,
    }
}

/// Extract the top-level `schema` from the old `state.json`; if parsing fails, revert to the top-level original integer scanning.
fn probe_json_schema(bytes: &[u8]) -> Option<StateSchema> {
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(value) => value
            .get("schema")
            .and_then(store::probe_json_schema_number)
            .and_then(map_json_schema_number),
        Err(_) => {
            let text = std::str::from_utf8(bytes).ok()?;
            store::scan_top_level_json_integer(text, "schema").and_then(map_json_schema_number)
        }
    }
}

/// Check and create the controlled directory chain step by step. Reject any links, re-parsements, or files with the same name as placeholders.
fn ensure_safe_directory_chain(root: &Path, segments: &[&str]) -> AppResult<PathBuf> {
    let mut current = root.to_path_buf();
    for segment in segments {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
                    return Err(AppError::conflict("隔离恢复目录路径不安全"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(source) => {
                        return Err(AppError::infrastructure_with_source(
                            "创建隔离恢复目录失败",
                            source,
                        ));
                    }
                }
                let metadata = fs::symlink_metadata(&current).map_err(|source| {
                    AppError::infrastructure_with_source("检查隔离恢复目录失败", source)
                })?;
                if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
                    return Err(AppError::conflict("隔离恢复目录路径不安全"));
                }
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查隔离恢复目录失败",
                    source,
                ));
            }
        }
    }
    Ok(current)
}

/// To restore a file, it must first be fully copied and synchronized to the recovery area. Only after that can the original file be deleted. If the copying fails, the original file will not be moved at all.
fn copy_regular_file_preserving_original(
    source: &Path,
    destination: &Path,
    metadata: &Metadata,
) -> AppResult<()> {
    if !metadata.is_file() || !layout::safe_metadata(metadata) {
        return Err(AppError::conflict("待恢复插件记录不是安全普通文件"));
    }
    let mut input = layout::open_read_no_follow(source)
        .map_err(|source| AppError::infrastructure_with_source("打开插件恢复记录失败", source))?;
    let opened = input
        .metadata()
        .map_err(|source| AppError::infrastructure_with_source("检查插件恢复记录失败", source))?;
    if !opened.is_file() || !layout::safe_metadata(&opened) || opened.len() != metadata.len() {
        return Err(AppError::conflict("插件恢复记录在复制前发生变化"));
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source| AppError::infrastructure_with_source("创建插件恢复副本失败", source))?;
    let mut buffer = [0u8; COPY_BUFFER_BYTES];
    let mut copied = 0u64;
    loop {
        let read = input.read(&mut buffer).map_err(|source| {
            AppError::infrastructure_with_source("读取插件恢复记录失败", source)
        })?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read]).map_err(|source| {
            AppError::infrastructure_with_source("写入插件恢复副本失败", source)
        })?;
        copied = copied.saturating_add(read as u64);
        if copied > metadata.len() {
            return Err(AppError::conflict("插件恢复记录在复制期间增长"));
        }
    }
    if copied != metadata.len() {
        return Err(AppError::conflict("插件恢复记录复制不完整"));
    }
    output
        .sync_all()
        .map_err(|source| AppError::infrastructure_with_source("同步插件恢复副本失败", source))?;
    drop(output);
    remove_file_with_parent_sync(source).map_err(|error| match error {
        AtomicCommitError::NotCommitted(source) | AtomicCommitError::CommitUnknown(source) => {
            AppError::infrastructure_with_source("移除已恢复插件记录失败", source)
        }
    })?;
    Ok(())
}

/// Wrap the underlying I/O errors as `AppError::infrastructure_with_source`, which does not reveal any details about the internal paths involved.
fn io_error(message: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(message, source)
}

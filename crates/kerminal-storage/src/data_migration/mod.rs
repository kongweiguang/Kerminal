//! It represents the root guard for user data in the current format, as well as the security recovery adapter.
//!
//! Versions 0.3.x and earlier use a simplified format conversion mechanism. This module is only responsible for handling these versions.
//! 1. The empty root directory (or those containing only harmless system-related files) initializes the current `.kerminal-format.toml` and `kerminal-config.md` values.
//! 2. The legal root mode is enabled, and necessary plugins that can self-repair are isolated accordingly.
//! 3. For old formats, future formats, damaged/oversized files, or unknown directories that are not
//!    empty, the protected `RecoveryRequired` window will be used. User data will never be
//!    overwritten. Two safe recovery options are provided: full backup reconstruction and independent
//!    isolation of the workspace.
//!
//! @author kongweiguang

mod fs_guard;
mod marker;
pub mod plugins;
mod recovery;

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    AppError, AppResult,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        BackupAndInitializeReport, DataMigrationBlocker, DataMigrationInspection,
        DataMigrationIssue, DataMigrationOutcome, DataMigrationReadiness, DataMigrationReport,
        DataMigrationRepository, DataMigrationSubsystem, IsolatedWorkspaceReport,
        PluginLayoutReadiness, RecoveryAction, RecoveryImpact, StartupDisposition,
        StartupRecoverySummary,
    },
};

use crate::storage::{RootLease, StorageCoordinator, StorageLock};

const OS_JUNK_FILES: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];

/// It’s a pure current format data root guard that is shared between the desktop and the headless entry point. The construction itself doesn’t involve any contact with the disk.
#[derive(Clone)]
pub struct FileDataMigrationRepository {
    root: PathBuf,
    storage: StorageCoordinator,
    host_types: Option<Arc<HostConfigurationCatalog>>,
}

impl FileDataMigrationRepository {
    /// The user data root has been bound to the resolved value. Locking and directory creation are delayed to ensure that `inspect` remains purely read-only.
    ///
    /// @author kongweiguang
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            storage: StorageCoordinator::new(root.clone()),
            root,
            host_types: None,
        }
    }

    /// The codec directories used during startup are frozen in place, ensuring that the built-in types match the configurations stored in the configuration repository.
    ///
    /// @author kongweiguang
    pub fn with_host_types(mut self, host_types: Arc<HostConfigurationCatalog>) -> Self {
        self.host_types = Some(host_types);
        self
    }

    /// When the entire backup instance holds exclusive rights to use the root resource, a new root instance is created. Internal locks are used to bypass shared leases, preventing self-locking situations.
    ///
    /// @author kongweiguang
    pub(crate) fn migrate_under_exclusive_lease(
        &self,
        exclusive_lease: &RootLease,
    ) -> AppResult<DataMigrationReport> {
        self.migrate_inner(Some(exclusive_lease))
    }

    /// Verify the identity of the built-in codec before any scanning or writing operations. Share the gate with `ConfigurationStore`.
    fn ensure_host_types(&self) -> AppResult<()> {
        if let Some(host_types) = self.host_types.as_deref() {
            crate::configuration::ensure_builtin_types(host_types)?;
        }
        Ok(())
    }

    /// The locking method to be used depends on whether the caller already possesses an exclusive root external lease.
    fn lock_storage<'a>(
        &'a self,
        exclusive_lease: Option<&RootLease>,
    ) -> AppResult<StorageLock<'a>> {
        match exclusive_lease {
            Some(lease) => self.storage.lock_under_exclusive_lease(lease),
            None => self.storage.lock(),
        }
        .map_err(|_| AppError::infrastructure("用户数据存储锁不可用"))
    }

    /// It belongs to the read-only root/marking/plugin category. No directories are created, files are not locked, and no materials are restored.
    /// - `ignore_storage_lock` should only be set to `true` when the process already holds `.storage.lock`. This prevents mistakenly identifying the lock file created by oneself as an unknown directory.
    /// - `allow_pending_backup_receipt` is only sent when `backup_and_initialize` already holds an exclusive lease on the resource, and this backup receipt has just been written. In such cases, `true` will be sent instead.
    fn inspect_inner(
        &self,
        ignore_storage_lock: bool,
        allow_pending_backup_receipt: bool,
    ) -> AppResult<DataMigrationInspection> {
        self.ensure_host_types()?;
        let root_meta = match fs::symlink_metadata(&self.root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(fresh_inspection());
            }
            Err(_) => {
                return Ok(root_protected_inspection(
                    DataMigrationBlocker::MarkerCorrupt,
                    "root_unreadable",
                    DataMigrationSubsystem::Root,
                    marker::MarkerFields::default(),
                ));
            }
        };
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Ok(root_protected_inspection(
                DataMigrationBlocker::UnknownNonEmptyRoot,
                "root_not_directory",
                DataMigrationSubsystem::Root,
                marker::MarkerFields::default(),
            ));
        }

        let details = marker::read_marker_detailed(&self.root)?;
        if details.protected_unclassifiable {
            return Ok(root_protected_inspection(
                DataMigrationBlocker::MarkerCorrupt,
                "marker_oversized_unclassifiable",
                DataMigrationSubsystem::FormatMarker,
                details.fields,
            ));
        }

        match details.state {
            marker::MarkerRead::Current => {
                let plugin_inspection = plugins::inspect_for_migration(&self.root);
                let plugin_layout = plugin_inspection.readiness();
                let needs_plugin_quarantine = plugin_inspection.requires_migration();
                let pending_backup = recovery::read_pending_backup_receipt(&self.root)?.is_some();
                let mut issues = plugin_inspection.issues().to_vec();
                issues.sort_by(|left, right| left.code.cmp(&right.code));
                let disposition = if needs_plugin_quarantine || pending_backup {
                    StartupDisposition::MaintenanceRequired
                } else {
                    StartupDisposition::Ready
                };
                Ok(DataMigrationInspection {
                    readiness: DataMigrationReadiness::Current,
                    data_format: Some(marker::CURRENT_DATA_FORMAT),
                    migration_contract: Some(marker::CURRENT_MIGRATION_CONTRACT),
                    blockers: Vec::new(),
                    notices: Vec::new(),
                    recovery_pending: false,
                    plugin_layout,
                    disposition,
                    issues,
                    available_actions: if disposition == StartupDisposition::MaintenanceRequired {
                        vec![RecoveryAction::Retry, RecoveryAction::OpenDataDirectory]
                    } else {
                        Vec::new()
                    },
                })
            }
            marker::MarkerRead::Missing => {
                if directory_is_empty_or_junk(
                    &self.root,
                    ignore_storage_lock,
                    allow_pending_backup_receipt,
                )? {
                    Ok(fresh_inspection())
                } else {
                    Ok(root_protected_inspection(
                        DataMigrationBlocker::UnknownNonEmptyRoot,
                        "unknown_non_empty_root",
                        DataMigrationSubsystem::Root,
                        marker::MarkerFields::default(),
                    ))
                }
            }
            marker::MarkerRead::Blocked(blocker) => {
                let code =
                    match &blocker {
                        DataMigrationBlocker::FutureDataFormat { .. } => {
                            if details.fields.migration_contract.is_some_and(|contract| {
                                contract > marker::CURRENT_MIGRATION_CONTRACT
                            }) {
                                "future_migration_contract"
                            } else {
                                "future_data_format"
                            }
                        }
                        DataMigrationBlocker::UnsupportedDataFormat { .. } => {
                            if details.fields.data_format == Some(marker::CURRENT_DATA_FORMAT) {
                                "unsupported_migration_contract"
                            } else {
                                "unsupported_data_format"
                            }
                        }
                        _ => "marker_corrupt",
                    };
                Ok(root_protected_inspection(
                    blocker,
                    code,
                    DataMigrationSubsystem::FormatMarker,
                    details.fields,
                ))
            }
        }
    }

    /// Perform empty root initialization or current root security maintenance; all protected roots will result in conflicts, with zero writes being performed.
    fn migrate_inner(&self, exclusive_lease: Option<&RootLease>) -> AppResult<DataMigrationReport> {
        self.ensure_host_types()?;
        let allow_pending_backup_receipt = exclusive_lease.is_some();
        let initial = self.inspect_inner(false, allow_pending_backup_receipt)?;
        if initial.requires_recovery() {
            return Err(AppError::conflict(
                "用户数据根受保护，请先在恢复窗口选择操作",
            ));
        }
        if initial.readiness == DataMigrationReadiness::Current
            && initial.disposition == StartupDisposition::Ready
        {
            return Ok(already_current_report(None));
        }

        let _storage_guard = self.lock_storage(exclusive_lease)?;
        // The lock internally rechecks the physical boundaries and format markers, to prevent any
        // external concurrent modifications between pre-checking and actual writing operations. The
        // `.storage.lock` created during this process (as well as the response files generated
        // during the backup process) are ignored.
        let under_lock = self.inspect_inner(true, allow_pending_backup_receipt)?;
        if under_lock.requires_recovery() {
            return Err(AppError::conflict(
                "用户数据根受保护，请先在恢复窗口选择操作",
            ));
        }

        let mut recovery_summary: Option<StartupRecoverySummary> = None;
        let outcome = if under_lock.readiness == DataMigrationReadiness::Fresh {
            let guide_path = self.root.join("kerminal-config.md");
            if fs::symlink_metadata(&guide_path).is_err() {
                let _ = fs_guard::commit_bytes_no_replace(
                    &guide_path,
                    &crate::configuration::managed_config_guide(),
                    "初始化配置指南失败",
                );
            }
            let marker_path = self.root.join(marker::MARKER_FILE_NAME);
            fs_guard::commit_bytes_no_replace(
                &marker_path,
                &marker::current_marker_bytes(),
                "初始化用户数据格式标记失败",
            )?;
            DataMigrationOutcome::Initialized
        } else {
            let plugin_snapshot = plugins::inspect_for_migration(&self.root);
            if plugin_snapshot.requires_migration() {
                let plugin_report = plugin_snapshot.reconcile_with_quarantine()?;
                let summary = plugin_report.recovery_summary();
                if !summary.is_empty() {
                    recovery_summary = Some(summary);
                }
            }
            DataMigrationOutcome::AlreadyCurrent
        };

        let pending_backup = recovery::read_pending_backup_receipt(&self.root)?;
        if let Some(backup_directory_name) = pending_backup.as_deref() {
            let summary = recovery_summary.get_or_insert_with(StartupRecoverySummary::default);
            summary.previous_root_backup_name = Some(backup_directory_name.to_owned());
        }
        if pending_backup.is_some() {
            recovery::clear_pending_backup_receipt(&self.root)?;
        }

        Ok(DataMigrationReport {
            outcome,
            changed_file_count: usize::from(outcome == DataMigrationOutcome::Initialized),
            resumed: false,
            backup_relative_path: None,
            backup_relative_paths: Vec::new(),
            plugin_layout: None,
            recovery_summary,
        })
    }
}

impl DataMigrationRepository for FileDataMigrationRepository {
    /// Read-only pre-check of the root directory format and plugin layout, without generating any file-side effects.
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        self.inspect_inner(false, false)
    }

    /// Initialize the empty root or perform current root maintenance. Any operation that involves non-current/non-protected roots will result in a failure.
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.migrate_inner(None)
    }

    /// After the user provides explicit confirmation, the original root directory will be backed up to a sibling directory, and a new root structure will be established.
    fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        recovery::backup_and_initialize(self)
    }

    /// After explicit confirmation by the user, a separate isolated workspace is created and initialized, without touching the original root.
    fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        recovery::create_isolated_workspace(self)
    }
}

/// Determine whether the directory is empty, or contains only those files generated automatically
/// by the operating system (`.storage.lock` will be ignored during lock-based rechecks;
/// `.kerminal-recovery/pending-root-backup.json` will be allowed for newly created files during
/// initialization of the entire backup). Any other files, symbolic links, or subdirectories are
/// considered to be unknown and potentially empty directories, so as to protect user data.
fn directory_is_empty_or_junk(
    root: &Path,
    ignore_storage_lock: bool,
    allow_pending_backup_receipt: bool,
) -> AppResult<bool> {
    for entry in fs_guard::read_dir_sorted(root, "读取用户数据目录失败")? {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ignore_storage_lock && name_str == ".storage.lock" {
            continue;
        }
        if allow_pending_backup_receipt
            && name_str == recovery::RECOVERY_DIRECTORY
            && recovery::directory_contains_only_pending_backup_receipt(&entry.path())?
        {
            continue;
        }
        if !OS_JUNK_FILES.contains(&name_str.as_ref()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Constructing a new, empty root for the read-only pre-check results.
fn fresh_inspection() -> DataMigrationInspection {
    DataMigrationInspection {
        readiness: DataMigrationReadiness::Fresh,
        data_format: None,
        migration_contract: None,
        blockers: Vec::new(),
        notices: Vec::new(),
        recovery_pending: false,
        plugin_layout: PluginLayoutReadiness::Fresh,
        disposition: StartupDisposition::MaintenanceRequired,
        issues: Vec::new(),
        available_actions: Vec::new(),
    }
}

/// Construct a unified recovery window preview for protected roots (old format, future format, damaged files, or empty/unknown directories).
fn root_protected_inspection(
    blocker: DataMigrationBlocker,
    code: &'static str,
    subsystem: DataMigrationSubsystem,
    fields: marker::MarkerFields,
) -> DataMigrationInspection {
    let actions = vec![
        RecoveryAction::BackupAndInitialize,
        RecoveryAction::OpenIsolatedWorkspace,
        RecoveryAction::OpenDataDirectory,
        RecoveryAction::CopyDiagnostics,
        RecoveryAction::Exit,
    ];
    let issue = DataMigrationIssue {
        code: code.to_owned(),
        subsystem,
        impact: RecoveryImpact::RootProtected,
        relative_path: (subsystem == DataMigrationSubsystem::FormatMarker)
            .then(|| marker::MARKER_FILE_NAME.to_owned()),
        auto_recoverable: false,
        detail: None,
        suggested_actions: vec![
            RecoveryAction::BackupAndInitialize,
            RecoveryAction::OpenIsolatedWorkspace,
        ],
    };
    DataMigrationInspection {
        readiness: DataMigrationReadiness::Blocked,
        data_format: fields.data_format,
        migration_contract: fields.migration_contract,
        blockers: vec![blocker],
        notices: Vec::new(),
        recovery_pending: false,
        plugin_layout: PluginLayoutReadiness::Fresh,
        disposition: StartupDisposition::RecoveryRequired,
        issues: vec![issue],
        available_actions: actions,
    }
}

/// Unify the current format and make the receipts idempotent.
fn already_current_report(recovery_summary: Option<StartupRecoverySummary>) -> DataMigrationReport {
    DataMigrationReport {
        outcome: DataMigrationOutcome::AlreadyCurrent,
        changed_file_count: 0,
        resumed: false,
        backup_relative_path: None,
        backup_relative_paths: Vec::new(),
        plugin_layout: None,
        recovery_summary,
    }
}

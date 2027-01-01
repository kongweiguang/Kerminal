//! 纯当前格式用户数据根守卫与安全恢复适配器。
//!
//! 0.3.x 与早期格式转换逻辑已彻底移除；本模块只负责：
//! 1. 空根（或仅含无害系统垃圾文件）初始化当前 `.kerminal-format.toml` 与 `kerminal-config.md`；
//! 2. 合法当前根放行启动，并按需隔离可自愈的插件残留；
//! 3. 旧格式、未来格式、损坏/超大标记或非空未知目录进入受保护的 `RecoveryRequired` 窗口，
//!    绝不覆盖用户数据，并提供整根备份重建与独立隔离工作区两个安全恢复动作。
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

/// 桌面与无头入口共用的纯当前格式数据根守卫；构造本身不触碰磁盘。
#[derive(Clone)]
pub struct FileDataMigrationRepository {
    root: PathBuf,
    storage: StorageCoordinator,
    host_types: Option<Arc<HostConfigurationCatalog>>,
}

impl FileDataMigrationRepository {
    /// 绑定已解析的用户数据根；延迟建锁与建目录，确保 `inspect` 保持纯只读。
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

    /// 注入启动时冻结的 codec 目录，保证内置类型校验与配置仓储一致。
    ///
    /// @author kongweiguang
    pub fn with_host_types(mut self, host_types: Arc<HostConfigurationCatalog>) -> Self {
        self.host_types = Some(host_types);
        self
    }

    /// 整根备份已持有独占根外租约时初始化新根；内部锁跳过共享租约以避免自锁。
    ///
    /// @author kongweiguang
    pub(crate) fn migrate_under_exclusive_lease(
        &self,
        exclusive_lease: &RootLease,
    ) -> AppResult<DataMigrationReport> {
        self.migrate_inner(Some(exclusive_lease))
    }

    /// 在任何扫描或写入前校验内置 codec 身份，与 `ConfigurationStore` 共用门禁。
    fn ensure_host_types(&self) -> AppResult<()> {
        if let Some(host_types) = self.host_types.as_deref() {
            crate::configuration::ensure_builtin_types(host_types)?;
        }
        Ok(())
    }

    /// 根据调用方是否已持有独占根外租约选择加锁方式。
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

    /// 纯只读根/标记/插件分类；绝不创建目录、锁文件或恢复材料。
    /// - `ignore_storage_lock` 仅在已持有本进程 `.storage.lock` 时传 `true`，避免把自己刚创建的锁文件误判为未知目录；
    /// - `allow_pending_backup_receipt` 仅在 `backup_and_initialize` 已持有独占租约且刚写入本次备份回执时传 `true`。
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

    /// 执行空根初始化或当前根安全维护；受保护根一律返回冲突，零写入。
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
        // 锁内重新检查物理边界与格式标记，防止锁前预检与写入之间出现外部并发修改；
        // 忽略本操作刚刚创建的 `.storage.lock`（以及整根备份刚耐久写入的回执目录）。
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
    /// 只读预检根目录格式与插件布局，不产生任何文件副作用。
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        self.inspect_inner(false, false)
    }

    /// 初始化空根或执行当前根维护，对任何非当前/受保护根严格 fail closed。
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.migrate_inner(None)
    }

    /// 用户显式确认后将原根整根备份到兄弟目录并初始化新根。
    fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        recovery::backup_and_initialize(self)
    }

    /// 用户显式确认后创建并初始化独立隔离工作区，不触碰原根。
    fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        recovery::create_isolated_workspace(self)
    }
}

/// 判断目录是否为空，或仅包含 OS 自动生成的垃圾文件（持锁重检时忽略 `.storage.lock`；
/// 整根备份初始化新根时允许刚写入的 `.kerminal-recovery/pending-root-backup.json`）；
/// 任何其他文件、符号链接或子目录都保守视为未知非空目录以保护用户数据。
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

/// 构造全新空根的只读预检结果。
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

/// 构造受保护根（旧格式、未来格式、损坏标记或非空未知目录）的统一恢复窗口预检结果。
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

/// 统一当前格式幂等回执。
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

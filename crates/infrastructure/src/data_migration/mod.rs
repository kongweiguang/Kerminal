//! 将旧格式判定、规划和磁盘提交收口到同一迁移 adapter。
//!
//! @author kongweiguang

mod agents;
mod configuration;
mod inspection;
mod journal;
mod marker;
mod offline_guard;
mod operational_state;
pub mod plugins;
mod profile_hosts;
mod profile_import;
mod recovery;
mod sqlite;
mod transaction;
mod vault;
mod window_state;
mod workspace;

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    AppError, AppResult,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        BackupAndInitializeReport, DataMigrationBlocker, DataMigrationInspection,
        DataMigrationOutcome, DataMigrationReadiness, DataMigrationReport, DataMigrationRepository,
        DataMigrationSubsystem, IsolatedWorkspaceReport, ProfileImportPreview,
        StartupRecoverySummary,
    },
};

use crate::storage::{RootLease, StorageCoordinator, StorageLock};
use zeroize::Zeroize;

/// 隔离收敛最多复核轮次；实际循环以隔离计划集合不再变化或活动根无移除进展提前退出。
const MAX_QUARANTINE_ROUNDS: usize = 8;

/// 业务 planner 对单个固定相对路径提出的 CAS 内容变更。
///
/// `None` 表示该文件按预期缺失；实际提交前 core 仍会重新读取并核对。
#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileEdit {
    pub relative_path: PathBuf,
    pub before: Option<Vec<u8>>,
    pub after: Vec<u8>,
}

impl fmt::Debug for FileEdit {
    /// 迁移项可能包含旧环境变量或新 Vault 密钥；诊断只展示路径与字节数量。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileEdit")
            .field("relative_path", &self.relative_path)
            .field("before_bytes", &self.before.as_ref().map(Vec::len))
            .field("after_bytes", &self.after.len())
            .finish()
    }
}

impl Drop for FileEdit {
    /// dry-run 和失败路径同样清除计划中的密钥与用户配置字节，避免普通 Vec 长期残留。
    fn drop(&mut self) {
        if let Some(before) = &mut self.before {
            before.zeroize();
        }
        self.after.zeroize();
    }
}

/// 适配桌面与 console 的显式迁移存储入口；构造本身不触碰数据根。
#[derive(Clone)]
pub struct FileDataMigrationRepository {
    root: PathBuf,
    storage: StorageCoordinator,
    legacy_window_state: Option<PathBuf>,
    legacy_instance_check: bool,
    host_types: Option<Arc<HostConfigurationCatalog>>,
}

impl FileDataMigrationRepository {
    /// 绑定调用方解析好的数据根；延迟创建锁与目录，确保 inspect 保持纯只读。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            storage: StorageCoordinator::new(root.clone()),
            root,
            legacy_window_state: None,
            legacy_instance_check: false,
            host_types: None,
        }
    }

    /// 只为正式默认根显式提供旧 Tauri 窗口状态位置；隔离根默认不会访问该位置。
    pub fn with_legacy_window_state(mut self, path: impl Into<PathBuf>) -> Self {
        self.legacy_window_state = Some(path.into());
        self
    }

    /// 启用旧版单实例探测；该探测不是跨平台租约，调用方还须遵守关闭旧版的离线约束。
    pub fn with_legacy_instance_check(mut self) -> Self {
        self.legacy_instance_check = true;
        self
    }

    /// 迁移必须在普通配置扫描前拿到同一目录，避免把已安装插件当成未知提供方。
    pub fn with_host_types(mut self, host_types: Arc<HostConfigurationCatalog>) -> Self {
        self.host_types = Some(host_types);
        self
    }
}

impl DataMigrationRepository for FileDataMigrationRepository {
    /// 只使用只读 scanner；不会创建根目录、共享锁、事务文件或 SQLite 辅助文件。
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        self.ensure_host_types()?;
        inspection::inspect_root(
            &self.root,
            self.legacy_window_state.as_deref(),
            self.host_types.as_deref(),
        )
    }

    /// apply 先取得共享根锁并重扫；当前 marker 与物理边界先于插件探测，
    /// 自动可恢复的材料在锁内完成校验备份隔离后再执行格式迁移或幂等读回。
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.migrate_inner(None)
    }

    /// 用户显式确认后整根备份并初始化新根，转发到唯一隔离引擎实现。
    fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        recovery::backup_and_initialize(self)
    }

    /// 用户显式确认后创建并初始化独立隔离根，转发到唯一隔离引擎实现。
    fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        recovery::create_isolated_workspace(self)
    }

    /// 预演仅读取两个指定根并复用实际规划，随机密钥仅在内存中生成并随计划清除。
    fn preview_legacy_profiles(&self, source_root: &Path) -> AppResult<ProfileImportPreview> {
        self.ensure_host_types()?;
        let source = self.validate_import_roots(source_root)?;
        let plan = profile_import::plan_profile_import(&source, &self.root)?;
        inspection::validate_edits(&self.root, &plan.edits)
            .map_err(|_| AppError::conflict("导入文件路径或源状态无效"))?;
        Ok(plan.preview)
    }

    /// 同时持有来源和目标的协作锁，按目标当前状态重新规划并通过单一事务提交。
    fn import_legacy_profiles(&self, source_root: &Path) -> AppResult<DataMigrationReport> {
        self.ensure_host_types()?;
        let source = self.validate_import_roots(source_root)?;
        let source_storage = StorageCoordinator::new(source.clone());
        let _source_guard = source_storage
            .lock()
            .map_err(|_| AppError::conflict("导入来源正在使用或无法取得存储锁"))?;
        let _target_guard = self
            .storage
            .lock()
            .map_err(|_| AppError::conflict("导入目标正在使用或无法取得存储锁"))?;
        let source = self.validate_import_roots(&source)?;
        let plan = profile_import::plan_profile_import(&source, &self.root)?;
        inspection::validate_edits(&self.root, &plan.edits)
            .map_err(|_| AppError::conflict("导入文件路径或源状态已变化"))?;
        if plan.edits.is_empty() {
            return Ok(already_current_report());
        }
        transaction::apply_current_profile_import_locked(&self.root, plan.edits)
    }
}

impl FileDataMigrationRepository {
    /// 整根备份已持有独占根租约时初始化新根；内部存储锁不再重复申请共享租约。
    pub(crate) fn migrate_under_exclusive_lease(
        &self,
        exclusive_lease: &RootLease,
    ) -> AppResult<DataMigrationReport> {
        self.migrate_inner(Some(exclusive_lease))
    }

    /// 普通迁移传 None 并取得共享根租约；独占备份传 Some 并复用调用方租约。
    fn migrate_inner(&self, exclusive_lease: Option<&RootLease>) -> AppResult<DataMigrationReport> {
        self.ensure_host_types()?;
        // 物理根与未来/超大 marker 是零写入门禁，必须早于根租约、.storage.lock 和 intent 恢复。
        ensure_migration_root_precheck(&self.root)?;
        recovery::validate_staging_intents(&self.root)?;
        let staging_pending = recovery::has_staging_intents(&self.root)?;
        let backup_receipt_pending = recovery::has_pending_backup_receipt(&self.root)?;
        let mut recovery_summary: Option<StartupRecoverySummary> = None;
        let sqlite_material_present = has_sqlite_material(&self.root);
        let initial = inspection::inspect_root_detailed(
            &self.root,
            self.legacy_window_state.as_deref(),
            self.host_types.as_deref(),
        )?;
        if initial.inspection.requires_recovery() {
            return Err(AppError::conflict("用户数据迁移预检存在阻断项"));
        }
        // 插件布局迁移与数据 marker 不是同一格式代：旧插件目录必须先迁移，不能走 guide-only 快路径。
        let plugin_gate = plugins::inspect(&self.root)?;
        if !plugin_gate.blockers.is_empty() {
            tracing::warn!("插件布局预检包含局部问题，已交由自动维护处理");
        }
        let plugin_settled =
            plugin_gate.readiness().is_settled() && !plugin_gate.requires_migration();
        let clean_current = initial.inspection.readiness == DataMigrationReadiness::Current
            && !initial.inspection.recovery_pending
            && initial.inspection.issues.is_empty()
            && initial.inspection.blockers.is_empty()
            && initial.quarantine.is_empty()
            && !staging_pending
            && !backup_receipt_pending
            && !sqlite_material_present;
        if plugin_settled && clean_current {
            match self.migrate_current_guide_only(exclusive_lease) {
                Ok(Some(report)) => return Ok(report),
                Ok(None) => {}
                Err(error) => {
                    // 指南同步仅是可选的辅助更新，失败不得阻断启动。
                    tracing::warn!(
                        error_code = error.public_code().as_str(),
                        message = error.public_message(),
                        "当前配置指南更新失败，已跳过"
                    );
                }
            }
        }
        let _storage_guard = self.lock_storage(exclusive_lease)?;
        // 锁内再次验证物理边界；旧根离线检查和 intent 恢复都必须在这道门禁之后。
        ensure_migration_root_precheck(&self.root)?;
        recovery::validate_staging_intents(&self.root)?;
        let staging_under_lock = recovery::has_staging_intents(&self.root)?;
        let marker_before_recovery = marker::read_marker(&self.root)?;
        let mut offline_checked = false;
        if self.legacy_instance_check
            && matches!(marker_before_recovery, marker::MarkerRead::Missing)
            && (staging_under_lock || initial.inspection.readiness != DataMigrationReadiness::Fresh)
        {
            // 有 pending intent 的无 marker 根也保守探测，避免把正式旧根误分类后先删除暂存数据。
            offline_guard::ensure_legacy_instance_stopped()?;
            offline_checked = true;
        }
        if staging_under_lock {
            // 只有物理根、protected marker 和旧版离线检查全部通过，才允许恢复并删除 staging。
            let summary = recovery::reconcile_staging_intents(&self.root)?;
            merge_recovery_summary(&mut recovery_summary, summary);
        }
        // reconciler 改变根内容后重新扫描，绝不沿用锁前的 quarantine.plan。
        let under_lock = inspection::inspect_root_detailed(
            &self.root,
            self.legacy_window_state.as_deref(),
            self.host_types.as_deref(),
        )?;
        if under_lock.inspection.requires_recovery() {
            return Err(AppError::conflict("用户数据迁移预检存在阻断项"));
        }
        // 无 intent 的普通旧根仍在首次写入前完成同一离线检查。
        if self.legacy_instance_check
            && !offline_checked
            && under_lock.inspection.readiness != DataMigrationReadiness::Fresh
            && matches!(
                marker::read_marker(&self.root)?,
                marker::MarkerRead::Missing
            )
        {
            offline_guard::ensure_legacy_instance_stopped()?;
        }
        // 插件自愈隔离先于数据格式迁移执行；外层与事务内只维护一次，避免重复扫描和归档。
        let plugin_snapshot = plugins::inspect(&self.root)?;
        if !plugin_snapshot.blockers.is_empty() {
            tracing::warn!("插件布局预检包含局部问题，已交由自动维护处理");
        }
        if plugin_snapshot.requires_migration() {
            let plugin_report = plugin_snapshot.reconcile_with_quarantine()?;
            merge_recovery_summary(&mut recovery_summary, plugin_report.recovery_summary());
        }
        let mut previous_plan_keys: Option<Vec<String>> = None;
        for _ in 0..MAX_QUARANTINE_ROUNDS {
            let detailed = inspection::inspect_root_detailed(
                &self.root,
                self.legacy_window_state.as_deref(),
                self.host_types.as_deref(),
            )?;
            if detailed.inspection.requires_recovery() {
                return Err(AppError::conflict("用户数据迁移预检存在阻断项"));
            }
            if detailed.quarantine.is_empty() {
                break;
            }
            let mut plan_keys = detailed
                .quarantine
                .iter()
                .map(|plan| plan.relative_path.to_string_lossy().replace('\\', "/"))
                .collect::<Vec<_>>();
            plan_keys.sort();
            plan_keys.dedup();
            if previous_plan_keys.as_deref() == Some(plan_keys.as_slice()) {
                break;
            }
            previous_plan_keys = Some(plan_keys);
            let summary = recovery::execute_quarantine(&self.root, &detailed.quarantine)?;
            // 以活动根实际移出项判定进展；仅备份不入驻或目标缺失不再重复建恢复目录。
            let made_progress = summary.items.iter().any(|item| {
                std::fs::symlink_metadata(self.root.join(Path::new(&item.original_relative_path)))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            });
            merge_recovery_summary(&mut recovery_summary, summary);
            if !made_progress {
                break;
            }
        }
        // 当前根且无 active journal 时，在同一把存储锁内完成 SQLite 深检与自愈。
        let current = inspection::inspect_root_detailed(
            &self.root,
            self.legacy_window_state.as_deref(),
            self.host_types.as_deref(),
        )?;
        let command_history_quarantine_pending = current
            .quarantine
            .iter()
            .any(|plan| plan.subsystem == DataMigrationSubsystem::CommandHistory);
        if current.inspection.readiness == DataMigrationReadiness::Current
            && !current.inspection.requires_recovery()
            && current.inspection.blockers.is_empty()
            && !current.inspection.recovery_pending
            && !command_history_quarantine_pending
            && has_sqlite_material(&self.root)
            && let Some(summary) = sqlite::heal_current_command_history_locked(&self.root)?
        {
            merge_recovery_summary(&mut recovery_summary, summary);
        }
        let mut report = transaction::apply_locked(
            &self.root,
            &self.legacy_window_state,
            self.host_types.as_deref(),
        )?;
        // apply 阶段也可能产生 SQLite 隔离摘要；与预检阶段合并，避免后写覆盖先写。
        if let Some(apply_summary) = report.recovery_summary.take() {
            merge_recovery_summary(&mut recovery_summary, apply_summary);
        }
        let pending_backup = recovery::read_pending_backup_receipt(&self.root)?;
        if let Some(backup_directory_name) = pending_backup.as_deref() {
            merge_recovery_summary(
                &mut recovery_summary,
                StartupRecoverySummary {
                    previous_root_backup_name: Some(backup_directory_name.to_owned()),
                    ..StartupRecoverySummary::default()
                },
            );
        }
        report.recovery_summary = recovery_summary;
        // 只有成功报告已经携带备份名，才允许清除 pending receipt。
        if pending_backup.is_some() {
            recovery::clear_pending_backup_receipt(&self.root)?;
        }
        Ok(report)
    }

    /// 按调用方租约模式取得存储锁，独占分支由 recovery 的外部守卫继续排除其他写者。
    fn lock_storage<'a>(
        &'a self,
        exclusive_lease: Option<&RootLease>,
    ) -> AppResult<StorageLock<'a>> {
        match exclusive_lease {
            Some(lease) => self.storage.lock_under_exclusive_lease(lease),
            None => self.storage.lock(),
        }
        .map_err(|_| AppError::infrastructure("用户数据迁移存储锁不可用"))
    }

    /// 在任何迁移扫描或写入前验证内置 codec 身份，与配置仓储使用相同门禁。
    fn ensure_host_types(&self) -> AppResult<()> {
        if let Some(host_types) = self.host_types.as_deref() {
            crate::configuration::ensure_builtin_types(host_types)?;
        }
        Ok(())
    }

    /// 仅允许旧来源与已完整迁移的目标；来源和目标解析为同一根时直接拒绝。
    fn validate_import_roots(&self, source_root: &Path) -> AppResult<PathBuf> {
        let source_metadata = std::fs::symlink_metadata(source_root)
            .map_err(|_| AppError::invalid("导入来源不存在或不可读取"))?;
        if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
            return Err(AppError::invalid("导入来源必须是普通目录"));
        }
        let source = std::fs::canonicalize(source_root)
            .map_err(|_| AppError::invalid("导入来源不存在或不可读取"))?;
        let target = std::fs::canonicalize(&self.root)
            .map_err(|_| AppError::invalid("导入目标不存在或不可读取"))?;
        if source.starts_with(&target) || target.starts_with(&source) {
            return Err(AppError::invalid("导入来源与目标不能相同或互相嵌套"));
        }
        let source_marker = marker::read_marker_detailed(&source)?;
        if source_marker.protected_unclassifiable {
            return Err(AppError::invalid("导入来源的格式标记超出安全读取范围"));
        }
        match source_marker.state {
            marker::MarkerRead::Missing | marker::MarkerRead::PreviousSupported(_) => {}
            marker::MarkerRead::Current => {
                return Err(AppError::invalid("来源已是当前格式，请选择旧版数据根"));
            }
            marker::MarkerRead::Blocked(
                DataMigrationBlocker::FutureDataFormat { .. }
                | DataMigrationBlocker::FutureMigrationContract { .. },
            ) => {
                return Err(AppError::invalid("导入来源的数据格式不受支持"));
            }
            // 可隔离的损坏/旧标记来源会在显式迁移中先备份再尽力迁移。
            marker::MarkerRead::Blocked(_) => {}
        }
        let source_inspection =
            inspection::inspect_root(&source, None, self.host_types.as_deref())?;
        if source_inspection.requires_recovery() || source_inspection.recovery_pending {
            return Err(AppError::conflict("导入来源需要先完成旧事务恢复"));
        }
        let current = inspection::inspect_current_fast_path(&self.root)?
            .ok_or_else(|| AppError::invalid("导入目标尚未完成当前格式初始化"))?;
        if current.readiness != DataMigrationReadiness::Current || current.recovery_pending {
            return Err(AppError::conflict("导入目标需要先完成现有迁移或恢复"));
        }
        let target_recovery = match self.host_types.as_deref() {
            Some(host_types) => {
                crate::configuration::inspect_current_configuration_with_host_types(
                    &self.root, host_types,
                )
            }
            None => crate::configuration::inspect_current_configuration(&self.root),
        };
        if target_recovery.mode != kerminal_domain::preferences::ConfigurationMode::ReadWrite {
            return Err(AppError::conflict("导入目标配置需要先恢复"));
        }
        Ok(source)
    }

    /// Only frozen guide edits may use this current-contract branch; recheck readiness under the
    /// shared root lock so a stale read cannot overwrite user edits or bypass pending recovery.
    ///
    /// @author kongweiguang
    fn migrate_current_guide_only(
        &self,
        exclusive_lease: Option<&RootLease>,
    ) -> AppResult<Option<DataMigrationReport>> {
        let guide_plan = match configuration::plan_current_config_guide_edit(&self.root) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::warn!(
                    error_code = error.public_code().as_str(),
                    message = error.public_message(),
                    "当前配置指南规划失败，已跳过"
                );
                return Ok(Some(already_current_report()));
            }
        };
        if guide_plan.is_none() {
            return Ok(Some(already_current_report()));
        }

        let _storage_guard = self.lock_storage(exclusive_lease)?;
        // 快路径也有同一把零写入门禁；锁前出现 intent 时退回主流程，不能越过 reconciler。
        ensure_migration_root_precheck(&self.root)?;
        if recovery::has_staging_intents(&self.root)? {
            return Ok(None);
        }
        // 快路径在锁内也必须重检插件布局，避免预检后出现待迁移或恢复材料。
        let plugin_gate = plugins::inspect(&self.root)?;
        if !plugin_gate.blockers.is_empty() || plugin_gate.requires_migration() {
            return Ok(None);
        }
        let Some(current) = inspection::inspect_current_fast_path(&self.root)? else {
            return Ok(None);
        };
        if current.requires_recovery() {
            return Err(AppError::conflict("用户数据迁移预检存在阻断项"));
        }
        if current.readiness != DataMigrationReadiness::Current
            || current.recovery_pending
            || !current.issues.is_empty()
            || !current.blockers.is_empty()
        {
            return Ok(None);
        }

        let guide_edit = match configuration::plan_current_config_guide_edit(&self.root) {
            Ok(Some(edit)) => edit,
            Ok(None) => return Ok(Some(already_current_report())),
            Err(error) => {
                tracing::warn!(
                    error_code = error.public_code().as_str(),
                    message = error.public_message(),
                    "当前配置指南规划失败，已跳过"
                );
                return Ok(Some(already_current_report()));
            }
        };
        match transaction::apply_current_guide_locked(&self.root, guide_edit) {
            Ok(report) => Ok(Some(report)),
            Err(error) => {
                tracing::warn!(
                    error_code = error.public_code().as_str(),
                    message = error.public_message(),
                    "当前配置指南更新失败，已跳过"
                );
                Ok(Some(already_current_report()))
            }
        }
    }
}

/// 合并多轮隔离操作摘要；不同批次目录并存时指向 `.kerminal-recovery` 公共父目录，
/// 避免工作台按钮只看到最后一次隔离而隐藏 earlier backups。
fn merge_recovery_summary(
    target: &mut Option<StartupRecoverySummary>,
    next: StartupRecoverySummary,
) {
    if next.is_empty() {
        return;
    }
    match target {
        None => *target = Some(next),
        Some(existing) => {
            let existing_dir = existing.recovery_dir_relative_path.clone();
            let next_dir = next.recovery_dir_relative_path.clone();
            existing.items.extend(next.items);
            existing.recovery_dir_relative_path = match (existing_dir, next_dir) {
                (Some(left), Some(right)) if left != right => {
                    Some(recovery::RECOVERY_DIRECTORY.to_owned())
                }
                (Some(left), _) => Some(left),
                (None, right) => right,
            };
            existing.isolated_workspace |= next.isolated_workspace;
            if next.previous_root_backup_name.is_some() {
                existing.previous_root_backup_name = next.previous_root_backup_name;
            }
        }
    }
}

/// 迁移写入前的只读物理根/protected marker 门禁；缺失根仍可由后续锁初始化。
/// 链接、非目录、未来代和超大 marker 都返回 conflict，且此函数不创建任何文件或目录。
fn ensure_migration_root_precheck(root: &Path) -> AppResult<()> {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(AppError::conflict("用户数据根物理边界无法确认")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict("用户数据根不是普通目录"));
    }
    let details = marker::read_marker_detailed(root)?;
    let future = matches!(
        &details.state,
        marker::MarkerRead::Blocked(
            DataMigrationBlocker::FutureDataFormat { .. }
                | DataMigrationBlocker::FutureMigrationContract { .. }
        )
    );
    if details.protected_unclassifiable || future {
        return Err(AppError::conflict("受保护或未来格式的数据根禁止迁移"));
    }
    Ok(())
}

/// 快路径只有在主库及 sidecar 都不存在时才可跳过 SQLite 深检；任何读取错误都保守走锁内路径。
fn has_sqlite_material(root: &Path) -> bool {
    [
        "data/command.sqlite",
        "data/command.sqlite-wal",
        "data/command.sqlite-shm",
    ]
    .into_iter()
    .any(
        |relative| match std::fs::symlink_metadata(root.join(relative)) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        },
    )
}

/// 统一当前格式幂等回执，且不为只读路径创建根锁或本地文件。
fn already_current_report() -> DataMigrationReport {
    DataMigrationReport {
        outcome: DataMigrationOutcome::AlreadyCurrent,
        changed_file_count: 0,
        resumed: false,
        backup_relative_path: None,
        backup_relative_paths: Vec::new(),
        plugin_layout: None,
        recovery_summary: None,
    }
}

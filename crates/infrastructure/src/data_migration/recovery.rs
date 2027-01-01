//! 受保护数据根的用户显式恢复动作：整根备份并初始化、创建独立隔离工作区。
//!
//! 绝不静默覆盖或删除用户原有目录；整根重命名在根外独占租约保护下完成，并通过
//! `.kerminal-recovery/pending-root-backup.json` 持久化备份名回执以确保中断重试仍能交付。
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Component, Path},
};

use chrono::Utc;
use kerminal_application::{
    AppError, AppResult,
    data_migration::{BackupAndInitializeReport, IsolatedWorkspaceReport, StartupRecoverySummary},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::{RootLease, StorageLockError, acquire_root_lease_exclusive};

use super::{FileDataMigrationRepository, fs_guard};

pub(super) const RECOVERY_DIRECTORY: &str = ".kerminal-recovery";
const PENDING_BACKUP_RECEIPT_FILE: &str = "pending-root-backup.json";
const MAX_RECOVERY_JSON_BYTES: u64 = 16 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreviousRootBackupReceipt {
    backup_directory_name: String,
}

/// 读取并校验待交付的整根备份回执；损坏、链接或超限只记录告警并忽略，不阻断启动。
///
/// @author kongweiguang
pub(super) fn read_pending_backup_receipt(root: &Path) -> AppResult<Option<String>> {
    let relative = Path::new(RECOVERY_DIRECTORY).join(PENDING_BACKUP_RECEIPT_FILE);
    let path = match fs_guard::checked_relative_no_follow(root, &relative, "历史备份回执路径无效")
    {
        Ok(Some(path)) => path,
        Ok(None) => return Ok(None),
        Err(error) => {
            tracing::warn!(
                error_code = error.public_code().as_str(),
                "历史备份展示回执路径不安全，已忽略"
            );
            return Ok(None);
        }
    };
    let receipt: PreviousRootBackupReceipt =
        match fs_guard::read_bounded_json(&path, MAX_RECOVERY_JSON_BYTES, "读取历史备份回执失败")
        {
            Ok(receipt) => receipt,
            Err(error) => {
                tracing::warn!(
                    error_code = error.public_code().as_str(),
                    "历史备份展示回执损坏或不可安全读取，已忽略"
                );
                return Ok(None);
            }
        };
    if let Err(error) = validate_backup_directory_name(&receipt.backup_directory_name) {
        tracing::warn!(
            error_code = error.public_code().as_str(),
            "历史备份展示回执目录名无效，已忽略"
        );
        return Ok(None);
    }
    Ok(Some(receipt.backup_directory_name))
}

/// 新根创建后立即耐久记录备份名，确保后续步骤失败时重试仍能交付同一回执。
///
/// @author kongweiguang
pub(super) fn write_pending_backup_receipt(
    root: &Path,
    backup_directory_name: &str,
) -> AppResult<()> {
    validate_backup_directory_name(backup_directory_name)?;
    let recovery_root = root.join(RECOVERY_DIRECTORY);
    fs_guard::ensure_dir_chain(
        root,
        &recovery_root,
        "恢复目录越过数据根",
        "创建恢复目录失败",
    )?;
    let receipt = PreviousRootBackupReceipt {
        backup_directory_name: backup_directory_name.to_owned(),
    };
    fs_guard::write_json_no_replace(
        &recovery_root,
        PENDING_BACKUP_RECEIPT_FILE,
        &receipt,
        "记录整根备份回执失败",
    )
}

/// 确认 `.kerminal-recovery` 为普通目录且仅包含本次整根备份刚写入的普通回执文件，
/// 防止把未知非空目录或符号链接误判为可初始化的新根。
///
/// @author kongweiguang
pub(super) fn directory_contains_only_pending_backup_receipt(
    recovery_root: &Path,
) -> AppResult<bool> {
    let metadata = match fs::symlink_metadata(recovery_root) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(false),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(false);
    }
    let mut saw_receipt = false;
    for entry in fs_guard::read_dir_sorted(recovery_root, "读取恢复目录失败")? {
        let name = entry.file_name();
        if name == PENDING_BACKUP_RECEIPT_FILE {
            let entry_meta = fs::symlink_metadata(entry.path()).map_err(|source| {
                AppError::infrastructure_with_source("检查历史备份回执失败", source)
            })?;
            if entry_meta.file_type().is_symlink() || !entry_meta.is_file() {
                return Ok(false);
            }
            saw_receipt = true;
            continue;
        }
        return Ok(false);
    }
    Ok(saw_receipt)
}

/// 回执已并入成功报告后才删除；删除失败返回错误，避免伪造已交付。
///
/// @author kongweiguang
pub(super) fn clear_pending_backup_receipt(root: &Path) -> AppResult<()> {
    let relative = Path::new(RECOVERY_DIRECTORY).join(PENDING_BACKUP_RECEIPT_FILE);
    let Some(path) = fs_guard::checked_relative_no_follow(root, &relative, "历史备份回执路径无效")?
    else {
        return Ok(());
    };
    fs_guard::remove_file_synced(&path, "清理备份回执失败", "清理备份回执结果未知")
}

/// 用户显式确认的“备份并全新启动”：在独占根外租约内将原根重命名为唯一兄弟备份目录后再初始化新根。
///
/// @author kongweiguang
pub(super) fn backup_and_initialize(
    repository: &FileDataMigrationRepository,
) -> AppResult<BackupAndInitializeReport> {
    let root = &repository.root;
    validate_sibling_operation_root(root)?;
    let metadata = fs::symlink_metadata(root)
        .map_err(|source| AppError::infrastructure_with_source("检查待备份数据根失败", source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::invalid("待备份数据根必须是普通目录"));
    }
    let (parent, basename) =
        fs_guard::parent_and_basename(root, "数据根没有可用的父目录", "数据根名称无效")?;

    let exclusive_lease = acquire_exclusive_lease(root)?;
    // 借独占租约探测 `.storage.lock` 所有权，避免同线程重复申请共享租约自锁。
    let storage_guard = repository
        .storage
        .lock_under_exclusive_lease(&exclusive_lease)
        .map_err(|_| AppError::conflict("数据根正在被其他进程使用，无法执行整根备份"))?;
    drop(storage_guard);

    let metadata = fs::symlink_metadata(root)
        .map_err(|source| AppError::infrastructure_with_source("复核待备份数据根失败", source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict("数据根在备份前已变化"));
    }
    match fs::symlink_metadata(root.join(".storage.lock")) {
        Ok(_) => {
            return Err(AppError::conflict(
                "数据根锁在备份前再次出现，已取消整根备份",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "复核数据根锁失败",
                source,
            ));
        }
    }

    let backup_dir_name = unique_sibling_name(parent, basename, "backup")?;
    let backup_dir = parent.join(&backup_dir_name);
    fs::rename(root, &backup_dir)
        .map_err(|source| AppError::infrastructure_with_source("备份原数据根失败", source))?;
    let backup_ok = fs::symlink_metadata(&backup_dir)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir());
    let root_absent =
        matches!(fs::symlink_metadata(root), Err(error) if error.kind() == io::ErrorKind::NotFound);
    if !backup_ok || !root_absent {
        return Err(AppError::outcome_unknown_with_source(
            "原数据根重命名后的备份状态无法确认",
            BackupReceiptError {
                backup_directory_name: backup_dir_name,
            },
        ));
    }

    if let Err(source) = fs::create_dir(root) {
        return match fs::rename(&backup_dir, root) {
            Ok(()) => Err(AppError::infrastructure_with_source(
                "创建新数据根失败，原根已回滚",
                source,
            )),
            Err(rollback_error) => Err(backup_failure(
                "创建新数据根及回滚均失败，备份目录已保留",
                &backup_dir_name,
                rollback_error,
            )),
        };
    }

    write_pending_backup_receipt(root, &backup_dir_name)
        .map_err(|error| backup_failure("记录整根备份回执失败", &backup_dir_name, error))?;
    crate::vault::secure_directory(root).map_err(|error| {
        backup_failure("保护新数据根失败，备份目录已保留", &backup_dir_name, error)
    })?;

    let mut migration_report = repository
        .migrate_under_exclusive_lease(&exclusive_lease)
        .map_err(|error| {
            backup_failure("新根初始化失败，备份目录已保留", &backup_dir_name, error)
        })?;
    let mut recovery_summary = migration_report.recovery_summary.take().unwrap_or_default();
    recovery_summary.previous_root_backup_name = Some(backup_dir_name.clone());
    migration_report.recovery_summary = Some(recovery_summary);
    clear_pending_backup_receipt(root)
        .map_err(|error| backup_failure("交付整根备份回执后清理失败", &backup_dir_name, error))?;

    Ok(BackupAndInitializeReport {
        backup_directory_name: backup_dir_name,
        migration_report,
    })
}

/// 用户显式确认的“使用新目录启动”：在父目录创建独立私有新根并初始化，完全不触碰原根。
///
/// @author kongweiguang
pub(super) fn create_isolated_workspace(
    repository: &FileDataMigrationRepository,
) -> AppResult<IsolatedWorkspaceReport> {
    let root = &repository.root;
    let (parent, basename) =
        fs_guard::parent_and_basename(root, "数据根没有可用的父目录", "数据根名称无效")?;
    fs_guard::ensure_real_dir(parent, "隔离工作区父目录必须是普通目录")?;
    let isolated_name = unique_sibling_name(parent, basename, "isolated")?;
    let isolated_root = parent.join(isolated_name);
    fs::create_dir(&isolated_root)
        .map_err(|source| AppError::infrastructure_with_source("创建隔离工作区失败", source))?;
    crate::vault::secure_directory(&isolated_root)
        .map_err(|source| AppError::infrastructure_with_source("保护隔离工作区失败", source))?;
    let mut isolated_repository = FileDataMigrationRepository::new(isolated_root.clone());
    if let Some(host_types) = &repository.host_types {
        isolated_repository = isolated_repository.with_host_types(host_types.clone());
    }
    let mut migration_report = match isolated_repository.migrate_inner(None) {
        Ok(report) => report,
        Err(error) => {
            let _ = remove_tree_no_follow(&isolated_root);
            return Err(error);
        }
    };
    migration_report.recovery_summary = Some(StartupRecoverySummary {
        isolated_workspace: true,
        ..StartupRecoverySummary::default()
    });
    Ok(IsolatedWorkspaceReport {
        isolated_root,
        migration_report,
    })
}

/// 备份目录名必须是单一文件名，防止路径分隔符进入恢复元数据。
fn validate_backup_directory_name(name: &str) -> AppResult<()> {
    let mut components = Path::new(name).components();
    let valid = !name.is_empty()
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(AppError::conflict("备份目录名无效"))
    }
}

/// 整根备份要求绝对、非文件系统根且名称有效的路径，避免误搬系统目录。
fn validate_sibling_operation_root(root: &Path) -> AppResult<()> {
    if !root.is_absolute()
        || root.parent().is_none()
        || root
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name.is_empty())
    {
        return Err(AppError::invalid("数据根路径不适合执行整根备份"));
    }
    Ok(())
}

/// 生成同父目录内唯一 `<basename>-<kind>-<utc-ts>-<short-uuid>` 名称，绝不覆盖既有目录。
fn unique_sibling_name(parent: &Path, basename: &str, kind: &str) -> AppResult<String> {
    for _ in 0..16 {
        let timestamp = Utc::now().format("%Y%m%dT%H%M%SZ");
        let uuid = Uuid::new_v4().simple().to_string();
        let name = format!("{basename}-{kind}-{timestamp}-{}", &uuid[..8]);
        match fs::symlink_metadata(parent.join(&name)) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(name),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查恢复目标目录名失败",
                    source,
                ));
            }
        }
    }
    Err(AppError::conflict("无法生成唯一的恢复目录名"))
}

/// 递归清理本操作刚创建且初始化失败的隔离目录，绝不跟随符号链接。
fn remove_tree_no_follow(path: &Path) -> AppResult<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source("检查待移除目录失败", source))?;
    if metadata.file_type().is_symlink() {
        return Err(AppError::conflict("拒绝移除符号链接目录"));
    }
    if metadata.is_file() {
        return fs::remove_file(path)
            .map_err(|source| AppError::infrastructure_with_source("移除隔离文件失败", source));
    }
    if !metadata.is_dir() {
        return Err(AppError::conflict("拒绝移除非普通路径"));
    }
    for entry in fs_guard::read_dir_sorted(path, "读取待移除目录失败")? {
        remove_tree_no_follow(&entry.path())?;
    }
    fs::remove_dir(path)
        .map_err(|source| AppError::infrastructure_with_source("移除隔离目录失败", source))
}

/// 将根外独占租约竞争映射为明确冲突，避免误导成未知故障。
fn acquire_exclusive_lease(root: &Path) -> AppResult<RootLease> {
    acquire_root_lease_exclusive(root).map_err(|source| match source {
        StorageLockError::Locked => {
            AppError::conflict("数据根正在被其他进程使用，无法执行整根备份")
        }
        source => AppError::infrastructure_with_source("获取根外独占租约失败", source),
    })
}

/// 将精确备份目录名附入结构化诊断详情并保留原始错误 source。
fn backup_failure<E>(context: &'static str, backup_directory_name: &str, source: E) -> AppError
where
    E: std::error::Error + Send + Sync + 'static,
{
    AppError::infrastructure_with_detail(
        context,
        format!("previous_root_backup_name={backup_directory_name}"),
        source,
    )
}

#[derive(Debug)]
struct BackupReceiptError {
    backup_directory_name: String,
}

impl std::fmt::Display for BackupReceiptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "previous_root_backup_name={}",
            self.backup_directory_name
        )
    }
}

impl std::error::Error for BackupReceiptError {}

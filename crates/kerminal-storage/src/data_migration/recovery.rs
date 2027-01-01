//! Explicit recovery actions for the protected data root: entire backup and initialization, creation of a separate isolated workspace.
//!
//! Never silently overwrite or delete users’ existing directories. Renaming of entire directories
//! is performed under exclusive lease protection at the root level. Additionally, the backup names
//! are preserved through `.kerminal-recovery/pending-root-backup.json` to ensure that interrupted
//! operations can be resumed without issues.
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

/// Read and verify the entire backup record to be delivered. If the backup is damaged, corrupted, or exceeds the allowed size, only an alert will be generated, and the process will be ignored without causing any interruption in the delivery process.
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

/// After the new root is created, a backup name is generated for the durability records. This ensures that if subsequent steps fail, the system can still deliver the same response message.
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

/// Confirmed that `.kerminal-recovery` is a regular directory, and it contains only those return
/// files that were newly written during this backup process. This helps prevent the mistake of
/// treating unknown directories or symbolic links as potentially eligible candidates for
/// initialization as the new root directory.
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

/// The receipt is only deleted after being incorporated into the success report. If the deletion fails, an error will be returned to prevent any attempts at falsifying delivery records.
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

/// User explicitly selects the option “Back up and restart completely”. In this case, the original root directory will be renamed to a unique brother backup directory, and then a new root directory will be created.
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
    // Use exclusive leases to determine ownership of `.storage.lock` resources, thereby avoiding duplicate requests for shared leases by the same thread. This prevents self-locking issues.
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

/// Users explicitly choose to start the process using a new directory. This involves creating a separate private root directory and initializing it, without any impact on the original root directory.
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

/// The backup directory name must be a single file name. This ensures that any path separators are not included in the recovered metadata.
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

/// It requires a path that is absolute, not part of the file system root, and has a valid name. This helps prevent accidentally moving system directories.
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

/// Generate a unique `<basename>-<kind>-<utc-ts>-<short-uuid>` name within the same parent directory. Ensure that no existing directory is overwritten.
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

/// Recursively cleans the isolated directories that were created during this operation, but failed to initialize properly. These directories will not be tracked by any symbolic links.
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

/// Map exclusive root-outer lease conflicts as clear conflicts, to avoid misleading users into thinking of these issues as unknown failures.
fn acquire_exclusive_lease(root: &Path) -> AppResult<RootLease> {
    acquire_root_lease_exclusive(root).map_err(|source| match source {
        StorageLockError::Locked => {
            AppError::conflict("数据根正在被其他进程使用，无法执行整根备份")
        }
        source => AppError::infrastructure_with_source("获取根外独占租约失败", source),
    })
}

/// The exact backup directory name is included in the structured diagnostic details, along with the original error source.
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

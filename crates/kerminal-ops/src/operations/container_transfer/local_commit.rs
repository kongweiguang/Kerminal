//! After the container is downloaded to the local machine, all security-related tasks are performed, and the atomic files are submitted accordingly.
//!
//! @author kongweiguang

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    fs, io,
    path::{Path, PathBuf},
};

use kerminal_core::model::files::{ConflictPolicy, TransferKind};

use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};

/// A local submission plan has been completed, with all necessary checks for types and conflicts performed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalCommitAction {
    CreateDirectory {
        destination: PathBuf,
    },
    ReplaceFile {
        source: PathBuf,
        destination: PathBuf,
        bytes: u64,
        replace_existing: bool,
    },
}

/// It has been confirmed that the submission has been completed. Those cases where submission did not occur, as well as those with unknown status of the receipt, must be mapped separately. No automatic retries should be performed for cases with unknown results.
#[derive(Debug)]
pub(crate) enum LocalCommitError {
    Known(io::Error),
    Unknown(io::Error),
}

impl From<io::Error> for LocalCommitError {
    /// The pre-check for the regular file system failed. It appears that the submission of the target has not yet begun. Therefore, this issue is considered a confirmed error.
    fn from(error: io::Error) -> Self {
        Self::Known(error)
    }
}

/// The local directory is pre-iterated during the merge operation, enabling asynchronous queues to reliably request and record acknowledgments for each atomic item.
pub(crate) fn plan_local_archive(
    staging_root: &Path,
    archive_name: &str,
    destination: &Path,
    kind: TransferKind,
    conflict_policy: ConflictPolicy,
) -> Result<Vec<LocalCommitAction>, LocalCommitError> {
    let staged_object = staging_root.join(archive_name);
    let staged_metadata = fs::symlink_metadata(&staged_object)?;
    if staged_metadata.file_type().is_symlink() {
        return Err(invalid_data("暂存对象不能是符号链接").into());
    }
    let mut actions = Vec::new();
    match (kind, staged_metadata.is_file(), staged_metadata.is_dir()) {
        (TransferKind::File, true, _) => {
            plan_file(&staged_object, destination, conflict_policy, &mut actions)?;
        }
        (TransferKind::Directory, _, true) => {
            plan_directory(&staged_object, destination, conflict_policy, &mut actions)?;
        }
        _ => return Err(invalid_data("本机暂存对象类型与传输请求不匹配").into()),
    }
    Ok(actions)
}

/// Perform a local commit; the file will be renamed in the same directory as the storage, and only any missing paths will be created.
pub(crate) fn commit_local_action(
    action: &LocalCommitAction,
    owner: &str,
) -> Result<u64, LocalCommitError> {
    match action {
        LocalCommitAction::CreateDirectory { destination } => match fs::create_dir(destination) {
            Ok(()) => Ok(0),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                match fs::symlink_metadata(destination) {
                    Ok(metadata)
                        if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() =>
                    {
                        Ok(0)
                    }
                    Ok(_) => Err(conflict_error("目录目标在提交期间变为非目录项")),
                    Err(error) => Err(LocalCommitError::Known(error)),
                }
            }
            Err(error) => Err(LocalCommitError::Known(error)),
        },
        LocalCommitAction::ReplaceFile {
            source,
            destination,
            bytes,
            replace_existing,
        } => {
            commit_file(source, destination, *replace_existing, owner)?;
            Ok(*bytes)
        }
    }
}

/// Keep the target’s unique files intact. The “Overwrite” option will only replace ordinary files with the same name, and will not accidentally replace entire directories with new files.
fn plan_directory(
    source: &Path,
    destination: &Path,
    conflict_policy: ConflictPolicy,
    actions: &mut Vec<LocalCommitAction>,
) -> Result<(), LocalCommitError> {
    let source_metadata = fs::symlink_metadata(source)?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        return Err(invalid_data("暂存目录类型无效").into());
    }
    let merge_existing = match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            actions.push(LocalCommitAction::CreateDirectory {
                destination: destination.to_path_buf(),
            });
            false
        }
        Err(error) => return Err(LocalCommitError::Known(error)),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(conflict_error("目录目标类型与传输源不匹配"));
        }
        Ok(_) if conflict_policy != ConflictPolicy::Overwrite => {
            return Err(conflict_error("目录目标在提交前已出现冲突"));
        }
        Ok(_) => true,
    };

    let mut entries = fs::read_dir(source)?
        .map(|entry| entry.map(|entry| (entry.file_name(), entry.path())))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, source_entry) in entries {
        let destination_entry = destination.join(name);
        let metadata = fs::symlink_metadata(&source_entry)?;
        if metadata.file_type().is_symlink() {
            return Err(invalid_data("暂存目录包含链接项").into());
        }
        let child_policy = if merge_existing {
            ConflictPolicy::Overwrite
        } else {
            conflict_policy
        };
        if metadata.is_dir() {
            plan_directory(&source_entry, &destination_entry, child_policy, actions)?;
        } else if metadata.is_file() {
            plan_file(&source_entry, &destination_entry, child_policy, actions)?;
        } else {
            return Err(invalid_data("暂存目录包含特殊文件").into());
        }
    }
    Ok(())
}

/// New files will use the “no-clobber” setting. For existing ordinary files with the same name, atomic replacement will only occur under explicit Overwrite conditions.
fn plan_file(
    source: &Path,
    destination: &Path,
    conflict_policy: ConflictPolicy,
    actions: &mut Vec<LocalCommitAction>,
) -> Result<(), LocalCommitError> {
    let source_metadata = fs::symlink_metadata(source)?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return Err(invalid_data("暂存对象不是普通文件").into());
    }
    let replace_existing = match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(LocalCommitError::Known(error)),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(conflict_error("文件目标类型与传输源不匹配"));
        }
        Ok(_) if conflict_policy == ConflictPolicy::Overwrite => true,
        Ok(_) => return Err(conflict_error("文件目标在提交前已出现冲突")),
    };
    actions.push(LocalCommitAction::ReplaceFile {
        source: source.to_path_buf(),
        destination: destination.to_path_buf(),
        bytes: source_metadata.len(),
        replace_existing,
    });
    Ok(())
}

/// The ordinary staging files that are archived and unpacked will first be synced with their contents. Then, they will be renamed in the same directory to ensure durability and atomicity of the operations.
fn commit_file(
    source: &Path,
    destination: &Path,
    replace_existing: bool,
    owner: &str,
) -> Result<(), LocalCommitError> {
    if replace_existing {
        let staging_sibling = replacement_sibling(destination, owner)?;
        commit_staged_file(source, &staging_sibling, CommitMode::MoveStagedNoReplace)
            .map_err(map_atomic_error)?;
        if let Err(error) =
            commit_staged_file(&staging_sibling, destination, CommitMode::ReplaceExisting)
        {
            return match error {
                AtomicCommitError::NotCommitted(error) => match fs::remove_file(&staging_sibling) {
                    Ok(()) => Err(LocalCommitError::Known(error)),
                    Err(cleanup_error) if cleanup_error.kind() == io::ErrorKind::NotFound => {
                        Err(LocalCommitError::Known(error))
                    }
                    Err(cleanup_error) => {
                        tracing::warn!(
                            commit_error_kind = ?error.kind(),
                            cleanup_error_kind = ?cleanup_error.kind(),
                            "本机原子替换未提交且 staging 清理失败"
                        );
                        let kind = error.kind();
                        Err(LocalCommitError::Known(io::Error::new(
                            kind,
                            LocalCommitCleanupFailure {
                                commit_error: error,
                                cleanup_error,
                            },
                        )))
                    }
                },
                AtomicCommitError::CommitUnknown(error) => Err(LocalCommitError::Unknown(error)),
            };
        }
        Ok(())
    } else {
        commit_staged_file(source, destination, CommitMode::MoveStagedNoReplace)
            .map_err(map_atomic_error)
    }
}

/// At the same time, it retains the records of atomic operation errors that were not submitted, as well as errors related to the replacement of temporary files.
#[derive(Debug)]
struct LocalCommitCleanupFailure {
    commit_error: io::Error,
    cleanup_error: io::Error,
}

impl Display for LocalCommitCleanupFailure {
    /// The I/O categories on both sides are displayed for diagnostic purposes. The specific paths remain only within the internal source directory.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "atomic replacement was not committed ({:?}) and staging cleanup failed ({:?})",
            self.commit_error.kind(),
            self.cleanup_error.kind()
        )
    }
}

impl Error for LocalCommitCleanupFailure {
    /// The error chain prioritizes the root cause of the error. Any corrections made to those errors are also recorded as aggregate values for internal audits.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.commit_error)
    }
}

/// The temporary replacement file is placed in the same directory as the target file. This prevents any potential issues caused by renaming across different volumes, which could lead to non-atomic copying operations.
fn replacement_sibling(destination: &Path, owner: &str) -> Result<PathBuf, LocalCommitError> {
    let name = destination
        .file_name()
        .ok_or_else(|| LocalCommitError::Known(invalid_data("本机目标缺少文件名")))?;
    let parent = destination
        .parent()
        .ok_or_else(|| LocalCommitError::Known(invalid_data("本机目标缺少父目录")))?;
    Ok(parent.join(format!(
        ".{}.kerminal-{owner}.stage",
        name.to_string_lossy()
    )))
}

/// The storage system retains the category of unknown feedback messages that occur during failed renames.
fn map_atomic_error(error: AtomicCommitError) -> LocalCommitError {
    match error {
        AtomicCommitError::NotCommitted(error) => LocalCommitError::Known(error),
        AtomicCommitError::CommitUnknown(error) => LocalCommitError::Unknown(error),
    }
}

/// Use stable conflict categories to indicate type mismatches. Absolute paths should not be exposed to the UI or MCP.
fn conflict_error(message: &'static str) -> LocalCommitError {
    LocalCommitError::Known(io::Error::new(io::ErrorKind::AlreadyExists, message))
}

/// Fixed error messages are used for invalid archive structures. The specific path is only retained within the internal IO system.
fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

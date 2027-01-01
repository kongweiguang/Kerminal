//! SQLite online consistent backup, reading transactional pages instead of copying the WAL main file.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, backup::Backup};
use uuid::Uuid;

use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};

use super::error::CommandHistoryInitError;

/// Perform an online backup through a temporary staging file with atomic publish; refuses to overwrite an existing target.
///
/// @author kongweiguang
pub(super) fn create_backup(
    source: &Connection,
    destination: &Path,
) -> Result<(), CommandHistoryInitError> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let _ = destination
        .file_name()
        .ok_or(CommandHistoryInitError::InvalidBackupPath)?;
    fs::create_dir_all(parent)?;
    match fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(CommandHistoryInitError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "backup destination already exists",
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(CommandHistoryInitError::Io(error)),
    }
    let staged = staged_path(destination)?;
    let backup_result = (|| {
        let mut target = Connection::open(&staged)?;
        {
            let backup = Backup::new(source, &mut target)?;
            backup.run_to_completion(128, Duration::from_millis(20), None)?;
        }
        target.pragma_update(None, "journal_mode", "DELETE")?;
        drop(target);
        match commit_staged_file(&staged, destination, CommitMode::CreateNew) {
            Ok(()) => Ok(()),
            Err(
                AtomicCommitError::NotCommitted(error) | AtomicCommitError::CommitUnknown(error),
            ) => Err(CommandHistoryInitError::Io(error)),
        }
    })();
    let cleanup_result = remove_staging_files(&staged);
    match (backup_result, cleanup_result) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Place the staging file in the target directory, ensuring the rename and final backup live on the same volume.
fn staged_path(destination: &Path) -> Result<PathBuf, CommandHistoryInitError> {
    let name = destination
        .file_name()
        .ok_or(CommandHistoryInitError::InvalidBackupPath)?
        .to_string_lossy();
    Ok(destination.with_file_name(format!(".{name}.pending-{}", Uuid::new_v4().simple())))
}

/// Delete the failed or aborted staging database and WAL sidecar, leaving no copies of command bodies behind.
fn remove_staging_files(staged: &Path) -> Result<(), CommandHistoryInitError> {
    let mut first_error = None;
    for path in [
        staged.to_path_buf(),
        PathBuf::from(format!("{}-wal", staged.display())),
        PathBuf::from(format!("{}-shm", staged.display())),
    ] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    first_error.map_or(Ok(()), |error| Err(CommandHistoryInitError::Io(error)))
}

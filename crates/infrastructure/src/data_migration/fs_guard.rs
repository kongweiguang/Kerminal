//! Symlink-free path validation, bounded I/O, and directory creation helpers shared by the data root guard and safe recovery.
//!
//! Keeps only the minimal primitives actually required by the current-format root guard and `.kerminal-recovery/` backup restore,
//! ensuring all operations follow the same symlink defenses and atomic on-disk commit semantics.
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::storage::{
    AtomicCommitError, CommitMode, commit_staged_file, remove_file_with_parent_sync,
};

/// Splits an absolute path into its parent directory and a single final component; rejects filesystem roots and invalid names.
///
/// @author kongweiguang
pub(super) fn parent_and_basename<'a>(
    path: &'a Path,
    missing_parent: &'static str,
    invalid_name: &'static str,
) -> AppResult<(&'a Path, &'a str)> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid(missing_parent))?;
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AppError::invalid(invalid_name))?;
    Ok((parent, basename))
}

/// Enumerates a directory sorted by filename, eliminating nondeterminism from differing filesystem traversal orders.
///
/// @author kongweiguang
pub(super) fn read_dir_sorted(
    directory: &Path,
    context: &'static str,
) -> AppResult<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(directory)
        .map_err(|source| AppError::infrastructure_with_source(context, source))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|source| AppError::infrastructure_with_source(context, source))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

/// Checks a relative path component by component, never following symlinks; returns `Ok(None)` if it is missing or an intermediate component is not a directory.
///
/// @author kongweiguang
pub(super) fn checked_relative_no_follow(
    root: &Path,
    relative: &Path,
    error_context: &'static str,
) -> AppResult<Option<PathBuf>> {
    let mut current = root.to_path_buf();
    let components = relative.components().collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AppError::conflict(error_context));
    }
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(AppError::infrastructure_with_source(error_context, source)),
        };
        if metadata.file_type().is_symlink() {
            return Err(AppError::conflict(error_context));
        }
        let is_last = index + 1 == components.len();
        if !is_last && !metadata.is_dir() {
            return Ok(None);
        }
    }
    Ok(Some(current))
}

/// Creates private directories step by step under a real directory root, aborting immediately if any existing symlink is encountered.
///
/// @author kongweiguang
pub(super) fn ensure_dir_chain(
    root: &Path,
    directory: &Path,
    escape_context: &'static str,
    io_context: &'static str,
) -> AppResult<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| AppError::conflict(escape_context))?;
    ensure_real_dir(root, io_context)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(AppError::conflict(escape_context));
        }
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::conflict(escape_context));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|source| AppError::infrastructure_with_source(io_context, source))?;
                crate::vault::secure_directory(&current)
                    .map_err(|source| AppError::infrastructure_with_source(io_context, source))?;
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(io_context, source));
            }
        }
    }
    Ok(())
}

/// Verifies the path exists and is still a plain directory, preventing recovery writes from being redirected by a symlink.
///
/// @author kongweiguang
pub(super) fn ensure_real_dir(path: &Path, context: &'static str) -> AppResult<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source(context, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict(context));
    }
    Ok(())
}

/// Safely reads a bounded plain JSON file, rejecting symlinks, directories, and oversized content.
///
/// @author kongweiguang
pub(super) fn read_bounded_json<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
    error_context: &'static str,
) -> AppResult<T> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Err(AppError::conflict(error_context));
    }
    let file = fs::File::open(path)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    if bytes.len() as u64 > max_bytes {
        return Err(AppError::conflict(error_context));
    }
    serde_json::from_slice(&bytes)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))
}

/// Stages and syncs JSON in the same directory, then atomically creates it (no-clobber), avoiding overwrite of existing recovery evidence.
///
/// @author kongweiguang
pub(super) fn write_json_no_replace<T: Serialize>(
    directory: &Path,
    file_name: &str,
    value: &T,
    error_context: &'static str,
) -> AppResult<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    commit_bytes_no_replace(&directory.join(file_name), &bytes, error_context)
}

/// Writes and syncs to a unique `.tmp` file in the same directory, then publishes atomically with `CommitMode::CreateNew`.
///
/// @author kongweiguang
pub(super) fn commit_bytes_no_replace(
    destination: &Path,
    bytes: &[u8],
    error_context: &'static str,
) -> AppResult<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::invalid(error_context))?;
    let mut temp_name = destination
        .file_name()
        .ok_or_else(|| AppError::invalid(error_context))?
        .to_os_string();
    temp_name.push(format!(".{}.tmp", Uuid::new_v4()));
    let temp_path = parent.join(temp_name);
    let result = (|| -> AppResult<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
        io::Write::write_all(&mut file, bytes)
            .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
        file.sync_all()
            .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
        drop(file);
        commit_staged_file(&temp_path, destination, CommitMode::CreateNew).map_err(|error| {
            match error {
                AtomicCommitError::NotCommitted(source) => {
                    AppError::conflict(error_context).with_source(source)
                }
                AtomicCommitError::CommitUnknown(source) => {
                    AppError::outcome_unknown_with_source(error_context, source)
                }
            }
        })
    })();
    if result.is_err()
        && !result.as_ref().is_err_and(|err| {
            err.public_code() == kerminal_application::PublicErrorCode::OutcomeUnknown
        })
    {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Deletes a confirmed non-symlink plain file and syncs the parent directory, mapping commit uncertainty to `OutcomeUnknown`.
///
/// @author kongweiguang
pub(super) fn remove_file_synced(
    path: &Path,
    not_committed_context: &'static str,
    unknown_context: &'static str,
) -> AppResult<()> {
    match remove_file_with_parent_sync(path) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source))
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(AtomicCommitError::NotCommitted(source)) => Err(AppError::infrastructure_with_source(
            not_committed_context,
            source,
        )),
        Err(AtomicCommitError::CommitUnknown(source)) => Err(
            AppError::outcome_unknown_with_source(unknown_context, source),
        ),
    }
}

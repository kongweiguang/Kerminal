//! Agent facilitates security verification, hash summaries, synchronous writing, and error mapping for session file systems.
//!
//! @author kongweiguang

use std::{
    fs::{self as sync_fs, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
};

#[cfg(not(windows))]
use std::fs::File;

use kerminal_application::{AppError, AppResult, PublicErrorCode};
use kerminal_domain::identity::AgentSessionId;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::repository::AgentWorkspaceRevision;

use super::{JOURNAL_FILE, RESUME_CHECKPOINT_FILE, SessionEntryLoad};

/// Only secure single-path components are allowed. The opaque domain ID retains its compatibility semantics.
pub(super) fn validate_path_id(id: &AgentSessionId) -> AppResult<()> {
    let value = id.as_str();
    let mut components = Path::new(value).components();
    if value.trim().is_empty()
        || value.contains('/')
        || value.contains('\\')
        || value.contains(':')
        || value.chars().any(char::is_control)
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(AppError::invalid(
            "Agent session id is not a safe path component",
        ));
    }
    Ok(())
}

/// Check each directory from `session_root` to `path.parent()` individually. You can choose to create any missing sections and reject any soft links or out-of-bounds references.
///
/// @author kongweiguang
fn traverse_parent_sync(
    root: &Path,
    session_root: &Path,
    path: &Path,
    create_missing: bool,
) -> AppResult<bool> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("Agent document has no parent"))?;
    let relative = parent
        .strip_prefix(session_root)
        .map_err(|_| AppError::invalid("Agent document path escapes its session"))?;
    let canonical_session = sync_fs::canonicalize(session_root)
        .map_err(|error| io_error_with_context("Agent session path inspection failed", error))?;
    let mut current = session_root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(AppError::invalid("Agent document path is not normalized"));
        };
        current.push(name);
        let created = match sync_fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::configuration_corrupt("Agent document path"));
            }
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_missing => {
                sync_fs::create_dir(&current).map_err(|error| {
                    io_error_with_context("Agent document directory creation failed", error)
                })?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(io_error_with_context(
                    "Agent document path inspection failed",
                    error,
                ));
            }
        };
        if created && let Some(parent) = current.parent() {
            sync_directory(parent).map_err(|error| {
                io_error_with_context("Agent document directory durability failed", error)
            })?;
        }
        let canonical = sync_fs::canonicalize(&current).map_err(|error| {
            io_error_with_context("Agent document path inspection failed", error)
        })?;
        if !canonical.starts_with(root) || !canonical.starts_with(&canonical_session) {
            return Err(AppError::invalid("Agent document path escapes its session"));
        }
    }
    Ok(true)
}

/// When reading the optional files within the managed session, if a missing parent directory or file is found, `Ok(None)` will be returned. Symbolic links and out-of-bounds paths are also rejected.
pub(super) fn read_optional_file(
    root: &Path,
    session_root: &Path,
    path: &Path,
) -> AppResult<Option<Vec<u8>>> {
    if !ensure_existing_parent_sync(root, session_root, path)? {
        return Ok(None);
    }
    let metadata = match sync_fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io_error_with_context(
                "Agent document inspection failed",
                error,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::configuration_corrupt("Agent document"));
    }
    let canonical = sync_fs::canonicalize(path)
        .map_err(|error| io_error_with_context("Agent document path inspection failed", error))?;
    let canonical_session = sync_fs::canonicalize(session_root)
        .map_err(|error| io_error_with_context("Agent session path inspection failed", error))?;
    if !canonical.starts_with(root) || !canonical.starts_with(canonical_session) {
        return Err(AppError::invalid("Agent document path escapes its session"));
    }
    sync_fs::read(path)
        .map(Some)
        .map_err(|error| io_error_with_context("Agent document read failed", error))
}

/// The missing session.toml and corrupted files should be handled separately. The revision data and the actual content always come from the same byte snapshot.
pub(super) fn read_required_file(
    root: &Path,
    session_root: &Path,
    path: &Path,
) -> AppResult<Vec<u8>> {
    read_optional_file(root, session_root, path)?
        .ok_or_else(|| AppError::not_found("Agent session not found"))
}

/// Only those errors that are confirmed to be related to the metadata phase are marked as optional. However, unexpected errors and transaction-related errors still propagate explicitly.
///
/// @author kongweiguang
pub(super) fn classify_metadata_error(error: AppError) -> AppResult<SessionEntryLoad> {
    match error.public_code() {
        PublicErrorCode::ConfigurationCorrupt | PublicErrorCode::Unsupported => {
            Ok(SessionEntryLoad::CorruptMetadata(error))
        }
        PublicErrorCode::Infrastructure | PublicErrorCode::Timeout => {
            Ok(SessionEntryLoad::TemporarilyUnavailable(error))
        }
        PublicErrorCode::Conflict | PublicErrorCode::OutcomeUnknown => {
            Ok(SessionEntryLoad::TransactionProtected(error))
        }
        _ => Err(error),
    }
}

/// When metadata is missing, it’s necessary to first verify the contents of the directory. Empty directories can be skipped, while transaction-related remnants must be preserved.
///
/// @author kongweiguang
pub(super) fn classify_missing_session_directory(session_root: &Path) -> SessionEntryLoad {
    match inspect_missing_session_directory(session_root) {
        Ok((_, true)) => SessionEntryLoad::TransactionProtected(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        )),
        Ok((false, false)) => SessionEntryLoad::EmptyOrUnpublished,
        Ok((true, false)) => {
            SessionEntryLoad::CorruptMetadata(AppError::configuration_corrupt("Agent session"))
        }
        Err(error) => SessionEntryLoad::TemporarilyUnavailable(io_error_with_context(
            "Agent session directory classification failed",
            error,
        )),
    }
}

/// It recursively checks for missing metadata directories using symbolic links. It returns two results: “Some directory items are missing” and “Transaction remnants remain.”
///
/// @author kongweiguang
fn inspect_missing_session_directory(directory: &Path) -> std::io::Result<(bool, bool)> {
    let mut has_entries = false;
    for entry in sync_fs::read_dir(directory)? {
        let entry = entry?;
        has_entries = true;
        let name = entry.file_name();
        if name == std::ffi::OsStr::new(JOURNAL_FILE)
            || name == std::ffi::OsStr::new(RESUME_CHECKPOINT_FILE)
            || name.to_string_lossy().ends_with(".agent-stage")
        {
            return Ok((true, true));
        }
        let file_type = entry.file_type()?;
        if file_type.is_dir() && !file_type.is_symlink() {
            let (nested_entries, nested_transaction) =
                inspect_missing_session_directory(&entry.path())?;
            has_entries |= nested_entries;
            if nested_transaction {
                return Ok((true, true));
            }
        }
    }
    Ok((has_entries, false))
}

/// When reading the session root, links or non-directory entries are rejected section by section. It is ensured that the canonical path remains within the user data root.
pub(super) fn ensure_existing_session_directory(root: &Path, session_root: &Path) -> AppResult<()> {
    let metadata = sync_fs::symlink_metadata(session_root).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::not_found("Agent session directory not found")
        } else {
            io_error_with_context("Agent session directory inspection failed", error)
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::configuration_corrupt("Agent session directory"));
    }
    let canonical = sync_fs::canonicalize(session_root).map_err(|error| {
        io_error_with_context("Agent session directory inspection failed", error)
    })?;
    if !canonical.starts_with(root) {
        return Err(AppError::invalid(
            "Agent session directory escapes workspace",
        ));
    }
    Ok(())
}

/// During reading, each level is verified to have a parent directory. If any directory is missing, no user data directory will be created.
pub(super) fn ensure_existing_parent_sync(
    root: &Path,
    session_root: &Path,
    path: &Path,
) -> AppResult<bool> {
    traverse_parent_sync(root, session_root, path, false)
}

/// Create parent directories for each section of the fixed document that needs to be written. Also, reject symbolic links. Do not use create_dir_all, as it creates links that can be followed throughout the system.
pub(super) fn ensure_parent_sync(root: &Path, session_root: &Path, path: &Path) -> AppResult<()> {
    let _ = traverse_parent_sync(root, session_root, path, true)?;
    Ok(())
}

/// The name of the fixed type, along with the verified UUID, are used to determine the file name for journal staging.
pub(super) fn stage_path_for(target: &Path, nonce: &Uuid) -> AppResult<PathBuf> {
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::invalid("Agent document filename is invalid"))?;
    Ok(target.with_file_name(format!("{name}.{nonce}.agent-stage")))
}

/// The Journal itself only uses fixed target names and restricted, randomly generated file names.
pub(super) fn journal_stage_path(session_root: &Path, nonce: &Uuid) -> PathBuf {
    session_root.join(format!("{JOURNAL_FILE}.{nonce}.agent-stage"))
}

/// Only relative journal paths that do not contain absolute paths, parent directories, or current directory components are accepted.
pub(super) fn validate_normal_relative_path(path: &Path) -> AppResult<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        ));
    }
    Ok(())
}

/// Generate restricted staging files, and set the default permissions on Linux/macOS to read/write only by the owner.
pub(super) fn write_new_synced_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Convert the path into a controlled session relative name. Paths that do not follow UTF-8 encoding or exceed the allowed limit will be rejected, preventing them from being used to restore the journal.
pub(super) fn relative_to_session(session_root: &Path, path: &Path) -> AppResult<String> {
    let relative = path
        .strip_prefix(session_root)
        .map_err(|_| AppError::invalid("Agent staging path escapes its session"))?;
    validate_normal_relative_path(relative)?;
    relative
        .components()
        .map(|component| match component {
            Component::Normal(value) => value
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| AppError::invalid("Agent staging path is not UTF-8")),
            _ => Err(AppError::invalid("Agent staging path is not normalized")),
        })
        .collect::<AppResult<Vec<_>>>()
        .map(|parts| parts.join("/"))
}

/// The original bytes are processed using SHA-256 for CAS and recovery purposes. They cannot be serialized in TOML/JSON format for comparison.
pub(super) fn revision_for_bytes(bytes: &[u8]) -> AgentWorkspaceRevision {
    AgentWorkspaceRevision::Sha256(sha256_hex(bytes))
}

/// Extract the hash representation from the revision. It is ensured that the input comes from the same original byte snapshot at the call site.
pub(super) fn sha256_revision(bytes: &[u8]) -> AgentWorkspaceRevision {
    revision_for_bytes(bytes)
}

/// A fixed lowercase hexadecimal digest is generated, thereby avoiding the need for additional hash encoding mechanisms.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The Journal hash field only accepts 64-bit lowercase SHA-256 strings.
pub(super) fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Ensure that both the initial journal installation and the intermediate directory use the same platform policies.
pub(super) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        File::open(path)?.sync_all()
    }
}

/// After submission, the target is re-persistent. In Windows, it is necessary to write the handle without changing the original file permissions. If there is a failure, the recovery journal will be retained.
pub(super) fn sync_committed_file(path: &Path) -> AppResult<()> {
    #[cfg(windows)]
    let file = OpenOptions::new().write(true).open(path);
    #[cfg(not(windows))]
    let file = File::open(path);

    file.and_then(|file| file.sync_all())
        .and_then(|()| path.parent().map(sync_directory).unwrap_or_else(|| Ok(())))
        .map_err(|error| {
            AppError::outcome_unknown_with_source(
                "Agent workspace commit durability is unresolved",
                error,
            )
        })
}

/// The lock error related to the shared data root has been categorized as a security application error. The detailed cause code is also retained for further analysis purposes.
pub(super) fn storage_lock_error(error: kerminal_storage::storage::StorageLockError) -> AppError {
    AppError::infrastructure_with_source("Agent workspace storage lock failed", error)
}

/// When the background blocking task panics or is canceled, it does not mask the success of the disk submission.
pub(super) fn join_error(error: tokio::task::JoinError) -> AppError {
    AppError::infrastructure_with_source("Agent workspace storage task failed", error)
}

/// Confining operating system file errors to stable application errors, without revealing users’ paths.
pub(super) fn io_error_with_context(context: &'static str, error: std::io::Error) -> AppError {
    AppError::infrastructure_with_source(context, error)
}

/// Confining operating system file errors to stable application errors, without revealing users’ paths.
pub(super) fn io_error(error: std::io::Error) -> AppError {
    io_error_with_context("Agent workspace file operation failed", error)
}

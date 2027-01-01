//! A unified versioned format for storing TOML/ByteDoc data in an atomic manner.
//!
//! The read-back of `configuration`, `workspace`, and `configuration_sync` overlaps with the
//! template in the transaction log, which consists of “limited secure reading + symbolic link gate
//! + `0o600` temporary storage + `sync_all` + CAS submission + unknown result read-back”. A single
//!   definition ensures consistency in crash handling and error classification.
//!
//! @author kongweiguang

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use kerminal_application::{AppError, AppResult, PublicErrorCode};
use kerminal_domain::preferences::ConfigRevision;
use sha2::{Digest, Sha256};

use crate::storage::{
    AtomicCommitError, CommitMode, commit_staged_file, commit_staged_file_with_replace_retry,
};

/// Calculate the SHA-256 hexadecimal representation of the original bytes; this value is used to retain the exact number of bytes for comments and unknown fields.
///
/// @author kongweiguang
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Construct `ConfigRevision` based on the byte content of the file, to avoid misjudgments and concurrency issues caused by re-serializing the TOML format.
///
/// @author kongweiguang
pub(crate) fn revision_for_bytes(bytes: &[u8]) -> ConfigRevision {
    ConfigRevision::from_sha256(sha256_hex(bytes))
}

/// Only symbolic links on the final path segments are identified, while parent directory links remain compatible with existing workspace read/write semantics.
///
/// @author kongweiguang
pub(crate) fn final_path_is_symlink(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_symlink()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Read ordinary files according to the current configuration path (following the final link). There is a limit on both opening and reading operations when `max_bytes` is replaced by `Some`.
///
/// @author kongweiguang
pub(crate) fn read_regular_file_bytes(
    path: &Path,
    max_bytes: Option<u64>,
    follow_symlink: bool,
) -> io::Result<Option<Vec<u8>>> {
    let link_metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = if link_metadata.file_type().is_symlink() {
        if !follow_symlink {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target must not be a symbolic link",
            ));
        }
        fs::metadata(path)?
    } else {
        link_metadata
    };
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "target must be a regular file",
        ));
    }
    if let Some(limit) = max_bytes
        && metadata.len() > limit
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds configured size limit",
        ));
    }
    match max_bytes {
        Some(limit) => {
            let file = OpenOptions::new().read(true).open(path)?;
            let mut bytes = Vec::with_capacity(metadata.len().min(limit) as usize);
            file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file exceeds configured size limit",
                ));
            }
            Ok(Some(bytes))
        }
        None => fs::read(path).map(Some),
    }
}

/// Atomic commit strategy: Controls whether to enable Windows 1175 narrow retries, pre-commit permission convergence, and read-back confirmation for unknown results.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
pub(crate) struct AtomicWriteOptions {
    /// Enable the single narrow retry mechanism for `ReplaceFileW` 1175 cases (still requires passing the CAS closure again).
    pub(crate) replace_retry: bool,
    /// When `CommitUnknown`, immediately read-back the target bytes to confirm whether they have
    /// been persisted to disk completely. For writes that require manual verification, such as
    /// configuration editors, it should be set to `false`.
    pub(crate) verify_unknown_by_readback: bool,
    /// Save the file in a temporary location, and apply the Unix `0o600` owner permissions to the target file (when the operation is successful).
    pub(crate) owner_only_permissions: bool,
}

impl Default for AtomicWriteOptions {
    /// The default configuration retains `.tmp` for read-back verification of unknown submissions. No automatic replay or silent acceptance of errors is performed.
    fn default() -> Self {
        Self {
            replace_retry: false,
            verify_unknown_by_readback: false,
            owner_only_permissions: true,
        }
    }
}

/// Create a unique staging file in the same directory as the target, flush the disk, execute the hook after the caller’s temporary storage, and then perform an atomic commit using CAS/backup gate.
///
/// - `on_staged` is executed after the temporary file is saved and before submission (for example, to apply Windows SID DACL permissions).
/// - It is ensured that staging files will be automatically cleaned up when no submission has been made.
/// - If `CommitUnknown` and the read-back is not confirmed to be consistent, the staging file will be retained (if it still exists) for verification during the recovery process.
/// - All error contexts use `&'static str`, following the contract that prohibits dynamic concatenation of sensitive paths/content.
///
/// @author kongweiguang
pub(crate) fn atomic_write_bytes_with_hook<F, H>(
    destination: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
    on_staged: H,
    before_commit: F,
    label: &'static str,
) -> AppResult<()>
where
    F: Fn() -> AppResult<CommitMode>,
    H: FnOnce(&Path),
{
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::invalid(label))?;
    fs::create_dir_all(parent)
        .map_err(|source| AppError::infrastructure_with_source(label, source))?;

    let mut temp_name = destination
        .file_name()
        .ok_or_else(|| AppError::invalid(label))?
        .to_os_string();
    temp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let temp_path = parent.join(temp_name);

    let write_result = (|| -> AppResult<()> {
        create_and_sync_staging(&temp_path, bytes, options.owner_only_permissions, label)?;
        on_staged(&temp_path);
        let mode = before_commit()?;
        let commit_result = if options.replace_retry {
            commit_staged_file_with_replace_retry(&temp_path, destination, mode, bytes, || {
                before_commit().is_ok_and(|retried| retried == mode)
            })
        } else {
            commit_staged_file(&temp_path, destination, mode)
        };
        match commit_result {
            Ok(()) => {
                if options.owner_only_permissions {
                    apply_owner_only_if_unix(destination);
                }
                Ok(())
            }
            Err(AtomicCommitError::NotCommitted(source)) => {
                if final_path_is_symlink(destination).unwrap_or(false) {
                    Err(AppError::conflict("符号链接文件可以读取，但不能覆盖").with_source(source))
                } else if matches!(
                    source.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                ) {
                    Err(AppError::conflict("文件状态已变化，请重新读取后保存").with_source(source))
                } else {
                    Err(AppError::infrastructure_with_source(label, source))
                }
            }
            Err(AtomicCommitError::CommitUnknown(source)) => {
                if options.verify_unknown_by_readback
                    && fs::read(destination).is_ok_and(|actual| actual == bytes)
                {
                    if options.owner_only_permissions {
                        apply_owner_only_if_unix(destination);
                    }
                    return Ok(());
                }
                Err(AppError::outcome_unknown_with_source(
                    "保存结果未知，请重新读取后确认",
                    source,
                ))
            }
        }
    })();

    if write_result
        .as_ref()
        .is_err_and(|error| error.public_code() != PublicErrorCode::OutcomeUnknown)
    {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// Create a unique staging file in the same directory as the target, flush the disk, execute the caller’s CAS/backup gate, and perform atomic submission.
///
/// @author kongweiguang
pub(crate) fn atomic_write_bytes<F>(
    destination: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
    before_commit: F,
    label: &'static str,
) -> AppResult<()>
where
    F: Fn() -> AppResult<CommitMode>,
{
    atomic_write_bytes_with_hook(destination, bytes, options, |_| {}, before_commit, label)
}

/// Perform a simple atomic write when it is confirmed that the file exists/does not exist, and there are no symbolic links involved. This operation is suitable for syncing metadata/supporting credential files.
///
/// @author kongweiguang
pub(crate) fn atomic_write_simple(
    destination: &Path,
    bytes: &[u8],
    owner_only_permissions: bool,
    verify_unknown_by_readback: bool,
    label: &'static str,
) -> AppResult<()> {
    let options = AtomicWriteOptions {
        replace_retry: false,
        verify_unknown_by_readback,
        owner_only_permissions,
    };
    atomic_write_bytes(
        destination,
        bytes,
        options,
        || match fs::symlink_metadata(destination) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                Err(AppError::conflict("目标路径不是普通文件"))
            }
            Ok(_) => Ok(CommitMode::ReplaceExisting),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CommitMode::CreateNew),
            Err(source) => Err(AppError::infrastructure_with_source(label, source)),
        },
        label,
    )
}

/// The staging files are written with complete bytes, and `sync_all` is executed; in Unix systems, creation is performed using `0o600` by default.
fn create_and_sync_staging(
    temp_path: &Path,
    bytes: &[u8],
    owner_only: bool,
    label: &'static str,
) -> AppResult<()> {
    #[cfg(unix)]
    let mut temp_file = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if owner_only {
            options.mode(0o600);
        }
        options.open(temp_path)
    }
    .map_err(|source| AppError::infrastructure_with_source(label, source))?;
    #[cfg(not(unix))]
    let mut temp_file = {
        let _ = owner_only;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_path)
    }
    .map_err(|source| AppError::infrastructure_with_source(label, source))?;

    temp_file
        .write_all(bytes)
        .map_err(|source| AppError::infrastructure_with_source(label, source))?;
    temp_file
        .sync_all()
        .map_err(|source| AppError::infrastructure_with_source(label, source))?;
    Ok(())
}

/// On Unix systems, the permissions of target files are set to allow the owner to read and write them. In Windows, however, the ACL of the target file depends on the permissions of the parent directory.
fn apply_owner_only_if_unix(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// A decoded document snapshot with a revision number; the original byte hash is retained for precise CAS operations during concurrent editing.
#[derive(Clone, Debug)]
pub(crate) struct VersionedDocument<T> {
    pub(crate) value: T,
    pub(crate) revision: ConfigRevision,
}

/// The encoding/decoding and verification strategies used by `VersionedTomlStore<T>`.
pub(crate) trait TomlDocumentCodec<T> {
    /// Read and verify the original TOML text, then return the domain/DTO values.
    fn decode(&self, relative: &Path, source: &str) -> AppResult<T>;
    /// Encode the new values as TOML text. Passing in the existing text allows for maintaining unknown fields and comments during the processing.
    fn encode(&self, relative: &Path, existing: Option<&str>, value: &T) -> AppResult<String>;
}

/// A generic atomic storage for any type of TOML document; it can uniformly handle revision CAS, optional backups, and read-back of unknown results.
///
/// @author kongweiguang
pub(crate) struct VersionedTomlStore<T, C> {
    root: PathBuf,
    codec: C,
    options: AtomicWriteOptions,
    label: &'static str,
    _marker: PhantomData<T>,
}

impl<T, C> VersionedTomlStore<T, C>
where
    C: TomlDocumentCodec<T>,
{
    /// The data root directory is bound to the document codec. The caller should invoke the read/write methods within the shared `StorageCoordinator` lock.
    pub(crate) fn new(
        root: impl Into<PathBuf>,
        codec: C,
        options: AtomicWriteOptions,
        label: &'static str,
    ) -> Self {
        Self {
            root: root.into(),
            codec,
            options,
            label,
            _marker: PhantomData,
        }
    }

    /// Reading and decoding a single relative path document. If the document is missing, `Ok(None)` will be returned. If the document is damaged or contains incorrect UTF-8 characters, an error message will be displayed.
    pub(crate) fn load(&self, relative: &Path) -> AppResult<Option<VersionedDocument<T>>> {
        let path = self.root.join(relative);
        let Some(bytes) = read_regular_file_bytes(&path, None, true)
            .map_err(|source| AppError::infrastructure_with_source("读取配置文档失败", source))?
        else {
            return Ok(None);
        };
        let source = String::from_utf8(bytes)
            .map_err(|source| AppError::configuration_corrupt(self.label).with_source(source))?;
        let revision = revision_for_bytes(source.as_bytes());
        let value = self.codec.decode(relative, &source)?;
        Ok(Some(VersionedDocument { value, revision }))
    }

    /// Save the document using the exact revision ID as the CAS value. Before writing, ensure that the target file is not a symbolic link, and that it matches the original revision on the disk.
    ///
    /// The returned new `ConfigRevision` is bound to the actual bytes persisted to disk. If the
    /// platform returns `OutcomeUnknown`, it will be decided according to `AtomicWriteOptions`
    /// whether to immediately read-back for confirmation or to retain `.tmp` for further
    /// verification by higher-level parties.
    pub(crate) fn save(
        &self,
        relative: &Path,
        value: &T,
        expected_revision: Option<&ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        let path = self.root.join(relative);
        if final_path_is_symlink(&path)
            .map_err(|source| AppError::infrastructure_with_source("检查配置目标失败", source))?
        {
            return Err(AppError::conflict(
                "符号链接配置可以读取，但不能通过编辑器覆盖",
            ));
        }
        let existing_bytes = read_regular_file_bytes(&path, None, true)
            .map_err(|source| AppError::infrastructure_with_source("读取配置文档失败", source))?;
        let existing_source = existing_bytes
            .map(String::from_utf8)
            .transpose()
            .map_err(|source| AppError::configuration_corrupt(self.label).with_source(source))?;
        match (expected_revision, existing_source.as_deref()) {
            (None, None) => {}
            (Some(expected), Some(current))
                if expected.as_str() == revision_for_bytes(current.as_bytes()).as_str() => {}
            _ => {
                return Err(AppError::conflict("配置已被其它操作修改，请重新读取后保存"));
            }
        }
        let next_source = self
            .codec
            .encode(relative, existing_source.as_deref(), value)?;
        // Please recheck the encoding results using the same decoder before writing the data. This helps ensure that the encoded document adheres to the specified schema.
        let _ = self.codec.decode(relative, &next_source)?;
        atomic_write_bytes(
            &path,
            next_source.as_bytes(),
            self.options,
            || {
                if final_path_is_symlink(&path).map_err(|source| {
                    AppError::infrastructure_with_source("检查配置目标失败", source)
                })? {
                    return Err(AppError::conflict(
                        "符号链接配置可以读取，但不能通过编辑器覆盖",
                    ));
                }
                let latest = read_regular_file_bytes(&path, None, true).map_err(|source| {
                    AppError::infrastructure_with_source("重新读取配置文档失败", source)
                })?;
                match (expected_revision, latest.as_deref()) {
                    (None, None) => Ok(CommitMode::CreateNew),
                    (Some(expected), Some(current))
                        if expected.as_str() == revision_for_bytes(current).as_str() =>
                    {
                        Ok(CommitMode::ReplaceExisting)
                    }
                    _ => Err(AppError::conflict("配置已被其它操作修改，请重新读取后保存")),
                }
            },
            self.label,
        )?;
        Ok(revision_for_bytes(next_source.as_bytes()))
    }
}

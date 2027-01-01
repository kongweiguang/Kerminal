//! Resumable write operations for vault/key pairing files.
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use tracing::warn;
use uuid::Uuid;
use zeroize::Zeroizing;

use kerminal_application::connections::credentials::VaultKeyExportMode;

use crate::storage::{AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file};

use super::error::VaultError;

pub(super) const KEY_RELATIVE_PATH: &str = "secrets/vault-key.toml";
pub(super) const VAULT_RELATIVE_PATH: &str = "secrets/vault.toml";
const JOURNAL_RELATIVE_PATH: &str = "secrets/.vault-transaction";
const ACTIVE_JOURNAL_NAME: &str = "active";

/// During this same change process, either the key or the vault can be updated separately. The journal is always backed up and restored as a complete pair.
pub(super) struct PairUpdate<'a> {
    pub key: Option<&'a [u8]>,
    pub vault: Option<&'a [u8]>,
}

/// It retains the read results of both “key” and “vault” elements, allowing them to exist independently without merging their lifecycle processes.
///
/// @author kongweiguang
type OptionalVaultFilePair = (Option<Zeroizing<Vec<u8>>>, Option<Zeroizing<Vec<u8>>>);

/// Returns the absolute path to the vault file, which is controlled by the root account.
pub(super) fn key_path(storage: &StorageCoordinator) -> PathBuf {
    storage.root().join(KEY_RELATIVE_PATH)
}

/// Returns the absolute path to the encrypted vault file where synchronization is allowed.
pub(super) fn vault_path(storage: &StorageCoordinator) -> PathBuf {
    storage.root().join(VAULT_RELATIVE_PATH)
}

/// Check the path and read any optional regular files when the caller holds the shared coordinator lock.
pub(super) fn read_optional(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, VaultError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(VaultError::UnsafePath)
        }
        Ok(_) => fs::read(path)
            .map(|bytes| Some(Zeroizing::new(bytes)))
            .map_err(VaultError::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(VaultError::from(error)),
    }
}

/// When reading keys/vaults, devices uniformly reject entries that are in a half-paired state. This
/// ensures that ciphertexts without corresponding keys will not be overwritten by default values.
/// The return type aliases only reduce the complexity of signatures, without affecting the order of
/// keys/vaults or their zeroing boundaries.
///
/// @author kongweiguang
pub(super) fn read_pair(storage: &StorageCoordinator) -> Result<OptionalVaultFilePair, VaultError> {
    ensure_secrets_dir(storage.root())?;
    let key = read_optional(&key_path(storage))?;
    let vault = read_optional(&vault_path(storage))?;
    Ok((key, vault))
}

/// Start the diagnostic read-only check for the pair. The non-existent secrets directory is left
/// unchanged, to avoid affecting the readiness checks related to the user directory. The pair type
/// is shared with the write path, but this branch does not create directories, restore
/// transactions, or modify credential files.
///
/// @author kongweiguang
pub(super) fn read_pair_readonly(
    storage: &StorageCoordinator,
) -> Result<OptionalVaultFilePair, VaultError> {
    let directory = storage.root().join("secrets");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(VaultError::UnsafePath);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, None));
        }
        Err(error) => return Err(VaultError::from(error)),
    }
    Ok((
        read_optional(&key_path(storage))?,
        read_optional(&vault_path(storage))?,
    ))
}

/// Use the “journal” to create a crash-recoverable commit point between the two files.
pub(super) fn commit_pair_updates(
    storage: &StorageCoordinator,
    update: PairUpdate<'_>,
) -> Result<(), VaultError> {
    let root = storage.root();
    ensure_secrets_dir(root)?;
    recover_pending(storage)?;
    let (old_key, old_vault) = read_pair(storage)?;
    let journal_root = root.join(JOURNAL_RELATIVE_PATH);
    ensure_directory(&journal_root)?;
    let active = journal_root.join(ACTIVE_JOURNAL_NAME);
    match fs::symlink_metadata(&active) {
        Ok(_) => return Err(VaultError::RecoveryRequired),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(VaultError::from(error)),
    }

    let token = Uuid::new_v4().simple().to_string();
    let preparing = journal_root.join(format!("preparing-{token}"));
    fs::create_dir(&preparing)?;
    write_new_file(
        &preparing.join("manifest"),
        &[u8::from(old_key.is_some()), u8::from(old_vault.is_some())],
    )?;
    if let Some(bytes) = &old_key {
        write_new_file(&preparing.join("key.backup"), bytes.as_slice())?;
    }
    if let Some(bytes) = &old_vault {
        write_new_file(&preparing.join("vault.backup"), bytes.as_slice())?;
    }
    sync_directory(&preparing)?;
    fs::rename(&preparing, &active)?;
    if let Err(error) = sync_directory(&journal_root) {
        return match recover_active(storage) {
            Ok(()) => Err(VaultError::CommitNotCommitted(Box::new(error))),
            Err(_) => Err(VaultError::RecoveryRequired),
        };
    }

    let apply = (|| {
        if let Some(bytes) = update.key {
            atomic_write(storage, &key_path(storage), bytes)?;
        }
        if let Some(bytes) = update.vault {
            atomic_write(storage, &vault_path(storage), bytes)?;
        }
        Ok::<(), VaultError>(())
    })();
    if let Err(error) = apply {
        return match recover_active(storage) {
            Ok(()) => Err(as_not_committed(error)),
            Err(_) => Err(VaultError::RecoveryRequired),
        };
    }

    // Only after the journal has been changed from “active” to “committed”, does the new pair become visible as a complete submission.
    let committed = journal_root.join(format!("committed-{token}"));
    if let Err(error) = fs::rename(&active, &committed) {
        return match recover_active(storage) {
            Ok(()) => Err(VaultError::CommitNotCommitted(Box::new(VaultError::from(
                error,
            )))),
            Err(_) => Err(VaultError::RecoveryRequired),
        };
    }
    if let Err(error) = sync_directory(&journal_root) {
        return Err(VaultError::CommitOutcomeUnknown(Box::new(error)));
    }
    if remove_tree_if_present(&committed).is_err() {
        // Directory entries have been synchronized, and any changes to the data have been successfully committed. The markers are retained for future cleanup purposes, to avoid false failures.
        warn!("vault transaction cleanup pending after durable commit");
    }
    Ok(())
}

/// Restore the unfinished old pairs, and clean up the staging directory that has already been committed or not yet reached the commit point.
pub(super) fn recover_pending(storage: &StorageCoordinator) -> Result<(), VaultError> {
    match fs::symlink_metadata(storage.root().join("secrets")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(VaultError::from(error)),
        Ok(_) => {}
    }
    ensure_secrets_dir(storage.root())?;
    let journal_root = storage.root().join(JOURNAL_RELATIVE_PATH);
    if !journal_root.exists() {
        return Ok(());
    }
    ensure_directory(&journal_root)?;
    recover_active(storage)?;
    for item in fs::read_dir(&journal_root)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("preparing-") || name.starts_with("committed-") {
            remove_tree_if_present(&item.path())?;
        }
    }
    Ok(())
}

/// Export the TOML key to the specified external path. It is important to note that the destination path must be explicitly provided by the caller.
pub(super) fn export_key_file(
    destination: &Path,
    bytes: &[u8],
    mode: VaultKeyExportMode,
) -> Result<(), VaultError> {
    let name = destination.file_name().ok_or(VaultError::UnsafePath)?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent)?;
    let destination = canonical_parent.join(name);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(VaultError::UnsafePath);
        }
        Ok(_) if mode == VaultKeyExportMode::CreateNew => {
            return Err(VaultError::ExportTargetExists);
        }
        Ok(_) => set_private_file_permissions(&destination)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if mode == VaultKeyExportMode::ReplaceExisting {
                return Err(VaultError::ExportTargetMissing);
            }
        }
        Err(error) => return Err(VaultError::from(error)),
    }

    let staged = canonical_parent.join(format!(
        ".{}.pending-{}",
        name.to_string_lossy(),
        Uuid::new_v4().simple()
    ));
    if let Err(error) = write_new_file(&staged, bytes) {
        let _ = remove_file_if_present(&staged);
        return Err(error);
    }
    let commit_mode = match mode {
        VaultKeyExportMode::CreateNew => CommitMode::CreateNew,
        VaultKeyExportMode::ReplaceExisting => CommitMode::ReplaceExisting,
    };
    let commit_result = match commit_staged_file(&staged, &destination, commit_mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(error)) => Err(VaultError::CommitNotCommitted(
            Box::new(VaultError::from(error)),
        )),
        Err(AtomicCommitError::CommitUnknown(error)) => Err(VaultError::CommitOutcomeUnknown(
            Box::new(VaultError::from(error)),
        )),
    };
    if commit_result.is_ok() {
        if remove_file_if_present(&staged).is_err() {
            tracing::warn!("vault key export staging cleanup pending");
        }
    } else if remove_file_if_present(&staged).is_err() {
        tracing::warn!("vault key export staging cleanup pending after failed commit");
    }
    commit_result
}

/// Before holding the entire storage lock on the synchronization side, it is necessary to complete the recovery of the vault. This prevents any intermediate states during the upload or download process involving the key/vault.
pub fn lock_for_sync(
    storage: &StorageCoordinator,
) -> Result<crate::storage::StorageLock<'_>, VaultError> {
    let guard = storage.lock().map_err(|_| VaultError::LockUnavailable)?;
    recover_pending(storage)?;
    Ok(guard)
}

/// Create a backup file with a.bak extension for the legacy key/vault configuration. This backup will not overwrite any existing files.
pub(super) fn create_legacy_backup(
    storage: &StorageCoordinator,
    source_path: &Path,
    bytes: &[u8],
) -> Result<PathBuf, VaultError> {
    let token = format!("{}-{}", super::format::timestamp(), Uuid::new_v4());
    let name = source_path
        .file_name()
        .ok_or(VaultError::UnsafePath)?
        .to_string_lossy();
    let backup = source_path.with_file_name(format!("{name}.bak.{token}"));
    atomic_create(storage, &backup, bytes)?;
    Ok(backup)
}

/// If the active journal exists, it will be rolled back as a complete pair. Repeated recoveries can be safely retried.
fn recover_active(storage: &StorageCoordinator) -> Result<(), VaultError> {
    let journal_root = storage.root().join(JOURNAL_RELATIVE_PATH);
    let active = journal_root.join(ACTIVE_JOURNAL_NAME);
    let metadata = match fs::symlink_metadata(&active) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(VaultError::from(error)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(VaultError::UnsafePath);
    }
    let manifest = fs::read(active.join("manifest"))?;
    if manifest.len() != 2 || manifest.iter().any(|value| *value > 1) {
        return Err(VaultError::RecoveryRequired);
    }
    restore_target(
        storage,
        &active.join("key.backup"),
        &key_path(storage),
        manifest[0] == 1,
    )?;
    restore_target(
        storage,
        &active.join("vault.backup"),
        &vault_path(storage),
        manifest[1] == 1,
    )?;
    remove_tree_if_present(&active)?;
    sync_directory(&journal_root)?;
    Ok(())
}

/// After the pair was rolled back to its old value, it was reported that no business changes were committed.
fn as_not_committed(error: VaultError) -> VaultError {
    match error {
        VaultError::CommitNotCommitted(source) | VaultError::CommitOutcomeUnknown(source) => {
            VaultError::CommitNotCommitted(source)
        }
        error => VaultError::CommitNotCommitted(Box::new(error)),
    }
}

/// Restore the backup atoms, or delete those new files that actually did not exist in the beginning. This operation can be repeated as needed.
fn restore_target(
    storage: &StorageCoordinator,
    backup: &Path,
    target: &Path,
    existed_before: bool,
) -> Result<(), VaultError> {
    if existed_before {
        let bytes = read_optional(backup)?.ok_or(VaultError::RecoveryRequired)?;
        atomic_write(storage, target, bytes.as_slice())
    } else {
        remove_file_if_present(target)
    }
}

/// Create a private staging folder and replace the original target with the new folder using the Shared Storage atomic primitive.
fn atomic_write(
    storage: &StorageCoordinator,
    target: &Path,
    bytes: &[u8],
) -> Result<(), VaultError> {
    ensure_secrets_dir(storage.root())?;
    ensure_private_existing_file(target)?;
    let parent = target.parent().ok_or(VaultError::UnsafePath)?;
    let name = target
        .file_name()
        .ok_or(VaultError::UnsafePath)?
        .to_string_lossy();
    let staged = parent.join(format!(".{name}.pending-{}", Uuid::new_v4().simple()));
    if let Err(error) = write_new_file(&staged, bytes) {
        let _ = remove_file_if_present(&staged);
        return Err(error);
    }
    let mode = if target.exists() {
        CommitMode::ReplaceExisting
    } else {
        CommitMode::CreateNew
    };
    let result = match commit_staged_file(&staged, target, mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(error)) => Err(VaultError::CommitNotCommitted(
            Box::new(VaultError::from(error)),
        )),
        Err(AtomicCommitError::CommitUnknown(error)) => Err(VaultError::CommitOutcomeUnknown(
            Box::new(VaultError::from(error)),
        )),
    };
    let cleanup = remove_file_if_present(&staged);
    result.and(cleanup)
}

/// Do not overwrite existing backup files. Also, ensure that the Unix key/ciphertext files are only readable to the current user.
fn atomic_create(
    storage: &StorageCoordinator,
    target: &Path,
    bytes: &[u8],
) -> Result<(), VaultError> {
    ensure_secrets_dir(storage.root())?;
    let parent = target.parent().ok_or(VaultError::UnsafePath)?;
    let name = target
        .file_name()
        .ok_or(VaultError::UnsafePath)?
        .to_string_lossy();
    let staged = parent.join(format!(".{name}.pending-{}", Uuid::new_v4().simple()));
    if let Err(error) = write_new_file(&staged, bytes) {
        let _ = remove_file_if_present(&staged);
        return Err(error);
    }
    let result = match commit_staged_file(&staged, target, CommitMode::CreateNew) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(error)) => Err(VaultError::CommitNotCommitted(
            Box::new(VaultError::from(error)),
        )),
        Err(AtomicCommitError::CommitUnknown(error)) => Err(VaultError::CommitOutcomeUnknown(
            Box::new(VaultError::from(error)),
        )),
    };
    let cleanup = remove_file_if_present(&staged);
    result.and(cleanup)
}

/// Use create_new to prevent the staging/backup data from being overwritten concurrently. After writing the data, it should be flushed to the disk.
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    set_private_creation_mode(&mut options);
    let mut file = options.open(path)?;
    set_private_file_permissions(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Ensure that the secrets directory cannot be enumerated by other local users, and prevent the use of symbolic links to replace the original directory.
fn ensure_secrets_dir(root: &Path) -> Result<(), VaultError> {
    let secrets = root.join("secrets");
    match fs::symlink_metadata(&secrets) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(VaultError::UnsafePath);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_directory(&secrets)?;
        }
        Err(error) => return Err(VaultError::from(error)),
    }
    set_private_directory_permissions(&secrets)?;
    secure_existing_tree(&secrets)?;
    Ok(())
}

/// Create a journal subdirectory, and prevent the local recovery status from being redirected to an external path.
fn ensure_directory(path: &Path) -> Result<(), VaultError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            Err(VaultError::UnsafePath)
        }
        Ok(_) => secure_existing_tree(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_private_directory(path)
        }
        Err(error) => Err(VaultError::from(error)),
    }
}

/// Deletes the transaction log that is no longer needed. This does not affect any symbolic links to the directory.
fn remove_tree_if_present(path: &Path) -> Result<(), VaultError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::remove_file(path).map_err(VaultError::from)
        }
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path).map_err(VaultError::from),
        Ok(_) => fs::remove_file(path).map_err(VaultError::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VaultError::from(error)),
    }
}

/// Delete the rollback artifacts of files that never existed; symlinks will not be followed or mistaken for regular files.
fn remove_file_if_present(path: &Path) -> Result<(), VaultError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(VaultError::UnsafePath)
        }
        Ok(_) => fs::remove_file(path).map_err(VaultError::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VaultError::from(error)),
    }
}

/// First, tighten the Unix permissions on the old target files. This ensures that even if the atomic replacement fails, the old keys will not be exposed anymore.
fn ensure_private_existing_file(path: &Path) -> Result<(), VaultError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(VaultError::UnsafePath)
        }
        Ok(_) => set_private_file_permissions(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VaultError::from(error)),
    }
}

/// Create a private directory for the user. In Windows, the directory inherits the ACL settings configured for the user. In Unix systems, the permissions are explicitly set to 0700.
fn create_private_directory(path: &Path) -> Result<(), VaultError> {
    fs::create_dir(path)?;
    set_private_directory_permissions(path)
}

/// Synchronize the submission of directory items, ensuring that the creation and cleanup operations of the journal are performed in a consistent manner, thereby providing a reliable crash recovery mechanism.
fn sync_directory(path: &Path) -> Result<(), VaultError> {
    #[cfg(unix)]
    std::fs::File::open(path)?
        .sync_all()
        .map_err(VaultError::from)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Set the "owner-only" permissions for the new staging files on the supported platforms.
pub(super) fn set_private_creation_mode(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = options;
}

/// The Unix secrets directory is restricted to owners only; in Windows, the current user’s inheritable ACL is explicitly defined.
pub(super) fn set_private_directory_permissions(path: &Path) -> Result<(), VaultError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    set_windows_private_acl(path, true)?;
    #[cfg(not(any(unix, windows)))]
    let _ = path;
    Ok(())
}

/// Unix vault/key files allow only the owner to read and write them; Windows explicitly restricts the access rights of the current user.
pub(super) fn set_private_file_permissions(path: &Path) -> Result<(), VaultError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    set_windows_private_acl(path, false)?;
    #[cfg(not(any(unix, windows)))]
    let _ = path;
    Ok(())
}

/// Recursively revokes access to old keys, vaults, backups, and journal files within the secrets directory.
fn secure_existing_tree(directory: &Path) -> Result<(), VaultError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(VaultError::UnsafePath);
        }
        if metadata.is_dir() {
            set_private_directory_permissions(&path)?;
            secure_existing_tree(&path)?;
        } else if metadata.is_file() {
            set_private_file_permissions(&path)?;
        } else {
            return Err(VaultError::UnsafePath);
        }
    }
    Ok(())
}

/// On Windows, define the DACL using the current user’s SID. Normalize the path to support relative and long paths.
#[cfg(windows)]
fn set_windows_private_acl(path: &Path, is_directory: bool) -> Result<(), VaultError> {
    use std::{
        mem::{align_of, size_of},
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LocalFree},
        Security::Authorization::{
            EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW,
            SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
        },
        Security::{
            CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, GetTokenInformation,
            OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    const MAX_TOKEN_USER_BYTES: u32 = 4096;
    // The compilation process ensures that the Vec<u64> buffer meets the alignment requirements specified in TOKEN_USER.
    const {
        assert!(align_of::<TOKEN_USER>() <= align_of::<u64>());
    }

    struct AclHandle(*mut windows_sys::Win32::Security::ACL);
    impl Drop for AclHandle {
        /// Release the ACL buffer allocated through LocalAlloc, used for storing SetEntriesInAclW.
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SECURITY: value self.0 is successfully returned by SetEntriesInAclW, and is held exclusively by this guardian.
                unsafe { LocalFree(self.0.cast()) };
            }
        }
    }

    let mut raw_token = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns the handle of the current process, and raw_token points to a valid, writable output slot.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return Err(VaultError::from(std::io::Error::last_os_error()));
    }
    if raw_token.is_null() {
        return Err(VaultError::from(std::io::Error::other(
            "OpenProcessToken returned null handle",
        )));
    }
    // SAFETY: raw_token was returned non-null by a successful OpenProcessToken and is exclusively owned and released by OwnedHandle.<CR>
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let mut required = 0_u32;
    // SECURITY: Empty buffer areas and lengths of 0 bytes are used to determine the number of bytes required by TokenUser.
    let probe_ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut required,
        )
    };
    if required == 0 {
        return Err(VaultError::from(std::io::Error::last_os_error()));
    }
    if probe_ok == 0 {
        let probe_error = std::io::Error::last_os_error();
        if probe_error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(VaultError::from(probe_error));
        }
    }
    if required < size_of::<TOKEN_USER>() as u32 || required > MAX_TOKEN_USER_BYTES {
        return Err(VaultError::from(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected TokenUser buffer length",
        )));
    }
    let mut token_user_storage = vec![0_u64; (required as usize).div_ceil(size_of::<u64>())];
    // SAFETY: token_user_storage has at least `required` writable bytes and satisfies TOKEN_USER alignment.<CR>
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            token_user_storage.as_mut_ptr().cast(),
            required,
            &mut required,
        )
    } == 0
    {
        return Err(VaultError::from(std::io::Error::last_os_error()));
    }
    if required < size_of::<TOKEN_USER>() as u32 {
        return Err(VaultError::from(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "truncated TokenUser response",
        )));
    }
    // SAFETY: The assertion above has been aligned with the compilation period assertion and the runtime byte lower bound verification. Additionally, Win32 has initialized TOKEN_USER.
    let token_user = unsafe { &*token_user_storage.as_ptr().cast::<TOKEN_USER>() };
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: 0x001F_01FF,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: if is_directory {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: token_user.User.Sid.cast(),
        },
    };
    let mut acl = ptr::null_mut();
    // SAFETY: entry points to a valid current-user SID (living in token_user_storage), and acl is a writable output slot.<CR>
    let status = unsafe { SetEntriesInAclW(1, &entry, ptr::null(), &mut acl) };
    if status != ERROR_SUCCESS {
        return Err(VaultError::from(std::io::Error::from_raw_os_error(
            status as i32,
        )));
    }
    if acl.is_null() {
        return Err(VaultError::from(std::io::Error::other(
            "SetEntriesInAclW returned null ACL",
        )));
    }
    let _acl = AclHandle(acl);
    // The SetNamedSecurityInfoW function does not automatically handle extremely long relative
    // paths, unlike the Rust file API. Windows canonicalizes existing paths with extended prefixes,
    // preventing fallback to insecure, loose ACLs.
    let canonical_path = fs::canonicalize(path)?;
    let path = canonical_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SECURITY: The path is a normalized UTF-16 path that ends with NUL. The ACL is valid during the period when _acl exists.
    let status = unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(VaultError::from(std::io::Error::from_raw_os_error(
            status as i32,
        )));
    }
    Ok(())
}

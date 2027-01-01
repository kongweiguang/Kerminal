//! Read, import, backup, and rotate of the schema1 vault key.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf, str};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::credentials::{
        VaultKeyAvailability, VaultKeyDocument, VaultKeyExportMode, VaultKeyOperationReceipt,
        VaultKeyRepository, VaultRecoveryReason,
    },
};
use tokio::task;
use zeroize::Zeroizing;

use super::{
    VaultStore,
    error::{VaultError, to_app_error},
    format::{self, VaultFile, VaultKeyFile},
    store::{parse_key_bytes, parse_vault_bytes},
    transaction::{
        self, PairUpdate, create_legacy_backup, export_key_file, key_path, read_pair,
        read_pair_readonly, vault_path,
    },
};

const MAX_KEY_DOCUMENT_BYTES: u64 = 128 * 1024;
const MAX_VAULT_DOCUMENT_BYTES: u64 = 64 * 1024 * 1024;

impl VaultStore {
    /// After restoring the local pair journal, the diagnostic file is generated. When the file is damaged, a stable error code is returned. No default key is created, nor is any file replaced.
    pub(super) fn availability_sync(&self) -> VaultKeyAvailability {
        let _guard = match self.storage.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return VaultKeyAvailability::RecoveryRequired {
                    reason: VaultRecoveryReason::StorageUnavailable,
                };
            }
        };
        if let Err(error) = transaction::recover_pending(&self.storage) {
            return VaultKeyAvailability::RecoveryRequired {
                reason: recovery_reason(&error),
            };
        }
        let (key_source, vault_source) = match read_pair_readonly(&self.storage) {
            Ok(pair) => pair,
            Err(error) => {
                return VaultKeyAvailability::RecoveryRequired {
                    reason: recovery_reason(&error),
                };
            }
        };
        let key = match key_source.as_ref() {
            Some(source) => match parse_key_bytes(source.as_slice()) {
                Ok(key) => Some(key),
                Err(_) => {
                    return VaultKeyAvailability::RecoveryRequired {
                        reason: VaultRecoveryReason::InvalidKey,
                    };
                }
            },
            None if vault_source.is_some() => {
                if parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice())).is_err()
                {
                    return VaultKeyAvailability::RecoveryRequired {
                        reason: VaultRecoveryReason::InvalidVault,
                    };
                }
                return VaultKeyAvailability::MissingForExistingVault;
            }
            None => return VaultKeyAvailability::NotInitialized,
        };
        let vault = match parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice())) {
            Ok(vault) => vault,
            Err(_) => {
                return VaultKeyAvailability::RecoveryRequired {
                    reason: VaultRecoveryReason::InvalidVault,
                };
            }
        };
        let Some(key) = key else {
            return VaultKeyAvailability::NotInitialized;
        };
        if validate_key_against_vault(&key, &vault).is_err() {
            return VaultKeyAvailability::RecoveryRequired {
                reason: VaultRecoveryReason::KeyMismatch,
            };
        }
        VaultKeyAvailability::Ready { key_id: key.key_id }
    }

    /// The key is automatically generated only in a completely blank workspace. When the ciphertext exists but the key is missing, it enters the recovery state.
    pub(super) fn ensure_key_sync(&self) -> Result<VaultKeyAvailability, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        if let Err(error) = transaction::recover_pending(&self.storage) {
            return Ok(VaultKeyAvailability::RecoveryRequired {
                reason: recovery_reason(&error),
            });
        }
        let (key_source, vault_source) = match read_pair(&self.storage) {
            Ok(pair) => pair,
            Err(error) => {
                return Ok(VaultKeyAvailability::RecoveryRequired {
                    reason: recovery_reason(&error),
                });
            }
        };
        if let Some(source) = key_source.as_ref() {
            let key = match parse_key_bytes(source.as_slice()) {
                Ok(key) => key,
                Err(_) => {
                    return Ok(VaultKeyAvailability::RecoveryRequired {
                        reason: VaultRecoveryReason::InvalidKey,
                    });
                }
            };
            let vault =
                match parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice())) {
                    Ok(vault) => vault,
                    Err(_) => {
                        return Ok(VaultKeyAvailability::RecoveryRequired {
                            reason: VaultRecoveryReason::InvalidVault,
                        });
                    }
                };
            if validate_key_against_vault(&key, &vault).is_err() {
                return Ok(VaultKeyAvailability::RecoveryRequired {
                    reason: VaultRecoveryReason::KeyMismatch,
                });
            }
            return Ok(VaultKeyAvailability::Ready { key_id: key.key_id });
        }
        if vault_source.is_some() {
            if parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice())).is_err() {
                return Ok(VaultKeyAvailability::RecoveryRequired {
                    reason: VaultRecoveryReason::InvalidVault,
                });
            }
            return Ok(VaultKeyAvailability::MissingForExistingVault);
        }
        let key = format::new_key()?;
        let key_id = key.key_id.clone();
        let source = format::encode_key(&key)?;
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: Some(source.as_bytes()),
                vault: None,
            },
        )?;
        Ok(VaultKeyAvailability::Created { key_id })
    }

    /// The first workspace key is explicitly created only when neither the key nor the vault exists.
    pub(super) fn create_key_sync(&self) -> Result<Option<VaultKeyOperationReceipt>, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (key_source, vault_source) = read_pair(&self.storage)?;
        if key_source.is_some() || vault_source.is_some() {
            return Ok(None);
        }
        let key = format::new_key()?;
        let key_id = key.key_id.clone();
        let source = format::encode_key(&key)?;
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: Some(source.as_bytes()),
                vault: None,
            },
        )?;
        Ok(Some(VaultKeyOperationReceipt {
            key_id,
            dry_run: false,
            entry_count: 0,
            backup_created: false,
        }))
    }

    /// Read and verify the original TOML format of the current key. This ensures compatibility with older users who still prefer to perform offline backups.
    pub(super) fn read_key_sync(&self) -> Result<VaultKeyDocument, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (source, vault_source) = read_pair(&self.storage)?;
        let bytes = source.ok_or(VaultError::MissingKey)?;
        let text = str::from_utf8(bytes.as_slice()).map_err(|_| VaultError::InvalidData)?;
        let key = format::parse_key(text)?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        validate_key_against_vault(&key, &vault)?;
        Ok(VaultKeyDocument::from_zeroizing(Zeroizing::new(
            text.to_owned(),
        )))
    }

    /// Output the schema as a pretty TOML file, in accordance with the behavior of the old version of export_key_toml.
    pub(super) fn export_key_sync(&self) -> Result<VaultKeyDocument, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (source, vault_source) = read_pair(&self.storage)?;
        let bytes = source.ok_or(VaultError::MissingKey)?;
        let text = str::from_utf8(bytes.as_slice()).map_err(|_| VaultError::InvalidData)?;
        let key = format::parse_key(text)?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        validate_key_against_vault(&key, &vault)?;
        Ok(VaultKeyDocument::from_zeroizing(format::encode_key(&key)?))
    }

    /// During the export process, the current pair is verified within the same coordinator lock. This ensures that expired keys from before the rotation process are not mistakenly identified as valid backups.
    pub(super) fn export_key_to_path_sync(
        &self,
        path: PathBuf,
        mode: VaultKeyExportMode,
    ) -> Result<VaultKeyOperationReceipt, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (key_source, vault_source) = read_pair(&self.storage)?;
        let bytes = key_source.as_ref().ok_or(VaultError::MissingKey)?;
        let key = parse_key_bytes(bytes.as_slice())?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        validate_key_against_vault(&key, &vault)?;
        let document = format::encode_key(&key)?;
        export_key_file(&path, document.as_bytes(), mode)?;
        Ok(VaultKeyOperationReceipt {
            key_id: key.key_id,
            dry_run: false,
            entry_count: vault.entries.len(),
            backup_created: false,
        })
    }

    /// Verify that the input key can decrypt all previous entries. Then, back up the old keys and replace them with new keys using the pair journal mechanism.
    pub(super) fn import_key_sync(
        &self,
        source: Zeroizing<String>,
        dry_run: bool,
    ) -> Result<VaultKeyOperationReceipt, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let next_key = format::parse_key(source.as_str())?;
        let (old_key_source, vault_source) = read_pair(&self.storage)?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        validate_key_against_vault(&next_key, &vault)?;
        let backup_created = !dry_run && old_key_source.is_some();
        if !dry_run {
            if let Some(bytes) = old_key_source.as_ref() {
                create_legacy_backup(&self.storage, &key_path(&self.storage), bytes.as_slice())?;
            }
            let normalized = format::encode_key(&next_key)?;
            transaction::commit_pair_updates(
                &self.storage,
                PairUpdate {
                    key: Some(normalized.as_bytes()),
                    vault: None,
                },
            )?;
        }
        Ok(VaultKeyOperationReceipt {
            key_id: next_key.key_id,
            dry_run,
            entry_count: vault.entries.len(),
            backup_created,
        })
    }

    /// Restore the entire pair from the two files selected by the user. First, decrypt and verify all the data. Then, backup the old, corrupted parts of the file, and commit them atomically.
    pub(super) fn restore_pair_from_paths_sync(
        &self,
        key_path: PathBuf,
        vault_path: PathBuf,
        dry_run: bool,
    ) -> Result<VaultKeyOperationReceipt, VaultError> {
        let key_source = read_selected_file(&key_path, MAX_KEY_DOCUMENT_BYTES)?;
        let vault_source = read_selected_file(&vault_path, MAX_VAULT_DOCUMENT_BYTES)?;
        let key_text =
            str::from_utf8(key_source.as_slice()).map_err(|_| VaultError::InvalidData)?;
        let vault_text =
            str::from_utf8(vault_source.as_slice()).map_err(|_| VaultError::InvalidData)?;
        let key = format::parse_key(key_text)?;
        let vault = format::parse_vault(vault_text)?;
        validate_key_against_vault(&key, &vault)?;

        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (old_key, old_vault) = read_pair(&self.storage)?;
        let backup_created = !dry_run && (old_key.is_some() || old_vault.is_some());
        if !dry_run {
            if let Some(bytes) = old_key.as_ref() {
                create_legacy_backup(
                    &self.storage,
                    &super::transaction::key_path(&self.storage),
                    bytes.as_slice(),
                )?;
            }
            if let Some(bytes) = old_vault.as_ref() {
                create_legacy_backup(
                    &self.storage,
                    &super::transaction::vault_path(&self.storage),
                    bytes.as_slice(),
                )?;
            }
            transaction::commit_pair_updates(
                &self.storage,
                PairUpdate {
                    key: Some(key_source.as_slice()),
                    vault: Some(vault_source.as_slice()),
                },
            )?;
        }
        Ok(VaultKeyOperationReceipt {
            key_id: key.key_id,
            dry_run,
            entry_count: vault.entries.len(),
            backup_created,
        })
    }

    /// Generate a new key and re-encrypt all entries. The old pairs will be backed up, and remain protected by the recovery journal.
    pub(super) fn rotate_key_sync(
        &self,
        dry_run: bool,
    ) -> Result<VaultKeyOperationReceipt, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (old_key_source, vault_source) = read_pair(&self.storage)?;
        let old_key = parse_key_bytes(
            old_key_source
                .as_ref()
                .map(|source| source.as_slice())
                .ok_or(VaultError::MissingKey)?,
        )?;
        let mut vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        let new_key = format::new_key()?;
        let mut next_entries = Vec::with_capacity(vault.entries.len());
        for previous in &vault.entries {
            let aad = format::associated_data(previous)?;
            let plaintext = format::decrypt(&old_key, previous, &aad)?;
            let mut next = format::encrypt(
                &new_key,
                &previous.id,
                &previous.kind,
                &aad,
                plaintext.as_slice(),
            )?;
            next.created_at.clone_from(&previous.created_at);
            next_entries.push(next);
        }
        let entry_count = vault.entries.len();
        let key_id = new_key.key_id.clone();
        if !dry_run {
            if let Some(bytes) = old_key_source.as_ref() {
                create_legacy_backup(&self.storage, &key_path(&self.storage), bytes.as_slice())?;
            }
            if let Some(bytes) = vault_source.as_ref() {
                create_legacy_backup(&self.storage, &vault_path(&self.storage), bytes.as_slice())?;
            }
            vault.entries = next_entries;
            let key_text = format::encode_key(&new_key)?;
            let vault_text = format::encode_vault(&vault)?;
            transaction::commit_pair_updates(
                &self.storage,
                PairUpdate {
                    key: Some(key_text.as_bytes()),
                    vault: Some(vault_text.as_bytes()),
                },
            )?;
        }
        Ok(VaultKeyOperationReceipt {
            key_id,
            dry_run,
            entry_count,
            backup_created: !dry_run,
        })
    }
}

#[async_trait]
impl VaultKeyRepository for VaultStore {
    /// Fixed the issue where determinable local journals could cause the system to return a “typed” status. Additionally, damaged ciphertext no longer causes the entire desktop environment to fail to start.
    async fn availability(&self) -> AppResult<VaultKeyAvailability> {
        let store = self.clone();
        task::spawn_blocking(move || store.availability_sync())
            .await
            .map_err(|source| AppError::infrastructure_with_source("检查凭据库状态失败", source))
    }

    /// Put the workspace bootstrap and recovery checks into the blocking pool, and cancel the non-interruptable status uniformly.
    async fn ensure_key(&self) -> AppResult<VaultKeyAvailability> {
        let store = self.clone();
        task::spawn_blocking(move || store.ensure_key_sync())
            .await
            .map_err(|source| AppError::infrastructure_with_source("初始化凭据库失败", source))?
            .map_err(|source| to_app_error("初始化凭据库失败", source))
    }

    /// When creating something for the first time, it is not allowed to overwrite any existing configurations or ciphertexts.
    async fn create_key(&self) -> AppResult<VaultKeyOperationReceipt> {
        let store = self.clone();
        let receipt = task::spawn_blocking(move || store.create_key_sync())
            .await
            .map_err(|source| AppError::infrastructure_with_source("创建凭据库 key 失败", source))?
            .map_err(|source| to_app_error("创建凭据库 key 失败", source))?;
        receipt.ok_or_else(|| AppError::conflict("凭据库 key 或密文已存在"))
    }

    /// Read the original key document. If the ciphertext lacks the key, only a static recovery prompt will be displayed as an error message.
    async fn read_key(&self) -> AppResult<VaultKeyDocument> {
        let store = self.clone();
        task::spawn_blocking(move || store.read_key_sync())
            .await
            .map_err(|source| AppError::infrastructure_with_source("读取凭据库 key 失败", source))?
            .map_err(|source| to_app_error("读取凭据库 key 失败", source))
    }

    /// The export format continues to use Schema 1. The TOML format is only used for storing the zeroed return values.
    async fn export_key(&self) -> AppResult<VaultKeyDocument> {
        let store = self.clone();
        task::spawn_blocking(move || store.export_key_sync())
            .await
            .map_err(|source| AppError::infrastructure_with_source("导出凭据库 key 失败", source))?
            .map_err(|source| to_app_error("导出凭据库 key 失败", source))
    }

    /// When outputting secure backup files, use a clear mode for creation/overwrite operations, along with atomic replacement within the same directory.
    async fn export_key_to_path(
        &self,
        path: PathBuf,
        mode: VaultKeyExportMode,
    ) -> AppResult<VaultKeyOperationReceipt> {
        let store = self.clone();
        task::spawn_blocking(move || store.export_key_to_path_sync(path, mode))
            .await
            .map_err(|source| AppError::infrastructure_with_source("导出凭据库 key 失败", source))?
            .map_err(|source| to_app_error("导出凭据库 key 失败", source))
    }

    /// “Save” is the typed alias for the older version of import_key(dry-run=False).
    async fn save_key(&self, document: VaultKeyDocument) -> AppResult<VaultKeyOperationReceipt> {
        self.import_key(document, false).await
    }

    /// Commits an import only when the provided key decrypts all entries; unknown or mismatched keys never overwrite the existing file.
    async fn import_key(
        &self,
        document: VaultKeyDocument,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt> {
        let store = self.clone();
        task::spawn_blocking(move || store.import_key_sync(document.into_zeroizing(), dry_run))
            .await
            .map_err(|source| AppError::infrastructure_with_source("导入凭据库 key 失败", source))?
            .map_err(|source| to_app_error("导入凭据库 key 失败", source))
    }

    /// Read the selected key file from the blocking pool, immediately zero the buffer, and then reuse the strictly verified import use case.
    async fn import_key_from_path(
        &self,
        path: PathBuf,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt> {
        let document = task::spawn_blocking(move || read_key_document(&path))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("读取待导入凭据库 key 失败", source)
            })?
            .map_err(|source| to_app_error("读取待导入凭据库 key 失败", source))?;
        self.import_key(document, dry_run).await
    }

    /// Restored the pair based on files selected by two users. Transactions with unknown status are retained in the transaction journal along with their backups, for further analysis later.
    async fn restore_pair_from_paths(
        &self,
        key_path: PathBuf,
        vault_path: PathBuf,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt> {
        let store = self.clone();
        task::spawn_blocking(move || {
            store.restore_pair_from_paths_sync(key_path, vault_path, dry_run)
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("恢复凭据库文件失败", source))?
        .map_err(|source| to_app_error("恢复凭据库文件失败", source))
    }

    /// Rotation failed; existing backups were not cleared. Additionally, encrypted entries were incorrectly closed.
    async fn rotate_key(&self, dry_run: bool) -> AppResult<VaultKeyOperationReceipt> {
        let store = self.clone();
        task::spawn_blocking(move || store.rotate_key_sync(dry_run))
            .await
            .map_err(|source| AppError::infrastructure_with_source("轮换凭据库 key 失败", source))?
            .map_err(|source| to_app_error("轮换凭据库 key 失败", source))
    }
}

/// Use the current key to verify the entire vault, ensuring that files that cannot be decrypted are not stored in a persistent state.
pub(super) fn validate_key_against_vault(
    key: &VaultKeyFile,
    vault: &VaultFile,
) -> Result<(), VaultError> {
    for entry in &vault.entries {
        let aad = format::associated_data(entry)?;
        format::decrypt(key, entry, &aad)?;
    }
    Ok(())
}

/// Convert the path of the key file into a masked document. Links, non-normal files, and files exceeding the allowed size are not allowed to be imported.
fn read_key_document(path: &std::path::Path) -> Result<VaultKeyDocument, VaultError> {
    let source = read_selected_file(path, MAX_KEY_DOCUMENT_BYTES)?;
    let text = str::from_utf8(source.as_slice()).map_err(|_| VaultError::InvalidData)?;
    format::parse_key(text)?;
    Ok(VaultKeyDocument::from_zeroizing(Zeroizing::new(
        text.to_owned(),
    )))
}

/// Read the ordinary files explicitly selected by the user, and store the original bytes in the zeroize container before returning the results.
fn read_selected_file(
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Err(
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                VaultError::UnsafePath
            } else {
                VaultError::InvalidData
            },
        );
    }
    let source = Zeroizing::new(fs::read(path)?);
    if source.len() as u64 > max_bytes {
        return Err(VaultError::InvalidData);
    }
    Ok(source)
}

/// The recovery diagnosis only records the reasons for the finite state issues. It does not extract additional information from underlying IO logs or TOML errors.
fn recovery_reason(error: &VaultError) -> VaultRecoveryReason {
    match error {
        VaultError::InvalidData => VaultRecoveryReason::PairTransaction,
        VaultError::RecoveryRequired
        | VaultError::CommitNotCommitted(_)
        | VaultError::CommitOutcomeUnknown(_) => VaultRecoveryReason::PairTransaction,
        VaultError::UnsafePath => VaultRecoveryReason::UnsafePath,
        VaultError::KeyMismatch => VaultRecoveryReason::KeyMismatch,
        VaultError::MissingKey => VaultRecoveryReason::StorageUnavailable,
        VaultError::Io(_) | VaultError::LockUnavailable => VaultRecoveryReason::StorageUnavailable,
        VaultError::MissingEntry
        | VaultError::ExportTargetExists
        | VaultError::ExportTargetMissing => VaultRecoveryReason::StorageUnavailable,
    }
}

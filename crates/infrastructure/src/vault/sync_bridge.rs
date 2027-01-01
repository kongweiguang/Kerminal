//! It serves as an internal, controlled bridge between the Vault and the end-to-end encryption synchronization engine.
//!
//! For internal use only within the `kerminal-infrastructure` crate: Used within the shared
//! `StorageCoordinator` lock mechanism. The DEK is securely exported for envelope encryption
//! purposes. It can also be used to align or re-encrypt the local Vault when new devices are
//! connected. Additionally, it allows for read/write operations on the encrypted `VaultEntry`
//! collections at the entry level.
//!
//! @author kongweiguang

use kerminal_application::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::configuration_sync::crypto::WrappedVaultDek;

use super::{
    VaultStore,
    error::{VaultError, to_app_error},
    format::{
        self, SecretString, VAULT_ALGORITHM, VAULT_SCHEMA_VERSION, VaultEntry, VaultFile,
        VaultKeyFile,
    },
    store::{parse_key_bytes, parse_vault_bytes},
    transaction::{self, PairUpdate, create_legacy_backup, key_path, read_pair, vault_path},
};

/// Mirroring of individual encrypted vault entries transmitted across synchronization boundaries (without plaintext information). These entries are only involved in the formation of the overall dataset after the DEKs are aligned.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncedVaultEntry {
    pub id: String,
    pub kind: String,
    pub algorithm: String,
    pub key_id: String,
    pub associated_data: String,
    pub nonce: String,
    pub ciphertext: String,
    pub created_at: String,
    pub updated_at: String,
}

impl From<VaultEntry> for SyncedVaultEntry {
    fn from(entry: VaultEntry) -> Self {
        Self {
            id: entry.id,
            kind: entry.kind,
            algorithm: entry.algorithm,
            key_id: entry.key_id,
            associated_data: entry.associated_data,
            nonce: entry.nonce,
            ciphertext: entry.ciphertext,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
        }
    }
}

impl From<SyncedVaultEntry> for VaultEntry {
    fn from(entry: SyncedVaultEntry) -> Self {
        Self {
            id: entry.id,
            kind: entry.kind,
            algorithm: entry.algorithm,
            key_id: entry.key_id,
            associated_data: entry.associated_data,
            nonce: entry.nonce,
            ciphertext: entry.ciphertext,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
        }
    }
}

impl VaultStore {
    /// Returns the absolute path to `secrets/vault-key.toml` on this machine, used for read-only display in the synchronization status page.
    pub(crate) fn vault_key_path(&self) -> std::path::PathBuf {
        key_path(&self.storage)
    }

    /// Ensure that the local Vault key is available (the empty workspace will be initialized automatically) and export the zeroized DEK for envelope encryption.
    ///
    /// If the ciphertext is already available, but the key is missing, or the file is damaged, the system will strictly refuse to process such requests. No new key will be generated to overwrite the corrupted file.
    ///
    /// @author kongweiguang
    pub(crate) fn ensure_and_export_dek_sync(&self) -> AppResult<WrappedVaultDek> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| to_app_error("无法锁定凭据存储", VaultError::LockUnavailable))?;
        transaction::recover_pending(&self.storage)
            .map_err(|error| to_app_error("恢复未完成密钥事务失败", error))?;
        let (key_source, vault_source) = read_pair(&self.storage)
            .map_err(|error| to_app_error("读取本地密钥与凭据失败", error))?;

        let key = match key_source.as_ref() {
            Some(bytes) => {
                let parsed = parse_key_bytes(bytes.as_slice())
                    .map_err(|error| to_app_error("本机 Vault 密钥文件损坏", error))?;
                let vault = parse_vault_bytes(vault_source.as_ref().map(|b| b.as_slice()))
                    .map_err(|error| to_app_error("本机 Vault 凭据文件损坏", error))?;
                validate_key_can_decrypt_all(&parsed, &vault)
                    .map_err(|error| to_app_error("本机密钥无法解密当前凭据库", error))?;
                parsed
            }
            None if vault_source.is_some() => {
                return Err(AppError::conflict(
                    "检测到已有加密凭据但缺少本机密钥文件，请先导入原密钥或通过远端恢复",
                ));
            }
            None => {
                let created = format::new_key()
                    .map_err(|error| to_app_error("生成本机 Vault 密钥失败", error))?;
                let encoded = format::encode_key(&created)
                    .map_err(|error| to_app_error("编码本机 Vault 密钥失败", error))?;
                transaction::commit_pair_updates(
                    &self.storage,
                    PairUpdate {
                        key: Some(encoded.as_bytes()),
                        vault: None,
                    },
                )
                .map_err(|error| to_app_error("保存本机 Vault 密钥失败", error))?;
                created
            }
        };

        Ok(WrappedVaultDek {
            key_id: key.key_id,
            created_at: key.created_at,
            master_key: Zeroizing::new(key.master_key.as_str().to_owned()),
        })
    }

    /// When new devices are connected, or existing devices are combined together, the local Vault data should be aligned with the DEK extracted from the remote envelope.
    ///
    /// - The local device is not initialized, or it contains an empty vault. In this case, the data can be directly written to the remote DEK.
    /// - The local machine already has the same DEK: idempotent return.
    /// - This machine already has another DEK and all the necessary credentials available. It’s
    ///   recommended to keep a backup of `.bak.*` first. Use the old key to decrypt all local
    ///   entries, then re-encrypt them using the remote DEK. By performing an atomic switch via the
    ///   pair journal, we can ensure that no data is lost.
    ///
    /// @author kongweiguang
    pub(crate) fn align_with_remote_dek_sync(&self, remote_dek: &WrappedVaultDek) -> AppResult<()> {
        remote_dek.validated()?;
        let _guard = self
            .storage
            .lock()
            .map_err(|_| to_app_error("无法锁定凭据存储", VaultError::LockUnavailable))?;
        transaction::recover_pending(&self.storage)
            .map_err(|error| to_app_error("恢复未完成密钥事务失败", error))?;
        let (key_source, vault_source) =
            read_pair(&self.storage).map_err(|error| to_app_error("读取本机 Vault 失败", error))?;

        let target_key = VaultKeyFile {
            schema_version: format::KEY_SCHEMA_VERSION,
            key_id: remote_dek.key_id.clone(),
            algorithm: VAULT_ALGORITHM.to_owned(),
            created_at: remote_dek.created_at.clone(),
            master_key: SecretString::new(remote_dek.master_key.as_str().to_owned()),
        };
        let encoded_target_key = format::encode_key(&target_key)
            .map_err(|error| to_app_error("编码远端 Vault 密钥失败", error))?;

        match key_source.as_ref() {
            None => {
                // If there is a vault on this device that contains keys, it’s necessary to first verify whether the remote DEK can decrypt such vaults. This helps prevent accidentally overwriting important files.
                if let Some(vault_bytes) = vault_source.as_ref() {
                    let vault = parse_vault_bytes(Some(vault_bytes.as_slice()))
                        .map_err(|error| to_app_error("本机 Vault 文件损坏", error))?;
                    validate_key_can_decrypt_all(&target_key, &vault)
                        .map_err(|error| to_app_error("远端密钥无法解密本机现有凭据库", error))?;
                }
                transaction::commit_pair_updates(
                    &self.storage,
                    PairUpdate {
                        key: Some(encoded_target_key.as_bytes()),
                        vault: None,
                    },
                )
                .map_err(|error| to_app_error("写入远端 Vault 密钥失败", error))?;
                Ok(())
            }
            Some(local_key_bytes) => {
                let local_key = parse_key_bytes(local_key_bytes.as_slice())
                    .map_err(|error| to_app_error("本机 Vault 密钥文件损坏", error))?;
                if local_key.master_key.as_str() == target_key.master_key.as_str()
                    && local_key.key_id == target_key.key_id
                {
                    return Ok(());
                }
                let local_vault = parse_vault_bytes(vault_source.as_ref().map(|b| b.as_slice()))
                    .map_err(|error| to_app_error("本机 Vault 凭据文件损坏", error))?;

                // Back up the original key and the corresponding vault. Then, use the remote DEK to re-encrypt all the existing entries on the local device, thereby achieving seamless integration between both systems.
                create_legacy_backup(
                    &self.storage,
                    &key_path(&self.storage),
                    local_key_bytes.as_slice(),
                )
                .map_err(|error| to_app_error("备份原 Vault 密钥失败", error))?;
                if let Some(vault_bytes) = vault_source.as_ref() {
                    create_legacy_backup(
                        &self.storage,
                        &vault_path(&self.storage),
                        vault_bytes.as_slice(),
                    )
                    .map_err(|error| to_app_error("备份原 Vault 凭据失败", error))?;
                }

                let mut reencrypted_entries = Vec::with_capacity(local_vault.entries.len());
                for entry in &local_vault.entries {
                    let aad = format::associated_data(entry)
                        .map_err(|error| to_app_error("读取凭据绑定数据失败", error))?;
                    let plaintext = format::decrypt(&local_key, entry, &aad)
                        .map_err(|error| to_app_error("解密本机凭据以合流远端密钥失败", error))?;
                    let mut migrated =
                        format::encrypt(&target_key, &entry.id, &entry.kind, &aad, &plaintext)
                            .map_err(|error| to_app_error("使用远端密钥重加密凭据失败", error))?;
                    migrated.created_at = entry.created_at.clone();
                    migrated.updated_at = entry.updated_at.clone();
                    reencrypted_entries.push(migrated);
                }
                let new_vault = VaultFile {
                    schema_version: VAULT_SCHEMA_VERSION,
                    entries: reencrypted_entries,
                };
                let encoded_vault = format::encode_vault(&new_vault)
                    .map_err(|error| to_app_error("编码合流后的凭据库失败", error))?;
                transaction::commit_pair_updates(
                    &self.storage,
                    PairUpdate {
                        key: Some(encoded_target_key.as_bytes()),
                        vault: Some(encoded_vault.as_bytes()),
                    },
                )
                .map_err(|error| to_app_error("原子提交合流后的密钥与凭据库失败", error))?;
                Ok(())
            }
        }
    }

    /// Read all encrypted Vault entries in the context where the caller has held the shared storage lock, to synchronize the snapshot scanning.
    ///
    /// @author kongweiguang
    pub(crate) fn read_entries_for_sync_locked(&self) -> AppResult<Vec<SyncedVaultEntry>> {
        transaction::recover_pending(&self.storage)
            .map_err(|error| to_app_error("恢复未完成密钥事务失败", error))?;
        let (_, vault_source) =
            read_pair(&self.storage).map_err(|error| to_app_error("读取本机凭据库失败", error))?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|b| b.as_slice()))
            .map_err(|error| to_app_error("解析本机凭据库失败", error))?;
        Ok(vault
            .entries
            .into_iter()
            .map(SyncedVaultEntry::from)
            .collect())
    }

    /// Verifies the merged Vault entries within the context where the caller has already acquired the shared storage lock, and performs atomic write operations on them.
    ///
    /// Before writing, verify each key on the local machine to ensure that it can legally decrypt the corresponding ciphertext. This prevents incorrect keys from contaminating the local Vault.
    ///
    /// @author kongweiguang
    pub(crate) fn write_merged_entries_locked(
        &self,
        mut entries: Vec<SyncedVaultEntry>,
    ) -> AppResult<()> {
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let (key_source, _) =
            read_pair(&self.storage).map_err(|error| to_app_error("读取本机密钥失败", error))?;
        let Some(key_bytes) = key_source else {
            return Err(AppError::conflict("缺少本机 Vault 密钥，无法写入同步凭据"));
        };
        let key = parse_key_bytes(key_bytes.as_slice())
            .map_err(|error| to_app_error("本机 Vault 密钥损坏", error))?;

        let converted: Vec<VaultEntry> = entries.into_iter().map(VaultEntry::from).collect();
        let vault = VaultFile {
            schema_version: VAULT_SCHEMA_VERSION,
            entries: converted,
        };
        validate_key_can_decrypt_all(&key, &vault)
            .map_err(|error| to_app_error("远端凭据密文与当前密钥不匹配", error))?;

        let encoded = format::encode_vault(&vault)
            .map_err(|error| to_app_error("编码合并后的凭据库失败", error))?;
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: None,
                vault: Some(encoded.as_bytes()),
            },
        )
        .map_err(|error| to_app_error("原子提交同步后的凭据库失败", error))?;
        Ok(())
    }

    /// Obtain the original 32-byte master key (zeroed out) for local use. This key can be reused when synchronizing encrypted credentials on this device.
    pub(crate) fn read_local_master_key_bytes(&self) -> AppResult<Zeroizing<Vec<u8>>> {
        let dek = self.ensure_and_export_dek_sync()?;
        let key_file = VaultKeyFile {
            schema_version: format::KEY_SCHEMA_VERSION,
            key_id: dek.key_id,
            algorithm: VAULT_ALGORITHM.to_owned(),
            created_at: dek.created_at,
            master_key: SecretString::new(dek.master_key.as_str().to_owned()),
        };
        format::decode_key(&key_file)
            .map_err(|error| to_app_error("解码本机 Vault 主密钥失败", error))
    }

    /// The Vault provides cross-platform private file permission management features (Unix 0600 format / Windows-based ACLs using the current user’s SID).
    pub(crate) fn apply_owner_only_permissions(path: &std::path::Path) -> AppResult<()> {
        transaction::set_private_file_permissions(path)
            .map_err(|error| to_app_error("设置同步凭据文件私有权限失败", error))
    }
}

fn validate_key_can_decrypt_all(key: &VaultKeyFile, vault: &VaultFile) -> Result<(), VaultError> {
    for entry in &vault.entries {
        let aad = format::associated_data(entry)?;
        let _ = format::decrypt(key, entry, &aad)?;
    }
    Ok(())
}

//! Vault 与端到端加密同步引擎之间的内部受控桥接。
//!
//! 仅限 `kerminal-infrastructure` crate 内部使用：用于在共享 `StorageCoordinator` 锁内
//! 安全导出 DEK 供信封加密包裹、在新设备接入时对齐或重加密本机 Vault，以及按条目
//! 粒度读写已加密的 `VaultEntry` 集合。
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

/// 跨同步边界传输的单条 Vault 密文条目镜像（不含明文，仅在 DEK 对齐后参与条目并集）。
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
    /// 返回本机 `secrets/vault-key.toml` 的绝对路径，供同步状态页只读展示。
    pub(crate) fn vault_key_path(&self) -> std::path::PathBuf {
        key_path(&self.storage)
    }

    /// 确保本机 Vault key 可用（空工作区自动初始化）并导出零化 DEK 供信封加密包裹。
    ///
    /// 若已有密文但缺少 key 或文件损坏，严格 fail-closed 拒绝，绝不生成新 key 覆盖。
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

    /// 新设备接入或双已有设备合流时，将本机 Vault 原子对齐到远端信封解包出的 DEK。
    ///
    /// - 本机未初始化或仅有空 Vault：直接写入远端 DEK。
    /// - 本机已是同一 DEK：幂等返回。
    /// - 本机已有另一把 DEK 与已有凭据：先留 `.bak.*` 备份，用旧密钥解密全部本地条目并
    ///   以远端 DEK 重新加密，通过 pair journal 原子切换，确保零数据丢失。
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
                // 若本机恰好残留无 key 的 vault，先验证远端 DEK 能否解密它，避免误覆盖损坏文件。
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

                // 备份原密钥与原 Vault，再用远端 DEK 重加密全部本机已有条目实现双机无缝合流。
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

    /// 在调用方已持共享存储锁的上下文中读取全部已加密 Vault 条目，用于同步快照扫描。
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

    /// 在调用方已持共享存储锁的上下文中校验并原子写回合并后的 Vault 条目集合。
    ///
    /// 写入前逐条验证当前本机 key 能够合法解密每条待写密文，杜绝错密钥条目污染本机 Vault。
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

    /// 获取本机原始 32 字节 master key（零化），供本机同步凭据降级加密文件复用。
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

    /// 复用 Vault 的跨平台私有文件权限控制（Unix 0600 / Windows 当前用户 SID DACL）。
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

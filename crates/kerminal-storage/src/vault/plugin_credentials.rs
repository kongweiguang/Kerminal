//! The plugin uses isolated references for secrets, and reuses Vault encryption along with pair-based transaction recovery mechanisms.
//! @author kongweiguang

use std::collections::BTreeSet;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode, plugin_settings::PluginSecretRepository,
};
use kerminal_domain::plugins::PluginId;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{
    VaultStore,
    error::{VaultError, to_app_error},
    format,
    store::{parse_key_bytes, parse_vault_bytes},
    transaction::{self, PairUpdate, read_pair, read_pair_readonly},
};

const KIND: &str = "plugin-secret";
const PLUGIN_SECRET_PREFIX: &str = "credential:kerminal-plugin:";
const MAX_SECRET_BYTES: usize = 4 * 1024 * 1024;

/// The slot values are only used for summarization purposes. This helps prevent confusion between different slots or plugins due to the presence of delimiter characters or path components.
fn slot_digest(slot: &str) -> AppResult<String> {
    if slot.is_empty() || slot.len() > 4096 || slot.contains('\0') {
        return Err(AppError::invalid("插件秘密槽无效"));
    }
    Ok(crate::encode_lower_hex(&Sha256::digest(slot.as_bytes())))
}

/// The plugin identity has been verified based on the domain type. The colon-separated boundaries ensure that prefix matching does not overlap with similar identities.
fn prefix(plugin: &PluginId) -> String {
    format!("{PLUGIN_SECRET_PREFIX}{}:", plugin.as_str())
}

/// Extract valid plugin identities from the `kind` and `id` entries in the vault. Ignore host credentials or non-plugin prefixes. Never decrypt encrypted data.
///
/// @author kongweiguang
fn plugin_id_from_vault_entry(entry: &format::VaultEntry) -> Option<PluginId> {
    if entry.kind != KIND {
        return None;
    }
    let rest = entry.id.strip_prefix(PLUGIN_SECRET_PREFIX)?;
    let (raw_id, _) = rest.split_once(':')?;
    PluginId::parse(raw_id).ok()
}

/// The API slot is stably mapped to one specific entry. When setting the slot, we use the immutable candidates with random versions.
fn api_reference(plugin: &PluginId, slot: &str) -> AppResult<String> {
    Ok(format!("{}api:{}:v1", prefix(plugin), slot_digest(slot)?))
}

/// New candidates will not overwrite existing references. If CAS is not set, both old and new references can be retained.
fn setting_reference(plugin: &PluginId, path: &str) -> AppResult<String> {
    Ok(format!(
        "{}settings:{}:{}:v1",
        prefix(plugin),
        slot_digest(path)?,
        uuid::Uuid::new_v4()
    ))
}

/// The reference must be associated with the same plugin, field descriptions, and valid random version. It cannot be used to access data from other slots.
fn owns_setting(plugin: &PluginId, path: &str, reference: &str) -> AppResult<bool> {
    let prefix = format!("{}settings:{}:", prefix(plugin), slot_digest(path)?);
    Ok(reference
        .strip_prefix(&prefix)
        .and_then(|tail| tail.strip_suffix(":v1"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()))
}

/// The cancel operation only takes effect before submission. Submissions that have been made or results that are unknown must be indicated by the vault receipt.
fn ensure_active(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("插件秘密操作已取消"))
    } else {
        Ok(())
    }
}

/// Even if the target slot does not exist, we still verify whether there is a valid pair available. This helps prevent false positives, indicating empty slots when in fact there are valid keys or data stored in those slots.
fn validated_key(
    source: Option<&[u8]>,
    vault_exists: bool,
    vault: &format::VaultFile,
) -> AppResult<Option<format::VaultKeyFile>> {
    match source {
        Some(source) => {
            let key = parse_key_bytes(source)
                .map_err(|error| to_app_error("读取 Vault 密钥失败", error))?;
            super::key_management::validate_key_against_vault(&key, vault)
                .map_err(|error| to_app_error("验证 Vault 失败", error))?;
            Ok(Some(key))
        }
        None if !vault_exists => Ok(None),
        None => Err(to_app_error("读取 Vault 密钥失败", VaultError::MissingKey)),
    }
}

impl VaultStore {
    /// When the outcome is unknown, only the restored plaintext values of the same references are compared. Encrypted writes or deletions are not considered as candidates for replay.
    fn save_plugin_entry_readback(
        &self,
        reference: &str,
        secret: Zeroizing<String>,
        unique: bool,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let expected = secret.clone();
        match self.save_plugin_entry(reference, secret, unique, cancellation) {
            Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                match self.read_plugin_entry(reference, &CancellationToken::new()) {
                    Ok(Some(actual)) if actual.as_str() == expected.as_str() => Ok(()),
                    _ => Err(error),
                }
            }
            result => result,
        }
    }

    /// The same storage lock is used to protect the key, ciphertext, and candidate versions. For unknown pairs, they are submitted to the existing recovery transactions for processing.
    fn save_plugin_entry(
        &self,
        reference: &str,
        secret: Zeroizing<String>,
        unique: bool,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        ensure_active(cancellation)?;
        if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
            return Err(AppError::invalid("插件秘密长度无效"));
        }
        let _guard = self
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("无法锁定 Vault"))?;
        ensure_active(cancellation)?;
        transaction::recover_pending(&self.storage)
            .map_err(|error| to_app_error("恢复插件秘密失败", error))?;
        let (key_source, vault_source) =
            read_pair(&self.storage).map_err(|error| to_app_error("读取插件秘密失败", error))?;
        let mut key = match key_source.as_ref() {
            Some(source) => Some(
                parse_key_bytes(source)
                    .map_err(|error| to_app_error("读取 Vault 密钥失败", error))?,
            ),
            None if vault_source.is_none() => None,
            None => return Err(to_app_error("读取 Vault 密钥失败", VaultError::MissingKey)),
        };
        let mut vault = parse_vault_bytes(vault_source.as_deref().map(|source| source.as_slice()))
            .map_err(|error| to_app_error("读取插件秘密失败", error))?;
        if let Some(key) = key.as_ref() {
            super::key_management::validate_key_against_vault(key, &vault)
                .map_err(|error| to_app_error("验证 Vault 失败", error))?;
        }
        let previous = vault.entries.iter().find(|entry| entry.id == reference);
        if previous.is_some_and(|entry| entry.kind != KIND) {
            return Err(AppError::conflict("插件秘密槽类型不匹配"));
        }
        if unique && previous.is_some() {
            return Err(AppError::conflict("插件秘密候选身份冲突"));
        }
        let created_key = key.is_none();
        if created_key {
            key = Some(
                format::new_key().map_err(|error| to_app_error("创建 Vault 密钥失败", error))?,
            );
        }
        let key = key
            .as_ref()
            .ok_or_else(|| AppError::infrastructure("Vault 密钥不可用"))?;
        let mut entry = format::encrypt(
            key,
            reference,
            KIND,
            reference.as_bytes(),
            secret.as_bytes(),
        )
        .map_err(|error| to_app_error("加密插件秘密失败", error))?;
        if let Some(previous) = previous {
            entry.created_at.clone_from(&previous.created_at);
        }
        vault.entries.retain(|old| old.id != reference);
        vault.entries.push(entry);
        vault.entries.sort_by(|left, right| left.id.cmp(&right.id));
        let vault_source = format::encode_vault(&vault)
            .map_err(|error| to_app_error("编码插件秘密失败", error))?;
        let key_source = if created_key {
            Some(
                format::encode_key(key)
                    .map_err(|error| to_app_error("编码 Vault 密钥失败", error))?,
            )
        } else {
            None
        };
        ensure_active(cancellation)?;
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: key_source.as_ref().map(|source| source.as_bytes()),
                vault: Some(vault_source.as_bytes()),
            },
        )
        .map_err(|error| to_app_error("保存插件秘密失败", error))
    }

    /// Before decryption, verify the ciphertext’s tag and AAD. Damaged ciphertext should not be misinterpreted as being missing from the list.
    fn read_plugin_entry(
        &self,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> AppResult<Option<Zeroizing<String>>> {
        ensure_active(cancellation)?;
        let _guard = self
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("无法锁定 Vault"))?;
        ensure_active(cancellation)?;
        transaction::recover_pending(&self.storage)
            .map_err(|error| to_app_error("恢复插件秘密失败", error))?;
        let (key_source, vault_source) =
            read_pair(&self.storage).map_err(|error| to_app_error("读取插件秘密失败", error))?;
        let vault = parse_vault_bytes(vault_source.as_deref().map(|source| source.as_slice()))
            .map_err(|error| to_app_error("读取插件秘密失败", error))?;
        let key = validated_key(
            key_source.as_deref().map(|source| source.as_slice()),
            vault_source.is_some(),
            &vault,
        )?;
        let Some(entry) = vault.entries.iter().find(|entry| entry.id == reference) else {
            return Ok(None);
        };
        if entry.kind != KIND {
            return Err(AppError::conflict("插件秘密槽类型不匹配"));
        }
        let key = key
            .as_ref()
            .ok_or_else(|| to_app_error("读取 Vault 密钥失败", VaultError::MissingKey))?;
        let plaintext = format::decrypt(key, entry, reference.as_bytes())
            .map_err(|error| to_app_error("解密插件秘密失败", error))?;
        let text = std::str::from_utf8(&plaintext)
            .map_err(|_| AppError::configuration_corrupt("插件秘密编码"))?;
        ensure_active(cancellation)?;
        Ok(Some(Zeroizing::new(text.to_owned())))
    }

    /// Batch deletion only applies to plugins with exactly matching prefixes. In cases of conflicts between different types of plugins, all original entries will be retained.
    fn delete_plugin_entries(
        &self,
        selector: &str,
        exact: bool,
        cancellation: &CancellationToken,
    ) -> AppResult<bool> {
        ensure_active(cancellation)?;
        let _guard = self
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("无法锁定 Vault"))?;
        ensure_active(cancellation)?;
        transaction::recover_pending(&self.storage)
            .map_err(|error| to_app_error("恢复插件秘密失败", error))?;
        let (key_source, vault_source) =
            read_pair(&self.storage).map_err(|error| to_app_error("读取插件秘密失败", error))?;
        let mut vault = parse_vault_bytes(vault_source.as_deref().map(|source| source.as_slice()))
            .map_err(|error| to_app_error("读取插件秘密失败", error))?;
        validated_key(
            key_source.as_deref().map(|source| source.as_slice()),
            vault_source.is_some(),
            &vault,
        )?;
        let matches = |id: &str| {
            if exact {
                id == selector
            } else {
                id.starts_with(selector)
            }
        };
        if vault
            .entries
            .iter()
            .any(|entry| matches(&entry.id) && entry.kind != KIND)
        {
            return Err(AppError::conflict("插件秘密槽类型不匹配"));
        }
        if !vault.entries.iter().any(|entry| matches(&entry.id)) {
            return Ok(false);
        }
        vault.entries.retain(|entry| !matches(&entry.id));
        let source =
            format::encode_vault(&vault).map_err(|error| to_app_error("编码 Vault 失败", error))?;
        ensure_active(cancellation)?;
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: None,
                vault: Some(source.as_bytes()),
            },
        )
        .map_err(|error| to_app_error("删除插件秘密失败", error))?;
        Ok(true)
    }

    /// The read-only scan of the Vault entry index includes the valid plugin IDs for those plugin-specific secret namespaces.
    ///
    /// Using `read_pair_readonly` does not create the `secrets/` directory, does not modify the
    /// disk, nor decrypt any ciphertext. It is designed for orphan data scanning to detect plugins
    /// that remain only with Vault credentials after unmounting.
    ///
    /// @author kongweiguang
    fn list_plugin_ids_sync(&self) -> AppResult<BTreeSet<PluginId>> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("无法锁定 Vault"))?;
        let (_key_source, vault_source) = read_pair_readonly(&self.storage)
            .map_err(|error| to_app_error("读取插件秘密失败", error))?;
        let Some(vault_source) = vault_source else {
            return Ok(BTreeSet::new());
        };
        let vault = parse_vault_bytes(Some(vault_source.as_slice()))
            .map_err(|error| to_app_error("读取插件秘密失败", error))?;
        let mut ids = BTreeSet::new();
        for entry in &vault.entries {
            if let Some(plugin_id) = plugin_id_from_vault_entry(entry) {
                ids.insert(plugin_id);
            }
        }
        Ok(ids)
    }
}

#[async_trait]
impl PluginSecretRepository for VaultStore {
    /// The candidate references remain fixed before the task starts. If a worker thread fails, it returns an unknown result instead of replaying the process.
    async fn create_setting(
        &self,
        plugin: &PluginId,
        path: &str,
        secret: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<String> {
        let reference = setting_reference(plugin, path)?;
        let saved = reference.clone();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.save_plugin_entry_readback(&saved, secret, true, &cancellation)
        })
        .await
        .map_err(|error| {
            AppError::outcome_unknown_with_source("插件秘密结果未知，请读回核对", error)
        })??;
        Ok(reference)
    }

    /// Field references are decrypted after the host verifies the identity. The missing candidates are not empty strings.
    async fn read_setting(
        &self,
        plugin: &PluginId,
        path: &str,
        reference: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Zeroizing<String>> {
        if !owns_setting(plugin, path, reference)? {
            return Err(AppError::invalid("插件秘密引用不属于此字段"));
        }
        let reference = reference.to_owned();
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.read_plugin_entry(&reference, &cancellation))
            .await
            .map_err(|error| AppError::infrastructure_with_source("读取插件秘密任务失败", error))??
            .ok_or_else(|| AppError::configuration_corrupt("插件秘密引用缺失"))
    }

    /// The hash of the fixed slot is calculated by the host. Callers cannot inject any other plugins or references.
    async fn get(
        &self,
        plugin: &PluginId,
        slot: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Zeroizing<String>>> {
        let reference = api_reference(plugin, slot)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.read_plugin_entry(&reference, &cancellation))
            .await
            .map_err(|error| AppError::infrastructure_with_source("读取插件秘密任务失败", error))?
    }

    /// The call is covered by the shared blocking pool; unknown results are not converted into regular failures.
    async fn set(
        &self,
        plugin: &PluginId,
        slot: &str,
        secret: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let reference = api_reference(plugin, slot)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.save_plugin_entry_readback(&reference, secret, false, &cancellation)
        })
        .await
        .map_err(|error| {
            AppError::outcome_unknown_with_source("插件秘密结果未知，请读回核对", error)
        })?
    }

    /// Deleting a slot shares the same transaction mechanism as other Vault updates. Any missing entries will result in a false return value.
    async fn delete(
        &self,
        plugin: &PluginId,
        slot: &str,
        cancellation: CancellationToken,
    ) -> AppResult<bool> {
        let reference = api_reference(plugin, slot)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.delete_plugin_entries(&reference, true, &cancellation)
        })
        .await
        .map_err(|error| {
            AppError::outcome_unknown_with_source("插件秘密删除结果未知，请读回核对", error)
        })?
    }

    /// When explicitly deleted, the candidate and API slots for the same plugin are cleared. Unmounted plugins can still be executed as identities.
    async fn delete_all(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let reference = prefix(plugin);
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.delete_plugin_entries(&reference, false, &cancellation)
        })
        .await
        .map_err(|error| {
            AppError::outcome_unknown_with_source("插件秘密删除结果未知，请读回核对", error)
        })??;
        Ok(())
    }

    /// The read-only enumeration of the Vault entry index includes the IDs of legitimate plugins, along with the secret namespaces associated with those plugins. No ciphertext is decrypted in this process.
    ///
    /// @author kongweiguang
    async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.list_plugin_ids_sync())
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("读取插件秘密索引任务失败", error)
            })?
    }
}

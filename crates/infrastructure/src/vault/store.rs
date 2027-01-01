//! Credential vault repository and connection resolver adapter.
//!
//! @author kongweiguang

use std::str;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, ResolvedCredential,
        credentials::{CredentialVaultRepository, CredentialVaultSaveMetadata},
    },
};
use kerminal_domain::connections::{
    CredentialRef,
    credentials::{CredentialMaterial, CredentialReference},
};
use tokio::task;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::storage::StorageLock;

use super::{
    error::{VaultError, to_app_error},
    format::{self, VaultFile, VaultKeyFile},
    transaction::{self, PairUpdate, read_pair},
};

/// It is necessary to intentionally limit the size of individual credentials to prevent damage to data. Unbounded content should be stored using encryption or cloud storage solutions.
const MAX_SECRET_BYTES: usize = 4 * 1024 * 1024;

impl super::VaultStore {
    /// Encrypt and persist the secret; the first credential generates a key/vault pair only in an empty workspace.
    pub(super) fn save_sync(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> Result<CredentialVaultSaveMetadata, VaultError> {
        if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
            return Err(VaultError::InvalidData);
        }
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (key_source, vault_source) = read_pair(&self.storage)?;
        let mut key = match key_source.as_ref() {
            Some(source) => Some(parse_key_bytes(source.as_slice())?),
            None if vault_source.is_none() => None,
            None => return Err(VaultError::MissingKey),
        };
        let mut vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        if let Some(key) = key.as_ref() {
            super::key_management::validate_key_against_vault(key, &vault)?;
        }
        let created_key = key.is_none();
        if created_key {
            key = Some(format::new_key()?);
        }
        let key = key.as_ref().ok_or(VaultError::MissingKey)?;
        let reference_text = reference.reference().as_str();
        let mut next_entry = format::encrypt(
            key,
            reference_text,
            reference.kind().as_str(),
            reference_text.as_bytes(),
            secret.as_bytes(),
        )?;
        if let Some(previous) = vault
            .entries
            .iter()
            .find(|entry| entry.id == reference_text)
        {
            next_entry.created_at.clone_from(&previous.created_at);
            vault.entries.retain(|entry| entry.id != reference_text);
        }
        let metadata = CredentialVaultSaveMetadata {
            entry_id: next_entry.id.clone(),
            kind: next_entry.kind.clone(),
            key_id: next_entry.key_id.clone(),
            updated_at: next_entry.updated_at.clone(),
        };
        vault.entries.push(next_entry);
        vault.entries.sort_by(|left, right| left.id.cmp(&right.id));
        let vault_source = format::encode_vault(&vault)?;
        let key_source = if created_key {
            Some(format::encode_key(key)?)
        } else {
            None
        };
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: key_source.as_ref().map(|source| source.as_bytes()),
                vault: Some(vault_source.as_bytes()),
            },
        )?;
        Ok(metadata)
    }

    /// It only checks whether there are any references based on the vault entries, and does not
    /// require the use of local keys. If no keys are available, it still needs to distinguish
    /// between ciphertexts that have been saved and those that have not been saved. The actual
    /// decryption process is handled by resolve fail closed.
    ///
    /// @author kongweiguang
    pub(super) fn contains_sync(&self, reference: &CredentialRef) -> Result<bool, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (key_source, vault_source) = read_pair(&self.storage)?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        if let Some(source) = key_source.as_ref() {
            let key = parse_key_bytes(source.as_slice())?;
            super::key_management::validate_key_against_vault(&key, &vault)?;
        }
        Ok(vault
            .entries
            .iter()
            .any(|entry| entry.id == reference.as_str()))
    }

    /// The independent transaction should obtain a shared lock first, to prevent interference with other transactions or configurations related to the vault.
    ///
    /// @author kongweiguang
    pub(super) fn remove_sync(&self, reference: &CredentialRef) -> Result<bool, VaultError> {
        let guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        self.remove_with_storage_lock(&guard, reference)
    }

    /// The caller already holds a shared lock of the same type. Reusing Vault log recovery and atomic commits helps avoid nested locks.
    ///
    /// @author kongweiguang
    pub(crate) fn remove_with_storage_lock(
        &self,
        _guard: &StorageLock<'_>,
        reference: &CredentialRef,
    ) -> Result<bool, VaultError> {
        transaction::recover_pending(&self.storage)?;
        let (key_source, vault_source) = read_pair(&self.storage)?;
        let mut vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        if let Some(source) = key_source.as_ref() {
            let key = parse_key_bytes(source.as_slice())?;
            super::key_management::validate_key_against_vault(&key, &vault)?;
        } else if !vault.entries.is_empty() {
            return Err(VaultError::MissingKey);
        }
        let old_count = vault.entries.len();
        vault.entries.retain(|entry| entry.id != reference.as_str());
        if vault.entries.len() == old_count {
            return Ok(false);
        }
        let source = format::encode_vault(&vault)?;
        transaction::commit_pair_updates(
            &self.storage,
            PairUpdate {
                key: None,
                vault: Some(source.as_bytes()),
            },
        )?;
        Ok(true)
    }

    /// Decrypt each credential individually and convert them into runtime credentials protected by zeroize, based on the type of credential.
    pub(super) fn resolve_sync(
        &self,
        reference: &CredentialRef,
    ) -> Result<ResolvedCredential, VaultError> {
        let _guard = self
            .storage
            .lock()
            .map_err(|_| VaultError::LockUnavailable)?;
        transaction::recover_pending(&self.storage)?;
        let (key_source, vault_source) = read_pair(&self.storage)?;
        let key = parse_key_bytes(
            key_source
                .as_ref()
                .map(|source| source.as_slice())
                .ok_or(VaultError::MissingKey)?,
        )?;
        let vault = parse_vault_bytes(vault_source.as_ref().map(|source| source.as_slice()))?;
        super::key_management::validate_key_against_vault(&key, &vault)?;
        let entry = vault
            .entries
            .iter()
            .find(|entry| entry.id == reference.as_str())
            .ok_or(VaultError::MissingEntry)?;
        let parsed_reference =
            CredentialReference::parse(reference.clone()).map_err(|_| VaultError::InvalidData)?;
        // In earlier versions, `kind` was used as a description tag (e.g., ssh-password). However, it is not guaranteed that this value will match the protocol segment used in the reference implementation.
        let plaintext = format::decrypt(&key, entry, reference.as_str().as_bytes())?;
        match parsed_reference.material() {
            CredentialMaterial::Password => Ok(ResolvedCredential::Password(
                secret_bytes_to_string(plaintext.as_slice())?,
            )),
            CredentialMaterial::PrivateKey => Ok(ResolvedCredential::PrivateKey(plaintext)),
            CredentialMaterial::KeyPassphrase => Ok(ResolvedCredential::KeyPassphrase(
                secret_bytes_to_string(plaintext.as_slice())?,
            )),
        }
    }
}

#[async_trait]
impl CredentialVaultRepository for super::VaultStore {
    /// Place CPU/disk encryption tasks in the blocking pool, to prevent the UI or MCP Tokio executors from being blocked by file operations.
    async fn save(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> AppResult<CredentialVaultSaveMetadata> {
        let store = self.clone();
        task::spawn_blocking(move || store.save_sync(reference, secret))
            .await
            .map_err(|source| AppError::infrastructure_with_source("保存凭据失败", source))?
            .map_err(|source| to_app_error("保存凭据失败", source))
    }

    /// Only the encrypted indexes are read and executed in the blocking pool. The ciphertext or references are not written to the log.
    async fn contains(&self, reference: &CredentialRef) -> AppResult<bool> {
        let store = self.clone();
        let reference = reference.clone();
        task::spawn_blocking(move || store.contains_sync(&reference))
            .await
            .map_err(|source| AppError::infrastructure_with_source("检查凭据状态失败", source))?
            .map_err(|source| to_app_error("检查凭据状态失败", source))
    }

    /// After the host CAS is successful, the old refs are cleared atomically. Missing items are returned as false based on the idempotent result.
    async fn remove(&self, reference: &CredentialRef) -> AppResult<bool> {
        let store = self.clone();
        let reference = reference.clone();
        task::spawn_blocking(move || store.remove_sync(&reference))
            .await
            .map_err(|source| AppError::infrastructure_with_source("删除凭据失败", source))?
            .map_err(|source| to_app_error("删除凭据失败", source))
    }
}

#[async_trait]
impl CredentialResolver for super::VaultStore {
    /// The reference is decrypted only during the connection call, and the temporary plaintext buffer is cleared after it is returned or canceled.
    async fn resolve(
        &self,
        reference: &CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("凭据解析已取消"));
        }
        let store = self.clone();
        let reference = reference.clone();
        let resolved = task::spawn_blocking(move || store.resolve_sync(&reference))
            .await
            .map_err(|source| AppError::infrastructure_with_source("解析凭据失败", source))?
            .map_err(|source| to_app_error("解析凭据失败", source))?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("凭据解析已取消"));
        }
        Ok(resolved)
    }
}

/// Parsed the verified key in TOML UTF-8 format. If there are any errors, the source content will not be displayed.
pub(super) fn parse_key_bytes(source: &[u8]) -> Result<VaultKeyFile, VaultError> {
    let source = str::from_utf8(source).map_err(|_| VaultError::InvalidData)?;
    format::parse_key(source)
}

/// Decode the optional vault bytes into schema 1 format. Files that do not meet the requirements will be treated as empty vaults.
pub(super) fn parse_vault_bytes(source: Option<&[u8]>) -> Result<VaultFile, VaultError> {
    match source {
        Some(source) => {
            let source = str::from_utf8(source).map_err(|_| VaultError::InvalidData)?;
            format::parse_vault(source)
        }
        None => Ok(VaultFile {
            schema_version: format::VAULT_SCHEMA_VERSION,
            entries: Vec::new(),
        }),
    }
}

/// Convert the decrypted password/passphrase into a new Zeroizing string, to prevent ordinary strings from remaining in the system for an extended period.
fn secret_bytes_to_string(bytes: &[u8]) -> Result<Zeroizing<String>, VaultError> {
    let text = str::from_utf8(bytes).map_err(|_| VaultError::InvalidData)?;
    Ok(Zeroizing::new(text.to_owned()))
}

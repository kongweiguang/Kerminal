//! Use case for credential storage and vault key management.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use kerminal_domain::{
    connections::{
        CredentialRef,
        credentials::{CredentialKind, CredentialMaterial, CredentialReference, CredentialScope},
    },
    identity::HostId,
};
use zeroize::Zeroizing;

use crate::{AppError, AppResult};

/// One credential saving request at a time; Debug intentionally hides certain sensitive information.
pub struct SaveCredentialRequest {
    pub kind: CredentialKind,
    pub host_id: HostId,
    pub scope: CredentialScope,
    pub material: CredentialMaterial,
    pub secret: SecretValue,
}

/// After saving, it will be returned by the MCP as compatible metadata. The reference values and diagnostic outputs are masked accordingly.
#[derive(Clone, Eq, PartialEq)]
pub struct CredentialSaveReceipt {
    pub reference: CredentialRef,
    pub entry_id: String,
    pub kind: String,
    pub key_id: String,
    pub updated_at: String,
}

/// The metadata written by the Vault adapter is stable and secure, containing neither plaintext, nonce, nor ciphertext.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialVaultSaveMetadata {
    pub entry_id: String,
    pub kind: String,
    pub key_id: String,
    pub updated_at: String,
}

/// A temporary reference to the vault is created for display in the UI. This reference indicates whether the item has been saved or is missing. However, this information should not be used to retrieve the secret data directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialPresence {
    Saved,
    Missing,
}

/// The plaintext only exists temporarily within the current use case. When it is stored in the repository, it is converted into a zero-string.
pub struct SecretValue(Zeroizing<String>);

/// The TOML file used for one-time import/export should be clearly marked. By default, the debug output does not include the key values.
pub struct VaultKeyDocument(Zeroizing<String>);

/// The masking forms are saved, imported, and rotated using the “Key” function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultKeyOperationReceipt {
    pub key_id: String,
    pub dry_run: bool,
    pub entry_count: usize,
    pub backup_created: bool,
}

/// When there are errors in the file content, only limited error codes are returned. The path, TOML data, or credentials are not sent to the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaultRecoveryReason {
    InvalidKey,
    InvalidVault,
    KeyMismatch,
    PairTransaction,
    UnsafePath,
    StorageUnavailable,
}

/// Vault readiness also distinguishes between empty workspaces, available spaces, files that lack independent keys, and files that require explicit recovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VaultKeyAvailability {
    NotInitialized,
    Ready { key_id: String },
    Created { key_id: String },
    MissingForExistingVault,
    RecoveryRequired { reason: VaultRecoveryReason },
}

/// File export only allows the caller to explicitly choose between creating a new file or overwriting the existing one. This prevents implicit overwriting of secure backups.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaultKeyExportMode {
    CreateNew,
    ReplaceExisting,
}

/// It’s the persistence port for credentials in the vault. Plain text is transmitted using zero-knowledge protocols, allowing for seamless communication between applications and infrastructure components.
#[async_trait]
pub trait CredentialVaultRepository: Send + Sync + 'static {
    /// Encrypt and upsert a single secret token. Updating an entry does not change its creation time.
    async fn save(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> AppResult<CredentialVaultSaveMetadata>;

    /// Check whether the reference exists, but it hasn’t been decrypted or the secrets haven’t been returned.
    async fn contains(&self, reference: &CredentialRef) -> AppResult<bool>;

    /// Delete the specified reference. If the reference is missing, return false. The caller can then proceed with safe cleanup after the host CAS operation is successful.
    async fn remove(&self, reference: &CredentialRef) -> AppResult<bool>;
}

/// The Legacy Key document management port; responsible for supporting compatibility with Schema 1 and Pair Recovery mechanisms.
#[async_trait]
pub trait VaultKeyRepository: Send + Sync + 'static {
    /// First, restore the local pair journal. Then, determine the current state of the system. Do not automatically create new keys or replace damaged files.
    async fn availability(&self) -> AppResult<VaultKeyAvailability>;

    /// The key is created only when neither the key nor the vault exists. If there are ciphertext files but no corresponding key, then no files will be overwritten.
    async fn ensure_key(&self) -> AppResult<VaultKeyAvailability>;

    /// Explicitly create a new key. Only empty workpaces where neither the key nor the vault exist are allowed.
    async fn create_key(&self) -> AppResult<VaultKeyOperationReceipt>;

    /// The original TOML format is read and saved by the user in an offline, secure location.
    async fn read_key(&self) -> AppResult<VaultKeyDocument>;

    /// Export the semantic data in a standardized format and return it in TOML format.
    async fn export_key(&self) -> AppResult<VaultKeyDocument>;

    /// The normalized key will be exported to the path explicitly selected by the user. It is important to ensure that any semantic overrides are properly specified by the caller.
    async fn export_key_to_path(
        &self,
        path: PathBuf,
        mode: VaultKeyExportMode,
    ) -> AppResult<VaultKeyOperationReceipt>;

    /// After verifying that the key is valid for the current vault, it will be saved. Retaining backups of older versions of keys is also necessary.
    async fn save_key(&self, document: VaultKeyDocument) -> AppResult<VaultKeyOperationReceipt>;

    /// The dry-run operation only verifies whether the existing vault is available for decryption using the provided key, without actually writing any data to the file.
    async fn import_key(
        &self,
        document: VaultKeyDocument,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt>;

    /// Importing keys from files explicitly selected by the user. Reading and verification are handled by the adapter, without involving the UI for any file I/O operations.
    async fn import_key_from_path(
        &self,
        path: PathBuf,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt>;

    /// Restores the damaged pair from a set of key/vault files selected by the user. Only when the full verification succeeds will the restoration be carried out.
    async fn restore_pair_from_paths(
        &self,
        key_path: PathBuf,
        vault_path: PathBuf,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt>;

    /// Re-encrypt all entries. Back up the old key and the vault before submitting the changes. The dry-run will not affect the actual disk operations.
    async fn rotate_key(&self, dry_run: bool) -> AppResult<VaultKeyOperationReceipt>;
}

/// Only save the data that is entered once, and return an opaque reference. This prevents the UI or MCP DTO from holding a reference to the vault adapter.
#[derive(Clone)]
pub struct CredentialService {
    repository: Arc<dyn CredentialVaultRepository>,
}

/// The old-style “key maintenance” commands have been transformed into typed application cases that can be integrated into the system.
#[derive(Clone)]
pub struct VaultKeyManagementService {
    repository: Arc<dyn VaultKeyRepository>,
}

impl SecretValue {
    /// Receive the UI/MCP secret keys once, and immediately store them in the zeroize container.
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// The secret ownership is transferred to the encryption adapter, preventing the caller from saving a second, ordinary string version of the data.
    pub fn into_zeroizing(self) -> Zeroizing<String> {
        self.0
    }
}

impl VaultKeyDocument {
    /// Package the selected old format key TOML, and clear the temporary text after exiting the application use case.
    pub fn new(source: String) -> Self {
        Self(Zeroizing::new(source))
    }

    /// Receive the already zeroed-key encoded data, thereby avoiding the need to create an ordinary plaintext copy when the adapter generates the export text.
    pub fn from_zeroizing(source: Zeroizing<String>) -> Self {
        Self(source)
    }

    /// Returns read-only text for UI export or user inspection purposes. The caller must not record or cache this information.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Submit the document to the repository for parsing and storage, thereby avoiding the need to create another copy of the plaintext TOML file.
    pub fn into_zeroizing(self) -> Zeroizing<String> {
        self.0
    }
}

impl std::fmt::Debug for SecretValue {
    /// Output is masked and adjusted to prevent the log from containing incorrect credentials entered by users.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretValue([redacted])")
    }
}

impl std::fmt::Debug for CredentialSaveReceipt {
    /// MCP requires that compatible fields be explicitly serialized. Regular Debug versions do not expose host references or vault entry IDs.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CredentialSaveReceipt([redacted])")
    }
}

impl std::fmt::Debug for VaultKeyDocument {
    /// The key TOML itself contains a master key, so the debugging information can only display fixed placeholders.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VaultKeyDocument([redacted])")
    }
}

impl CredentialService {
    /// The use case involves injecting the vault repository through the composition root, where the application does not recognize the file path.
    pub fn new(repository: Arc<dyn CredentialVaultRepository>) -> Self {
        Self { repository }
    }

    /// The data is saved as an entry in the legacy reference database. However, the host configuration remains under the control of the caller, who still needs to submit it independently using the CAS mechanism.
    pub async fn save(&self, request: SaveCredentialRequest) -> AppResult<CredentialRef> {
        self.save_with_metadata(request)
            .await
            .map(|receipt| receipt.reference)
    }

    /// Save the credentials and retrieve the masking index metadata required for the old MCP. This helps prevent the adapter from being directly called by the MCP.
    pub async fn save_with_metadata(
        &self,
        request: SaveCredentialRequest,
    ) -> AppResult<CredentialSaveReceipt> {
        let reference = CredentialReference::new(
            request.kind,
            request.host_id,
            request.scope,
            request.material,
        )
        .map_err(|_| AppError::invalid("凭据引用参数无效"))?;
        let metadata = self
            .repository
            .save(reference.clone(), request.secret.into_zeroizing())
            .await?;
        Ok(CredentialSaveReceipt {
            reference: reference.reference().clone(),
            entry_id: metadata.entry_id,
            kind: metadata.kind,
            key_id: metadata.key_id,
            updated_at: metadata.updated_at,
        })
    }

    /// Only the saved status needs to be confirmed. The editing interface should not be used to enter old secrets again.
    pub async fn inspect(&self, reference: &CredentialRef) -> AppResult<CredentialPresence> {
        CredentialReference::parse(reference.clone())
            .map_err(|_| AppError::invalid("凭据引用格式无效"))?;
        if self.repository.contains(reference).await? {
            Ok(CredentialPresence::Saved)
        } else {
            Ok(CredentialPresence::Missing)
        }
    }

    /// Deletes a specifically designated vault reference. The party calling the host CAS should only proceed with the deletion after ensuring that all references have been successfully removed.
    pub async fn remove(&self, reference: &CredentialRef) -> AppResult<bool> {
        CredentialReference::parse(reference.clone())
            .map_err(|_| AppError::invalid("凭据引用格式无效"))?;
        self.repository.remove(reference).await
    }
}

impl VaultKeyManagementService {
    /// The shared vault adapter is injected into the system, ensuring that the configuration interface no longer directly accesses the key/vault files.
    pub fn new(repository: Arc<dyn VaultKeyRepository>) -> Self {
        Self { repository }
    }

    /// Read the typed readiness status. No key is created; this information is used in the settings page and global recovery prompts to indicate the current state.
    pub async fn availability(&self) -> AppResult<VaultKeyAvailability> {
        self.repository.availability().await
    }

    /// Reading key documents in compatible formats; the return value contains debugging information that is masked before being returned. This information will be cleared upon release of the resource.
    pub async fn read(&self) -> AppResult<VaultKeyDocument> {
        self.repository.read_key().await
    }

    /// Ensure that the new workspace can create secrets, but existing ciphertext will not be overwritten with random keys.
    pub async fn ensure(&self) -> AppResult<VaultKeyAvailability> {
        self.repository.ensure_key().await
    }

    /// When explicitly creating the first key, or when a key or vault already exists, a conflict will be returned.
    pub async fn create(&self) -> AppResult<VaultKeyOperationReceipt> {
        self.repository.create_key().await
    }

    /// Export the standardized TOML format, maintaining the old-style offline backup functionality.
    pub async fn export(&self) -> AppResult<VaultKeyDocument> {
        self.repository.export_key().await
    }

    /// Write the key explicitly selected by the user to the corresponding path. The operation is performed atomically, and any attempts at unauthorized overwriting will be rejected.
    pub async fn export_to_path(
        &self,
        path: PathBuf,
        mode: VaultKeyExportMode,
    ) -> AppResult<VaultKeyOperationReceipt> {
        self.repository.export_key_to_path(path, mode).await
    }

    /// Before saving the key, make sure it can decrypt all the vault entries currently stored in the vault.
    pub async fn save(&self, document: VaultKeyDocument) -> AppResult<VaultKeyOperationReceipt> {
        self.repository.save_key(document).await
    }

    /// The “dry-run” function can be used for pre-import checks. The success notification after writing data includes information about the number of backups and entries involved.
    pub async fn import(
        &self,
        document: VaultKeyDocument,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt> {
        self.repository.import_key(document, dry_run).await
    }

    /// Import the key from the file selected by the user, to avoid the need for the UI to handle or cache plain-text keys in TOML format.
    pub async fn import_from_path(
        &self,
        path: PathBuf,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt> {
        self.repository.import_key_from_path(path, dry_run).await
    }

    /// The selected key and ciphertext files are explicitly restored. The adapter verifies the pair thoroughly before performing backup and submission.
    pub async fn restore_pair_from_paths(
        &self,
        key_path: PathBuf,
        vault_path: PathBuf,
        dry_run: bool,
    ) -> AppResult<VaultKeyOperationReceipt> {
        self.repository
            .restore_pair_from_paths(key_path, vault_path, dry_run)
            .await
    }

    /// Re-encrypt all credentials during rotation and retain the older rollback backups.
    pub async fn rotate(&self, dry_run: bool) -> AppResult<VaultKeyOperationReceipt> {
        self.repository.rotate_key(dry_run).await
    }
}

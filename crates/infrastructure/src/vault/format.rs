//! The current serialization and encryption format for vaults in schema 1. Historical field corrections only apply during one-time migration processes.
//!
//! @author kongweiguang

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use super::error::VaultError;

pub(super) const KEY_SCHEMA_VERSION: u32 = 1;
pub(super) const VAULT_SCHEMA_VERSION: u32 = 1;
pub(super) const VAULT_ALGORITHM: &str = "xchacha20poly1305";
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 24;

/// Use serde TOML string fields, and promptly clear the master key encoding from memory.
pub(super) struct SecretString(Zeroizing<String>);

/// Internal representation of key schema 1; deliberately not implementing Debug to prevent accidental printing of the master key.
#[derive(Serialize, Deserialize)]
pub(super) struct VaultKeyFile {
    pub schema_version: u32,
    pub key_id: String,
    pub algorithm: String,
    pub created_at: String,
    pub master_key: SecretString,
}

/// The current vault schema consists of 1 root object. The field structure is stable, and versions older than the current version are not allowed.
#[derive(Serialize, Deserialize)]
pub(super) struct VaultFile {
    pub schema_version: u32,
    #[serde(default)]
    pub entries: Vec<VaultEntry>,
}

/// Each schema contains one encrypted piece of data. Do not implement the “Debug” option, to avoid exposing credentials or the entire encrypted data in log files.
#[derive(Serialize, Deserialize)]
pub(super) struct VaultEntry {
    pub id: String,
    pub kind: String,
    pub algorithm: String,
    pub key_id: String,
    #[serde(default)]
    pub associated_data: String,
    pub nonce: String,
    pub ciphertext: String,
    pub created_at: String,
    pub updated_at: String,
}

impl SecretString {
    /// Place the master key text decoded by serde in the zeroize storage.
    pub(super) fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Reading key encoding is only used for Base64 decoding or TOML serialization purposes.
    pub(super) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Serialize for SecretString {
    /// Output the Base64-encoded text using the old-style TOML format. This ensures that internal containers are not exposed as generic DTOs.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SecretString {
    /// After deserialization, the master key text is placed into an automatically cleared container for deletion.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::new)
    }
}

impl std::fmt::Debug for SecretString {
    /// Prevent the master key from being printed out through container debugging output.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretString([redacted])")
    }
}

/// Decodes and verifies the master key field, returning the original 32-byte key, which is reset to zero during release.
pub(super) fn decode_key(key: &VaultKeyFile) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    if key.schema_version != KEY_SCHEMA_VERSION
        || key.key_id.trim().is_empty()
        || key.algorithm != VAULT_ALGORITHM
        || key.created_at.trim().is_empty()
    {
        return Err(VaultError::InvalidData);
    }
    let decoded = Zeroizing::new(
        BASE64
            .decode(key.master_key.as_str())
            .map_err(|_| VaultError::InvalidData)?,
    );
    if decoded.len() != KEY_BYTES {
        return Err(VaultError::InvalidData);
    }
    Ok(decoded)
}

/// Generating a random XChaCha20-Poly1305 master key for the current key schema 1.
pub(super) fn new_key() -> Result<VaultKeyFile, VaultError> {
    let mut bytes = Zeroizing::new(vec![0_u8; KEY_BYTES]);
    getrandom::fill(bytes.as_mut_slice()).map_err(|_| VaultError::InvalidData)?;
    Ok(VaultKeyFile {
        schema_version: KEY_SCHEMA_VERSION,
        key_id: "workspace-default".to_owned(),
        algorithm: VAULT_ALGORITHM.to_owned(),
        created_at: timestamp(),
        master_key: SecretString::new(BASE64.encode(bytes.as_slice())),
    })
}

/// Write one encrypted record using the XChaCha20-Poly1305 + Base64 encoding method, based on the current schema 1.
pub(super) fn encrypt(
    key: &VaultKeyFile,
    entry_id: &str,
    kind: &str,
    associated_data: &[u8],
    plaintext: &[u8],
) -> Result<VaultEntry, VaultError> {
    let key_bytes = decode_key(key)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key_bytes.as_slice())
        .map_err(|_| VaultError::InvalidData)?;
    let mut nonce = [0_u8; NONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| VaultError::InvalidData)?;
    let nonce = XNonce::from(nonce);
    let encrypted = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: associated_data,
            },
        )
        .map_err(|_| VaultError::InvalidData)?;
    let now = timestamp();
    Ok(VaultEntry {
        id: entry_id.to_owned(),
        kind: kind.to_owned(),
        algorithm: key.algorithm.clone(),
        key_id: key.key_id.clone(),
        associated_data: BASE64.encode(associated_data),
        nonce: BASE64.encode(nonce),
        ciphertext: BASE64.encode(encrypted),
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Decrypt using the reference bindings defined in the current schema 1. Any missing or incorrect AAD entries must be repaired through a one-time migration process.
pub(super) fn decrypt(
    key: &VaultKeyFile,
    entry: &VaultEntry,
    associated_data: &[u8],
) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    if entry.algorithm != key.algorithm || entry.key_id != key.key_id {
        return Err(VaultError::KeyMismatch);
    }
    let saved_aad = decode_associated_data(entry)?;
    if saved_aad != associated_data || saved_aad != entry.id.as_bytes() {
        return Err(VaultError::KeyMismatch);
    }
    let key_bytes = decode_key(key)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key_bytes.as_slice())
        .map_err(|_| VaultError::InvalidData)?;
    let nonce = BASE64
        .decode(&entry.nonce)
        .map_err(|_| VaultError::InvalidData)?;
    if nonce.len() != NONCE_BYTES {
        return Err(VaultError::InvalidData);
    }
    let nonce: [u8; NONCE_BYTES] = nonce.try_into().map_err(|_| VaultError::InvalidData)?;
    let nonce = XNonce::from(nonce);
    let ciphertext = BASE64
        .decode(&entry.ciphertext)
        .map_err(|_| VaultError::InvalidData)?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext.as_slice(),
                    aad: associated_data,
                },
            )
            .map_err(|_| VaultError::KeyMismatch)?,
    );
    Ok(plaintext)
}

/// Strictly read the persistent AAD and verify the entry ID to prevent old entries from being decrypted secretly during runtime.
pub(super) fn associated_data(entry: &VaultEntry) -> Result<Vec<u8>, VaultError> {
    let decoded = decode_associated_data(entry)?;
    if decoded != entry.id.as_bytes() {
        return Err(VaultError::KeyMismatch);
    }
    Ok(decoded)
}

/// We recommend using a uniform format for rejecting empty fields and incorrect Base64 encoding. This will ensure that decryption, import validation, and key rotation can all use the same format standards.
fn decode_associated_data(entry: &VaultEntry) -> Result<Vec<u8>, VaultError> {
    if entry.associated_data.is_empty() {
        return Err(VaultError::InvalidData);
    }
    BASE64
        .decode(&entry.associated_data)
        .map_err(|_| VaultError::InvalidData)
}

/// Read the schema from a TOML file, and verify that all required fields are present before any data is written.
pub(super) fn parse_key(source: &str) -> Result<VaultKeyFile, VaultError> {
    let key: VaultKeyFile = toml::from_str(source).map_err(|_| VaultError::InvalidData)?;
    decode_key(&key)?;
    Ok(key)
}

/// Export the key document according to the current field order and the semantics of pretty TOML.
pub(super) fn encode_key(key: &VaultKeyFile) -> Result<Zeroizing<String>, VaultError> {
    decode_key(key)?;
    toml::to_string_pretty(key)
        .map(Zeroizing::new)
        .map_err(|_| VaultError::InvalidData)
}

/// Reading the schema of vault 1; operations will fail due to unknown versions or duplicate entry IDs.
pub(super) fn parse_vault(source: &str) -> Result<VaultFile, VaultError> {
    let vault: VaultFile = toml::from_str(source).map_err(|_| VaultError::InvalidData)?;
    if vault.schema_version != VAULT_SCHEMA_VERSION {
        return Err(VaultError::InvalidData);
    }
    let mut ids = std::collections::HashSet::with_capacity(vault.entries.len());
    if vault
        .entries
        .iter()
        .any(|entry| !ids.insert(entry.id.as_str()))
    {
        return Err(VaultError::InvalidData);
    }
    Ok(vault)
}

/// Serialize the ciphertext collection based on the current vault schema, with 1 field per item.
pub(super) fn encode_vault(vault: &VaultFile) -> Result<String, VaultError> {
    toml::to_string_pretty(vault).map_err(|_| VaultError::InvalidData)
}

/// Returns a Unix timestamp text that is identical to the value of the old key/vault file.
pub(super) fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

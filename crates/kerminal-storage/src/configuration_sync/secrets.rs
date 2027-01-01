//! Synchronized access to sensitive credentials on this device: Priority is given to using the system keychain (`keyring`). If this fails, a protected encrypted file will be used instead.
//!
//! The WebDAV password, S3 Secret Access Key, and synchronization credentials are never stored in
//! the regular `sync/config.toml` or log files. The `secrets/sync-secrets.enc` file is encrypted
//! using XChaCha20-Poly1305 encryption with the local Vault master key. Additionally, it implements
//! the same access control mechanisms as `vault-key.toml`—only allowing access from the current
//! user, with Unix 0600 permissions or Windows SID DACL restrictions.
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use kerminal_application::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    configuration::toml_store, configuration_sync::crypto::sha256_hex, storage::CommitMode,
    vault::VaultStore,
};

const KEYRING_SERVICE: &str = "io.github.kongweiguang.kerminal.sync";
const FALLBACK_SECRETS_FILE: &str = "sync-secrets.enc";
const LOCAL_SECRETS_MAGIC: &[u8; 4] = b"KSS1";
const LOCAL_SECRETS_AAD: &[u8] = b"kerminal-local-sync-secrets-v1";
const NONCE_BYTES: usize = 24;

/// Sensitive credentials stored in the local keychain or encrypted files; `Debug` is not allowed.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredSyncSecrets {
    #[serde(
        default,
        with = "crate::configuration_sync::crypto::option_zeroizing_string_serde"
    )]
    pub passphrase: Option<Zeroizing<String>>,
    #[serde(
        default,
        with = "crate::configuration_sync::crypto::option_zeroizing_string_serde"
    )]
    pub webdav_password: Option<Zeroizing<String>>,
    #[serde(
        default,
        with = "crate::configuration_sync::crypto::option_zeroizing_string_serde"
    )]
    pub s3_secret_access_key: Option<Zeroizing<String>>,
}

/// Encapsulate the reading, writing, and cleanup of local synchronization credentials; automated testing can disable the system keychain to avoid contaminating the host.
#[derive(Clone)]
pub(crate) struct LocalSyncSecretStore {
    root: PathBuf,
    vault: VaultStore,
    use_system_keyring: bool,
}

impl LocalSyncSecretStore {
    /// Default fallback: Prioritize using the system keychain. In Linux desktops/containers without a keychain, automatically fallback to encrypted files.
    pub(crate) fn new(root: PathBuf, vault: VaultStore) -> Self {
        Self {
            root,
            vault,
            use_system_keyring: true,
        }
    }

    /// Isolation test-specific construction: Only uses the protected encrypted files within the configuration root directory, without touching the host OS keychain.
    pub(crate) fn file_only_for_tests(root: PathBuf, vault: VaultStore) -> Self {
        Self {
            root,
            vault,
            use_system_keyring: false,
        }
    }

    /// Failed to read the saved synchronization credentials. If none of them exist, `Ok(None)` will be returned as the result.
    ///
    /// @author kongweiguang
    pub(crate) fn load(&self) -> AppResult<Option<StoredSyncSecrets>> {
        if self.use_system_keyring
            && let Ok(entry) = self.keyring_entry()
        {
            match entry.get_password() {
                Ok(raw) => {
                    let raw = Zeroizing::new(raw);
                    let parsed: StoredSyncSecrets = serde_json::from_str(raw.as_str())
                        .map_err(|_| AppError::invalid("系统钥匙串中的同步凭据格式无效"))?;
                    return Ok(Some(parsed));
                }
                Err(keyring::Error::NoEntry) => {}
                Err(_) => {}
            }
        }
        self.load_from_encrypted_file()
    }

    /// Saves synchronization credentials. Prioritizes writing them to the system keychain and removes any redundant or outdated files. If the keychain is unavailable, the credentials are written directly to an encrypted file.
    ///
    /// @author kongweiguang
    pub(crate) fn save(&self, secrets: &StoredSyncSecrets) -> AppResult<()> {
        let encoded = Zeroizing::new(
            serde_json::to_string(secrets)
                .map_err(|_| AppError::infrastructure("序列化同步凭据失败"))?,
        );
        if self.use_system_keyring
            && let Ok(entry) = self.keyring_entry()
            && entry.set_password(encoded.as_str()).is_ok()
        {
            let _ = self.remove_encrypted_file();
            return Ok(());
        }
        self.save_to_encrypted_file(encoded.as_bytes())
    }

    /// Disable and clean up all synchronization credentials stored on this device. This includes cleaning up the key chain as well as any downgrade encryption files that may be present.
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&self) -> AppResult<()> {
        if self.use_system_keyring
            && let Ok(entry) = self.keyring_entry()
        {
            let _ = entry.delete_credential();
        }
        self.remove_encrypted_file()
    }

    /// Keychain entries are organized based on the SHA-256 hash value of their root directory. This ensures that the official root directory and the test environment roots are not assigned the same serial numbers.
    fn keyring_entry(&self) -> Result<keyring::Entry, keyring::Error> {
        let account = format!(
            "root-{}",
            &sha256_hex(self.root.to_string_lossy().as_bytes())[..16]
        );
        keyring::Entry::new(KEYRING_SERVICE, &account)
    }

    fn encrypted_file_path(&self) -> PathBuf {
        self.root.join("secrets").join(FALLBACK_SECRETS_FILE)
    }

    fn load_from_encrypted_file(&self) -> AppResult<Option<StoredSyncSecrets>> {
        let path = self.encrypted_file_path();
        let bytes = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(AppError::conflict("同步凭据文件路径不安全"));
            }
            Ok(_) => fs::read(&path).map_err(|source| {
                AppError::infrastructure_with_source("读取本机同步凭据文件失败", source)
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查本机同步凭据文件失败",
                    source,
                ));
            }
        };
        let header_len = LOCAL_SECRETS_MAGIC.len() + NONCE_BYTES;
        if bytes.len() <= header_len || &bytes[..LOCAL_SECRETS_MAGIC.len()] != LOCAL_SECRETS_MAGIC {
            return Err(AppError::invalid("本机同步凭据文件格式已损坏"));
        }
        let key_bytes = self.vault.read_local_master_key_bytes()?;
        let cipher = XChaCha20Poly1305::new_from_slice(key_bytes.as_slice())
            .map_err(|_| AppError::infrastructure("初始化本机凭据解密器失败"))?;
        let nonce = XNonce::try_from(&bytes[LOCAL_SECRETS_MAGIC.len()..header_len])
            .map_err(|_| AppError::invalid("本机同步凭据文件 Nonce 无效"))?;
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    &nonce,
                    Payload {
                        msg: &bytes[header_len..],
                        aad: LOCAL_SECRETS_AAD,
                    },
                )
                .map_err(|_| AppError::invalid("本机同步凭据解密失败，请重新输入连接凭据"))?,
        );
        let parsed: StoredSyncSecrets = serde_json::from_slice(plaintext.as_slice())
            .map_err(|_| AppError::invalid("本机同步凭据内容损坏"))?;
        Ok(Some(parsed))
    }

    fn save_to_encrypted_file(&self, plaintext: &[u8]) -> AppResult<()> {
        let key_bytes = self.vault.read_local_master_key_bytes()?;
        let cipher = XChaCha20Poly1305::new_from_slice(key_bytes.as_slice())
            .map_err(|_| AppError::infrastructure("初始化本机凭据加密器失败"))?;
        let mut nonce = [0_u8; NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|_| AppError::infrastructure("生成随机 Nonce 失败"))?;
        let ciphertext = cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: LOCAL_SECRETS_AAD,
                },
            )
            .map_err(|_| AppError::infrastructure("加密本机同步凭据失败"))?;

        let mut frame =
            Vec::with_capacity(LOCAL_SECRETS_MAGIC.len() + NONCE_BYTES + ciphertext.len());
        frame.extend_from_slice(LOCAL_SECRETS_MAGIC);
        frame.extend_from_slice(&nonce);
        frame.extend_from_slice(&ciphertext);

        let destination = self.encrypted_file_path();
        toml_store::atomic_write_bytes_with_hook(
            &destination,
            &frame,
            toml_store::AtomicWriteOptions {
                replace_retry: false,
                verify_unknown_by_readback: true,
                owner_only_permissions: true,
            },
            |staged| {
                // Before submitting the file, apply Unix 0600 permissions or Windows SID DACL restrictions to prevent any temporary excessive permissions issues for the encrypted file.
                let _ = VaultStore::apply_owner_only_permissions(staged);
            },
            || match fs::symlink_metadata(&destination) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                    Err(AppError::conflict("同步凭据文件路径不安全"))
                }
                Ok(_) => Ok(CommitMode::ReplaceExisting),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CommitMode::CreateNew),
                Err(source) => Err(AppError::infrastructure_with_source(
                    "检查本机同步凭据路径失败",
                    source,
                )),
            },
            "本机同步凭据",
        )?;
        let _ = VaultStore::apply_owner_only_permissions(&destination);
        Ok(())
    }

    fn remove_encrypted_file(&self) -> AppResult<()> {
        let path = self.encrypted_file_path();
        remove_if_exists(&path)
    }
}

fn remove_if_exists(path: &Path) -> AppResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(AppError::infrastructure_with_source(
            "清理本机同步凭据文件失败",
            source,
        )),
    }
}

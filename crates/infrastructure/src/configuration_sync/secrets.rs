//! 本机同步敏感凭据存取：优先系统钥匙串（`keyring`），不可用时自动降级为受保护加密文件。
//!
//! WebDAV 密码、S3 Secret Access Key 与同步口令绝不写入普通 `sync/config.toml` 或日志；
//! 降级文件 `secrets/sync-secrets.enc` 使用本机 Vault 主密钥执行 XChaCha20-Poly1305 加密，
//! 并施加与 `vault-key.toml` 相同的仅限当前用户权限（Unix 0600 / Windows SID DACL）。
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
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    configuration_sync::crypto::sha256_hex,
    storage::{AtomicCommitError, CommitMode, commit_staged_file},
    vault::VaultStore,
};

const KEYRING_SERVICE: &str = "io.github.kongweiguang.kerminal.sync";
const FALLBACK_SECRETS_FILE: &str = "sync-secrets.enc";
const LOCAL_SECRETS_MAGIC: &[u8; 4] = b"KSS1";
const LOCAL_SECRETS_AAD: &[u8] = b"kerminal-local-sync-secrets-v1";
const NONCE_BYTES: usize = 24;

/// 保存在本机钥匙串或加密文件中的同步敏感凭据集；禁止实现 `Debug`。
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

/// 封装本机同步凭据的读取、写入与清理；自动化测试可禁用系统钥匙串避免污染宿主机。
#[derive(Clone)]
pub(crate) struct LocalSyncSecretStore {
    root: PathBuf,
    vault: VaultStore,
    use_system_keyring: bool,
}

impl LocalSyncSecretStore {
    /// 生产默认构造：优先使用系统钥匙串，在无 keyring 的 Linux 桌面/容器自动回退加密文件。
    pub(crate) fn new(root: PathBuf, vault: VaultStore) -> Self {
        Self {
            root,
            vault,
            use_system_keyring: true,
        }
    }

    /// 隔离测试专用构造：仅使用配置根目录内的受保护加密文件，不触碰宿主 OS 钥匙串。
    pub(crate) fn file_only_for_tests(root: PathBuf, vault: VaultStore) -> Self {
        Self {
            root,
            vault,
            use_system_keyring: false,
        }
    }

    /// 读取已保存的同步凭据；均不存在时返回 `Ok(None)`。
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

    /// 保存同步凭据；优先写入系统钥匙串并清除冗余降级文件，若钥匙串不可用则原子写入加密文件。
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

    /// 停用并清理本机保存的所有同步凭据（同时清理钥匙串与降级加密文件）。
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

    /// 按配置根目录的 SHA-256 前缀区分钥匙串条目，使正式根与测试隔离根互不串号。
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

        let dir = self.root.join("secrets");
        fs::create_dir_all(&dir)
            .map_err(|source| AppError::infrastructure_with_source("创建凭据目录失败", source))?;
        let destination = self.encrypted_file_path();
        let exists = match fs::symlink_metadata(&destination) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(AppError::conflict("同步凭据文件路径不安全"));
            }
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查本机同步凭据路径失败",
                    source,
                ));
            }
        };
        let staged = dir.join(format!(".sync-secrets.{}.tmp", Uuid::new_v4()));
        let write_res = (|| -> io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)?;
            io::Write::write_all(&mut file, &frame)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(source) = write_res {
            let _ = fs::remove_file(&staged);
            return Err(AppError::infrastructure_with_source(
                "暂存本机同步凭据文件失败",
                source,
            ));
        }
        let _ = VaultStore::apply_owner_only_permissions(&staged);
        let mode = if exists {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        match commit_staged_file(&staged, &destination, mode) {
            Ok(()) => {
                let _ = VaultStore::apply_owner_only_permissions(&destination);
                Ok(())
            }
            Err(AtomicCommitError::NotCommitted(source)) => {
                let _ = fs::remove_file(&staged);
                Err(AppError::infrastructure_with_source(
                    "提交本机同步凭据文件失败",
                    source,
                ))
            }
            Err(AtomicCommitError::CommitUnknown(source)) => match fs::read(&destination) {
                Ok(actual) if actual == frame => Ok(()),
                _ => Err(AppError::outcome_unknown_with_source(
                    "提交本机同步凭据结果未知",
                    source,
                )),
            },
        }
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

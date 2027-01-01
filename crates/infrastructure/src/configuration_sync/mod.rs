//! Implementation of infrastructure for synchronizing end-to-end encryption configurations.
//!
//! It will completely replace the old version of the external Git CLI for synchronization. It
//! supports three types of storage and synchronization methods: WebDAV and S3 compatible storage.
//! There is also no need for any additional server-side infrastructure. Additionally, it employs
//! Argon2id + XChaCha20-Poly1305 encryption for end-to-end security, along with third-party-defined
//! semantic integration mechanisms.
//!
//! @author kongweiguang

pub(crate) mod backend;
pub(crate) mod crypto;
mod engine;
pub(crate) mod manifest;
pub(crate) mod merge;
pub(crate) mod secrets;
pub(crate) mod snapshot;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    configuration_sync::{
        ConfigurationSyncRepository, SyncBackendCredentials, SyncConflictResolution,
        SyncPreferences, SyncProbeRequest, SyncProbeResult, SyncRunReport, SyncSetupRequest,
        SyncStatusSnapshot,
    },
};
use kerminal_domain::preferences::ConfigurationMode;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{configuration::ConfigurationStore, vault::VaultStore};

use self::{
    backend::{PutOutcome, PutPrecondition, build_backend},
    crypto::{
        KdfParameters, KeyEnvelope, create_key_envelope, generate_recovery_code, open_key_envelope,
    },
    engine::{
        KEY_ENVELOPE_OBJECT_KEY, MANIFEST_OBJECT_KEY, execute_change_passphrase,
        execute_resolve_conflict, execute_synchronize, execute_verify_unknown,
    },
    manifest::{
        CONFIG_SCHEMA_VERSION, LocalSyncState, PersistedSyncConfig, dismiss_legacy_git_notice,
        has_active_legacy_git_notice, read_sync_config, read_sync_state, write_sync_config,
        write_sync_state,
    },
    secrets::{LocalSyncSecretStore, StoredSyncSecrets},
};

/// In the desktop layer, you can choose the native synchronization directory for injection, thereby avoiding the need to hardcode desktop UI dependencies into the infrastructure layer.
pub type SyncFolderPicker = Arc<dyn Fn() -> AppResult<Option<String>> + Send + Sync>;

/// A new type of configuration synchronization storage system, based on immutable encrypted blocks and third-party semantic integration.
#[derive(Clone)]
pub struct EntitySyncRepository {
    configuration: ConfigurationStore,
    vault: VaultStore,
    secrets: LocalSyncSecretStore,
    kdf_params: KdfParameters,
    folder_picker: Option<SyncFolderPicker>,
}

impl EntitySyncRepository {
    /// Default production configuration: Both shared configuration storage and Vault storage are enabled. Strong Argon2id parameters and the system’s keystore are used for priority access purposes.
    pub fn new(configuration: ConfigurationStore, vault: VaultStore) -> Self {
        let root = configuration.root().to_path_buf();
        let secrets = LocalSyncSecretStore::new(root, vault.clone());
        Self {
            configuration,
            vault,
            secrets,
            kdf_params: KdfParameters::default(),
            folder_picker: None,
        }
    }

    /// Injected into the desktop native directory selector (used for the “Select Folder…” button in folder synchronization mode).
    pub fn with_folder_picker(mut self, picker: SyncFolderPicker) -> Self {
        self.folder_picker = Some(picker);
        self
    }

    /// Isolated integration test-specific configuration: Disabling the host system keychain and using the valid security lower bound KDF parameters to accelerate the testing process.
    pub fn for_isolated_tests(configuration: ConfigurationStore, vault: VaultStore) -> Self {
        let root = configuration.root().to_path_buf();
        let secrets = LocalSyncSecretStore::file_only_for_tests(root, vault.clone());
        Self {
            configuration,
            vault,
            secrets,
            kdf_params: KdfParameters {
                memory_kib: 8 * 1024,
                iterations: 1,
                parallelism: 1,
            },
            folder_picker: None,
        }
    }

    /// Read the configured connection settings and corresponding sensitive credentials that are currently enabled.
    fn load_enabled_context(&self) -> AppResult<(PersistedSyncConfig, StoredSyncSecrets)> {
        let config = read_sync_config(self.configuration.root())?
            .ok_or_else(|| AppError::invalid("尚未配置数据同步"))?;
        if !config.enabled {
            return Err(AppError::invalid("数据同步当前处于停用状态"));
        }
        let secrets = self
            .secrets
            .load()?
            .ok_or_else(|| AppError::invalid("缺少本机同步口令或认证凭据，请重新编辑连接设置"))?;
        Ok((config, secrets))
    }

    /// Use the synchronization password stored on this machine to retrieve the current session key pair from the remote `key-envelope.json` device, and ensure that the Vault DEK on this machine remains consistent.
    async fn unlock_session_keys(
        &self,
        backend: &dyn backend::SyncBackend,
        passphrase: &str,
        cancellation: CancellationToken,
    ) -> AppResult<crypto::SyncDerivedKeys> {
        let Some(envelope_obj) = backend.get(KEY_ENVELOPE_OBJECT_KEY, cancellation).await? else {
            return Err(AppError::invalid(
                "远端缺少密钥信封 key-envelope.json，请重新启用同步以初始化远端空间",
            ));
        };
        let envelope: KeyEnvelope = serde_json::from_slice(&envelope_obj.bytes)
            .map_err(|_| AppError::invalid("远端密钥信封格式损坏"))?;
        let (dek, keys) = open_key_envelope(passphrase, &envelope)?;
        self.vault.align_with_remote_dek_sync(&dek)?;
        Ok(keys)
    }
}

#[async_trait]
impl ConfigurationSyncRepository for EntitySyncRepository {
    async fn status(&self) -> AppResult<SyncStatusSnapshot> {
        let root = self.configuration.root();
        let config = read_sync_config(root)?;
        let device_id = config
            .as_ref()
            .map(|c| c.device_id.clone())
            .unwrap_or_else(default_device_id);
        let state = read_sync_state(root, &device_id)?;
        let writable = self.configuration.recovery_state().mode == ConfigurationMode::ReadWrite;
        let legacy_git_notice = has_active_legacy_git_notice(root);
        let conflicts = state
            .pending_conflicts
            .iter()
            .map(|record| record.item.clone())
            .collect();

        Ok(SyncStatusSnapshot {
            configured: config.is_some(),
            enabled: config.as_ref().is_some_and(|c| c.enabled),
            writable,
            backend: config.as_ref().map(|c| c.backend.clone()),
            preferences: config
                .as_ref()
                .map(|c| c.preferences.clone())
                .unwrap_or_else(default_sync_preferences),
            device_id,
            last_sync_at: state.last_sync_at.clone(),
            last_revision: state.last_revision,
            entity_counts: state.entity_counts(),
            conflicts,
            outcome_unknown: state.outcome_unknown,
            legacy_git_notice,
            encryption_label: "XChaCha20-Poly1305".to_owned(),
            workspace_root: root.display().to_string(),
            vault_key_path: self.vault.vault_key_path().display().to_string(),
        })
    }

    async fn probe(
        &self,
        request: SyncProbeRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncProbeResult> {
        ensure_backend_target_safe(self.configuration.root(), &request.backend)?;
        let stored = self.secrets.load().ok().flatten();
        let backend = build_backend(
            &request.backend,
            Some(&request.credentials),
            stored.as_ref(),
        )?;
        backend.probe(cancellation.clone()).await?;
        backend.verify_write_access(cancellation.clone()).await?;

        let envelope = backend
            .get(KEY_ENVELOPE_OBJECT_KEY, cancellation.clone())
            .await?;
        if envelope.is_some() {
            let has_manifest = backend
                .get(MANIFEST_OBJECT_KEY, cancellation)
                .await?
                .is_some();
            let summary = if has_manifest {
                "连接成功，检测到远端已有加密同步数据，请输入原同步口令解锁。"
            } else {
                "连接成功，检测到远端已有密钥信封，请输入原同步口令解锁。"
            };
            Ok(SyncProbeResult {
                reachable: true,
                remote_initialized: true,
                remote_revision: None,
                summary: summary.to_owned(),
            })
        } else {
            Ok(SyncProbeResult {
                reachable: true,
                remote_initialized: false,
                remote_revision: None,
                summary: "连接成功，远端为空空间，可设置同步口令并启用同步。".to_owned(),
            })
        }
    }

    async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        let root = self.configuration.root();
        ensure_backend_target_safe(root, &request.backend)?;
        let existing_config = read_sync_config(root)?;
        let backend_target_changed = existing_config
            .as_ref()
            .is_some_and(|cfg| cfg.backend != request.backend);
        let existing_secrets = self.secrets.load().ok().flatten().unwrap_or_default();

        let next_secrets = merge_stored_secrets(
            existing_secrets,
            &request.credentials,
            request.passphrase.clone(),
        );
        let passphrase = next_secrets
            .passphrase
            .clone()
            .ok_or_else(|| AppError::invalid("请提供同步口令或恢复码"))?;

        let backend = build_backend(&request.backend, None, Some(&next_secrets))?;
        backend.probe(cancellation.clone()).await?;
        backend.ensure_namespace(cancellation.clone()).await?;

        // Check whether a key envelope exists on the remote side. If it does, use the password to unlock it and align the local Vault with it. If there is no such envelope, use the local DEK to initialize the remote side.
        let session_keys = if let Some(envelope_obj) = backend
            .get(KEY_ENVELOPE_OBJECT_KEY, cancellation.clone())
            .await?
        {
            let envelope: KeyEnvelope = serde_json::from_slice(&envelope_obj.bytes)
                .map_err(|_| AppError::invalid("远端密钥信封格式损坏"))?;
            let (remote_dek, keys) = open_key_envelope(passphrase.as_str(), &envelope)?;
            self.vault.align_with_remote_dek_sync(&remote_dek)?;
            keys
        } else {
            let local_dek = self.vault.ensure_and_export_dek_sync()?;
            let (envelope, keys) =
                create_key_envelope(passphrase.as_str(), &local_dek, self.kdf_params)?;
            let envelope_bytes = serde_json::to_vec_pretty(&envelope)
                .map_err(|_| AppError::infrastructure("序列化密钥信封失败"))?;
            match backend
                .put(
                    KEY_ENVELOPE_OBJECT_KEY,
                    envelope_bytes,
                    PutPrecondition::IfNoneMatch,
                    cancellation.clone(),
                )
                .await?
            {
                PutOutcome::Written { .. } => keys,
                PutOutcome::PreconditionFailed => {
                    // Another device has just initialized the remote envelope. It reads the data again and verifies the integrity of the package using the same password.
                    let latest = backend
                        .get(KEY_ENVELOPE_OBJECT_KEY, cancellation.clone())
                        .await?
                        .ok_or_else(|| AppError::conflict("远端密钥信封状态发生变化，请重试"))?;
                    let envelope: KeyEnvelope = serde_json::from_slice(&latest.bytes)
                        .map_err(|_| AppError::invalid("远端密钥信封格式损坏"))?;
                    let (remote_dek, keys) = open_key_envelope(passphrase.as_str(), &envelope)?;
                    self.vault.align_with_remote_dek_sync(&remote_dek)?;
                    keys
                }
            }
        };

        let mut preferences = request.preferences;
        if preferences.device_name.trim().is_empty() {
            preferences.device_name = default_device_name();
        }
        let device_id = existing_config
            .as_ref()
            .map(|c| c.device_id.clone())
            .unwrap_or_else(default_device_id);
        let persisted = PersistedSyncConfig {
            schema_version: CONFIG_SCHEMA_VERSION,
            enabled: true,
            device_id,
            backend: request.backend,
            preferences,
        };

        // First, persist to disk the sensitive credentials (after ensuring that the encryption files are upgraded using the new key obtained from Vault DEK alignment), then write the configuration.
        self.secrets.save(&next_secrets)?;
        write_sync_config(root, &persisted)?;
        // If the remote storage target is changed, it is necessary to reset the local baseline state to avoid misjudging the new empty remote as having all entities deleted.
        if backend_target_changed {
            write_sync_state(root, &LocalSyncState::fresh(&persisted.device_id))?;
        }

        execute_synchronize(
            &self.configuration,
            &self.vault,
            &persisted,
            backend.as_ref(),
            &session_keys,
            cancellation,
        )
        .await
    }

    async fn update_preferences(
        &self,
        mut preferences: SyncPreferences,
    ) -> AppResult<SyncStatusSnapshot> {
        let root = self.configuration.root();
        let mut config =
            read_sync_config(root)?.ok_or_else(|| AppError::invalid("请先配置并启用同步后端"))?;
        if preferences.device_name.trim().is_empty() {
            preferences.device_name = default_device_name();
        }
        config.preferences = preferences;
        write_sync_config(root, &config)?;
        self.status().await
    }

    async fn synchronize(&self, cancellation: CancellationToken) -> AppResult<SyncRunReport> {
        let (config, secrets) = self.load_enabled_context()?;
        let passphrase = secrets
            .passphrase
            .as_ref()
            .ok_or_else(|| AppError::invalid("缺少本机保存的同步口令，请重新输入"))?;
        let backend = build_backend(&config.backend, None, Some(&secrets))?;
        let keys = self
            .unlock_session_keys(backend.as_ref(), passphrase.as_str(), cancellation.clone())
            .await?;
        execute_synchronize(
            &self.configuration,
            &self.vault,
            &config,
            backend.as_ref(),
            &keys,
            cancellation,
        )
        .await
    }

    async fn verify_unknown_outcome(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SyncStatusSnapshot> {
        let (config, secrets) = self.load_enabled_context()?;
        let passphrase = secrets
            .passphrase
            .as_ref()
            .ok_or_else(|| AppError::invalid("缺少本机保存的同步口令，请重新输入"))?;
        let backend = build_backend(&config.backend, None, Some(&secrets))?;
        let keys = self
            .unlock_session_keys(backend.as_ref(), passphrase.as_str(), cancellation.clone())
            .await?;
        execute_verify_unknown(
            &self.configuration,
            &config,
            backend.as_ref(),
            &keys,
            cancellation,
        )
        .await?;
        self.status().await
    }

    async fn resolve_conflict(
        &self,
        entity_id: String,
        resolution: SyncConflictResolution,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        let (config, secrets) = self.load_enabled_context()?;
        let passphrase = secrets
            .passphrase
            .as_ref()
            .ok_or_else(|| AppError::invalid("缺少本机保存的同步口令，请重新输入"))?;
        let backend = build_backend(&config.backend, None, Some(&secrets))?;
        let keys = self
            .unlock_session_keys(backend.as_ref(), passphrase.as_str(), cancellation.clone())
            .await?;
        execute_resolve_conflict(
            &self.configuration,
            &self.vault,
            &config,
            backend.as_ref(),
            &keys,
            (&entity_id, resolution),
            cancellation,
        )
        .await
    }

    async fn change_passphrase(
        &self,
        current_passphrase: Zeroizing<String>,
        new_passphrase: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        let (config, mut secrets) = self.load_enabled_context()?;
        let backend = build_backend(&config.backend, None, Some(&secrets))?;
        let report = execute_change_passphrase(
            &self.configuration,
            &config,
            backend.as_ref(),
            current_passphrase.as_str(),
            new_passphrase.as_str(),
            self.kdf_params,
            cancellation,
        )
        .await?;
        if report.outcome == kerminal_application::configuration_sync::SyncOutcome::Succeeded {
            secrets.passphrase = Some(new_passphrase);
            self.secrets.save(&secrets)?;
        }
        Ok(report)
    }

    async fn disable(&self, clear_credentials: bool) -> AppResult<SyncStatusSnapshot> {
        let root = self.configuration.root();
        if let Some(mut config) = read_sync_config(root)? {
            config.enabled = false;
            write_sync_config(root, &config)?;
        }
        if clear_credentials {
            self.secrets.clear()?;
        }
        self.status().await
    }

    async fn dismiss_legacy_git_notice(&self) -> AppResult<()> {
        dismiss_legacy_git_notice(self.configuration.root())
    }

    async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>> {
        generate_recovery_code()
    }

    async fn pick_sync_folder(&self) -> AppResult<Option<String>> {
        let Some(picker) = self.folder_picker.clone() else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || picker())
            .await
            .map_err(|_| AppError::infrastructure("选择同步文件夹任务异常终止"))?
    }
}

fn merge_stored_secrets(
    mut existing: StoredSyncSecrets,
    credentials: &SyncBackendCredentials,
    passphrase: Option<Zeroizing<String>>,
) -> StoredSyncSecrets {
    if let Some(pass) = passphrase {
        existing.passphrase = Some(pass);
    }
    match credentials {
        SyncBackendCredentials::WebDav {
            password: Some(pwd),
        } => existing.webdav_password = Some(pwd.clone()),
        SyncBackendCredentials::S3 {
            secret_access_key: Some(secret),
        } => existing.s3_secret_access_key = Some(secret.clone()),
        SyncBackendCredentials::WebDav { password: None }
        | SyncBackendCredentials::S3 {
            secret_access_key: None,
        }
        | SyncBackendCredentials::Folder => {}
    }
    existing
}

/// Avoid pointing the synchronization folder to the Kerminal’s own configuration directory (or its parent/directories). This prevents issues where running files conflict with encrypted data blocks.
fn ensure_backend_target_safe(
    root: &Path,
    backend: &kerminal_application::configuration_sync::SyncBackendConfig,
) -> AppResult<()> {
    let kerminal_application::configuration_sync::SyncBackendConfig::Folder(folder) = backend
    else {
        return Ok(());
    };
    let normalized_root = normalize_comparable_path(root);
    let normalized_target = normalize_comparable_path(Path::new(&folder.directory_path));
    if normalized_root == normalized_target
        || normalized_target.starts_with(&normalized_root)
        || normalized_root.starts_with(&normalized_target)
    {
        return Err(AppError::invalid(
            "同步文件夹不能与 Kerminal 配置目录重叠或互为父子目录",
        ));
    }
    Ok(())
}

/// Try to standardize paths as much as possible, so that parent-child relationships can be accurately compared (this feature is compatible with newly created directories that yet to exist).
fn normalize_comparable_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut existing = path.to_path_buf();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    let mut base = std::fs::canonicalize(&existing).unwrap_or(existing);
    for seg in suffix.into_iter().rev() {
        base.push(seg);
    }
    base
}

fn default_device_id() -> String {
    Uuid::new_v4().to_string()
}

fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "My Device".to_owned())
}

fn default_sync_preferences() -> SyncPreferences {
    SyncPreferences {
        device_name: default_device_name(),
        ..SyncPreferences::default()
    }
}

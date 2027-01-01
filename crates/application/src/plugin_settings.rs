//! External plugins require proper settings, as well as access to secure application ports.
//! @author kongweiguang

use crate::{AppError, AppResult, PublicErrorCode, plugin_ports::PluginProcessPort};
use async_trait::async_trait;
use kerminal_domain::{
    plugins::{PluginId, PluginRuntimeState},
    preferences::ConfigRevision,
};
use kerminal_plugin_protocol::ConfigurationSchema;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex as StdMutex},
};
use tokio::sync::{Mutex, MutexGuard, broadcast};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub(crate) mod schema;
use schema::{clear_secret_values, remove_pointer, secret_paths, set_pointer};

pub const MAX_PLUGIN_STATE_BYTES: usize = 1024 * 1024;

/// The global settings feature prevents plugins from overwriting changes made by other pages or external editors.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginSettingsSnapshot {
    pub values: Value,
    pub secret_paths: BTreeSet<String>,
    pub revision: Option<ConfigRevision>,
}

/// The snapshot allows the plugin settings form to display the saved secrets of the edited snapshot; broadcast events still only send masked `PluginSettingsSnapshot`.
///
/// @author kongweiguang
pub struct EditablePluginSettingsSnapshot {
    pub snapshot: PluginSettingsSnapshot,
    pub secrets: BTreeMap<String, Zeroizing<String>>,
}

impl std::fmt::Debug for EditablePluginSettingsSnapshot {
    /// Only the number of masked snapshots and saved secrets should be displayed, to prevent plaintext data from being logged.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EditablePluginSettingsSnapshot")
            .field("snapshot", &self.snapshot)
            .field("secret_count", &self.secrets.len())
            .finish()
    }
}

/// The original snapshot is only transmitted between the service and the storage system. The secret fields are stored as references, not in plain text.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredPluginSettings {
    pub values: Option<Value>,
    pub revision: Option<ConfigRevision>,
}

/// The replacement secret is carried as a separate input, to prevent the snapshot of the form or debug logs from holding its plaintext.
pub enum PluginSecretEdit {
    Replace(Zeroizing<String>),
    Remove,
}

/// The form uses JSON pointers to identify secret fields; fields not listed are kept as they are.
pub struct PluginSettingsSave {
    pub values: Value,
    pub secrets: BTreeMap<String, PluginSecretEdit>,
    pub expected_revision: Option<ConfigRevision>,
}

/// The submitted events only include masked snapshots and do not contain secrets or drafts that need to be submitted.
#[derive(Clone, Debug)]
pub struct PluginSettingsChanged {
    pub plugin: PluginId,
    pub snapshot: PluginSettingsSnapshot,
}

/// The file implementation must be executed in the same configuration storage system. Canceling cannot override already started submissions.
#[async_trait]
pub trait PluginSettingsRepository: Send + Sync + 'static {
    /// The “Missing Plugin Sections” and “Empty Objects” fields indicate that there are no configured settings for those sections/objects, or that they have been explicitly preserved as empty values.
    async fn load(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<StoredPluginSettings>;
    /// The write operation only replaces the current plugin section. The old version must be compatible with the entire file.
    async fn save(
        &self,
        plugin: &PluginId,
        values: Value,
        expected: Option<ConfigRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<ConfigRevision>;
    /// When deleting a plugin section, it is still necessary for the caller to provide the file revision used during the retrieval process.
    async fn delete(
        &self,
        plugin: &PluginId,
        expected: Option<ConfigRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<Option<ConfigRevision>>;
    /// In the read-only enumeration configuration document, there is a section labeled `[plugins.<id>]`, which contains valid plugin IDs. These IDs are used to identify remaining settings after the scanning process for orphan data has been completed.
    ///
    /// By default, an empty collection is returned, allowing for compatibility with lightweight test stumps that only affect the reading and writing of a single plugin.
    ///
    /// @author kongweiguang
    async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
        Ok(BTreeSet::new())
    }
}

/// The state file and the entire plugin data directory are managed by the infrastructure system. They cannot be concatenated from the paths provided by the plugin itself.
#[async_trait]
pub trait PluginStateRepository: Send + Sync + 'static {
    /// When the state does not exist, return None. In cases of damage, the value should not be set to the default value.
    async fn get(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Value>>;
    /// It is necessary to check for cancellations before atomic submission, and the size of the encoded data should not exceed one MiB.
    async fn set(
        &self,
        plugin: &PluginId,
        state: Value,
        cancellation: CancellationToken,
    ) -> AppResult<()>;
    /// It is called only when the plugin data process is explicitly deleted; normal unmounts require retaining the data.
    async fn delete_data(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<()>;
    /// There are valid plugin IDs in the read-only enumeration state storage that contain persistent data. By default, an empty collection is returned to ensure compatibility with lightweight test stumps.
    ///
    /// @author kongweiguang
    async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
        Ok(BTreeSet::new())
    }
}

/// Vault references are generated and verified by the adapter. Callers cannot provide raw references to other plugins.
#[async_trait]
pub trait PluginSecretRepository: Send + Sync + 'static {
    /// Created immutable candidates; the submission result is unknown, so the candidates need to be retained for future reference.
    async fn create_setting(
        &self,
        plugin: &PluginId,
        path: &str,
        secret: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<String>;
    /// Only those settings where the plugin, fields, and references are all matched will be decrypted.
    async fn read_setting(
        &self,
        plugin: &PluginId,
        path: &str,
        reference: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Zeroizing<String>>;
    /// The API slots are separated from the set candidates. It is necessary to check the secrets permissions before making any calls during runtime.
    async fn get(
        &self,
        plugin: &PluginId,
        slot: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Zeroizing<String>>>;
    /// After covering the fixed slots, if the result is unknown, the caller must read back the data instead of automatically playing it again.
    async fn set(
        &self,
        plugin: &PluginId,
        slot: &str,
        secret: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()>;
    /// Missing slots are treated as idempotent elements, and other plugin entries cannot be deleted.
    async fn delete(
        &self,
        plugin: &PluginId,
        slot: &str,
        cancellation: CancellationToken,
    ) -> AppResult<bool>;
    /// Only the API slots associated with this plugin will be removed, while all other Vault entries remain intact.
    async fn delete_all(&self, plugin: &PluginId, cancellation: CancellationToken)
    -> AppResult<()>;
    /// It represents the valid plugin IDs found in the read-only enumeration of the Vault, including those corresponding to plugin-specific secret namespaces. No ciphertexts are decrypted during this process.
    ///
    /// By default, an empty collection is returned, allowing for compatibility with lightweight test stumps that only affect the reading and writing of a single plugin.
    ///
    /// @author kongweiguang
    async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
        Ok(BTreeSet::new())
    }
}

/// The deletion and submission of the same service instance are carried out in a serial manner. The caller must share the clone instance in order to maintain this consistency.
#[derive(Clone)]
pub struct PluginSettingsService {
    settings: Arc<dyn PluginSettingsRepository>,
    state: Arc<dyn PluginStateRepository>,
    secrets: Arc<dyn PluginSecretRepository>,
    operations: Arc<Mutex<()>>,
    changes: broadcast::Sender<PluginSettingsChanged>,
    process: Arc<StdMutex<Option<Arc<dyn PluginProcessPort>>>>,
}

impl PluginSettingsService {
    /// Still responding to cancels when waiting for other plugins to complete their operations. Only after obtaining the lock is it allowed to start the side effects.
    async fn lock_operation(
        &self,
        cancellation: &CancellationToken,
    ) -> AppResult<MutexGuard<'_, ()>> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AppError::cancelled("插件操作已取消")),
            guard = self.operations.lock() => {
                ensure_active(cancellation)?;
                Ok(guard)
            }
        }
    }

    /// The combined root is connected to the three ports of the shared root. This prevents the UI or RPC from directly accessing files and the Vault.
    pub fn new(
        settings: Arc<dyn PluginSettingsRepository>,
        state: Arc<dyn PluginStateRepository>,
        secrets: Arc<dyn PluginSecretRepository>,
    ) -> Self {
        let (changes, _) = broadcast::channel(64);
        Self {
            settings,
            state,
            secrets,
            operations: Arc::new(Mutex::new(())),
            changes,
            process: Arc::new(StdMutex::new(None)),
        }
    }

    /// Bind the port to the supervised process, so that we can check whether Sidecar/Oneshot is still running before performing explicit data deletion.
    ///
    /// By using the `Arc<StdMutex<_>>` mechanism for in-place binding, the desktop and headless
    /// components can inherit the process state view automatically. This is achieved through the
    /// same service cloned via `PluginHostApiService`.
    ///
    /// @author kongweiguang
    pub fn bind_process_port(&self, process: Arc<dyn PluginProcessPort>) {
        let mut guard = self
            .process
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(process);
    }

    /// The supervised process ports are bound in the form of builders, making it easy to inject them into tests or for independent integration purposes.
    ///
    /// @author kongweiguang
    pub fn with_process_port(self, process: Arc<dyn PluginProcessPort>) -> Self {
        self.bind_process_port(process);
        self
    }

    /// Combines data from various sources such as the merge state database, `settings.toml`, and the Vault, to generate a unified collection of identities that contain remnants of plugins from all these sources.
    ///
    /// Only perform read-only index scans and do not decrypt the Vault plaintext. Combine the
    /// results with `plugins/data/` to completely overwrite any remnants left after unmounting.
    /// This will completely eliminate any orphaned entries that remain after unmounting, leaving
    /// only pure settings or Vault credentials.
    ///
    /// @author kongweiguang
    pub async fn list_stored_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
        let mut ids = self.state.list_plugin_ids().await?;
        ids.extend(self.settings.list_plugin_ids().await?);
        ids.extend(self.secrets.list_plugin_ids().await?);
        Ok(ids)
    }

    /// When subscriptions fall behind, the snapshot should be reread. Events should not be regarded as authoritative data storage.
    pub fn subscribe(&self) -> broadcast::Receiver<PluginSettingsChanged> {
        self.changes.subscribe()
    }

    /// After verifying the actual value using the list schema, a masked snapshot is returned; any missing configurations are left for form initialization.
    pub async fn load(
        &self,
        plugin: &PluginId,
        schema: &ConfigurationSchema,
        cancellation: CancellationToken,
    ) -> AppResult<PluginSettingsSnapshot> {
        let editable = self.load_for_editing(plugin, schema, cancellation).await?;
        Ok(editable.snapshot)
    }

    /// Set the editing form for plugins to read the verified configurations and zeroed-secret plaintext, enabling the ability to directly display and edit the secret values in the corresponding fields.
    ///
    /// @author kongweiguang
    pub async fn load_for_editing(
        &self,
        plugin: &PluginId,
        schema: &ConfigurationSchema,
        cancellation: CancellationToken,
    ) -> AppResult<EditablePluginSettingsSnapshot> {
        let stored = self.settings.load(plugin, cancellation.clone()).await?;
        self.decode_for_editing(plugin, schema, stored, cancellation)
            .await
    }

    /// First, verify the plaintext and the schema. Then, generate independent candidates for consideration, and use CAS to publish references to those candidates. If any attempt fails, the candidates can be retained for later use in case of failure.
    pub async fn save(
        &self,
        plugin: &PluginId,
        schema: &ConfigurationSchema,
        request: PluginSettingsSave,
        cancellation: CancellationToken,
    ) -> AppResult<PluginSettingsSnapshot> {
        let editable = self
            .save_for_editing(plugin, schema, request, cancellation)
            .await?;
        Ok(editable.snapshot)
    }

    /// Save the plugin settings and return the latest edited snapshot along with the secret plaintext; event broadcasting will still only push the masked snapshot.
    ///
    /// @author kongweiguang
    pub async fn save_for_editing(
        &self,
        plugin: &PluginId,
        schema: &ConfigurationSchema,
        mut request: PluginSettingsSave,
        cancellation: CancellationToken,
    ) -> AppResult<EditablePluginSettingsSnapshot> {
        let _guard = self.lock_operation(&cancellation).await?;
        ensure_active(&cancellation)?;
        let current = self.settings.load(plugin, cancellation.clone()).await?;
        if current.revision != request.expected_revision {
            return Err(AppError::conflict("设置已被其它操作修改，请重新读取后保存"));
        }
        if !request.values.is_object() {
            return Err(AppError::invalid("插件设置必须是对象"));
        }
        let paths = secret_paths(schema, &request.values)?;
        if request.secrets.keys().any(|path| !paths.contains(path)) {
            return Err(AppError::invalid("插件设置秘密字段未声明"));
        }
        let mut plaintext = BTreeMap::new();
        let mut replacements = BTreeSet::new();
        let mut stored = request.values.clone();
        for path in &paths {
            if !request.values.pointer(path).is_some_and(Value::is_null) {
                return Err(AppError::invalid("插件设置秘密只能通过专用输入提交"));
            }
            match request.secrets.remove(path) {
                Some(PluginSecretEdit::Remove) => {
                    remove_pointer(&mut request.values, path)?;
                    remove_pointer(&mut stored, path)?;
                }
                Some(PluginSecretEdit::Replace(secret)) => {
                    if secret.is_empty() {
                        return Err(AppError::invalid("插件秘密不能为空"));
                    }
                    plaintext.insert(path.clone(), secret);
                    replacements.insert(path.clone());
                }
                None => {
                    let reference = current
                        .values
                        .as_ref()
                        .and_then(|value| value.pointer(path))
                        .and_then(Value::as_str)
                        .ok_or_else(|| AppError::invalid("插件设置秘密尚未提供"))?;
                    let secret = self
                        .secrets
                        .read_setting(plugin, path, reference, cancellation.clone())
                        .await?;
                    plaintext.insert(path.clone(), secret);
                    set_pointer(&mut stored, path, Value::String(reference.to_owned()))?;
                }
            }
        }
        let validation = (|| {
            for (path, secret) in &plaintext {
                set_pointer(&mut request.values, path, Value::String(secret.to_string()))?;
            }
            schema
                .validate(&request.values)
                .map_err(|_| AppError::invalid("插件设置不符合声明的 schema"))
        })();
        clear_secret_values(&mut request.values, &paths);
        validation?;
        for path in replacements {
            let secret = plaintext
                .remove(&path)
                .ok_or_else(|| AppError::infrastructure("插件秘密候选缺失"))?;
            let reference = self
                .secrets
                .create_setting(plugin, &path, secret, cancellation.clone())
                .await?;
            set_pointer(&mut stored, &path, Value::String(reference))?;
        }
        ensure_active(&cancellation)?;
        let revision = match self
            .settings
            .save(
                plugin,
                stored.clone(),
                request.expected_revision,
                cancellation,
            )
            .await
        {
            Ok(revision) => revision,
            Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                let observed = self.settings.load(plugin, CancellationToken::new()).await;
                match observed {
                    Ok(StoredPluginSettings {
                        values: Some(values),
                        revision: Some(revision),
                    }) if values == stored => revision,
                    _ => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        let editable = self
            .decode_for_editing(
                plugin,
                schema,
                StoredPluginSettings {
                    values: Some(stored),
                    revision: Some(revision),
                },
                CancellationToken::new(),
            )
            .await
            .map_err(|_| AppError::outcome_unknown("插件设置已提交，状态尚未确认，请读回核对"))?;
        let _ = self.changes.send(PluginSettingsChanged {
            plugin: plugin.clone(),
            snapshot: editable.snapshot.clone(),
        });
        Ok(editable)
    }

    /// State limits are calculated based on the actual number of JSON bytes, ensuring that multiple-byte contents cannot exceed the maximum limit.
    pub async fn state_get(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Value>> {
        self.state.get(plugin, cancellation).await
    }

    /// Write and delete shared use case locks to avoid re-creating directories after late writes after explicit deletion.
    pub async fn state_set(
        &self,
        plugin: &PluginId,
        state: Value,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let _guard = self.lock_operation(&cancellation).await?;
        ensure_active(&cancellation)?;
        if serde_json::to_vec(&state)
            .map_err(|_| AppError::invalid("插件状态不能编码"))?
            .len()
            > MAX_PLUGIN_STATE_BYTES
        {
            return Err(AppError::invalid("插件状态超过 1 MiB"));
        }
        self.state.set(plugin, state, cancellation).await
    }

    /// The slot read operation is only called after the permission check is completed during runtime. The return value will be cleared when the resource is released.
    pub async fn secret_get(
        &self,
        plugin: &PluginId,
        slot: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<Zeroizing<String>>> {
        self.secrets.get(plugin, slot, cancellation).await
    }

    /// Both slot writing and explicit data deletion use the same order, thereby avoiding any delays in rebuilding the receipt after deletion. This ensures that all operations are executed efficiently.
    pub async fn secret_set(
        &self,
        plugin: &PluginId,
        slot: &str,
        secret: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let _guard = self.lock_operation(&cancellation).await?;
        ensure_active(&cancellation)?;
        self.secrets.set(plugin, slot, secret, cancellation).await
    }

    /// The deletion of the target is determined solely by the plugin identity and the corresponding slot. The Vault reference provided by the caller is not considered during the deletion process.
    pub async fn secret_delete(
        &self,
        plugin: &PluginId,
        slot: &str,
        cancellation: CancellationToken,
    ) -> AppResult<bool> {
        let _guard = self.lock_operation(&cancellation).await?;
        ensure_active(&cancellation)?;
        self.secrets.delete(plugin, slot, cancellation).await
    }

    /// This process may be carried out in stages. If any step fails, the remaining parts will be retained, and the caller will be asked to retrieve those parts again before deciding whether to continue with the process or not.
    ///
    /// Before deletion, it is necessary to ensure that the corresponding plugin does not have any
    /// active Sidecar/Oneshot processes. This prevents partial deletion due to the Windows `cwd`
    /// handle being locked, or ensuring that running plugins are properly written back to the dirty
    /// vault and configuration after deletion.
    ///
    /// @author kongweiguang
    pub async fn delete_data(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let _guard = self.lock_operation(&cancellation).await?;
        ensure_active(&cancellation)?;
        self.ensure_plugin_inactive_for_delete(plugin)?;
        let current = self.settings.load(plugin, cancellation.clone()).await?;
        let settings_existed = current.values.is_some();
        if let Err(error) = self
            .settings
            .delete(plugin, current.revision, cancellation.clone())
            .await
            && (error.public_code() != PublicErrorCode::OutcomeUnknown
                || !matches!(
                    self.settings.load(plugin, CancellationToken::new()).await,
                    Ok(StoredPluginSettings { values: None, .. })
                ))
        {
            return Err(error);
        }
        if let Err(error) = self.state.delete_data(plugin, cancellation.clone()).await {
            return Err(if settings_existed {
                AppError::outcome_unknown_with_source("插件数据可能已部分删除，请读回后继续", error)
            } else {
                error
            });
        }
        self.secrets
            .delete_all(plugin, cancellation)
            .await
            .map_err(|error| {
                AppError::outcome_unknown_with_source("插件数据可能已部分删除，请读回后继续", error)
            })
    }

    /// It is confirmed that the target plugin does not have any active Sidecar/OneShot instances running. There are no corresponding processes or ports available, and none of them are configured to operate in non-running states.
    ///
    /// @author kongweiguang
    fn ensure_plugin_inactive_for_delete(&self, plugin: &PluginId) -> AppResult<()> {
        let process = self
            .process
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(process) = process else {
            return Ok(());
        };
        match process.state(plugin) {
            Ok(PluginRuntimeState::Idle | PluginRuntimeState::Failed) => Ok(()),
            Ok(
                PluginRuntimeState::Starting
                | PluginRuntimeState::Ready { .. }
                | PluginRuntimeState::Stopping
                | PluginRuntimeState::Crashed { .. },
            ) => Err(AppError::conflict(
                "插件进程仍在运行，请停用并重启后再删除数据",
            )),
            Err(error) if error.public_code() == PublicErrorCode::NotFound => Ok(()),
            Err(_) => Err(AppError::conflict(
                "插件进程状态未就绪，请停用并重启后再删除数据",
            )),
        }
    }

    /// Decrypt and verify the actual value using the same schema. The masked snapshot is used for broadcasting, while the zeroed secrets are displayed separately in the editing form.
    ///
    /// @author kongweiguang
    async fn decode_for_editing(
        &self,
        plugin: &PluginId,
        schema: &ConfigurationSchema,
        stored: StoredPluginSettings,
        cancellation: CancellationToken,
    ) -> AppResult<EditablePluginSettingsSnapshot> {
        let Some(mut values) = stored.values else {
            return Ok(EditablePluginSettingsSnapshot {
                snapshot: PluginSettingsSnapshot {
                    values: serde_json::json!({}),
                    secret_paths: BTreeSet::new(),
                    revision: stored.revision,
                },
                secrets: BTreeMap::new(),
            });
        };
        if !values.is_object() {
            return Err(AppError::configuration_corrupt("插件设置"));
        }
        let paths = secret_paths(schema, &values)?;
        let mut plaintext = BTreeMap::new();
        for path in &paths {
            let reference = values
                .pointer(path)
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::configuration_corrupt("插件设置秘密引用"))?;
            let secret = self
                .secrets
                .read_setting(plugin, path, reference, cancellation.clone())
                .await?;
            plaintext.insert(path.clone(), secret);
        }
        let validation = (|| {
            for (path, secret) in &plaintext {
                set_pointer(&mut values, path, Value::String(secret.to_string()))?;
            }
            schema
                .validate(&values)
                .map_err(|_| AppError::configuration_corrupt("插件设置不符合声明的 schema"))
        })();
        clear_secret_values(&mut values, &paths);
        validation?;
        Ok(EditablePluginSettingsSnapshot {
            snapshot: PluginSettingsSnapshot {
                values,
                secret_paths: paths,
                revision: stored.revision,
            },
            secrets: plaintext,
        })
    }
}

/// After waiting for the shared lock, check again to cancel it. The irreversible commits that have already started will return the actual results from the storage.
fn ensure_active(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("插件操作已取消"))
    } else {
        Ok(())
    }
}

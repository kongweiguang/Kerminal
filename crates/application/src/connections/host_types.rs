//! Host configuration types and immutable codec directories; these elements are assembled by the composite root before data scanning begins.
//!
//! @author kongweiguang

use std::{
    any::Any,
    collections::BTreeMap,
    sync::{Arc, RwLock, Weak},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_domain::{
    connections::{CredentialRef, RemoteProtocol},
    identity::HostId,
    preferences::ConfigRevision,
    sessions::SessionTarget,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{
    management::{HostDraft, HostManagementService, ManagedHost, ManagedLocalHost},
    probe::{
        ConnectionProbeOutcome, ConnectionProbeRequest, ConnectionProbeService, MAX_PROBE_TIMEOUT,
        MIN_PROBE_TIMEOUT,
    },
};
use crate::{AppError, AppResult, plugins::PluginRegistry};

/// The codec only handles non-secret configurations; the host is responsible for file identity, revision, key verification, and atomic submission.
pub trait HostConfigurationCodec: Any + Send + Sync + 'static {
    /// Generates plugin projections based on persistent fields. It cannot be used to read from or modify the status of other hosts.
    fn decode(&self, version: u32, configuration: &toml::Value) -> AppResult<toml::Value>;

    /// Encode the plugin draft into a persistent field. Before actual writing, it still needs to be reviewed and decoded by the host.
    fn encode(&self, version: u32, configuration: &toml::Value) -> AppResult<toml::Value>;

    /// Returns “Some” only when all vault references in the decoded configuration can be listed. By default, unknown configurations are not considered to have any references.
    ///
    /// All references in the persistent configuration must be covered; if the decoding results are
    /// insufficient to prove coverage, None will be returned. Types without secrets should
    /// explicitly return an empty set; failures or None will prevent the host from cleaning up the
    /// candidate credentials.
    ///
    /// @author kongweiguang
    fn credential_references(
        &self,
        _version: u32,
        _configuration: &toml::Value,
    ) -> AppResult<Option<Vec<CredentialRef>>> {
        Ok(None)
    }
}

/// The frozen schema and static projections used for verifying secret references can be saved for scanning without the need for decryption.
pub struct ExternalHostCodec {
    schema: kerminal_plugin_protocol::ConfigurationSchema,
    stored_schema: kerminal_plugin_protocol::ConfigurationSchema,
    plugin_id: String,
}

impl ExternalHostCodec {
    /// Secret constraints are verified using plain text during actual calls. Static scans only accept references to the Vault provided by this plugin.
    pub fn new(
        schema: kerminal_plugin_protocol::ConfigurationSchema,
        plugin_id: &str,
    ) -> AppResult<Self> {
        kerminal_domain::plugins::PluginId::parse(plugin_id)
            .map_err(|_| AppError::invalid("插件身份无效"))?;
        let mut document = schema.document.clone();
        project_secret_schema(&mut document);
        let bytes =
            serde_json::to_vec(&document).map_err(|_| AppError::invalid("插件主机 schema 无效"))?;
        let stored_schema = kerminal_plugin_protocol::ConfigurationSchema::parse(&bytes)
            .map_err(|_| AppError::invalid("插件主机 schema 无效"))?;
        Ok(Self {
            schema,
            stored_schema,
            plugin_id: plugin_id.to_owned(),
        })
    }
}

/// The constraints related to replacing secret leaf nodes are also adjusted, so as to enable checking references. The original schema remains used for verifying the plaintext during calls.
fn project_secret_schema(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object)
            if object.get("x-secret") == Some(&serde_json::Value::Bool(true)) =>
        {
            *value = serde_json::json!({"type":"string"});
        }
        serde_json::Value::Object(object) => object.values_mut().for_each(project_secret_schema),
        serde_json::Value::Array(items) => items.iter_mut().for_each(project_secret_schema),
        _ => {}
    }
}

impl HostConfigurationCodec for ExternalHostCodec {
    /// It does not accept any secret references related to plain text or other plugins. Regular fields are subjected to static verification according to the projection schema.
    fn decode(&self, version: u32, configuration: &toml::Value) -> AppResult<toml::Value> {
        if version != 1 || !configuration.is_table() {
            return Err(AppError::unsupported("插件主机配置版本不可用"));
        }
        let value = serde_json::to_value(configuration)
            .map_err(|_| AppError::invalid("插件主机配置无效"))?;
        let paths = crate::plugin_settings::schema::secret_paths(&self.schema, &value)?;
        let prefix = format!("credential:kerminal-plugin:{}:settings:", self.plugin_id);
        for path in paths {
            let reference = value
                .pointer(&path)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| AppError::invalid("插件主机秘密引用无效"))?;
            let Some(tail) = reference
                .strip_prefix(&prefix)
                .and_then(|tail| tail.strip_suffix(":v1"))
            else {
                return Err(AppError::invalid("插件主机秘密引用无效"));
            };
            let Some((hash, id)) = tail.split_once(':') else {
                return Err(AppError::invalid("插件主机秘密引用无效"));
            };
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                || uuid::Uuid::parse_str(id).is_err()
            {
                return Err(AppError::invalid("插件主机秘密引用无效"));
            }
        }
        self.stored_schema
            .validate(&value)
            .map_err(|_| AppError::invalid("插件主机配置不符合 schema"))?;
        Ok(configuration.clone())
    }

    /// The same verification process is applied during both saving and reading. It is not possible to bypass this verification and write data to the disk in a way that violates the declared format.
    fn encode(&self, version: u32, configuration: &toml::Value) -> AppResult<toml::Value> {
        self.decode(version, configuration)
    }

    /// List all explicitly declared secrets, ensuring that the credentials of other hosts are not accidentally deleted as a result of this process.
    fn credential_references(
        &self,
        version: u32,
        configuration: &toml::Value,
    ) -> AppResult<Option<Vec<CredentialRef>>> {
        self.decode(version, configuration)?;
        let value = serde_json::to_value(configuration)
            .map_err(|_| AppError::invalid("插件主机配置无效"))?;
        let mut references = Vec::new();
        for path in crate::plugin_settings::schema::secret_paths(&self.schema, &value)? {
            let reference = value
                .pointer(&path)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| AppError::invalid("插件主机秘密引用无效"))?;
            references.push(
                CredentialRef::new(reference)
                    .map_err(|_| AppError::invalid("插件主机秘密引用无效"))?,
            );
        }
        Ok(Some(references))
    }
}

/// The host secret candidates are created independently before the CAS is configured. Those candidates that have not been confirmed yet are kept aside for future use in recovery scenarios.
#[derive(Clone)]
pub struct ExternalHostSecretService {
    plugin: kerminal_domain::plugins::PluginId,
    schema: kerminal_plugin_protocol::ConfigurationSchema,
    vault: Arc<dyn crate::plugin_settings::PluginSecretRepository>,
}

impl ExternalHostSecretService {
    /// Both the plugin identity and schema are derived from the frozen list. They cannot be redefined during the form drafting process.
    pub fn new(
        plugin: kerminal_domain::plugins::PluginId,
        schema: kerminal_plugin_protocol::ConfigurationSchema,
        vault: Arc<dyn crate::plugin_settings::PluginSecretRepository>,
    ) -> Self {
        Self {
            plugin,
            schema,
            vault,
        }
    }

    /// When editing existing plugin hosts, the secret path of the schema is used to decrypt the saved entries, allowing for direct display and modification of these entries in the form.
    ///
    /// @author kongweiguang
    pub async fn load_secrets(
        &self,
        host: &HostId,
        configuration: Option<&toml::Value>,
        cancellation: CancellationToken,
    ) -> AppResult<BTreeMap<String, Zeroizing<String>>> {
        let Some(configuration) = configuration else {
            return Ok(BTreeMap::new());
        };
        let value = serde_json::to_value(configuration)
            .map_err(|_| AppError::invalid("插件主机配置无效"))?;
        let paths = crate::plugin_settings::schema::secret_paths(&self.schema, &value)?;
        let mut secrets = BTreeMap::new();
        for path in paths {
            let Some(reference) = value.pointer(&path).and_then(serde_json::Value::as_str) else {
                continue;
            };
            let slot = format!("host/{}/{}", host.as_str(), path);
            let secret = self
                .vault
                .read_setting(&self.plugin, &slot, reference, cancellation.clone())
                .await?;
            secrets.insert(path, secret);
        }
        Ok(secrets)
    }

    /// When testing, no drafts are saved. Only existing references are retrieved, and no new candidates or commitments to the host configuration are created.
    pub async fn preview(
        &self,
        host: &HostId,
        mut values: serde_json::Value,
        previous: Option<&toml::Value>,
        mut edits: BTreeMap<String, crate::plugin_settings::PluginSecretEdit>,
        cancellation: CancellationToken,
    ) -> AppResult<(
        serde_json::Value,
        serde_json::Map<String, serde_json::Value>,
    )> {
        use crate::plugin_settings::{
            PluginSecretEdit,
            schema::{clear_secret_values, remove_pointer, secret_paths, set_pointer},
        };
        let previous = previous
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| AppError::invalid("插件主机配置无效"))?;
        let paths = secret_paths(&self.schema, &values)?;
        if edits.keys().any(|path| !paths.contains(path)) {
            return Err(AppError::invalid("插件主机秘密字段未声明"));
        }
        let mut plaintext = BTreeMap::new();
        for path in &paths {
            let current = previous
                .as_ref()
                .and_then(|value| value.pointer(path))
                .and_then(serde_json::Value::as_str);
            let supplied = values
                .pointer(path)
                .ok_or_else(|| AppError::invalid("插件主机秘密路径无效"))?;
            if !supplied.is_null() && supplied.as_str() != current {
                return Err(AppError::invalid("插件主机秘密只能通过专用输入提交"));
            }
            match edits.remove(path) {
                Some(PluginSecretEdit::Remove) => {
                    remove_pointer(&mut values, path)?;
                }
                Some(PluginSecretEdit::Replace(secret)) => {
                    if secret.is_empty() {
                        return Err(AppError::invalid("插件主机秘密不能为空"));
                    }
                    plaintext.insert(path.clone(), secret);
                }
                None if current.is_none() => {
                    remove_pointer(&mut values, path)?;
                }
                None => {
                    let reference =
                        current.ok_or_else(|| AppError::invalid("插件主机秘密尚未提供"))?;
                    let slot = format!("host/{}/{}", host.as_str(), path);
                    let secret = self
                        .vault
                        .read_setting(&self.plugin, &slot, reference, cancellation.clone())
                        .await?;
                    plaintext.insert(path.clone(), secret);
                }
            }
        }
        let validation = (|| {
            for (path, secret) in &plaintext {
                set_pointer(
                    &mut values,
                    path,
                    serde_json::Value::String(secret.to_string()),
                )?;
            }
            self.schema
                .validate(&values)
                .map_err(|_| AppError::invalid("插件主机配置不符合 schema"))
        })();
        clear_secret_values(&mut values, &paths);
        validation?;
        let secrets = plaintext
            .iter()
            .map(|(path, secret)| (path.clone(), serde_json::Value::String(secret.to_string())))
            .collect();
        Ok((values, secrets))
    }

    /// The system only accepts zeroed-in values in plain text format. The original values must belong to the same host field. Only after the candidate is approved can a valid reference be returned for storage purposes.
    pub async fn prepare(
        &self,
        host: &HostId,
        mut values: serde_json::Value,
        previous: Option<&toml::Value>,
        mut edits: BTreeMap<String, crate::plugin_settings::PluginSecretEdit>,
        cancellation: CancellationToken,
    ) -> AppResult<toml::Value> {
        use crate::plugin_settings::{
            PluginSecretEdit,
            schema::{clear_secret_values, remove_pointer, secret_paths, set_pointer},
        };
        if !values.is_object() {
            return Err(AppError::invalid("插件主机配置必须是对象"));
        }
        let previous = previous
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| AppError::invalid("插件主机配置无效"))?;
        let paths = secret_paths(&self.schema, &values)?;
        if edits.keys().any(|path| !paths.contains(path)) {
            return Err(AppError::invalid("插件主机秘密字段未声明"));
        }
        let mut stored = values.clone();
        let mut plaintext = BTreeMap::new();
        let mut replacements = std::collections::BTreeSet::new();
        for path in &paths {
            let current = previous
                .as_ref()
                .and_then(|value| value.pointer(path))
                .and_then(serde_json::Value::as_str);
            let supplied = values
                .pointer(path)
                .ok_or_else(|| AppError::invalid("插件主机秘密路径无效"))?;
            if !supplied.is_null() && supplied.as_str() != current {
                return Err(AppError::invalid("插件主机秘密只能通过专用输入提交"));
            }
            match edits.remove(path) {
                Some(PluginSecretEdit::Remove) => {
                    remove_pointer(&mut values, path)?;
                    remove_pointer(&mut stored, path)?;
                }
                Some(PluginSecretEdit::Replace(secret)) => {
                    if secret.is_empty() {
                        return Err(AppError::invalid("插件主机秘密不能为空"));
                    }
                    plaintext.insert(path.clone(), secret);
                    replacements.insert(path.clone());
                }
                None if current.is_none() => {
                    remove_pointer(&mut values, path)?;
                    remove_pointer(&mut stored, path)?;
                }
                None => {
                    let reference =
                        current.ok_or_else(|| AppError::invalid("插件主机秘密尚未提供"))?;
                    let slot = format!("host/{}/{}", host.as_str(), path);
                    let secret = self
                        .vault
                        .read_setting(&self.plugin, &slot, reference, cancellation.clone())
                        .await?;
                    plaintext.insert(path.clone(), secret);
                    set_pointer(
                        &mut stored,
                        path,
                        serde_json::Value::String(reference.to_owned()),
                    )?;
                }
            }
        }
        let validation = (|| {
            for (path, secret) in &plaintext {
                set_pointer(
                    &mut values,
                    path,
                    serde_json::Value::String(secret.to_string()),
                )?;
            }
            self.schema
                .validate(&values)
                .map_err(|_| AppError::invalid("插件主机配置不符合 schema"))
        })();
        clear_secret_values(&mut values, &paths);
        validation?;
        for path in replacements {
            let secret = plaintext
                .remove(&path)
                .ok_or_else(|| AppError::infrastructure("插件主机秘密候选缺失"))?;
            let slot = format!("host/{}/{}", host.as_str(), path);
            let reference = self
                .vault
                .create_setting(&self.plugin, &slot, secret, cancellation.clone())
                .await?;
            set_pointer(&mut stored, &path, serde_json::Value::String(reference))?;
        }
        toml::Value::try_from(stored).map_err(|_| AppError::invalid("插件主机配置无法持久化"))
    }
}

/// The running provider only weakly holds the plugin service, to avoid a loop where the host directory and the host API are kept alive simultaneously.
pub struct ExternalHostProvider {
    plugin: Arc<crate::external_contributions::PreparedPlugin>,
    runtime: Weak<crate::plugin_runtime::PluginRuntimeService>,
    local_type: String,
    title_locale: String,
    secrets: Arc<dyn crate::plugin_settings::PluginSecretRepository>,
}

impl ExternalHostProvider {
    /// Both the type and the plugin originate from the same frozen declaration. Therefore, they cannot be replaced by request parameters in the future.
    pub fn new(
        plugin: Arc<crate::external_contributions::PreparedPlugin>,
        runtime: Weak<crate::plugin_runtime::PluginRuntimeService>,
        local_type: String,
        title_locale: String,
        secrets: Arc<dyn crate::plugin_settings::PluginSecretRepository>,
    ) -> AppResult<Self> {
        if !plugin
            .package
            .manifest
            .contributes
            .host_types
            .iter()
            .any(|host| host.id == local_type)
        {
            return Err(AppError::invalid("插件主机类型未声明"));
        }
        Ok(Self {
            plugin,
            runtime,
            local_type,
            title_locale,
            secrets,
        })
    }

    /// Only decrypt the secrets associated with the bound hosts and fields during this call. Also, re-check the schema against the actual values.
    async fn call(
        &self,
        host: &PluginHost,
        method: &str,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        if host.provider_id != self.plugin.id.as_str()
            || host.type_id != format!("{}/{}", self.plugin.id.as_str(), self.local_type)
        {
            return Err(AppError::invalid("插件主机类型不匹配"));
        }
        let config = host
            .configuration
            .as_ref()
            .ok_or_else(|| AppError::unsupported("插件主机配置不可用"))?;
        let mut config =
            serde_json::to_value(config).map_err(|_| AppError::invalid("插件主机配置无效"))?;
        let host_type = self
            .plugin
            .package
            .manifest
            .contributes
            .host_types
            .iter()
            .find(|entry| entry.id == self.local_type)
            .ok_or_else(|| AppError::invalid("插件主机类型未声明"))?;
        let schema = self
            .plugin
            .package
            .configuration_schemas
            .get(&host_type.schema)
            .ok_or_else(|| AppError::invalid("插件主机 schema 缺失"))?;
        let paths = crate::plugin_settings::schema::secret_paths(schema, &config)?;
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| AppError::unsupported("插件运行服务不可用"))?;
        let mut plaintext = BTreeMap::new();
        for path in &paths {
            let reference = config
                .pointer(path)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| AppError::invalid("插件主机秘密引用无效"))?;
            let slot = format!("host/{}/{}", host.id.as_str(), path);
            let secret = self
                .secrets
                .read_setting(&self.plugin.id, &slot, reference, cancel.clone())
                .await?;
            plaintext.insert(path.clone(), secret);
        }
        for (path, secret) in &plaintext {
            if let Some(target) = config.pointer_mut(path) {
                *target = serde_json::Value::String(secret.to_string());
            } else {
                crate::plugin_settings::schema::clear_secret_values(&mut config, &paths);
                return Err(AppError::invalid("插件主机秘密路径无效"));
            }
        }
        let validation = schema
            .validate(&config)
            .map_err(|_| AppError::invalid("插件主机配置不符合 schema"));
        crate::plugin_settings::schema::clear_secret_values(&mut config, &paths);
        validation?;
        let secrets: serde_json::Map<String, serde_json::Value> = plaintext
            .iter()
            .map(|(path, secret)| (path.clone(), serde_json::Value::String(secret.to_string())))
            .collect();
        // The detection may involve real networks. According to the protocol, a timeout of 60 seconds is allowed. For opening operations, a shorter timeout should be used.
        let timeout = if method == "host.test" {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(10)
        };
        runtime
            .call_plugin(
                self.plugin.id.clone(),
                method.into(),
                serde_json::json!({"host_type":self.local_type,"config":config,"secrets":secrets}),
                Instant::now() + timeout,
                cancel,
            )
            .await
    }

    /// The title is parsed in the frozen resources section, both in the current language and English. The title provided by the untrusted plugin during runtime is not trusted.
    fn tab_title(&self, title: &str) -> AppResult<String> {
        let Some(key) = title
            .strip_prefix('%')
            .and_then(|text| text.strip_suffix('%'))
        else {
            return Ok(title.to_owned());
        };
        self.plugin
            .localizations
            .get(&self.title_locale)
            .and_then(|messages| messages.get(key))
            .or_else(|| {
                self.plugin
                    .localizations
                    .get("en")
                    .and_then(|messages| messages.get(key))
            })
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .ok_or_else(|| AppError::invalid("插件标签标题缺少翻译"))
    }
}

#[async_trait]
impl HostTypeProvider for ExternalHostProvider {
    /// The success of the detection is indicated by the plugin itself. It’s important to note that a successful RPC call doesn’t necessarily mean a successful connection.
    async fn test(&self, host: &PluginHost, cancel: CancellationToken) -> AppResult<()> {
        let value = self.call(host, "host.test", cancel).await?;
        let result: kerminal_plugin_protocol::HostTestResult =
            serde_json::from_value(value).map_err(|_| AppError::invalid("插件主机测试结果无效"))?;
        if result.ok {
            Ok(())
        } else {
            Err(AppError::infrastructure("插件主机测试失败"))
        }
    }

    /// Plugins can only access tags that they have explicitly declared to be able to access, or they can return to a controlled local terminal where data is structured and protected from credential exposure.
    async fn open(
        &self,
        host: &PluginHost,
        cancel: CancellationToken,
    ) -> AppResult<PluginHostOpenIntent> {
        let value = self.call(host, "host.open", cancel).await?;
        let result: kerminal_plugin_protocol::HostOpenResult =
            serde_json::from_value(value).map_err(|_| AppError::invalid("插件主机打开结果无效"))?;
        match result {
            kerminal_plugin_protocol::HostOpenResult::Tab(tab_result) => {
                let tab = self
                    .plugin
                    .package
                    .manifest
                    .contributes
                    .tabs
                    .iter()
                    .find(|tab| tab.id == tab_result.tab)
                    .ok_or_else(|| AppError::invalid("插件主机返回未声明的标签"))?;
                let size = serde_json::to_vec(&tab_result.state)
                    .map_err(|_| AppError::invalid("插件标签状态无效"))?
                    .len();
                if size > kerminal_plugin_protocol::MAX_VIEW_STATE_BYTES {
                    return Err(AppError::invalid("插件标签状态超过上限"));
                }
                Ok(PluginHostOpenIntent::Content {
                    provider_id: self.plugin.id.as_str().to_owned(),
                    content_type_id: format!("{}/{}", self.plugin.id.as_str(), tab.id),
                    title: self.tab_title(&tab.title)?,
                    state_version: tab.state_version,
                    state: tab_result.state,
                })
            }
            kerminal_plugin_protocol::HostOpenResult::Terminal(terminal) => {
                map_host_open_terminal_intent(terminal)
            }
        }
    }
}

/// Verified, and mapped protocol layer `HostOpenTerminalResult` to `PluginHostOpenIntent::Terminal`.
///
/// Based on the protocol verification, further bind the absolute path semantics of the current host
/// to the `LocalSessionTarget` field boundaries. It is strictly prohibited to open the result from
/// plugins that contain non-local targets or plaintext credentials.
///
/// @author kongweiguang
pub fn map_host_open_terminal_intent(
    terminal: kerminal_plugin_protocol::HostOpenTerminalResult,
) -> AppResult<PluginHostOpenIntent> {
    terminal
        .validate()
        .map_err(|_| AppError::invalid("插件主机终端打开结果无效"))?;
    let working_directory = match terminal.cwd {
        Some(cwd) => {
            let path = std::path::PathBuf::from(&cwd);
            if !path.is_absolute() {
                return Err(AppError::invalid(
                    "插件主机终端工作目录必须是当前平台绝对路径",
                ));
            }
            Some(path)
        }
        None => None,
    };
    let environment = terminal
        .env
        .into_iter()
        .map(|(key, value)| {
            (
                std::ffi::OsString::from(key),
                std::ffi::OsString::from(value),
            )
        })
        .collect();
    let target = SessionTarget::Local(kerminal_domain::sessions::LocalSessionTarget {
        program: std::ffi::OsString::from(terminal.program),
        args: terminal
            .args
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect(),
        working_directory,
        environment,
    });
    validate_terminal_open_target(&target)?;
    Ok(PluginHostOpenIntent::Terminal(target))
}

/// At the `PluginHostService::open` boundary, the terminal’s intentions are reviewed: only `LocalSessionTarget` with non-empty values are accepted; other types of transmissions are rejected.
///
/// @author kongweiguang
fn validate_terminal_open_target(target: &SessionTarget) -> AppResult<()> {
    let SessionTarget::Local(local) = target else {
        return Err(AppError::invalid("插件主机终端意图只允许本地受控命令目标"));
    };
    let Some(program) = local.program.to_str() else {
        return Err(AppError::invalid("插件主机终端程序名必须是有效 UTF-8"));
    };
    if program.trim().is_empty() || program.chars().any(char::is_control) {
        return Err(AppError::invalid("插件主机终端程序名无效"));
    }
    if local
        .working_directory
        .as_ref()
        .is_some_and(|dir| !dir.is_absolute())
    {
        return Err(AppError::invalid("插件主机终端工作目录必须是绝对路径"));
    }
    Ok(())
}

/// A stable type is owned by only one provider. This ensures that if the original provider becomes unavailable, there will be another provider to take over the responsibility.
#[derive(Clone)]
#[non_exhaustive]
pub struct HostConfigurationType {
    pub provider_id: String,
    pub type_id: String,
    pub codec: Arc<dyn HostConfigurationCodec>,
    provider: Option<Arc<dyn HostTypeProvider>>,
}

impl HostConfigurationType {
    /// The syntax for indicating pre-restrictions ensures that configurations can be saved across platforms, thereby avoiding ambiguities caused by blank spaces or special characters.
    pub fn new(
        provider_id: impl Into<String>,
        type_id: impl Into<String>,
        codec: Arc<dyn HostConfigurationCodec>,
    ) -> AppResult<Self> {
        let provider_id = provider_id.into();
        let type_id = type_id.into();
        if !valid_host_type_id(&provider_id) || !valid_host_type_id(&type_id) {
            return Err(AppError::invalid("主机类型或提供方标识无效"));
        }
        Ok(Self {
            provider_id,
            type_id,
            codec,
            provider: None,
        })
    }

    /// The implementation of runtime services is not required to be registered along with the codec. Other implementations can be bound after the service is assembled.
    pub fn with_provider(mut self, provider: Arc<dyn HostTypeProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// It returns the implementation that is pre-registered with the codec. Later binding is achieved through directory queries.
    pub fn provider(&self) -> Option<&Arc<dyn HostTypeProvider>> {
        self.provider.as_ref()
    }
}

/// The configuration directory remains unchanged. The provider can be bound to the appropriate type after the service is assembled.
#[derive(Clone, Default)]
pub struct HostConfigurationCatalog {
    types: BTreeMap<String, HostConfigurationType>,
    runtime_providers: Arc<RwLock<BTreeMap<String, Arc<dyn HostTypeProvider>>>>,
}

impl HostConfigurationCatalog {
    /// All repetitive types are rejected to prevent any potential overwriting issues due to differences in plugin implementations or built-in functions.
    pub fn new(types: impl IntoIterator<Item = HostConfigurationType>) -> AppResult<Self> {
        let mut catalog = BTreeMap::new();
        for host_type in types {
            if !valid_host_type_id(&host_type.provider_id)
                || !valid_host_type_id(&host_type.type_id)
            {
                return Err(AppError::invalid("主机类型或提供方标识无效"));
            }
            if catalog
                .insert(host_type.type_id.clone(), host_type)
                .is_some()
            {
                return Err(AppError::conflict("主机类型重复注册"));
            }
        }
        Ok(Self {
            types: catalog,
            runtime_providers: Arc::default(),
        })
    }

    /// It also ensures that both the provider and type are matched correctly, thereby preventing the reading of configurations belonging to other types when the same name is used for different providers.
    pub fn get(&self, provider_id: &str, type_id: &str) -> Option<&HostConfigurationType> {
        self.types
            .get(type_id)
            .filter(|entry| entry.provider_id == provider_id)
    }

    /// Provide a freezing order for editing entries for hosts, ensuring that mutable registry settings are not exposed.
    pub fn iter(&self) -> impl Iterator<Item = &HostConfigurationType> {
        self.types.values()
    }

    /// Only those frozen type bindings can be executed once. This prevents the owner or codec from being replaced during execution.
    pub fn bind_runtime_provider(
        &self,
        provider_id: &str,
        type_id: &str,
        provider: Arc<dyn HostTypeProvider>,
    ) -> AppResult<()> {
        let entry = self
            .get(provider_id, type_id)
            .ok_or_else(|| AppError::not_found("主机类型未注册"))?;
        if entry.provider().is_some() {
            return Err(AppError::conflict("主机运行提供方重复注册"));
        }
        let mut providers = self
            .runtime_providers
            .write()
            .map_err(|_| AppError::infrastructure("主机运行目录不可用"))?;
        if providers.contains_key(type_id) {
            return Err(AppError::conflict("主机运行提供方重复注册"));
        }
        providers.insert(type_id.to_owned(), provider);
        Ok(())
    }

    /// At the same time, the identity of the provider is verified, and sharing is enabled. The lock will not be crossed between asynchronous calls.
    pub fn runtime_provider(
        &self,
        provider_id: &str,
        type_id: &str,
    ) -> AppResult<Option<Arc<dyn HostTypeProvider>>> {
        let Some(entry) = self.get(provider_id, type_id) else {
            return Ok(None);
        };
        if let Some(provider) = entry.provider() {
            return Ok(Some(provider.clone()));
        }
        let providers = self
            .runtime_providers
            .read()
            .map_err(|_| AppError::infrastructure("主机运行目录不可用"))?;
        Ok(providers.get(type_id).cloned())
    }
}

/// The rules for sharing identities with other contributors and host configurations ensure that the
/// inventory files are not rejected due to conflicting configurations in the configuration
/// directory. Old built-in identities remain unchanged, while external identities can use any
/// unique plugin delimiter and any length.
pub fn valid_host_type_id(value: &str) -> bool {
    crate::plugins::validate_id(value).is_ok()
}

/// Even when the provider is missing, the directory metadata will still be returned. The caller must ensure that any unavailable hosts are not allowed to be opened or edited.
#[derive(Clone)]
pub struct PluginHost {
    pub id: HostId,
    pub provider_id: String,
    pub type_id: String,
    pub name: String,
    pub group_id: Option<String>,
    pub sort_order: i64,
    pub configuration_version: u32,
    pub configuration: Option<toml::Value>,
    /// The codec and the execution engine are installed separately, so that editable configurations cannot be mistakenly considered as executable files.
    pub runtime_available: bool,
    pub revision: ConfigRevision,
}

impl PluginHost {
    /// Only those configurations that can be decoded using registered codecs are allowed to be passed to the plugin for processing.
    pub fn is_available(&self) -> bool {
        self.configuration.is_some()
    }

    /// Operation requires a valid projector and actual provider. Even if only the codec is available, the configuration can still be retained or edited.
    pub fn is_runnable(&self) -> bool {
        self.is_available() && self.runtime_available
    }
}

/// Convert the form's JSON data into a configuration document; the interface layer does not rely on persistent formats for implementation.
pub fn host_configuration_from_json(value: serde_json::Value) -> AppResult<toml::Value> {
    toml::Value::try_from(value).map_err(|_| AppError::invalid("主机配置无法转换"))
}

/// The draft version only contains non-secret fields; keys still need to be managed independently by the existing vault system.
#[derive(Clone)]
pub struct PluginHostDraft {
    pub id: Option<HostId>,
    pub provider_id: String,
    pub type_id: String,
    pub name: String,
    pub group_id: Option<String>,
    pub sort_order: i64,
    pub configuration_version: u32,
    pub configuration: toml::Value,
}

/// The built-in host remains in its original format and uses secret references. It cannot be
/// converted into a standard TOML format that can be used by all plugins. Both configurations are
/// stored indirectly, thereby avoiding any increase in the size of their fields, and allowing for
/// more efficient distribution of state across different providers.
#[derive(Clone, Debug)]
pub enum BuiltinHost {
    Remote(Box<ManagedHost>),
    Local(Box<ManagedLocalHost>),
}

impl BuiltinHost {
    /// Both operations and read-back always use the original host identity, preventing the provider from redirecting to other hosts.
    pub fn id(&self) -> &HostId {
        match self {
            Self::Remote(host) => &host.id,
            Self::Local(host) => &host.id,
        }
    }

    /// The protocol token follows the same format as existing configurations. It cannot be deduced from the displayed name.
    pub fn configuration_type(&self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::Remote(host) => match host.protocol {
                RemoteProtocol::Ssh => "ssh",
                RemoteProtocol::Sftp => "sftp",
                RemoteProtocol::Telnet => "telnet",
                RemoteProtocol::Serial => "serial",
                RemoteProtocol::Rdp => "rdp",
            },
        }
    }

    /// Only by using persistent revisions can we determine whether the asynchronous result still corresponds to the original configuration.
    pub fn revision(&self) -> &ConfigRevision {
        match self {
            Self::Remote(host) => &host.revision,
            Self::Local(host) => &host.revision,
        }
    }
}

/// The built-in opening method only requires the transmission of identity and protocol information. Specific known_hosts records, external credentials, and process lifecycle are handled by existing use cases.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinHostOpenIntent {
    pub host_id: HostId,
    pub configuration_type: String,
}

/// The provider only returns controlled targets that can be executed by existing workpaces, terminals, or RDP services.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum PluginHostOpenIntent {
    Builtin(BuiltinHostOpenIntent),
    Terminal(SessionTarget),
    Content {
        provider_id: String,
        content_type_id: String,
        title: String,
        state_version: u32,
        state: serde_json::Value,
    },
    Rdp {
        host_id: HostId,
    },
}

/// The built-in detection mechanism retains the results of both “known_hosts” records and protocol validation. Extended detection, on the other hand, only guarantees that the provider returns a successful response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostTestOutcome {
    Plugin,
    Builtin(ConnectionProbeOutcome),
}

/// The plugin's operation is responsible for detection and target conversion. Resource creation and reclaiming are still handled by the existing services.
#[async_trait]
pub trait HostTypeProvider: Send + Sync + 'static {
    /// The cancel signal is transmitted to the actual detection process, preventing the discarding of already started network results.
    async fn test(&self, host: &PluginHost, cancel: CancellationToken) -> AppResult<()>;

    /// Returns the session with type constraints. The caller then passes it to the corresponding session owner.
    async fn open(
        &self,
        host: &PluginHost,
        cancel: CancellationToken,
    ) -> AppResult<PluginHostOpenIntent>;

    /// The built-in draft testing mechanism uses separate external credentials and known_hosts records to determine results. The default implementation does not attempt to mask the success of the detection.
    async fn test_builtin(
        &self,
        _host: &BuiltinHost,
        _cancel: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        Err(AppError::unsupported("内置主机测试由连接表单执行"))
    }

    /// The draft detection mechanism retains temporary credentials and strongly typed results. There is no need to save the configuration beforehand.
    async fn probe_builtin_draft(
        &self,
        _request: ConnectionProbeRequest,
        _cancel: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        Err(AppError::unsupported("内置主机草稿测试不可用"))
    }

    /// The built-in protocols are not automatically processed by the plugin for target conversion. Providers must explicitly support this feature, including its strong-type projection capabilities.
    async fn open_builtin(
        &self,
        _host: &BuiltinHost,
        _cancel: CancellationToken,
    ) -> AppResult<PluginHostOpenIntent> {
        Err(AppError::unsupported("内置主机运行提供方不支持此操作"))
    }
}

/// Only the registered embedded hosts will be sent back to the existing connections. No new protocols will be created for operation.
pub struct BuiltinHostProvider {
    probe: Arc<ConnectionProbeService>,
}

impl BuiltinHostProvider {
    /// Rely on the original detection service to avoid recursive processing through the contribution directory.
    pub fn new(probe: Arc<ConnectionProbeService>) -> Self {
        Self {
            probe: Arc::new(probe.direct()),
        }
    }
}

#[async_trait]
impl HostTypeProvider for BuiltinHostProvider {
    /// The built-in implementation cannot take over extended hosts. This helps prevent issues caused by configurations being interpreted differently across different providers.
    async fn test(&self, _host: &PluginHost, _cancel: CancellationToken) -> AppResult<()> {
        Err(AppError::unsupported("内置提供方不能测试插件主机"))
    }

    /// The built-in implementation cannot forge the intentions of existing protocols for extended hosts.
    async fn open(
        &self,
        _host: &PluginHost,
        _cancel: CancellationToken,
    ) -> AppResult<PluginHostOpenIntent> {
        Err(AppError::unsupported("内置提供方不能打开插件主机"))
    }

    /// The remote host’s configuration has been saved, maintaining its original state while also reusing the detection backend. The local host does not have any related settings related to remote detection.
    ///
    /// @author kongweiguang
    async fn test_builtin(
        &self,
        host: &BuiltinHost,
        cancel: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        let BuiltinHost::Remote(host) = host else {
            return Err(AppError::unsupported("本地主机不支持连接探测"));
        };
        let draft = HostDraft {
            id: Some(host.id.clone()),
            group_id: host.group_id.clone(),
            name: host.name.clone(),
            note: host.note.clone(),
            protocol: host.protocol,
            endpoint: host.endpoint.clone(),
            authentication: host.authentication.clone(),
            authentication_mode: host.authentication_mode,
            rdp_password: host.rdp_password.clone(),
            route: host.route.clone(),
            serial: host.serial.clone(),
            tags: host.tags.clone(),
            sort_order: host.sort_order,
            connect_timeout_ms: host.connect_timeout_ms,
            keepalive_interval_ms: host.keepalive_interval_ms,
            terminal_options: host.terminal_options.clone(),
            sftp_options: host.sftp_options.clone(),
            rdp_display: host.rdp_display.clone(),
        };
        self.probe_builtin_draft(
            ConnectionProbeRequest {
                draft,
                credential_changes: Vec::new(),
                timeout: Duration::from_millis(host.connect_timeout_ms)
                    .clamp(MIN_PROBE_TIMEOUT, MAX_PROBE_TIMEOUT),
            },
            cancel,
        )
        .await
    }

    /// Transfer the unpersisted complete draft to the original use case, and cancel it with the same results.
    async fn probe_builtin_draft(
        &self,
        request: ConnectionProbeRequest,
        cancel: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        self.probe.probe(request, cancel).await
    }

    /// Only the configured identities are transmitted. The owner will be responsible for retrieving credentials, recording the host keys, and ensuring that everything is properly set up.
    async fn open_builtin(
        &self,
        host: &BuiltinHost,
        cancel: CancellationToken,
    ) -> AppResult<PluginHostOpenIntent> {
        ensure_host_operation_not_cancelled(&cancel)?;
        Ok(PluginHostOpenIntent::Builtin(BuiltinHostOpenIntent {
            host_id: host.id().clone(),
            configuration_type: host.configuration_type().to_owned(),
        }))
    }
}

enum ResolvedHost {
    Plugin(PluginHost),
    Builtin(BuiltinHost),
}

impl ResolvedHost {
    /// The results provided must be associated with the identity used for this query. It is not allowed to attempt to access other records through this process.
    fn id(&self) -> &HostId {
        match self {
            Self::Plugin(host) => &host.id,
            Self::Builtin(host) => host.id(),
        }
    }
}

/// Both opening and detection processes involve reading-back the current configuration to prevent the blocking of records that lack a providing party or whose implementation is not running.
#[derive(Clone)]
pub struct PluginHostService {
    hosts: HostManagementService,
    catalog: Arc<HostConfigurationCatalog>,
}

impl PluginHostService {
    /// The directory must use the same frozen instance as those used in configuring the storage. The caller is responsible for sharing this instance with the root of the combination.
    pub fn new(hosts: HostManagementService, catalog: Arc<HostConfigurationCatalog>) -> Self {
        Self { hosts, catalog }
    }

    /// Inject the frozen-enabled view into the same host management instance. Enable the use of unique mappings for both opening and detection purposes.
    ///
    /// Do not save the registry here, to avoid issues where PluginHostService and
    /// HostManagementService maintain separate copies of plugin mappings, which could lead to
    /// inconsistencies in future versions. The caller is responsible for injecting the same frozen
    /// snapshot.
    ///
    /// @author kongweiguang
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.hosts = self.hosts.with_plugins(plugins);
        self
    }

    /// The plugin host is still enabled or not. If disabled, the configuration will remain available for review and migration purposes. Only detection processes will be prevented from running.
    ///
    /// @author kongweiguang
    pub fn host_enabled(&self, host: &PluginHost) -> bool {
        self.hosts.plugin_host_enabled(host)
    }

    /// Check the configuration before and after testing, and report any cancellations accordingly. Late results from the old configuration cannot be reported as successful for the current host.
    pub async fn test(&self, id: &HostId, cancel: CancellationToken) -> AppResult<HostTestOutcome> {
        ensure_host_operation_not_cancelled(&cancel)?;
        let (host, provider) = self.resolve(id).await?;
        ensure_host_operation_not_cancelled(&cancel)?;
        let result = match &host {
            ResolvedHost::Plugin(host) => provider
                .test(host, cancel.clone())
                .await
                .map(|()| HostTestOutcome::Plugin),
            ResolvedHost::Builtin(host) => provider
                .test_builtin(host, cancel.clone())
                .await
                .map(HostTestOutcome::Builtin),
        };
        ensure_host_operation_not_cancelled(&cancel)?;
        self.ensure_current(&host, &cancel).await?;
        result
    }

    /// Return to the typed intent without directly manipulating the UI. The caller is responsible for handling any late results and managing the lifecycle of the gate.
    pub async fn open(
        &self,
        id: &HostId,
        cancel: CancellationToken,
    ) -> AppResult<PluginHostOpenIntent> {
        ensure_host_operation_not_cancelled(&cancel)?;
        let (host, provider) = self.resolve(id).await?;
        ensure_host_operation_not_cancelled(&cancel)?;
        let result = match &host {
            ResolvedHost::Plugin(host) => provider.open(host, cancel.clone()).await,
            ResolvedHost::Builtin(host) => provider.open_builtin(host, cancel.clone()).await,
        };
        ensure_host_operation_not_cancelled(&cancel)?;
        self.ensure_current(&host, &cancel).await?;
        let intent = result?;
        match (&host, &intent) {
            (ResolvedHost::Builtin(host), PluginHostOpenIntent::Builtin(intent))
                if intent.host_id == *host.id()
                    && intent.configuration_type == host.configuration_type() => {}
            (ResolvedHost::Builtin(_), _) | (_, PluginHostOpenIntent::Builtin(_)) => {
                return Err(AppError::invalid("内置主机返回的身份或类型无效"));
            }
            (
                ResolvedHost::Plugin(host),
                PluginHostOpenIntent::Content {
                    provider_id,
                    state_version,
                    ..
                },
            ) if provider_id != &host.provider_id || *state_version == 0 => {
                return Err(AppError::invalid("插件主机返回的内容提供方或版本无效"));
            }
            (_, PluginHostOpenIntent::Rdp { host_id }) if host_id != host.id() => {
                return Err(AppError::invalid("主机返回的 RDP 身份无效"));
            }
            (ResolvedHost::Plugin(_), PluginHostOpenIntent::Terminal(target)) => {
                validate_terminal_open_target(target)?;
            }
            _ => {}
        }
        Ok(intent)
    }

    /// The running results must correspond to the same persistent configuration; both failed read-back attempts and changes in records cannot be considered successful.
    async fn ensure_current(
        &self,
        host: &ResolvedHost,
        cancel: &CancellationToken,
    ) -> AppResult<()> {
        let unchanged = match host {
            ResolvedHost::Plugin(host) => {
                let current = self.hosts.load_plugin_host(&host.id).await;
                ensure_host_operation_not_cancelled(cancel)?;
                current?.is_some_and(|current| {
                    current.revision == host.revision
                        && current.provider_id == host.provider_id
                        && current.type_id == host.type_id
                        && current.configuration_version == host.configuration_version
                        && current.is_runnable()
                })
            }
            ResolvedHost::Builtin(BuiltinHost::Remote(host)) => {
                let current = self.hosts.load_host(&host.id).await;
                ensure_host_operation_not_cancelled(cancel)?;
                current?.is_some_and(|current| {
                    current.revision == host.revision && current.protocol == host.protocol
                })
            }
            ResolvedHost::Builtin(BuiltinHost::Local(host)) => {
                let current = self.hosts.load_local_host(&host.id).await;
                ensure_host_operation_not_cancelled(cancel)?;
                current?.is_some_and(|current| current.revision == host.revision)
            }
        };
        if unchanged {
            Ok(())
        } else {
            Err(AppError::conflict("主机配置已变化，请重新读取"))
        }
    }

    /// The built-in and extended records are used to read the strongly typed projections. Then, by freezing the identity, we can find the appropriate implementation for running the system.
    async fn resolve(&self, id: &HostId) -> AppResult<(ResolvedHost, Arc<dyn HostTypeProvider>)> {
        if let Some(host) = self.hosts.load_plugin_host(id).await? {
            let provider = self
                .catalog
                .runtime_provider(&host.provider_id, &host.type_id)?
                .filter(|_| host.is_available())
                .ok_or_else(|| AppError::unsupported("插件主机提供方不可用"))?;
            return Ok((ResolvedHost::Plugin(host), provider));
        }
        let host = if let Some(host) = self.hosts.load_host(id).await? {
            BuiltinHost::Remote(Box::new(host))
        } else if let Some(host) = self.hosts.load_local_host(id).await? {
            BuiltinHost::Local(Box::new(host))
        } else {
            return Err(AppError::not_found("主机不存在"));
        };
        let provider = self
            .catalog
            .runtime_provider("kerminal", host.configuration_type())?
            .ok_or_else(|| AppError::unsupported("内置主机运行提供方不可用"))?;
        Ok((ResolvedHost::Builtin(host), provider))
    }
}

/// Cancel the repeated confirmation at the provider boundary during read-only recheck and operation, to prevent canceled operations from proceeding to the next stage.
fn ensure_host_operation_not_cancelled(cancel: &CancellationToken) -> AppResult<()> {
    if cancel.is_cancelled() {
        Err(AppError::cancelled("插件主机操作已取消"))
    } else {
        Ok(())
    }
}

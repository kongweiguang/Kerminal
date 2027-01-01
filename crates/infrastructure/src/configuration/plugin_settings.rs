//! Isolate the plugin section on the existing CAS configuration. The status file should be placed in the separate plugin data directory.
//! @author kongweiguang

use std::collections::BTreeSet;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    plugin_settings::{PluginSettingsRepository, StoredPluginSettings},
    preferences::ConfigurationRepository,
};
use kerminal_domain::{
    plugins::PluginId,
    preferences::{ConfigDocumentPath, ConfigRevision},
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use toml_edit::{DocumentMut, Item, Table};

use super::ConfigurationStore;

mod state;

/// Only the structure and identities of namespaces are checked; actual fields are verified based on the protocol schema defined in the installed inventory.
pub(super) fn validate_namespaces(source: &str) -> AppResult<()> {
    let root: toml::Value =
        toml::from_str(source).map_err(|_| AppError::configuration_corrupt("插件设置"))?;
    let Some(plugins) = root.get("plugins") else {
        return Ok(());
    };
    let plugins = plugins
        .as_table()
        .ok_or_else(|| AppError::configuration_corrupt("插件设置命名空间"))?;
    for (id, value) in plugins {
        PluginId::parse(id.clone()).map_err(|_| AppError::configuration_corrupt("插件设置身份"))?;
        if !value.is_table() {
            return Err(AppError::configuration_corrupt("插件设置必须是表"));
        }
    }
    Ok(())
}

/// Parses the configuration of the current plugin section, ensuring that the settings of other plugins are not exposed to callers.
fn decode(source: &str, plugin: &PluginId) -> AppResult<Option<Value>> {
    validate_namespaces(source)?;
    let root: toml::Value =
        toml::from_str(source).map_err(|_| AppError::configuration_corrupt("插件设置"))?;
    root.get("plugins")
        .and_then(|plugins| plugins.get(plugin.as_str()))
        .map(|value| {
            serde_json::to_value(value).map_err(|_| AppError::configuration_corrupt("插件设置"))
        })
        .transpose()
}

/// List all valid plugin identities under `[plugins.<id>]` in the read-only enumeration `settings.toml`. These plugins must conform to the table structure requirements.
///
/// After unmounting, only the plugins that have no `plugins/data/<id>` directory remain as residual settings.
///
/// @author kongweiguang
fn list_namespace_ids(source: &str) -> AppResult<BTreeSet<PluginId>> {
    validate_namespaces(source)?;
    let root: toml::Value =
        toml::from_str(source).map_err(|_| AppError::configuration_corrupt("插件设置"))?;
    let Some(plugins) = root.get("plugins").and_then(toml::Value::as_table) else {
        return Ok(BTreeSet::new());
    };
    let mut ids = BTreeSet::new();
    for (raw_id, value) in plugins {
        if value.is_table()
            && let Ok(id) = PluginId::parse(raw_id.clone())
        {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// Keep the original settings and comments intact. Only the entire table of the target plugin will be replaced.
fn patch(
    source: Option<&str>,
    plugin: &PluginId,
    replacement: Option<&Value>,
) -> AppResult<String> {
    let mut document = match source {
        Some(source) => source
            .parse::<DocumentMut>()
            .map_err(|_| AppError::configuration_corrupt("设置"))?,
        None => {
            let mut document = DocumentMut::new();
            document["schema_version"] = toml_edit::value(1);
            document
        }
    };
    if document.get("plugins").is_none() {
        if replacement.is_none() {
            return Ok(document.to_string());
        }
        document["plugins"] = Item::Table(Table::new());
    }
    let plugins = document
        .get_mut("plugins")
        .ok_or_else(|| AppError::configuration_corrupt("插件设置"))?;
    if let Some(inline) = plugins.as_inline_table_mut() {
        *plugins = Item::Table(std::mem::take(inline).into_table());
    }
    let plugins = plugins
        .as_table_mut()
        .ok_or_else(|| AppError::configuration_corrupt("插件设置"))?;
    if let Some(replacement) = replacement {
        if !replacement.is_object() {
            return Err(AppError::invalid("插件设置必须是对象"));
        }
        let projected = toml_edit::ser::to_document(replacement)
            .map_err(|_| AppError::invalid("插件设置不能表示为 TOML"))?;
        plugins.insert(plugin.as_str(), Item::Table(projected.as_table().clone()));
    } else {
        plugins.remove(plugin.as_str());
    }
    Ok(document.to_string())
}

/// Check the cancelation status of the caller before each I/O operation. Do not pretend that it has been canceled after persistent submission.
fn ensure_active(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("插件操作已取消"))
    } else {
        Ok(())
    }
}

#[async_trait]
impl PluginSettingsRepository for ConfigurationStore {
    /// Both the original text and its revisions come from the same existing repository. This avoids the need for additional maintenance of configuration files.
    async fn load(
        &self,
        plugin: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<StoredPluginSettings> {
        ensure_active(&cancellation)?;
        let document = self.read(ConfigDocumentPath::Settings).await?;
        ensure_active(&cancellation)?;
        match document {
            Some(document) => Ok(StoredPluginSettings {
                values: decode(&document.source, plugin)?,
                revision: Some(document.revision),
            }),
            None => Ok(StoredPluginSettings {
                values: None,
                revision: None,
            }),
        }
    }

    /// The dual CAS mechanism ensures that any external changes made in the patch window will also cause conflicts.
    async fn save(
        &self,
        plugin: &PluginId,
        values: Value,
        expected: Option<ConfigRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<ConfigRevision> {
        ensure_active(&cancellation)?;
        let document = self.read(ConfigDocumentPath::Settings).await?;
        if document.as_ref().map(|document| &document.revision) != expected.as_ref() {
            return Err(AppError::conflict("设置已被其它操作修改，请重新读取后保存"));
        }
        let source = patch(
            document.as_ref().map(|document| document.source.as_str()),
            plugin,
            Some(&values),
        )?;
        ensure_active(&cancellation)?;
        self.write(ConfigDocumentPath::Settings, source, expected)
            .await
    }

    /// No files are created when there are no plugins available; commits and deletions only occur when there are no changes to the revision.
    async fn delete(
        &self,
        plugin: &PluginId,
        expected: Option<ConfigRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<Option<ConfigRevision>> {
        ensure_active(&cancellation)?;
        let document = self.read(ConfigDocumentPath::Settings).await?;
        if document.as_ref().map(|document| &document.revision) != expected.as_ref() {
            return Err(AppError::conflict("设置已被其它操作修改，请重新读取后删除"));
        }
        let Some(document) = document else {
            return Ok(None);
        };
        if decode(&document.source, plugin)?.is_none() {
            return Ok(Some(document.revision));
        }
        let source = patch(Some(&document.source), plugin, None)?;
        ensure_active(&cancellation)?;
        self.write(ConfigDocumentPath::Settings, source, expected)
            .await
            .map(Some)
    }

    /// Read-only scan: retrieves the `[plugins.<id>]` key from `settings.toml`; returns an empty collection if the file has not been created yet.
    ///
    /// @author kongweiguang
    async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
        let Some(document) = self.read(ConfigDocumentPath::Settings).await? else {
            return Ok(BTreeSet::new());
        };
        list_namespace_ids(&document.source)
    }
}

//! Frozen resources and static contribution declarations of external plugins; no disk or process lifecycle responsibilities.
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use kerminal_domain::plugins::{PluginId as ExternalPluginId, PluginVersion};
use kerminal_plugin_protocol::{SettingsContribution, ValidatedPackage};
use serde_json::Value;
use thiserror::Error;

use crate::plugins::{
    ContentDescriptor, ContentTypeId, HostTypeDescriptor, HostTypeId, PluginDescriptor, PluginId,
    PluginRegistryBuilder, PluginRegistryError, ToolDescriptor, ToolId,
};

/// Resources are frozen by the background loader before startup; opening views reads memory only, with no file operations.
#[derive(Clone, Debug)]
pub struct PreparedPlugin {
    pub id: ExternalPluginId,
    pub version: PluginVersion,
    pub directory: PathBuf,
    pub package: Arc<ValidatedPackage>,
    pub native_views: BTreeMap<String, Arc<Value>>,
    pub localizations: BTreeMap<String, BTreeMap<String, String>>,
    pub resources: BTreeMap<String, Arc<[u8]>>,
}

/// Manifest errors are distinguished from registry errors so callers can isolate the offending plugin and decide whether to continue startup.
#[derive(Debug, Error)]
pub enum ExternalContributionError {
    #[error("插件身份或版本与安装记录不一致：{0}")]
    IdentityMismatch(String),
    #[error("插件重复：{0}")]
    DuplicatePlugin(String),
    #[error("插件与宿主 API 不兼容：{0}")]
    Incompatible(String),
    #[error("插件 API 范围无效：{0}")]
    InvalidApi(String),
    #[error("插件翻译缺失或为空：{0}")]
    InvalidTranslation(String),
    #[error(transparent)]
    Registry(#[from] PluginRegistryError),
}

/// Command identities are globally qualified; the raw declaration remains available for reading shortcuts and extension fields.
#[derive(Clone, Debug)]
pub struct ExternalCommand {
    pub id: String,
    pub title: String,
    pub declaration: kerminal_plugin_protocol::CommandContribution,
}

/// Data beyond the static registration catalog is retained by the caller, so the registry does not take over UI or command runtimes.
#[derive(Clone, Debug)]
pub struct ExternalDeclarations {
    pub provider: PluginDescriptor,
    pub tools: Vec<ToolDescriptor>,
    pub tabs: Vec<ContentDescriptor>,
    pub host_types: Vec<HostTypeDescriptor>,
    pub settings: Option<SettingsContribution>,
    pub commands: Vec<ExternalCommand>,
}

impl ExternalDeclarations {
    /// All potentially failing descriptors are constructed up front, ensuring an invalid manifest cannot partially pollute the registry.
    pub fn prepare(
        prepared: &PreparedPlugin,
        host_api: &str,
        locale: &str,
    ) -> Result<Self, ExternalContributionError> {
        let manifest = &prepared.package.manifest;
        let plugin_id = prepared.id.as_str();
        if manifest.id != plugin_id || manifest.version != prepared.version.to_string() {
            return Err(ExternalContributionError::IdentityMismatch(
                plugin_id.into(),
            ));
        }
        if !manifest
            .supports_host_api(host_api)
            .map_err(|_| ExternalContributionError::InvalidApi(plugin_id.into()))?
        {
            return Err(ExternalContributionError::Incompatible(plugin_id.into()));
        }
        let provider_id = PluginId::new(plugin_id)?;
        let name = manifest
            .name
            .get(locale)
            .or_else(|| manifest.name.get("en"))
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| ExternalContributionError::InvalidTranslation(plugin_id.into()))?;
        let provider = PluginDescriptor::new(provider_id.clone(), name.clone(), true);
        let mut tools = Vec::new();
        let mut tabs = Vec::new();
        let mut host_types = Vec::new();
        let mut commands = Vec::new();
        for tool in &manifest.contributes.tools {
            let id = ToolId::new(format!("{plugin_id}/{}", tool.id))?;
            tools.push(ToolDescriptor::new(
                id,
                provider_id.clone(),
                localized_title(prepared, locale, &tool.title)?,
                None,
            ));
        }
        for tab in &manifest.contributes.tabs {
            let id = ContentTypeId::new(format!("{plugin_id}/{}", tab.id))?;
            tabs.push(ContentDescriptor::new(
                id,
                provider_id.clone(),
                localized_title(prepared, locale, &tab.title)?,
            ));
        }
        for host in &manifest.contributes.host_types {
            let id = format!("{plugin_id}/{}", host.id);
            host_types.push(HostTypeDescriptor::new(
                HostTypeId::new(&id)?,
                provider_id.clone(),
                id,
                localized_title(prepared, locale, &host.title)?,
                None,
            ));
        }
        for command in &manifest.contributes.commands {
            commands.push(ExternalCommand {
                id: format!("{plugin_id}/{}", command.id),
                title: localized_title(prepared, locale, &command.title)?,
                declaration: command.clone(),
            });
        }
        Ok(Self {
            provider,
            tools,
            tabs,
            host_types,
            settings: manifest.contributes.settings.clone(),
            commands,
        })
    }
}

/// Only complete translation markers are parsed; missing translations for the current language fall back to English explicitly, and plain text is never treated as an expression.
fn localized_title(
    prepared: &PreparedPlugin,
    locale: &str,
    text: &str,
) -> Result<String, ExternalContributionError> {
    let resolved = match text
        .strip_prefix('%')
        .and_then(|value| value.strip_suffix('%'))
    {
        Some(key) if !key.is_empty() => prepared
            .localizations
            .get(locale)
            .and_then(|messages| messages.get(key))
            .filter(|text| !text.trim().is_empty())
            .or_else(|| {
                prepared
                    .localizations
                    .get("en")
                    .and_then(|messages| messages.get(key))
            })
            .map(String::as_str),
        _ => Some(text),
    };
    resolved
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ExternalContributionError::InvalidTranslation(prepared.id.to_string()))
}

/// All plugins complete identity, compatibility, and descriptor checks first, then are appended in one batch, with freeze validating cross-source conflicts.
pub fn register_external_plugins<'a>(
    builder: &mut PluginRegistryBuilder,
    plugins: impl IntoIterator<Item = &'a PreparedPlugin>,
    host_api: &str,
    locale: &str,
) -> Result<Vec<ExternalDeclarations>, ExternalContributionError> {
    let mut identities = BTreeSet::new();
    let mut declarations = Vec::new();
    for plugin in plugins {
        if !identities.insert(plugin.id.clone()) {
            return Err(ExternalContributionError::DuplicatePlugin(
                plugin.id.to_string(),
            ));
        }
        declarations.push(ExternalDeclarations::prepare(plugin, host_api, locale)?);
    }
    for declaration in &declarations {
        builder.register_provider(declaration.provider.clone());
        for tool in &declaration.tools {
            builder.register_tool(tool.clone());
        }
        for tab in &declaration.tabs {
            builder.register_content_type(tab.clone());
        }
        for host in &declaration.host_types {
            builder.register_host_type(host.clone());
        }
    }
    Ok(declarations)
}

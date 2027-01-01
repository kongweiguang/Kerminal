//! Static plugin catalog assembly shared by desktop and offline entries; initializes no runtime services.
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

use kerminal_application::{
    AppError, AppResult,
    connections::host_types::{ExternalHostCodec, HostConfigurationCatalog, HostConfigurationType},
    external_contributions::{ExternalDeclarations, PreparedPlugin, register_external_plugins},
    plugins::{HOST_API_VERSION, PluginRegistry, PluginRegistryBuilder},
};
use kerminal_infrastructure::{
    configuration::host_configuration_catalog,
    data_migration::plugins as plugin_layout,
    plugins::{boot::ProtocolBootValidator, store::PluginStore},
    storage::StorageCoordinator,
};

pub(crate) type PluginCatalogs = (Arc<PluginRegistry>, Arc<HostConfigurationCatalog>);

/// Freeze declarations and codecs before the first config scan so migration, validation, and desktop services use the same rules.
///
/// @author kongweiguang
pub(crate) fn builtin_catalogs() -> AppResult<PluginCatalogs> {
    let plugins = Arc::new(PluginRegistry::builtin()?);
    let hosts = host_configuration_catalog(Vec::new())?;
    validate_host_catalog(&plugins, &hosts)?;
    Ok((plugins, hosts))
}

/// Freeze manifests and codecs together; disabling external plugins keeps static config capability but creates no runtime services.
///
/// @author kongweiguang
pub(crate) fn catalogs_for_plugins(
    plugins: &[Arc<PreparedPlugin>],
    active: &[Arc<PreparedPlugin>],
    locale: &str,
) -> AppResult<PluginCatalogs> {
    catalogs_for_plugins_inner(plugins, active, locale, false)
}

/// Only the acceptance entry may attach host declarations; all sources are still validated and frozen together before the first scan.
pub(crate) fn catalogs_for_plugins_inner(
    plugins: &[Arc<PreparedPlugin>],
    active: &[Arc<PreparedPlugin>],
    locale: &str,
    host_list: bool,
) -> AppResult<PluginCatalogs> {
    let mut builder = PluginRegistryBuilder::new();
    builder
        .register_builtins()
        .map_err(|source| AppError::infrastructure_with_source("注册内置插件贡献失败", source))?;
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    if host_list {
        use kerminal_application::plugins::{
            BUILTIN_PROVIDER_ID, ContentDescriptor, ContentTypeId, PluginId,
        };
        let content = ContentTypeId::new(kerminal_ui::RootView::HOST_LIST_PERFORMANCE_CONTENT_ID)
            .map_err(|source| {
            AppError::infrastructure_with_source("宿主列表贡献身份无效", source)
        })?;
        let provider = PluginId::new(BUILTIN_PROVIDER_ID)
            .map_err(|source| AppError::infrastructure_with_source("宿主来源身份无效", source))?;
        builder.register_content_type(ContentDescriptor::new(
            content,
            provider,
            "Host list acceptance",
        ));
    }
    #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
    let _ = host_list;
    register_external_plugins(
        &mut builder,
        active.iter().map(Arc::as_ref),
        // Catalog assembly and startup validation must use the same host contract version; reference the application authoritative constant
        // rather than a local literal, since the desktop main and headless MCP compile entries share the same source,
        // and a single source ensures migration and desktop see consistent plugin compatibility decisions.
        HOST_API_VERSION,
        locale,
    )
    .map_err(|source| AppError::infrastructure_with_source("注册外部插件贡献失败", source))?;
    for plugin in plugins
        .iter()
        .filter(|plugin| !active.iter().any(|enabled| enabled.id == plugin.id))
    {
        let mut declaration = ExternalDeclarations::prepare(plugin, HOST_API_VERSION, locale)
            .map_err(|source| {
                AppError::infrastructure_with_source("读取静态插件声明失败", source)
            })?;
        declaration.provider.default_enabled = false;
        builder.register_provider(declaration.provider);
        for host in declaration.host_types {
            builder.register_host_type(host);
        }
    }
    let registry = Arc::new(
        builder
            .freeze()
            .map_err(|source| AppError::infrastructure_with_source("冻结插件贡献失败", source))?,
    );
    let mut types = Vec::new();
    for plugin in plugins {
        for host in &plugin.package.manifest.contributes.host_types {
            let schema = plugin
                .package
                .configuration_schemas
                .get(&host.schema)
                .ok_or_else(|| AppError::invalid("插件主机 schema 缺失"))?;
            types.push(HostConfigurationType::new(
                plugin.id.as_str(),
                format!("{}/{}", plugin.id.as_str(), host.id),
                Arc::new(ExternalHostCodec::new(schema.clone(), plugin.id.as_str())?),
            )?);
        }
    }
    let hosts = host_configuration_catalog(types)?;
    validate_host_catalog(&registry, &hosts)?;
    Ok((registry, hosts))
}

/// Read-only frozen catalog before migration: current layout uses a static read-only snapshot; fresh, downgraded, or any external plugin read failure
/// falls back to the built-in catalog, ensuring precheck and startup are not dragged down by external plugin issues while never writing to the data root.
///
/// Phase 2 removed schema 1 layout migration; the read-only static snapshot can directly parse `schema = 2/3` state compatibly,
/// without writing to disk or changing the user directory.
///
/// @author kongweiguang
pub(crate) fn migration_catalogs(root: &Path) -> AppResult<PluginCatalogs> {
    let absolute = match absolute_root(root) {
        Ok(absolute) => absolute,
        Err(error) => {
            tracing::warn!(
                event = "PLUGIN_CATALOGS_FALLBACK",
                code = error.public_code().as_str(),
                reason = "root_unavailable",
                "迁移插件目录解析根失败，退回内置目录"
            );
            return builtin_catalogs();
        }
    };
    let inspection = match plugin_layout::inspect(&absolute) {
        Ok(inspection) => inspection,
        Err(error) => {
            tracing::warn!(
                event = "PLUGIN_CATALOGS_FALLBACK",
                code = error.public_code().as_str(),
                reason = "layout_inspection_failed",
                "迁移插件布局预检失败，退回内置目录"
            );
            return builtin_catalogs();
        }
    };
    if inspection.requires_builtin_only()
        || !matches!(inspection.class, plugin_layout::PluginLayoutClass::Current)
    {
        if inspection.requires_builtin_only() {
            tracing::warn!(
                event = "PLUGIN_CATALOGS_FALLBACK",
                reason = "builtin_only_protected",
                "插件布局受保护，迁移目录退回内置模式"
            );
        }
        return builtin_catalogs();
    }
    match offline_catalogs(&absolute) {
        Ok(catalogs) => Ok(catalogs),
        Err(error) => {
            tracing::warn!(
                event = "PLUGIN_CATALOGS_FALLBACK",
                code = error.public_code().as_str(),
                reason = "external_plugin_load_failed",
                "外部插件静态声明读取失败，退回内置目录"
            );
            builtin_catalogs()
        }
    }
}

/// Relative roots resolve against the calling process's current directory; this only resolves paths and creates no directory or lock.
fn absolute_root(root: &Path) -> AppResult<std::path::PathBuf> {
    if root.is_absolute() {
        Ok(root.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|source| AppError::infrastructure_with_source("解析配置根失败", source))?
            .join(root))
    }
}

/// Read only the currently effective package and recheck state; relative paths resolve against the calling process's current directory without creating directories.
pub(crate) fn offline_catalogs(root: &Path) -> AppResult<PluginCatalogs> {
    let absolute = absolute_root(root)?;
    let store = PluginStore::new(StorageCoordinator::new(absolute))
        .map_err(|source| AppError::infrastructure_with_source("读取插件存储失败", source))?;
    let platform = kerminal_plugin_protocol::Platform::current()
        .ok_or_else(|| AppError::unsupported("当前平台不支持独立插件"))?;
    let (plugins, _) = store
        .read_static_plugins(&ProtocolBootValidator {
            // Offline reads use the same authoritative host contract as online startup; new plugins declaring `>=1.1.0`
            // are also visible in the offline catalog; the old 1.0 literal would cause the same plugin to be judged differently across entries.
            host_api: HOST_API_VERSION.into(),
            platform,
        })
        .map_err(|source| AppError::infrastructure_with_source("读取插件静态快照失败", source))?;
    if plugins.is_empty() {
        return builtin_catalogs();
    }
    catalogs_for_plugins(
        &plugins
            .into_iter()
            .map(|plugin| Arc::new(plugin.manifest))
            .collect::<Vec<_>>(),
        &[],
        "en",
    )
}

/// Accept only declarations and codecs that correspond both ways, avoiding orphaned or wrong providers discovered after scanning.
///
/// @author kongweiguang
pub(crate) fn validate_host_catalog(
    plugins: &PluginRegistry,
    hosts: &HostConfigurationCatalog,
) -> AppResult<()> {
    for entry in plugins.host_types() {
        if hosts
            .get(entry.provider.as_str(), &entry.configuration_type)
            .is_none()
        {
            return Err(AppError::invalid("主机插件声明缺少对应配置 codec"));
        }
    }
    for entry in hosts.iter() {
        if plugins
            .host_type_for_configuration(&entry.provider_id, &entry.type_id)
            .is_none()
        {
            return Err(AppError::invalid("主机配置 codec 缺少对应插件声明"));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/support/plugin_catalogs_unit.rs"]
mod tests;

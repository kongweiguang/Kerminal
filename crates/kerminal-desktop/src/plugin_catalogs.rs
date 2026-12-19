//! 桌面与离线入口共享的静态插件目录装配，不初始化运行服务。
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

/// 首次配置扫描前冻结声明和 codec，确保迁移、校验与桌面服务使用相同规则。
///
/// @author kongweiguang
pub(crate) fn builtin_catalogs() -> AppResult<PluginCatalogs> {
    let plugins = Arc::new(PluginRegistry::builtin()?);
    let hosts = host_configuration_catalog(Vec::new())?;
    validate_host_catalog(&plugins, &hosts)?;
    Ok((plugins, hosts))
}

/// 清单和 codec 同时冻结，禁用外部插件保留静态配置能力但不创建运行服务。
///
/// @author kongweiguang
pub(crate) fn catalogs_for_plugins(
    plugins: &[Arc<PreparedPlugin>],
    active: &[Arc<PreparedPlugin>],
    locale: &str,
) -> AppResult<PluginCatalogs> {
    catalogs_for_plugins_inner(plugins, active, locale, false)
}

/// 只有验收入口能附加宿主声明，所有来源仍在首次扫描前共同校验和冻结。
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
        // 目录装配与启动校验必须用同一宿主契约版本；引用 application 权威常量
        // 而非本地字面量，本文件同时被主程序和 kerminal-migrate 两个编译入口引入，
        // 单一来源才能保证迁移入口与桌面看到的插件兼容判定一致。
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

/// 迁移前只读冻结目录：当前布局走静态只读快照；全新、降级或任何外部插件读取失败
/// 都退回内置目录，保证预检与启动不被外部插件问题拖垮，同时绝不写入数据根。
///
/// 阶段 2 已移除 schema 1 布局迁移；只读静态快照可直接兼容解析 `schema = 2/3` 状态，
/// 不写盘也不改变用户目录。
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

/// 相对根按调用进程当前目录解释；只做路径解析，不创建目录或锁。
fn absolute_root(root: &Path) -> AppResult<std::path::PathBuf> {
    if root.is_absolute() {
        Ok(root.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|source| AppError::infrastructure_with_source("解析配置根失败", source))?
            .join(root))
    }
}

/// 只读取当前生效包并复核状态；相对路径按调用进程当前目录解释，不创建目录。
#[allow(dead_code)] // 仅主程序与迁移入口使用，无头 MCP 使用带内置开关的只读快照。
pub(crate) fn offline_catalogs(root: &Path) -> AppResult<PluginCatalogs> {
    let absolute = absolute_root(root)?;
    let store = PluginStore::new(StorageCoordinator::new(absolute))
        .map_err(|source| AppError::infrastructure_with_source("读取插件存储失败", source))?;
    let platform = kerminal_plugin_protocol::Platform::current()
        .ok_or_else(|| AppError::unsupported("当前平台不支持独立插件"))?;
    let (plugins, _) = store
        .read_static_plugins(&ProtocolBootValidator {
            // 离线读取沿用与在线启动相同的权威宿主契约；声明 `>=1.1.0` 的新插件
            // 在离线目录同样可见，旧 1.0 字面量会让同一插件在两个入口出现判定漂移。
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

/// 无窗口运行态只读冻结插件目录：加载内置目录与已生效外部主机声明，
/// 绝不写入桌面启动事务、boot_phase 或崩溃安全模式状态。
///
/// @author kongweiguang
#[allow(dead_code)] // 由无窗口 kerminal-mcp 二进制调用，桌面主程序沿用 StartupPlugins 事务路径。
pub(crate) fn readonly_runtime_catalogs(
    storage: StorageCoordinator,
    locale: &str,
) -> AppResult<PluginCatalogs> {
    let absolute = absolute_root(storage.root())?;
    let store = PluginStore::new(if storage.root().is_absolute() {
        storage
    } else {
        StorageCoordinator::new(absolute)
    })
    .map_err(|source| AppError::infrastructure_with_source("读取插件存储失败", source))?;
    let platform = kerminal_plugin_protocol::Platform::current()
        .ok_or_else(|| AppError::unsupported("当前平台不支持独立插件"))?;
    let snapshot = store
        .read_static_catalog(&ProtocolBootValidator {
            host_api: HOST_API_VERSION.into(),
            platform,
        })
        .map_err(|source| AppError::infrastructure_with_source("读取插件只读快照失败", source))?;
    let all_plugins = snapshot
        .plugins
        .iter()
        .map(|plugin| Arc::new(plugin.manifest.clone()))
        .collect::<Vec<_>>();
    // 无窗口 MCP 只加载静态主机 codec 与内置目录，不拉起外部插件 sidecar。
    catalogs_for_plugins(&all_plugins, &[], locale)
}

/// 只接受双向对应的声明和 codec，避免扫描后才发现孤立或错误提供方。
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

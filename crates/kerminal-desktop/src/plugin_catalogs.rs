//! Desktop facade over shared static plugin catalog assembly, injecting optional desktop acceptance content types without coupling `kerminal-storage` to `kerminal-ui`.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{AppResult, external_contributions::PreparedPlugin};

pub(crate) use kerminal_storage::plugin_catalogs::{
    PluginCatalogs, builtin_catalogs, offline_catalogs, validate_host_catalog,
};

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

/// Only the desktop acceptance entry may attach host-list UI declarations; all sources are validated and frozen together through `kerminal-storage`.
///
/// @author kongweiguang
pub(crate) fn catalogs_for_plugins_inner(
    plugins: &[Arc<PreparedPlugin>],
    active: &[Arc<PreparedPlugin>],
    locale: &str,
    host_list: bool,
) -> AppResult<PluginCatalogs> {
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    let extra_content = if host_list {
        use kerminal_application::{
            AppError,
            plugins::{BUILTIN_PROVIDER_ID, ContentDescriptor, ContentTypeId, PluginId},
        };
        let content = ContentTypeId::new(kerminal_ui::RootView::HOST_LIST_PERFORMANCE_CONTENT_ID)
            .map_err(|source| {
            AppError::infrastructure_with_source("宿主列表贡献身份无效", source)
        })?;
        let provider = PluginId::new(BUILTIN_PROVIDER_ID)
            .map_err(|source| AppError::infrastructure_with_source("宿主来源身份无效", source))?;
        Some(ContentDescriptor::new(
            content,
            provider,
            "Host list acceptance",
        ))
    } else {
        None
    };
    #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
    let extra_content = {
        let _ = host_list;
        None
    };
    kerminal_storage::plugin_catalogs::catalogs_for_plugins_with_extra(
        plugins,
        active,
        locale,
        extra_content,
    )
}

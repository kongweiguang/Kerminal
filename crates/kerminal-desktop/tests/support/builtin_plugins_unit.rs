//! Pre-startup consistency tests between desktop static manifests and actual codecs.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{App, Window};
use kerminal_application::{
    AppError, AppResult, connections::host_types::HostConfigurationCatalog, plugins::PluginRegistry,
};
use kerminal_infrastructure::configuration::host_configuration_catalog;
use kerminal_ui::plugins::{
    content::{ContentFactory, ContentInstance, ContentKind, ContentSavedState, ContentScope},
    tools::{ToolContext, ToolFactory, ToolInstance, ToolPresentation, ToolScope},
};

use super::{validate_content_factories, validate_tool_factories};
use crate::plugin_catalogs::{builtin_catalogs, validate_host_catalog};

struct FixtureFactory(&'static str);

impl ContentFactory for FixtureFactory {
    /// Return fixed test identity so this check does not depend on real windows or network resources.
    ///
    /// @author kongweiguang
    fn content_id(&self) -> &str {
        self.0
    }

    /// Validation tests create no instances; scoped capability is unrelated to identity checks.
    ///
    /// @author kongweiguang
    fn supports(&self, _kind: ContentKind) -> bool {
        true
    }

    /// This fixture only verifies assembly gates; unexpected calls error explicitly instead of faking an instance.
    ///
    /// @author kongweiguang
    fn create(
        &self,
        _scope: &ContentScope,
        _state: Option<&ContentSavedState>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        Err(AppError::unsupported("测试工厂不创建视图"))
    }
}

struct FixtureToolFactory(&'static str);

impl ToolFactory for FixtureToolFactory {
    /// Assembly tests only need stable identity and create no windows or resources.
    ///
    /// @author kongweiguang
    fn tool_id(&self) -> &str {
        self.0
    }

    /// Display metadata and identity checks are orthogonal; this value only satisfies the real factory contract.
    ///
    /// @author kongweiguang
    fn presentation(&self) -> ToolPresentation {
        ToolPresentation::new("Fixture", "Fixture", gpui_kit::assets::IconName::Puzzle)
    }

    /// Use window scope to avoid tests depending on active tabs.
    ///
    /// @author kongweiguang
    fn scope(&self) -> ToolScope {
        ToolScope::Window
    }

    /// Fail explicitly if a test accidentally creates a view, avoiding treating an empty view as success.
    ///
    /// @author kongweiguang
    fn create(
        &self,
        _: &ToolContext,
        _: &mut Window,
        _: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>> {
        Err(AppError::unsupported("测试工厂不创建视图"))
    }
}

/// Declared extensions accept a factory only once; unknown identities and built-in tools cannot be overridden by extensions.
///
/// @author kongweiguang
#[test]
fn tool_factories_must_match_unique_extension_declarations() {
    use kerminal_application::plugins::{
        PluginDescriptor, PluginId, PluginRegistryBuilder, ToolDescriptor, ToolId,
    };
    let provider = PluginId::new("test.provider").unwrap();
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().unwrap();
    builder.register_provider(PluginDescriptor::new(provider.clone(), "Test", true));
    builder.register_tool(ToolDescriptor::new(
        ToolId::new("test.tool").unwrap(),
        provider,
        "Test",
        None,
    ));
    let plugins = builder.freeze().unwrap();
    let tool: Arc<dyn ToolFactory> = Arc::new(FixtureToolFactory("test.tool"));
    assert!(validate_tool_factories(&plugins, std::slice::from_ref(&tool)).is_ok());
    assert!(validate_tool_factories(&plugins, &[tool.clone(), tool]).is_err());
    assert!(
        validate_tool_factories(&plugins, &[Arc::new(FixtureToolFactory("test.missing"))]).is_err()
    );
    assert!(validate_tool_factories(&plugins, &[Arc::new(FixtureToolFactory("sftp"))]).is_err());
}

/// All production built-in descriptors must point to actual built-in codecs.
///
/// @author kongweiguang
#[test]
fn builtin_catalogs_match_both_directions() {
    let (plugins, hosts) = builtin_catalogs().expect("builtins have matching codecs");
    assert_eq!(plugins.host_types().len(), hosts.iter().count());
}

/// Refuse to enter scanning when any declared codec is missing, rather than discovering unavailability at runtime.
///
/// @author kongweiguang
#[test]
fn rejects_declared_host_without_codec() {
    let plugins = PluginRegistry::builtin().expect("valid builtins");
    assert!(validate_host_catalog(&plugins, &HostConfigurationCatalog::default()).is_err());
}

/// Undeclared extension codecs cannot bypass plugin identity checks to enter config scanning.
///
/// @author kongweiguang
#[test]
fn rejects_codec_without_declared_host() {
    let plugins = PluginRegistry::empty();
    let hosts = host_configuration_catalog(Vec::new()).expect("valid codecs");
    assert!(validate_host_catalog(&plugins, &hosts).is_err());
}

/// Declared identities may assemble once; missing declarations or duplicate factories are rejected at startup.
///
/// @author kongweiguang
#[test]
fn content_factories_must_match_unique_declarations() {
    let plugins = PluginRegistry::builtin().expect("valid builtins");
    let factory: Arc<dyn ContentFactory> = Arc::new(FixtureFactory("terminal"));
    assert!(validate_content_factories(&plugins, std::slice::from_ref(&factory)).is_ok());
    assert!(validate_content_factories(&plugins, &[factory.clone(), factory]).is_err());
    let missing: Arc<dyn ContentFactory> = Arc::new(FixtureFactory("test.missing"));
    assert!(validate_content_factories(&plugins, &[missing]).is_err());
}

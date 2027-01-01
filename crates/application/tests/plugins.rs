//! The pure data contract of the plugin directory; runtime and native views are covered by their respective tests.
//!
//! @author kongweiguang

use kerminal_application::plugins::{
    BUILTIN_PROVIDER_ID, ContentDescriptor, ContentTypeId, HostTypeDescriptor, HostTypeId,
    PluginDescriptor, PluginId, PluginRegistry, PluginRegistryBuilder, PluginRegistryError,
    PluginSource, ToolDescriptor, ToolId,
};

/// Use the same testing plugin to generate three types of contributions. Avoid sharing common product implementations or using shared testing environments during production testing.
///
/// @author kongweiguang
fn fixture() -> (
    PluginDescriptor,
    HostTypeDescriptor,
    ContentDescriptor,
    ToolDescriptor,
) {
    let provider = PluginDescriptor::new(
        PluginId::new("test.provider").expect("valid provider id"),
        "Test provider",
        true,
    );
    let content = ContentDescriptor::new(
        ContentTypeId::new("test.content").expect("valid content id"),
        provider.id.clone(),
        "Content",
    );
    let host = HostTypeDescriptor::new(
        HostTypeId::new("test.host").expect("valid host id"),
        provider.id.clone(),
        "test.host",
        "Host",
        Some(content.id.clone()),
    );
    let tool = ToolDescriptor::new(
        ToolId::new("test.tool").expect("valid tool id"),
        provider.id.clone(),
        "Tool",
        Some(content.id.clone()),
    );
    (provider, host, content, tool)
}

/// Contributions can be declared by the contributor itself. After freezing, they can be queried based on their stable identity, and three types of references can be identified.
///
/// @author kongweiguang
#[test]
fn freezes_cross_contribution_test_plugin() {
    let (provider, host, content, tool) = fixture();
    let mut builder = PluginRegistryBuilder::new();
    builder
        .register_builtins()
        .expect("valid builtin declarations");
    builder.register_host_type(host.clone());
    builder.register_tool(tool.clone());
    builder.register_content_type(content.clone());
    builder.register_provider(provider.clone());
    let registry = builder.freeze().expect("valid registry");
    assert_eq!(registry.provider("test.provider"), Some(&provider));
    assert_eq!(registry.host_type("test.host"), Some(&host));
    assert_eq!(
        registry.host_type_for_configuration("test.provider", "test.host"),
        Some(&host)
    );
    assert!(
        registry
            .host_type_for_configuration("other.provider", "test.host")
            .is_none()
    );
    assert_eq!(registry.content_type("test.content"), Some(&content));
    assert_eq!(registry.tool("test.tool"), Some(&tool));
    assert!(registry.tool("missing").is_none());
    assert!(
        registry
            .host_type_for_configuration("kerminal", "ssh")
            .is_some()
    );
}

/// The identity is unique across all types of contributions and providers, eliminating any potential for ambiguity when referring to different directories.
///
/// @author kongweiguang
#[test]
fn rejects_duplicate_ids_across_contribution_types() {
    let (provider, host, _, mut tool) = fixture();
    tool.id = ToolId::new(host.id.as_str()).expect("valid duplicate id");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_provider(provider);
    builder.register_host_type(host);
    builder.register_tool(tool);
    assert!(
        matches!(builder.freeze(), Err(PluginRegistryError::DuplicateId(id)) if id == "test.host")
    );
}

/// The provider and the contributor share the same identity space, thereby avoiding any confusion between the source identity and the view identity.
///
/// @author kongweiguang
#[test]
fn rejects_provider_id_reused_by_contribution() {
    let (provider, _, mut content, _) = fixture();
    content.id = ContentTypeId::new(provider.id.as_str()).expect("valid duplicate id");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_provider(provider);
    builder.register_content_type(content);
    assert!(
        matches!(builder.freeze(), Err(PluginRegistryError::DuplicateId(id)) if id == "test.provider")
    );
}

/// Even if the contribution IDs are different, two hosts cannot cover the same disk configuration type.
///
/// @author kongweiguang
#[test]
fn rejects_duplicate_host_configuration_types() {
    let (provider, mut host, _, _) = fixture();
    host.content_type = None;
    let mut other = host.clone();
    other.id = HostTypeId::new("test.other-host").expect("valid host id");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_provider(provider);
    builder.register_host_type(host);
    builder.register_host_type(other);
    assert!(
        matches!(builder.freeze(), Err(PluginRegistryError::DuplicateId(id)) if id == "test.host")
    );
}

/// Conduct thorough checks on sources before freezing them, to prevent isolated contributions from being included in configuration scans or interface assemblies.
///
/// @author kongweiguang
#[test]
fn rejects_missing_provider() {
    let (_, _, mut content, _) = fixture();
    content.provider = PluginId::new("test.missing").expect("valid provider id");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_content_type(content);
    assert!(
        matches!(builder.freeze(), Err(PluginRegistryError::MissingProvider { contribution, provider }) if contribution == "test.content" && provider == "test.missing")
    );
}

/// References to non-existent contents must be explicitly rejected. No host or tools can be used to replace those references.
///
/// @author kongweiguang
#[test]
fn rejects_missing_content_reference() {
    let (provider, host, _, _) = fixture();
    let mut builder = PluginRegistryBuilder::new();
    builder.register_provider(provider);
    builder.register_host_type(host);
    assert!(
        matches!(builder.freeze(), Err(PluginRegistryError::MissingContent { contribution, content }) if contribution == "test.host" && content == "test.content")
    );
}

/// Rejection cannot stabilize the identity of a persistent key; it is necessary to ensure that all types use consistent validation mechanisms.
///
/// @author kongweiguang
#[test]
fn rejects_invalid_ids_and_empty_names() {
    for value in [
        "",
        " bad",
        "bad ",
        ".bad",
        "vendor/part",
        "/part",
        "vendor/",
        "vendor.plugin//part",
        "vendor.plugin/part/extra",
        "主机",
    ] {
        assert!(PluginId::new(value).is_err(), "provider: {value}");
        assert!(HostTypeId::new(value).is_err(), "host: {value}");
        assert!(ContentTypeId::new(value).is_err(), "content: {value}");
        assert!(ToolId::new(value).is_err(), "tool: {value}");
    }
    for value in ["vendor.plugin/panel", "vendor.plugin-/panel"] {
        assert_eq!(
            HostTypeId::new(value).expect("namespaced host").as_str(),
            value
        );
        assert_eq!(ToolId::new(value).expect("namespaced tool").as_str(), value);
    }
    let (mut provider, _, _, _) = fixture();
    provider.name = " ".into();
    let mut builder = PluginRegistryBuilder::new();
    builder.register_provider(provider);
    assert!(
        matches!(builder.freeze(), Err(PluginRegistryError::EmptyName(id)) if id == "test.provider")
    );
}

/// The built-in directory for production purposes retains a unique `kerminal` identifier for the provider, along with static registration of core components/hosts/tools. Empty directories are used for testing scenarios where no plugins are required.
///
/// @author kongweiguang
#[test]
fn builtin_registry_covers_existing_configuration_keys() {
    let registry = PluginRegistry::builtin().expect("valid builtins");
    assert_eq!(registry.providers().len(), 1);
    let builtin = registry
        .provider(BUILTIN_PROVIDER_ID)
        .expect("sole builtin provider kerminal");
    assert_eq!(builtin.source, PluginSource::Builtin);
    assert!(builtin.default_enabled);
    assert!(!builtin.can_disable);
    assert!(registry.is_enabled(BUILTIN_PROVIDER_ID));

    for id in [
        "terminal",
        "files",
        "editor",
        "preferences",
        "commands",
        "connections",
        "agents",
        "sftpTransfer",
        "rdpSession",
        "workspaceFile",
    ] {
        let content = registry.content_type(id).expect("builtin content type");
        assert_eq!(content.provider.as_str(), BUILTIN_PROVIDER_ID);
        assert!(registry.content_type_enabled(id));
    }
    for kind in ["local", "ssh", "sftp", "telnet", "serial", "rdp"] {
        assert!(
            registry
                .host_type_for_configuration(BUILTIN_PROVIDER_ID, kind)
                .is_some()
        );
        assert!(registry.host_type_enabled(kind));
    }
    for id in [
        "agentLauncher",
        "sftp",
        "snippets",
        "tmux",
        "ports",
        "system",
        "logs",
        "containers",
        "context",
    ] {
        let tool = registry.tool(id).expect("builtin tool");
        assert_eq!(tool.provider.as_str(), BUILTIN_PROVIDER_ID);
        assert!(registry.tool_enabled(id));
    }
    assert!(PluginRegistry::default().providers().is_empty());
}

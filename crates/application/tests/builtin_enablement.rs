//! The only built-in provider `kerminal` has a contract with external plugins for starting and stopping operations; it does not launch the desktop or run any services.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use kerminal_application::plugins::{
    BUILTIN_PROVIDER_ID, ContentDescriptor, ContentTypeId, HostTypeDescriptor, HostTypeId,
    PluginDescriptor, PluginId, PluginRegistry, PluginRegistryBuilder, PluginSource,
    ToolDescriptor, ToolId, is_reserved_plugin_id,
};

/// Created an external plugin whose state is determined by default values. Verified that declarations of retention are separated from considerations related to availability.
///
/// @author kongweiguang
fn external_registry(default_enabled: bool) -> PluginRegistry {
    let provider = PluginDescriptor::new(
        PluginId::new("test.provider").expect("valid provider"),
        "Test provider",
        default_enabled,
    );
    let content = ContentDescriptor::new(
        ContentTypeId::new("test.content").expect("valid content"),
        provider.id.clone(),
        "Content",
    );
    let host = HostTypeDescriptor::new(
        HostTypeId::new("test.host").expect("valid host"),
        provider.id.clone(),
        "test.host",
        "Host",
        Some(content.id.clone()),
    );
    let tool = ToolDescriptor::new(
        ToolId::new("test.tool").expect("valid tool"),
        provider.id.clone(),
        "Tool",
        Some(content.id.clone()),
    );
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("valid builtins");
    builder.register_provider(provider);
    builder.register_host_type(host);
    builder.register_content_type(content);
    builder.register_tool(tool);
    builder.freeze().expect("valid registry")
}

/// The only provider officially supported is `kerminal`. There are 10 types of content, 6 types of hosts, and 9 tools available for use. These tools are registered statically and cannot be disabled.
///
/// @author kongweiguang
#[test]
fn builtin_provider_owns_all_core_contributions() {
    assert!(is_reserved_plugin_id(BUILTIN_PROVIDER_ID));
    assert!(is_reserved_plugin_id("kerminal.ssh"));
    assert!(!is_reserved_plugin_id("acme.notes"));

    let registry = PluginRegistry::builtin().expect("valid builtins");
    assert_eq!(registry.providers().len(), 1);
    let builtin = registry
        .plugin(BUILTIN_PROVIDER_ID)
        .expect("sole builtin provider");
    assert_eq!(builtin.source, PluginSource::Builtin);
    assert!(builtin.default_enabled);
    assert!(!builtin.can_disable);
    assert!(registry.is_enabled(BUILTIN_PROVIDER_ID));

    let expected_content = [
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
    ];
    let expected_hosts = ["local", "ssh", "sftp", "telnet", "serial", "rdp"];
    let expected_tools = [
        "agentLauncher",
        "sftp",
        "snippets",
        "tmux",
        "ports",
        "system",
        "logs",
        "containers",
        "context",
    ];

    for content in registry.content_types() {
        assert_eq!(content.provider.as_str(), BUILTIN_PROVIDER_ID);
        assert!(registry.content_type_enabled(content.id.as_str()));
    }
    for host in registry.host_types() {
        assert_eq!(host.provider.as_str(), BUILTIN_PROVIDER_ID);
        assert!(registry.host_type_enabled(&host.configuration_type));
        assert!(registry.host_type_enabled_for(BUILTIN_PROVIDER_ID, &host.configuration_type));
    }
    for tool in registry.tools() {
        assert_eq!(tool.provider.as_str(), BUILTIN_PROVIDER_ID);
        assert!(registry.tool_enabled(tool.id.as_str()));
    }

    let contents = registry
        .content_types()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(contents, expected_content.into_iter().collect());
    let hosts = registry
        .host_types()
        .iter()
        .map(|entry| entry.configuration_type.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(hosts, expected_hosts.into_iter().collect());
    let tools = registry
        .tools()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(tools, expected_tools.into_iter().collect());

    assert_eq!(
        registry
            .host_type_for_configuration(BUILTIN_PROVIDER_ID, "rdp")
            .and_then(|host| host.content_type.as_ref())
            .map(ContentTypeId::as_str),
        Some("rdpSession")
    );
    assert!(!registry.is_enabled("missing"));
    assert!(!registry.content_type_enabled("missing"));
    assert!(!registry.tool_enabled("missing"));
    assert!(!registry.host_type_enabled("missing"));
    assert!(!registry.host_type_enabled_for(BUILTIN_PROVIDER_ID, "missing"));
}

/// External plugins remain fully registered even when disabled by default. Enabling them only changes the available views, without re-establishing any credentials.
///
/// @author kongweiguang
#[test]
fn external_provider_enablement_follows_default_without_dropping_declarations() {
    let disabled = external_registry(false);
    assert_eq!(
        disabled.plugin("test.provider").map(|entry| entry.source),
        Some(PluginSource::External)
    );
    assert!(!disabled.is_enabled("test.provider"));
    assert!(!disabled.content_type_enabled("test.content"));
    assert!(disabled.content_type("test.content").is_some());
    assert!(!disabled.tool_enabled("test.tool"));
    assert!(disabled.tool("test.tool").is_some());
    assert!(!disabled.host_type_enabled("test.host"));
    assert!(
        disabled
            .host_type_for_configuration("test.provider", "test.host")
            .is_some()
    );
    assert!(disabled.is_enabled(BUILTIN_PROVIDER_ID));
    assert!(disabled.tool_enabled("context"));

    let enabled = external_registry(true);
    assert!(enabled.is_enabled("test.provider"));
    assert!(enabled.content_type_enabled("test.content"));
    assert!(enabled.tool_enabled("test.tool"));
    assert!(enabled.host_type_enabled("test.host"));
    assert!(enabled.host_type_enabled_for("test.provider", "test.host"));
}

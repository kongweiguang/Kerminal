//! The built-in contribution statements compiled along with the application will maintain a stable mapping to existing configuration keys and UI entries.
//!
//! @author kongweiguang

use super::{
    BUILTIN_PROVIDER_ID, ContentDescriptor, ContentTypeId, HostTypeDescriptor, HostTypeId,
    PluginDescriptor, PluginId, PluginRegistryBuilder, PluginRegistryError, ToolDescriptor, ToolId,
};

/// These statements describe only the existing implementations. Services, codecs, and GPUI
/// factories are managed by their respective component roots. The only built-in provider is
/// `kerminal`, which remains consistent with the existing host file mappings and tool/content
/// identities.
///
/// @author kongweiguang
pub(super) fn register(builder: &mut PluginRegistryBuilder) -> Result<(), PluginRegistryError> {
    let provider = PluginId::new(BUILTIN_PROVIDER_ID)?;
    builder.register_provider(PluginDescriptor::builtin(
        provider.clone(),
        "Kerminal",
        false,
    ));

    for (id, name) in [
        ("terminal", "Terminal"),
        ("files", "Files"),
        ("editor", "Editor"),
        ("preferences", "Preferences"),
        ("commands", "Commands"),
        ("connections", "Connections"),
        ("agents", "Agents"),
        ("sftpTransfer", "SFTP transfer"),
        ("rdpSession", "Remote Desktop"),
        ("workspaceFile", "Workspace file"),
    ] {
        builder.register_content_type(ContentDescriptor::new(
            ContentTypeId::new(id)?,
            provider.clone(),
            name,
        ));
    }

    for (kind, name, content) in [
        ("local", "Local", Some("terminal")),
        ("ssh", "SSH", Some("terminal")),
        ("sftp", "SFTP", Some("files")),
        ("telnet", "Telnet", Some("terminal")),
        ("serial", "Serial", Some("terminal")),
        ("rdp", "RDP", Some("rdpSession")),
    ] {
        builder.register_host_type(HostTypeDescriptor::new(
            HostTypeId::new(format!("host.{kind}"))?,
            provider.clone(),
            kind,
            name,
            content.map(ContentTypeId::new).transpose()?,
        ));
    }

    for (id, name) in [
        ("agentLauncher", "Agent"),
        ("sftp", "SFTP"),
        ("snippets", "Snippets"),
        ("tmux", "tmux"),
        ("ports", "Port forwarding"),
        ("system", "System"),
        ("logs", "Logs"),
        ("containers", "Containers"),
        ("context", "Context"),
    ] {
        builder.register_tool(ToolDescriptor::new(
            ToolId::new(id)?,
            provider.clone(),
            name,
            None,
        ));
    }
    Ok(())
}

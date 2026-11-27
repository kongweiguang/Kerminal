//! 随应用编译的内置贡献声明，与现有配置键和 UI 入口保持稳定映射。
//!
//! @author kongweiguang

use super::{
    BUILTIN_PROVIDER_ID, ContentDescriptor, ContentTypeId, HostTypeDescriptor, HostTypeId,
    PluginDescriptor, PluginId, PluginRegistryBuilder, PluginRegistryError, ToolDescriptor, ToolId,
};

/// 这些声明只描述已有实现；服务、codec 和 GPUI 工厂分别由组合根装配。
/// 唯一内置提供方为 `kerminal`，与现有主机文件持久键及工具/内容身份保持一致。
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

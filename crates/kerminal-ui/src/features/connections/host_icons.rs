//! The definitions for host type and connection protocol icons are shared among various elements such as new/edit protocols, host trees, drag-and-drop preview functions, and operation menus.
//!
//! @author kongweiguang

use gpui_kit::{assets::IconName, component::Icon};
use kerminal_core::model::connections::RemoteProtocol;

/// The host icon provides semantic coverage for all built-in remote protocols, as well as for local hosts and external plugin hosts. This ensures that various pages are organized in a coherent manner, without any scattered mappings between different elements.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostIconKind {
    Remote(RemoteProtocol),
    Local,
    Plugin,
}

/// Returns the unique Lucide linear icon corresponding to the host type. All built-in and plugin host types do not overlap with each other, and are semantically separate from container icons.
///
/// - `SSH` → `Server` (Remote server, consistent with the semantics of the SSH Config import page)
/// - `SFTP` → `FolderOpen` (Remote file service, consistent with the files in the right rail)
/// - `Local` → `SquareTerminal` (Local terminal; has the same semantics as local host lines and workbench terminals)
/// - `RDP` → `Monitor` (Remote desktop monitor; the symmetric border is not obscured by the session status indicator in the upper right corner of the host's screen)
/// - `Telnet` → `Terminal` (Command line network terminal, distinguishable from the framed local terminal and server terminals)
/// - `Serial` → `Cable` (Serial cable. This prevents confusion with network topology icons or conflicts with local terminals.)
/// - `Plugin` → `Puzzle` (Plugin host; shares the same icon as full-storage extensions, and can be distinguished from `Box` of top-mounted containers.)
///
/// @author kongweiguang
pub(crate) const fn host_icon_name(kind: HostIconKind) -> IconName {
    match kind {
        HostIconKind::Remote(RemoteProtocol::Ssh) => IconName::Server,
        HostIconKind::Remote(RemoteProtocol::Sftp) => IconName::FolderOpen,
        HostIconKind::Remote(RemoteProtocol::Rdp) => IconName::Monitor,
        HostIconKind::Remote(RemoteProtocol::Telnet) => IconName::Terminal,
        HostIconKind::Remote(RemoteProtocol::Serial) => IconName::Cable,
        HostIconKind::Local => IconName::SquareTerminal,
        HostIconKind::Plugin => IconName::Puzzle,
    }
}

/// A quick access point for remote protocols. This icon can be reused in the protocol column, host row, drag-and-drop preview sections, and through right-click actions.
///
/// @author kongweiguang
pub(crate) const fn remote_protocol_icon_name(protocol: RemoteProtocol) -> IconName {
    host_icon_name(HostIconKind::Remote(protocol))
}

/// The Form Protocol option uses `Option<RemoteProtocol>` to distinguish between remote protocols and local hosts, ensuring that all protocols are mapped to the same identifier.
///
/// @author kongweiguang
pub(crate) const fn editor_protocol_icon_name(protocol: Option<RemoteProtocol>) -> IconName {
    match protocol {
        Some(protocol) => remote_protocol_icon_name(protocol),
        None => host_icon_name(HostIconKind::Local),
    }
}

/// A quick access button for the local host icon. Features a unified protocol bar, host row display, drag-and-drop preview functionality, as well as options to create or open new hosts.
///
/// @author kongweiguang
pub(crate) const fn local_host_icon_name() -> IconName {
    host_icon_name(HostIconKind::Local)
}

/// The plugin host icon provides a quick access point, featuring a unified protocol bar, host listing, drag-and-drop preview functionality, and an open menu.
///
/// @author kongweiguang
pub(crate) const fn plugin_host_icon_name() -> IconName {
    host_icon_name(HostIconKind::Plugin)
}

/// Created host icon elements, available for direct use in host row icons and drag previews.
///
/// @author kongweiguang
pub(crate) fn host_icon(kind: HostIconKind) -> Icon {
    Icon::new(host_icon_name(kind))
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_host_icons.rs"]
mod tests;

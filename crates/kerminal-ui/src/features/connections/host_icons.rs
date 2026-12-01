//! 主机类型与连接协议图标的单一定义源，供新建/编辑协议栏、主机树、拖动预览与操作菜单共用。
//!
//! @author kongweiguang

use gpui_kit::{assets::IconName, component::Icon};
use kerminal_domain::connections::RemoteProtocol;

/// 主机图标语义覆盖全部内置远端协议、本地主机与外部插件主机，避免各页面散落各自映射。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostIconKind {
    Remote(RemoteProtocol),
    Local,
    Plugin,
}

/// 返回主机类型对应的唯一 Lucide 线性图标；所有内置与插件主机类型互不碰撞且与容器图标语义分立。
///
/// - `SSH` → `Server`（远程服务器，与 SSH Config 导入页语义一致）
/// - `SFTP` → `FolderOpen`（远程文件服务，与右栏文件工具一致）
/// - `Local` → `SquareTerminal`（本地终端，与本地主机行和工作台终端语义一致）
/// - `RDP` → `Monitor`（远程桌面显示器；对称外框不被主机行右上角会话状态点遮挡）
/// - `Telnet` → `Terminal`（命令行网络终端，与带框本地终端和服务器区分）
/// - `Serial` → `Cable`（串口线缆，避免误用网络拓扑图标或与本地终端重复）
/// - `Plugin` → `Puzzle`（插件主机，与全仓扩展图标统一并与置顶容器的 `Box` 区分）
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

/// 远端协议的快捷入口，供协议栏、主机行、拖动预览与右键主动作复用同一图标。
///
/// @author kongweiguang
pub(crate) const fn remote_protocol_icon_name(protocol: RemoteProtocol) -> IconName {
    host_icon_name(HostIconKind::Remote(protocol))
}

/// 表单协议选项使用 `Option<RemoteProtocol>` 区分远端协议与本地主机，统一收敛到同一映射。
///
/// @author kongweiguang
pub(crate) const fn editor_protocol_icon_name(protocol: Option<RemoteProtocol>) -> IconName {
    match protocol {
        Some(protocol) => remote_protocol_icon_name(protocol),
        None => host_icon_name(HostIconKind::Local),
    }
}

/// 本地主机图标快捷入口，统一协议栏、主机行、拖动预览与新建/打开菜单。
///
/// @author kongweiguang
pub(crate) const fn local_host_icon_name() -> IconName {
    host_icon_name(HostIconKind::Local)
}

/// 插件主机图标快捷入口，统一协议栏、主机行、拖动预览与打开菜单。
///
/// @author kongweiguang
pub(crate) const fn plugin_host_icon_name() -> IconName {
    host_icon_name(HostIconKind::Plugin)
}

/// 构造主机图标元素，供主机行图标容器和拖动预览直接消费。
///
/// @author kongweiguang
pub(crate) fn host_icon(kind: HostIconKind) -> Icon {
    Icon::new(host_icon_name(kind))
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_host_icons.rs"]
mod tests;

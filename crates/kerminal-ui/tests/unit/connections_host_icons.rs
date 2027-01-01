//! The icon for the host type must be defined uniquely. It is necessary to ensure that the icons of different types are unique, and that the mapping between icons and navigation functions is consistent. Additionally, it is important to ensure that the resources within the resource package are accessible.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::{
    AssetSource as _,
    assets::{AllAssets, IconName},
};
use kerminal_core::model::connections::RemoteProtocol;

use super::super::{form::HostEditorSection, form_render::editor_section_icon};
use super::{
    HostIconKind, editor_protocol_icon_name, host_icon_name, local_host_icon_name,
    plugin_host_icon_name, remote_protocol_icon_name,
};

#[test]
fn all_host_kinds_have_distinct_semantic_icons_and_bundled_svg_assets() {
    let kinds = [
        (HostIconKind::Remote(RemoteProtocol::Ssh), IconName::Server),
        (
            HostIconKind::Remote(RemoteProtocol::Sftp),
            IconName::FolderOpen,
        ),
        (HostIconKind::Local, IconName::SquareTerminal),
        (HostIconKind::Remote(RemoteProtocol::Rdp), IconName::Monitor),
        (
            HostIconKind::Remote(RemoteProtocol::Telnet),
            IconName::Terminal,
        ),
        (
            HostIconKind::Remote(RemoteProtocol::Serial),
            IconName::Cable,
        ),
        (HostIconKind::Plugin, IconName::Puzzle),
    ];

    let mut seen = BTreeSet::new();
    for (kind, expected) in kinds {
        let icon = host_icon_name(kind);
        assert_eq!(icon, expected, "unexpected icon for {kind:?}");
        assert!(
            seen.insert(icon.path().to_string()),
            "duplicate host icon path for {kind:?}: {}",
            icon.path()
        );
        let loaded = AllAssets
            .load(&icon.path())
            .expect("asset source should load bundled lucide icon");
        assert!(
            loaded.is_some_and(|bytes| !bytes.is_empty()),
            "bundled SVG missing for {kind:?}: {}",
            icon.path()
        );
    }
}

#[test]
fn editor_and_navigation_shortcuts_resolve_the_same_icon_for_every_host_type() {
    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Rdp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
    ] {
        assert_eq!(
            editor_protocol_icon_name(Some(protocol)),
            remote_protocol_icon_name(protocol),
            "editor and navigation must share one icon for {protocol:?}"
        );
    }
    assert_eq!(editor_protocol_icon_name(None), local_host_icon_name());
    assert_eq!(host_icon_name(HostIconKind::Local), local_host_icon_name());
    assert_eq!(
        host_icon_name(HostIconKind::Plugin),
        plugin_host_icon_name()
    );
}

#[test]
fn editor_section_icons_are_distinct_per_protocol_and_match_protocol_semantics() {
    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Rdp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
    ] {
        let mut seen = BTreeSet::new();
        for section in HostEditorSection::for_protocol(protocol)
            .iter()
            .copied()
            .filter(|section| *section != HostEditorSection::Authentication)
        {
            let icon = editor_section_icon(protocol, section);
            assert!(
                seen.insert(icon.path().to_string()),
                "duplicate section icon for {protocol:?} {section:?}: {}",
                icon.path()
            );
            let loaded = AllAssets
                .load(&icon.path())
                .expect("asset source should load section icon");
            assert!(
                loaded.is_some_and(|bytes| !bytes.is_empty()),
                "bundled SVG missing for {protocol:?} {section:?}: {}",
                icon.path()
            );
        }
    }

    assert_eq!(
        editor_section_icon(RemoteProtocol::Rdp, HostEditorSection::Display),
        remote_protocol_icon_name(RemoteProtocol::Rdp)
    );
    assert_eq!(
        editor_section_icon(RemoteProtocol::Serial, HostEditorSection::Terminal),
        remote_protocol_icon_name(RemoteProtocol::Serial)
    );
    assert_eq!(
        editor_section_icon(RemoteProtocol::Ssh, HostEditorSection::Proxy),
        IconName::Route
    );
    assert_eq!(
        editor_section_icon(RemoteProtocol::Ssh, HostEditorSection::JumpHosts),
        IconName::Waypoints
    );
}

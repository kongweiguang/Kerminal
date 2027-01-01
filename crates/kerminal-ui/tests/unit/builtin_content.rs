//! The built-in factory renders with stable identities, and it is not possible to mistake one workspace for another.
//!
//! @author kongweiguang

use super::{BuiltinContentInput, BuiltinPageRoute, FACTORIES, page_route, render};
use crate::features::rdp::content::RDP_SESSION_CONTENT_ID;
use gpui_kit::{IntoElement, div};

/// The real entry must be able to create elements. If the user has an unknown identity or makes incorrect inputs, a clear failure message should be displayed.
#[test]
fn registered_factories_render_only_their_matching_workspace() {
    for id in ["files", "sftpTransfer"] {
        assert!(
            render(
                id,
                BuiltinContentInput::Files {
                    view: div().into_any_element()
                }
            )
            .is_ok()
        );
    }
    for id in ["editor", "workspaceFile"] {
        assert!(
            render(
                id,
                BuiltinContentInput::WorkspaceFile {
                    view: div().into_any_element()
                }
            )
            .is_ok()
        );
    }
    assert!(
        render(
            "terminal",
            BuiltinContentInput::Terminal {
                view: div().into_any_element(),
                broadcast: None,
                inset: 4.0,
                inset_background: gpui_kit::transparent_black(),
            }
        )
        .is_ok()
    );
    for (id, input) in [
        (
            "commands",
            BuiltinContentInput::Commands {
                view: div().into_any_element(),
            },
        ),
        (
            "connections",
            BuiltinContentInput::Connections {
                view: div().into_any_element(),
            },
        ),
        (
            "preferences",
            BuiltinContentInput::Preferences {
                view: div().into_any_element(),
            },
        ),
        (
            "agents",
            BuiltinContentInput::Agents {
                view: div().into_any_element(),
            },
        ),
    ] {
        assert!(render(id, input).is_ok());
    }
    assert!(
        render(
            "terminal",
            BuiltinContentInput::Files {
                view: div().into_any_element()
            }
        )
        .is_err()
    );
    assert!(
        render(
            "unknown",
            BuiltinContentInput::Files {
                view: div().into_any_element()
            }
        )
        .is_err()
    );
    assert!(
        render(
            "commands",
            BuiltinContentInput::Connections {
                view: div().into_any_element()
            },
        )
        .is_err()
    );
}

/// Each built-in declaration must be uniquely covered by the direct rendering or content host factory, to prevent missing connections or duplicate registrations.
///
/// @author kongweiguang
#[test]
fn every_builtin_content_declaration_has_one_render_factory() {
    let registry = kerminal_application::plugins::PluginRegistry::builtin().unwrap();
    // RdpContentFactory is managed by the content host. It only supports tags and cannot be used for direct drawing or page routing tables.
    let hosted_factories = [RDP_SESSION_CONTENT_ID];
    assert_eq!(
        registry.content_types().len(),
        FACTORIES.len() + hosted_factories.len(),
    );
    for content in registry.content_types() {
        let direct_count = FACTORIES
            .iter()
            .filter(|(id, _, _)| *id == content.id.as_str())
            .count();
        let hosted_count = hosted_factories
            .iter()
            .filter(|id| **id == content.id.as_str())
            .count();
        assert_eq!(
            direct_count + hosted_count,
            1,
            "内置内容 {} 必须恰好对应一个绘制工厂",
            content.id.as_str(),
        );
    }
}

/// The directly rendered embedded content retains the typed navigation intent. The RDP tags managed by the host must not be disguised as pages.
///
/// @author kongweiguang
#[test]
fn builtin_page_routes_preserve_tab_specific_intents() {
    for (id, expected) in [
        ("terminal", BuiltinPageRoute::Terminal),
        ("files", BuiltinPageRoute::Files),
        ("editor", BuiltinPageRoute::Editor),
        ("preferences", BuiltinPageRoute::Preferences),
        ("commands", BuiltinPageRoute::Commands),
        ("connections", BuiltinPageRoute::Connections),
        ("agents", BuiltinPageRoute::Agents),
        ("sftpTransfer", BuiltinPageRoute::SftpTransfer),
        ("workspaceFile", BuiltinPageRoute::WorkspaceFile),
    ] {
        assert_eq!(page_route(id), Some(expected));
    }
    assert_eq!(page_route(RDP_SESSION_CONTENT_ID), None);
    assert_eq!(page_route("example.custom"), None);
}

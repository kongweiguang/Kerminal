//! 内置工厂按稳定身份渲染，且不能把一种工作区误当成另一种。
//!
//! @author kongweiguang

use super::{BuiltinContentInput, BuiltinPageRoute, FACTORIES, page_route, render};
use crate::features::rdp::content::RDP_SESSION_CONTENT_ID;
use gpui_kit::{IntoElement, div};

/// 真实入口必须能创建元素，未知身份和错误输入应返回明确失败。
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

/// 每个内置声明必须由直接绘制或内容宿主工厂唯一覆盖，防止漏接线或重复注册。
///
/// @author kongweiguang
#[test]
fn every_builtin_content_declaration_has_one_render_factory() {
    let registry = kerminal_application::plugins::PluginRegistry::builtin().unwrap();
    // RdpContentFactory 由内容宿主管理，只支持标签，不能加入直接绘制和页面路由表。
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

/// 直接绘制的内置内容保留 typed 导航意图，宿主管理的 RDP 标签不得伪装成页面。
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

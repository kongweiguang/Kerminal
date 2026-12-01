//! 扩展标签的状态与未知原文不依赖提供者是否在当前进程注册。
//!
//! @author kongweiguang

use kerminal_application::workspace::{
    WorkspaceSessionDocument, WorkspaceSessionTab, WorkspaceTabGroupColor, WorkspaceTabGroupId,
};
use serde_json::{Value, json};

/// 构造只有非终端标签的合法会话，避免引入与插件无关的 pane 依赖。
/// @author kongweiguang
fn document_with_tab(tab: Value) -> WorkspaceSessionDocument {
    WorkspaceSessionDocument::try_from_value(json!({
        "version": 3,
        "activeTabId": "tab-extension",
        "focusedPaneId": "",
        "selectedMachineId": "",
        "sidebarMachines": [],
        "terminalPanes": [],
        "terminalTabs": [tab]
    }))
    .expect("extension fixture must be a valid session")
}

/// 提供者缺席时仍可读写其他工作区字段，扩展的状态、额外字段和显式 null 不受损。
/// @author kongweiguang
#[test]
fn extension_state_and_unknown_fields_survive_session_roundtrip() {
    let original = json!({
        "kind": "extension",
        "id": "tab-extension",
        "tabGroupId": null,
        "title": "Notes",
        "contentId": "example.notes",
        "stateVersion": 1,
        "state": {"text": "saved", "future": [1, {"opaque": true}]},
        "providerMetadata": {"version": 2},
        "machineId": {"opaque": "not a machine binding"}
    });
    let mut document = document_with_tab(original.clone());
    let mut snapshot = document.workspace_snapshot().unwrap();
    assert!(matches!(
        &snapshot.terminal_tabs[0],
        WorkspaceSessionTab::Extension { content_id, state, .. }
            if content_id == "example.notes" && state["text"] == "saved"
    ));
    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(document.as_value()["terminalTabs"][0], original);
    assert_eq!(document.workspace_snapshot().unwrap(), snapshot);

    let WorkspaceSessionTab::Extension { state, .. } = &mut snapshot.terminal_tabs[0] else {
        panic!("extension must remain typed");
    };
    state["text"] = json!("updated");
    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(
        document.as_value()["terminalTabs"][0]["state"]["text"],
        "updated"
    );
    assert_eq!(
        document.as_value()["terminalTabs"][0]["providerMetadata"],
        original["providerMetadata"]
    );
    assert_eq!(document.workspace_snapshot().unwrap(), snapshot);
}

/// 损坏或未来格式只能作为不可用原文保留，不能伪造状态或阻止整个会话加载。
/// @author kongweiguang
#[test]
fn malformed_extension_is_preserved_as_unavailable() {
    let original = json!({
        "kind": "extension",
        "id": "tab-extension",
        "title": "Future extension",
        "contentId": "example.future",
        "futureState": {"version": 9}
    });
    let mut document = document_with_tab(original.clone());
    let snapshot = document.workspace_snapshot().unwrap();
    assert!(matches!(
        &snapshot.terminal_tabs[0],
        WorkspaceSessionTab::Unsupported { kind, raw, .. }
            if kind == "extension" && raw == &original
    ));
    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(document.as_value()["terminalTabs"][0], original);
}

/// 分组自定义 `#rrggbb` 颜色统一小写往返持久化；非十六进制未来字面值仍按 `Unsupported` 无损保留。
///
/// @author kongweiguang
#[test]
fn tab_group_custom_hex_color_roundtrips_and_preserves_unknown_strings() {
    let mut document = WorkspaceSessionDocument::try_from_value(json!({
        "version": 3,
        "activeTabId": "tab-extension",
        "focusedPaneId": "",
        "selectedMachineId": "",
        "sidebarMachines": [],
        "terminalPanes": [],
        "terminalTabs": [{
            "kind": "extension",
            "id": "tab-extension",
            "tabGroupId": "group-custom",
            "title": "Notes",
            "contentId": "example.notes",
            "stateVersion": 1,
            "state": {}
        }],
        "terminalTabGroups": {
            "group-custom": {
                "title": "Custom",
                "color": "#A1B2C3",
                "collapsed": false
            },
            "group-future": {
                "title": "Future",
                "color": "oklch(0.7 0.2 120)",
                "collapsed": false
            }
        }
    }))
    .expect("custom color session must parse");

    let snapshot = document.workspace_snapshot().unwrap();
    let custom_id = WorkspaceTabGroupId::parse("group-custom").unwrap();
    let future_id = WorkspaceTabGroupId::parse("group-future").unwrap();
    assert_eq!(
        snapshot.tab_groups[&custom_id].color,
        Some(WorkspaceTabGroupColor::Custom("#a1b2c3".to_owned()))
    );
    assert_eq!(
        snapshot.tab_groups[&custom_id]
            .color
            .as_ref()
            .and_then(WorkspaceTabGroupColor::custom_rgb),
        Some(0xa1b2c3)
    );
    assert_eq!(
        snapshot.tab_groups[&future_id].color,
        Some(WorkspaceTabGroupColor::Unsupported(
            "oklch(0.7 0.2 120)".to_owned()
        ))
    );
    assert_eq!(WorkspaceTabGroupColor::parse_custom_hex("#123"), None);
    assert_eq!(WorkspaceTabGroupColor::parse_custom_hex("a1b2c3"), None);
    assert_eq!(WorkspaceTabGroupColor::parse_custom_hex("#zzzzzz"), None);

    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(
        document.as_value()["terminalTabGroups"]["group-custom"]["color"],
        json!("#a1b2c3")
    );
    assert_eq!(
        document.as_value()["terminalTabGroups"]["group-future"]["color"],
        json!("oklch(0.7 0.2 120)")
    );
}

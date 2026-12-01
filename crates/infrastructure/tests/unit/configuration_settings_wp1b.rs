//! 文件设置格式与色盘扩展字段回归。
//! @author kongweiguang

use super::*;
use kerminal_application::preferences::settings::{
    CustomTerminalColorScheme, TerminalBellMode, TerminalColorScheme, TerminalKeywordTriggerAction,
    ToolRailPanelPlacement, ToolRailToolId, ToolbarItemId, ToolbarZone,
};

/// 旧文件缺省所有新字段且含未知键时，读取、校验及写回仍保留旧数据。
#[test]
fn legacy_toml_defaults_and_unknown_fields_survive_patch() {
    let source = "schema_version = 1\n[terminal]\ncolorScheme = \"github\"\nfutureOption = \"keep\" # 用户注释\n";
    let snapshot = decode_settings(source)
        .expect("legacy settings")
        .validated()
        .expect("valid");
    assert_eq!(snapshot.terminal.bell_mode, TerminalBellMode::None);
    assert!(snapshot.terminal.osc52_clipboard_write);
    let updated = patch_settings_document(Some(source), &snapshot).expect("patch");
    assert!(updated.contains("futureOption = \"keep\" # 用户注释"));
    assert_eq!(
        decode_settings(&updated).expect("read back").terminal,
        snapshot.terminal
    );
    assert_eq!(
        updated.parse::<DocumentMut>().expect("document")["schema_version"].as_integer(),
        Some(1)
    );
}

/// 新字段和规则动作经过真实 TOML patch 双向读写，删除引用不能复活旧值。
#[test]
fn new_fields_roundtrip_and_clear_selected_palette() {
    let mut snapshot = SettingsSnapshot::default();
    snapshot.terminal.color_scheme = TerminalColorScheme::OneDark;
    snapshot.terminal.bell_mode = TerminalBellMode::Notification;
    snapshot.terminal.background_command_notify_seconds = 0;
    snapshot.terminal.osc52_clipboard_write = false;
    snapshot.terminal.confirm_multiline_paste = false;
    snapshot.terminal.font_ligatures = false;
    snapshot.terminal.minimum_contrast = 4.5;
    snapshot.terminal.font_fallbacks = vec!["Cascadia Code".to_owned(), "等宽".to_owned()];
    snapshot.terminal.custom_color_scheme_id = Some("custom".to_owned());
    snapshot.terminal.custom_color_schemes = vec![CustomTerminalColorScheme {
        id: "custom".to_owned(),
        name: "测试".to_owned(),
        foreground: "#ABCDEF".to_owned(),
        background: "#123456".to_owned(),
        cursor: "#000000".to_owned(),
        ansi: std::array::from_fn(|_| "#102030".to_owned()),
    }];
    let mut rule =
        kerminal_application::preferences::TerminalKeywordHighlightRule::new("error", "");
    rule.trigger_action = TerminalKeywordTriggerAction::TabBadge;
    snapshot.terminal.keyword_highlights.rules.push(rule);
    let snapshot = snapshot.validated().expect("valid");
    let text = patch_settings_document(None, &snapshot).expect("write");
    let restored = decode_settings(&text)
        .expect("read")
        .validated()
        .expect("valid");
    assert_eq!(restored.terminal, snapshot.terminal);
    let mut cleared = restored;
    cleared.terminal.custom_color_scheme_id = None;
    let text = patch_settings_document(Some(&text), &cleared).expect("clear");
    let restored = decode_settings(&text).expect("read cleared");
    assert_eq!(restored.terminal.custom_color_scheme_id, None);
    assert_eq!(
        restored.terminal.custom_color_schemes,
        cleared.terminal.custom_color_schemes
    );
}

/// 自定义色盘数组表使用稳定 ID 合并，外部扩展键和注释不因保存丢失。
#[test]
fn custom_palette_array_table_preserves_unknown_fields() {
    let colors = std::iter::repeat_n("\"#102030\"", 16)
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "schema_version = 1\n[terminal]\ncustomColorSchemeId = \"custom\"\n[[terminal.customColorSchemes]]\nid = \"custom\"\nname = \"示例\"\nforeground = \"#123456\"\nbackground = \"#ABCDEF\"\ncursor = \"#000000\"\nansi = [{colors}]\nfutureOption = \"keep\" # 自定义扩展\n"
    );
    let snapshot = decode_settings(&source)
        .expect("read")
        .validated()
        .expect("valid");
    let updated = patch_settings_document(Some(&source), &snapshot).expect("patch");
    assert!(updated.contains("futureOption = \"keep\" # 自定义扩展"));
    assert_eq!(
        decode_settings(&updated).expect("read back").terminal,
        snapshot.terminal
    );
}

/// 规则和色盘可重排；扩展字段必须随 ID 走，而不是随原数组下标走。
#[test]
fn custom_palette_extensions_follow_reordered_ids() {
    let colors = std::iter::repeat_n("\"#102030\"", 16)
        .collect::<Vec<_>>()
        .join(", ");
    let row = |id: &str| {
        format!(
            "[[terminal.customColorSchemes]]\nid = \"{id}\"\nname = \"{id}\"\nforeground = \"#123456\"\nbackground = \"#ABCDEF\"\ncursor = \"#000000\"\nansi = [{colors}]\nfutureOption = \"{id}-extra\"\n[terminal.customColorSchemes.extra]\nowner = \"{id}\"\n"
        )
    };
    let source = format!(
        "schema_version = 1\n[terminal]\n{}{}",
        row("first"),
        row("second")
    );
    let mut snapshot = decode_settings(&source)
        .expect("read")
        .validated()
        .expect("valid");
    snapshot.terminal.custom_color_schemes.reverse();
    let updated = patch_settings_document(Some(&source), &snapshot).expect("patch");
    let document: toml::Value = toml::from_str(&updated).expect("read back");
    let rows = document["terminal"]["customColorSchemes"]
        .as_array()
        .expect("array");
    assert_eq!(rows[0]["id"].as_str(), Some("second"));
    assert_eq!(rows[0]["futureOption"].as_str(), Some("second-extra"));
    assert_eq!(rows[0]["extra"]["owner"].as_str(), Some("second"));
    assert_eq!(rows[1]["id"].as_str(), Some("first"));
    assert_eq!(rows[1]["futureOption"].as_str(), Some("first-extra"));
    assert_eq!(rows[1]["extra"]["owner"].as_str(), Some("first"));
}

/// 内联数组同样按 ID 合并；编辑已知字段不能覆盖同一行的扩展字段。
#[test]
fn custom_palette_inline_array_preserves_unknown_fields() {
    let colors = std::iter::repeat_n("\"#102030\"", 16)
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "schema_version = 1\n[terminal]\ncustomColorSchemes = [{{ id = \"custom\", name = \"Old\", foreground = \"#123456\", background = \"#ABCDEF\", cursor = \"#000000\", ansi = [{colors}], futureOption = \"keep\" }}]\n"
    );
    let mut snapshot = decode_settings(&source)
        .expect("read")
        .validated()
        .expect("valid");
    snapshot.terminal.custom_color_schemes[0].name = "New".to_owned();
    let updated = patch_settings_document(Some(&source), &snapshot).expect("patch");
    assert!(updated.contains("futureOption = \"keep\""));
    assert_eq!(
        decode_settings(&updated).expect("read back").terminal,
        snapshot.terminal
    );
    snapshot.terminal.custom_color_schemes.clear();
    let cleared = patch_settings_document(Some(&updated), &snapshot).expect("remove");
    assert!(
        decode_settings(&cleared)
            .expect("read cleared")
            .terminal
            .custom_color_schemes
            .is_empty()
    );
    assert!(!cleared.contains("futureOption"));
}

/// 内联表也遵守取消选择语义，同时保留其原有扩展字段。
#[test]
fn clearing_palette_from_inline_terminal_preserves_extensions() {
    let source = "schema_version = 1\nterminal = { customColorSchemeId = \"old\", futureOption = \"keep\" }\n";
    let updated =
        patch_settings_document(Some(source), &SettingsSnapshot::default()).expect("patch");
    assert!(!updated.contains("customColorSchemeId"));
    assert!(updated.contains("futureOption = \"keep\""));
    assert!(decode_settings(&updated).is_ok());
}

/// 工具栏五区映射、顶部面板高度、Top 停靠与外部插件工具经 patch 无损往返，并清理遗留 `toolRail.bottom` 且保留注释与未知键。
///
/// @author kongweiguang
#[test]
fn tool_rail_zones_top_placement_and_plugin_roundtrip_clears_legacy_bottom() {
    let plugin = ToolRailToolId::from_id("vendor.weather/panel").expect("valid plugin tool id");
    let plugin_item = ToolbarItemId::Tool(plugin);
    let source = concat!(
        "schema_version = 1\n",
        "\n",
        "[toolRail]\n",
        "order = [\"sftp\", \"ports\", \"vendor.weather/panel\"]\n",
        "bottom = [\"sftp\", \"vendor.weather/panel\"] # 遗留底部配置\n",
        "futureToolRailOption = \"keep\" # 工具栏扩展注释\n",
        "\n",
        "[toolRail.panelPlacements]\n",
        "ports = \"top\" # 顶部停靠注释\n",
        "\"vendor.weather/panel\" = \"top\"\n",
        "\n",
        "[workbenchLayout]\n",
        "topPanelHeight = 320 # 顶部面板高度注释\n",
        "futureLayoutOption = \"stay\" # 布局扩展注释\n",
    );

    let mut snapshot = decode_settings(source)
        .expect("decode legacy toolRail document")
        .validated()
        .expect("normalize and validate settings");
    assert!(snapshot.tool_rail.bottom.is_empty());
    assert_eq!(
        snapshot
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Sftp)),
        ToolbarZone::RightBottom
    );
    assert_eq!(
        snapshot
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Logs)),
        ToolbarZone::RightMain
    );
    assert_eq!(
        snapshot.tool_rail.effective_zone(plugin_item),
        ToolbarZone::RightBottom
    );
    assert_eq!(
        snapshot
            .tool_rail
            .effective_panel_placement(ToolRailToolId::Ports),
        ToolRailPanelPlacement::Top
    );
    assert_eq!(
        snapshot.tool_rail.effective_panel_placement(plugin),
        ToolRailPanelPlacement::Top
    );
    assert_eq!(snapshot.workbench_layout.top_panel_height, 320);

    snapshot
        .tool_rail
        .zones
        .insert(plugin_item, ToolbarZone::TopRight);
    snapshot.workbench_layout.top_panel_height = 360;
    let snapshot = snapshot.validated().expect("validate modified settings");

    let updated = patch_settings_document(Some(source), &snapshot).expect("patch settings");
    let document = updated.parse::<DocumentMut>().expect("parse patched TOML");
    let tool_rail_table = document["toolRail"]
        .as_table_like()
        .expect("toolRail table exists");
    assert!(
        tool_rail_table.get("bottom").is_none(),
        "遗留 toolRail.bottom 必须在写回后被清理"
    );
    assert_eq!(
        document["toolRail"]["zones"]["sftp"].as_str(),
        Some("rightBottom")
    );
    assert_eq!(
        document["toolRail"]["zones"]["logs"].as_str(),
        Some("rightMain")
    );
    assert_eq!(
        document["toolRail"]["zones"]["vendor.weather/panel"].as_str(),
        Some("topRight")
    );
    assert_eq!(
        document["toolRail"]["panelPlacements"]["ports"].as_str(),
        Some("top")
    );
    assert_eq!(
        document["toolRail"]["panelPlacements"]["vendor.weather/panel"].as_str(),
        Some("top")
    );
    assert_eq!(
        document["workbenchLayout"]["topPanelHeight"].as_integer(),
        Some(360)
    );
    assert!(updated.contains("futureToolRailOption = \"keep\" # 工具栏扩展注释"));
    assert!(updated.contains("futureLayoutOption = \"stay\" # 布局扩展注释"));
    assert!(updated.contains("# 顶部停靠注释"));
    assert!(updated.contains("# 顶部面板高度注释"));

    let restored = decode_settings(&updated)
        .expect("decode patched TOML")
        .validated()
        .expect("validate patched TOML");
    assert_eq!(restored.tool_rail, snapshot.tool_rail);
    assert_eq!(restored.workbench_layout, snapshot.workbench_layout);
}

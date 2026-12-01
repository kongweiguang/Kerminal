//! 设置用例只处理 typed 投影、业务校验和仓储 CAS 结果。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    preferences::{
        AppColorScheme, ConfigurationGuideStatus, ConfigurationRepository,
        ConfigurationValidationDiagnostic, ConfigurationValidationReport,
        ConfigurationValidationScope, ConfigurationValidationSeverity, KeybindingScope,
        PreferencesService, SettingsRepository, SettingsSnapshot, TerminalColorScheme, ThemeMode,
        ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone,
        VersionedSettings, WorkbenchActionItemId,
    },
};

/// 应用色板在快照中的稳定编码与缺省值独立于终端设置，旧快照缺字段仍可恢复。
///
/// @author kongweiguang
#[test]
fn app_color_scheme_snapshot_defaults_and_wire_values_are_stable() {
    let default = SettingsSnapshot::default();
    let terminal = default.terminal.clone();
    let mut legacy = serde_json::to_value(&default).expect("编码完整设置快照");
    legacy
        .as_object_mut()
        .expect("设置快照是对象")
        .remove("app_color_scheme");
    let restored: SettingsSnapshot = serde_json::from_value(legacy).expect("旧快照可缺少应用配色");
    assert_eq!(restored.app_color_scheme, AppColorScheme::Kerminal);
    assert_eq!(restored.terminal, terminal);

    for scheme in AppColorScheme::ALL {
        let encoded = serde_json::to_string(&scheme).expect("编码配色标识");
        assert_eq!(encoded, format!("\"{}\"", scheme.as_str()));
        assert_eq!(
            serde_json::from_str::<AppColorScheme>(&encoded).expect("解码配色标识"),
            scheme
        );
    }
    assert!(serde_json::from_str::<AppColorScheme>("\"future-palette\"").is_err());
}

/// 旧双主题只按首次有效外观归并一次，后续外观变化不能改变所选主题。
///
/// @author kongweiguang
#[test]
fn legacy_terminal_scheme_resolves_once_without_serializing_source_marker() {
    for (dark, expected) in [
        (false, TerminalColorScheme::Github),
        (true, TerminalColorScheme::TokyoNight),
    ] {
        let mut terminal = SettingsSnapshot::default().terminal;
        terminal.light_color_scheme = TerminalColorScheme::Github;
        terminal.dark_color_scheme = TerminalColorScheme::TokyoNight;
        terminal.legacy_color_scheme_missing = true;
        let encoded = serde_json::to_value(&terminal).expect("encode terminal settings");
        assert!(encoded.get("legacyColorSchemeMissing").is_none());

        terminal.resolve_legacy_terminal_scheme(dark);
        assert_eq!(terminal.color_scheme, expected);
        assert_eq!(terminal.light_color_scheme, expected);
        assert_eq!(terminal.dark_color_scheme, expected);
        assert!(!terminal.legacy_color_scheme_missing);

        terminal.resolve_legacy_terminal_scheme(!dark);
        assert_eq!(terminal.color_scheme, expected);
    }
}
use kerminal_domain::preferences::{
    ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
    ConfigurationRecoveryState,
};

/// 错误与警告通过同一诊断记录入口保留定位字段并维护各自计数。
///
/// @author kongweiguang
#[test]
fn validation_report_records_typed_error_and_warning_fields() {
    let mut report = ConfigurationValidationReport::new(ConfigurationValidationScope::All);
    let error = ConfigurationValidationDiagnostic {
        severity: ConfigurationValidationSeverity::Error,
        scope: ConfigurationValidationScope::Settings,
        path: "settings.toml".to_owned(),
        message: "unsupported schema".to_owned(),
        line: Some(4),
        column: Some(2),
        key: Some("schema_version".to_owned()),
        recovery: Some("restore a supported settings file".to_owned()),
    };
    let warning = ConfigurationValidationDiagnostic {
        severity: ConfigurationValidationSeverity::Warning,
        scope: ConfigurationValidationScope::Profiles,
        path: "profiles/work.toml".to_owned(),
        message: "optional setting uses a default".to_owned(),
        line: None,
        column: None,
        key: Some("shell".to_owned()),
        recovery: Some("set shell to an installed executable".to_owned()),
    };

    report.record(error.clone());
    report.record(warning.clone());

    assert!(!report.valid);
    assert_eq!(report.error_count, 1);
    assert_eq!(report.warning_count, 1);
    assert_eq!(report.diagnostics, vec![error, warning]);
}

/// 所有工具遵循五方向独立停靠设置；读取旧配置保留原值，未配置的工具仍默认贴靠右栏。
///
/// @author kongweiguang
#[test]
fn effective_tool_rail_placement_preserves_each_tools_stored_choice() {
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(ToolRailToolId::Sftp, ToolRailPanelPlacement::Center);
    settings
        .panel_placements
        .insert(ToolRailToolId::Containers, ToolRailPanelPlacement::Left);
    settings
        .panel_placements
        .insert(ToolRailToolId::Ports, ToolRailPanelPlacement::Top);
    settings
        .panel_placements
        .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Bottom);
    let stored_placements = settings.panel_placements.clone();

    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Sftp),
        ToolRailPanelPlacement::Center
    );
    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Containers),
        ToolRailPanelPlacement::Left
    );
    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Ports),
        ToolRailPanelPlacement::Top
    );
    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Logs),
        ToolRailPanelPlacement::Bottom
    );
    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Snippets),
        ToolRailPanelPlacement::Attached
    );
    assert_eq!(settings.panel_placements, stored_placements);
    assert_eq!(
        serde_json::to_string(&ToolRailPanelPlacement::Top).expect("top placement serializes"),
        "\"top\""
    );
    assert_eq!(
        serde_json::from_str::<ToolRailPanelPlacement>("\"top\"")
            .expect("top placement deserializes"),
        ToolRailPanelPlacement::Top
    );
}

/// 未安装的合法工具身份与动作标识必须跨 TOML 和设置校验保留，重新安装后才能恢复用户偏好。
///
/// @author kongweiguang
#[test]
fn unknown_tool_ids_survive_toml_round_trip_and_settings_validation() -> AppResult<()> {
    let present = ToolRailToolId::from_id("vendor.weather/panel").expect("valid tool id");
    let absent = ToolRailToolId::from_id("vendor.missing/panel").expect("valid tool id");
    let present_item = ToolbarItemId::Tool(present);
    let absent_item = ToolbarItemId::Tool(absent);
    let mut snapshot = SettingsSnapshot::default();
    snapshot.tool_rail.order.insert(1, present_item);
    snapshot
        .tool_rail
        .hidden
        .extend([present_item, absent_item]);
    snapshot.tool_rail.bottom.extend([present, absent]);
    snapshot
        .tool_rail
        .zones
        .insert(present_item, ToolbarZone::TopRight);
    snapshot
        .tool_rail
        .panel_placements
        .insert(present, ToolRailPanelPlacement::Left);
    snapshot
        .tool_rail
        .panel_placements
        .insert(absent, ToolRailPanelPlacement::Top);
    let encoded = toml::to_string(&snapshot).expect("encode settings");
    let decoded: SettingsSnapshot = toml::from_str(&encoded).expect("decode settings");
    let restored = decoded.validated()?;
    assert_eq!(restored.tool_rail.order[1], present_item);
    assert!(restored.tool_rail.bottom.is_empty());
    assert_eq!(
        restored.tool_rail.effective_zone(present_item),
        ToolbarZone::TopRight
    );
    assert_eq!(
        restored.tool_rail.effective_zone(absent_item),
        ToolbarZone::RightBottom
    );
    for (tool, item) in [(present, present_item), (absent, absent_item)] {
        assert!(restored.tool_rail.is_hidden(item));
        assert_eq!(
            restored.tool_rail.panel_placements.get(&tool),
            snapshot.tool_rail.panel_placements.get(&tool)
        );
    }
    let encoded_again = toml::to_string(&restored).expect("encode normalized settings");
    assert!(!encoded_again.contains("bottom ="));
    let round_trip: SettingsSnapshot =
        toml::from_str(&encoded_again).expect("decode normalized settings");
    assert_eq!(round_trip.tool_rail, restored.tool_rail);
    for invalid in [
        "vendor/invalid",
        "/panel",
        "vendor.weather/",
        "vendor.weather//panel",
        "vendor.weather/panel/extra",
    ] {
        assert!(ToolRailToolId::from_id(invalid).is_err(), "{invalid}");
        assert!(ToolbarItemId::from_id(invalid).is_err(), "{invalid}");
    }
    Ok(())
}

/// 默认 13 项顺序、六区归属及旧配置补齐稳定；支持动作项与历史 Context 无损往返。
///
/// @author kongweiguang
#[test]
fn tool_rail_default_order_and_legacy_completion_are_stable() -> AppResult<()> {
    let default = ToolRailSettings::default();
    assert_eq!(
        default.order,
        vec![
            ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar),
            ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench),
            ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette),
            ToolbarItemId::Action(WorkbenchActionItemId::Settings),
            ToolbarItemId::Action(WorkbenchActionItemId::CreateHost),
            ToolbarItemId::Tool(ToolRailToolId::AgentLauncher),
            ToolbarItemId::Tool(ToolRailToolId::Sftp),
            ToolbarItemId::Tool(ToolRailToolId::Snippets),
            ToolbarItemId::Tool(ToolRailToolId::Tmux),
            ToolbarItemId::Tool(ToolRailToolId::Ports),
            ToolbarItemId::Tool(ToolRailToolId::System),
            ToolbarItemId::Tool(ToolRailToolId::Logs),
            ToolbarItemId::Tool(ToolRailToolId::Containers),
        ]
    );
    assert!(default.hidden.is_empty());
    assert!(default.bottom.is_empty());
    assert_eq!(default.zones.len(), 13);
    assert_eq!(
        default.effective_zone(ToolbarItemId::Action(
            WorkbenchActionItemId::ToggleHostSidebar
        )),
        ToolbarZone::TopLeft
    );
    for action in [
        WorkbenchActionItemId::SftpWorkbench,
        WorkbenchActionItemId::CommandPalette,
    ] {
        assert_eq!(
            default.effective_zone(ToolbarItemId::Action(action)),
            ToolbarZone::TopRight
        );
    }
    assert_eq!(
        default.effective_zone(ToolbarItemId::Action(WorkbenchActionItemId::Settings)),
        ToolbarZone::LeftBottom
    );
    assert_eq!(
        default.effective_zone(ToolbarItemId::Action(WorkbenchActionItemId::CreateHost)),
        ToolbarZone::LeftBottomRight
    );
    assert_eq!(
        default.effective_zone(ToolbarItemId::Tool(ToolRailToolId::Logs)),
        ToolbarZone::RightBottom
    );
    for tool in [
        ToolRailToolId::AgentLauncher,
        ToolRailToolId::Sftp,
        ToolRailToolId::Snippets,
        ToolRailToolId::Tmux,
        ToolRailToolId::Ports,
        ToolRailToolId::System,
        ToolRailToolId::Containers,
    ] {
        assert_eq!(
            default.effective_zone(ToolbarItemId::Tool(tool)),
            ToolbarZone::RightMain
        );
    }
    assert_eq!(
        serde_json::to_string(&ToolRailToolId::Containers).expect("container tool serializes"),
        "\"containers\""
    );
    assert_eq!(
        serde_json::from_str::<ToolRailToolId>("\"containers\"")
            .expect("container tool deserializes"),
        ToolRailToolId::Containers
    );
    for (zone, wire) in [
        (ToolbarZone::TopLeft, "\"topLeft\""),
        (ToolbarZone::TopRight, "\"topRight\""),
        (ToolbarZone::LeftBottom, "\"leftBottom\""),
        (ToolbarZone::LeftBottomRight, "\"leftBottomRight\""),
        (ToolbarZone::RightMain, "\"rightMain\""),
        (ToolbarZone::RightBottom, "\"rightBottom\""),
    ] {
        assert_eq!(serde_json::to_string(&zone).expect("zone serializes"), wire);
        assert_eq!(
            serde_json::from_str::<ToolbarZone>(wire).expect("zone deserializes"),
            zone
        );
    }
    for (action, wire) in [
        (
            WorkbenchActionItemId::ToggleHostSidebar,
            "toggleHostSidebar",
        ),
        (WorkbenchActionItemId::CommandPalette, "commandPalette"),
        (WorkbenchActionItemId::Settings, "settings"),
        (WorkbenchActionItemId::CreateHost, "createHost"),
        (WorkbenchActionItemId::SftpWorkbench, "sftpWorkbench"),
    ] {
        let item = ToolbarItemId::Action(action);
        assert_eq!(ToolbarItemId::from_id(wire).expect("valid action id"), item);
        assert_eq!(item.as_str(), wire);
    }

    let mut legacy = SettingsSnapshot::default();
    legacy
        .tool_rail
        .order
        .retain(|item| *item != ToolbarItemId::Tool(ToolRailToolId::Containers));
    legacy
        .tool_rail
        .panel_placements
        .remove(&ToolRailToolId::Containers);
    legacy
        .tool_rail
        .panel_placements
        .insert(ToolRailToolId::Context, ToolRailPanelPlacement::Bottom);
    let mut expected_order = legacy.tool_rail.order.clone();
    expected_order.push(ToolbarItemId::Tool(ToolRailToolId::Containers));

    let validated = legacy.validated()?;
    assert_eq!(validated.tool_rail.order, expected_order);
    assert_eq!(
        validated
            .tool_rail
            .effective_panel_placement(ToolRailToolId::Containers),
        ToolRailPanelPlacement::Attached
    );
    assert_eq!(
        validated
            .tool_rail
            .effective_panel_placement(ToolRailToolId::Context),
        ToolRailPanelPlacement::Bottom
    );
    Ok(())
}

/// 主机栏开关禁止放入左底左右两区以防自锁，归一化与查询入口都会自动纠正回顶左区；全部隐藏被允许。
///
/// @author kongweiguang
#[test]
fn tool_rail_enforces_toggle_sidebar_zone_guard_and_allows_hiding_all_items() -> AppResult<()> {
    let toggle = ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar);
    for forbidden in [ToolbarZone::LeftBottom, ToolbarZone::LeftBottomRight] {
        assert!(!toggle.allows_zone(forbidden));
        assert!(ToolbarItemId::Action(WorkbenchActionItemId::Settings).allows_zone(forbidden));
        assert!(ToolbarItemId::Tool(ToolRailToolId::Sftp).allows_zone(forbidden));
    }
    for zone in [
        ToolbarZone::TopLeft,
        ToolbarZone::TopRight,
        ToolbarZone::RightMain,
        ToolbarZone::RightBottom,
    ] {
        assert!(toggle.allows_zone(zone));
    }

    for forbidden in [ToolbarZone::LeftBottom, ToolbarZone::LeftBottomRight] {
        let mut snapshot = SettingsSnapshot::default();
        snapshot.tool_rail.zones.insert(toggle, forbidden);
        assert_eq!(
            snapshot.tool_rail.effective_zone(toggle),
            ToolbarZone::TopLeft
        );
        snapshot.tool_rail.hidden = ToolbarItemId::default_toolbar_order();

        let validated = snapshot.validated()?;
        assert_eq!(
            validated.tool_rail.zones.get(&toggle),
            Some(&ToolbarZone::TopLeft)
        );
        assert_eq!(
            validated.tool_rail.hidden,
            ToolbarItemId::default_toolbar_order()
        );
        for item in ToolbarItemId::default_toolbar_order() {
            assert!(validated.tool_rail.is_hidden(item));
        }
    }
    Ok(())
}

/// 共享 `reorder_drop_onto` 支持同区向前/向后互换、跨区投放、隐藏项恢复与防自锁拒绝。
///
/// @author kongweiguang
#[test]
fn tool_rail_reorder_drop_onto_supports_same_zone_swap_and_cross_zone_drop() {
    let toggle = ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar);
    let sftp_wb = ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench);
    let palette = ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette);
    let settings_btn = ToolbarItemId::Action(WorkbenchActionItemId::Settings);
    let create_host = ToolbarItemId::Action(WorkbenchActionItemId::CreateHost);
    let sftp = ToolbarItemId::Tool(ToolRailToolId::Sftp);
    let snippets = ToolbarItemId::Tool(ToolRailToolId::Snippets);
    let tmux = ToolbarItemId::Tool(ToolRailToolId::Tmux);
    let context = ToolbarItemId::Tool(ToolRailToolId::Context);
    let plugin = ToolbarItemId::Tool(
        ToolRailToolId::from_id("vendor.weather/panel").expect("valid plugin tool id"),
    );

    let zone_items = |rail: &ToolRailSettings, zone: ToolbarZone| -> Vec<ToolbarItemId> {
        rail.order
            .iter()
            .copied()
            .filter(|item| !rail.is_hidden(*item) && rail.effective_zone(*item) == zone)
            .collect()
    };

    let mut rail = ToolRailSettings::default();
    assert_eq!(
        zone_items(&rail, ToolbarZone::TopRight),
        vec![sftp_wb, palette]
    );

    // 1. 同区两项向后拖（0 -> 1）：插到目标之后实现稳定互换。
    assert!(rail.reorder_drop_onto(sftp_wb, palette, ToolbarZone::TopRight));
    assert_eq!(
        zone_items(&rail, ToolbarZone::TopRight),
        vec![palette, sftp_wb]
    );

    // 2. 同区向前拖（1 -> 0）：插到目标之前还原位置。
    assert!(rail.reorder_drop_onto(sftp_wb, palette, ToolbarZone::TopRight));
    assert_eq!(
        zone_items(&rail, ToolbarZone::TopRight),
        vec![sftp_wb, palette]
    );

    // 3. 同区多项向后拖（Sftp -> Tmux）：Sftp 应落到 Tmux 之后。
    assert!(rail.reorder_drop_onto(sftp, tmux, ToolbarZone::RightMain));
    let right_main = zone_items(&rail, ToolbarZone::RightMain);
    let snippets_pos = right_main
        .iter()
        .position(|item| *item == snippets)
        .expect("snippets visible");
    let tmux_pos = right_main
        .iter()
        .position(|item| *item == tmux)
        .expect("tmux visible");
    let sftp_pos = right_main
        .iter()
        .position(|item| *item == sftp)
        .expect("sftp visible");
    assert!(snippets_pos < tmux_pos && tmux_pos < sftp_pos);

    // 4. 跨区投放（源项在全局 order 中位于目标之后）：落到目标之前并切换分区。
    assert!(rail.reorder_drop_onto(settings_btn, palette, ToolbarZone::TopRight));
    assert_eq!(rail.effective_zone(settings_btn), ToolbarZone::TopRight);
    assert_eq!(
        zone_items(&rail, ToolbarZone::TopRight),
        vec![sftp_wb, settings_btn, palette]
    );

    // 5. 跨区投放（源项在全局 order 中位于目标之前）：仍插到目标之前。
    assert!(rail.reorder_drop_onto(sftp_wb, create_host, ToolbarZone::LeftBottomRight));
    assert_eq!(rail.effective_zone(sftp_wb), ToolbarZone::LeftBottomRight);
    assert_eq!(
        zone_items(&rail, ToolbarZone::LeftBottomRight),
        vec![sftp_wb, create_host]
    );

    // 6. 隐藏项拖放到目标上：取消隐藏并插到目标之前。
    rail.hidden.push(settings_btn);
    assert!(rail.is_hidden(settings_btn));
    assert!(rail.reorder_drop_onto(settings_btn, palette, ToolbarZone::TopRight));
    assert!(!rail.is_hidden(settings_btn));
    assert_eq!(
        zone_items(&rail, ToolbarZone::TopRight),
        vec![settings_btn, palette]
    );

    // 7. 尚未进入 order 的插件项拖放到目标上时会自动补入并归入目标区。
    assert!(rail.reorder_drop_onto(plugin, create_host, ToolbarZone::LeftBottomRight));
    assert_eq!(
        zone_items(&rail, ToolbarZone::LeftBottomRight),
        vec![sftp_wb, plugin, create_host]
    );

    // 8. 非法投放（自身、退役 Context、主机栏开关落入左底双区）全部拒绝且不改状态。
    let snapshot = rail.clone();
    assert!(!rail.reorder_drop_onto(palette, palette, ToolbarZone::TopRight));
    assert!(!rail.reorder_drop_onto(context, palette, ToolbarZone::TopRight));
    assert!(!rail.reorder_drop_onto(toggle, settings_btn, ToolbarZone::LeftBottom));
    assert!(!rail.reorder_drop_onto(toggle, create_host, ToolbarZone::LeftBottomRight));
    assert_eq!(rail, snapshot);
}

/// 共享 `reorder_drop_at_zone_end` 支持非空区尾插、空区追加、幂等无变更判断与防自锁拒绝。
///
/// @author kongweiguang
#[test]
fn tool_rail_reorder_drop_at_zone_end_appends_to_empty_and_non_empty_zones() {
    let toggle = ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar);
    let sftp_wb = ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench);
    let palette = ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette);
    let create_host = ToolbarItemId::Action(WorkbenchActionItemId::CreateHost);
    let logs = ToolbarItemId::Tool(ToolRailToolId::Logs);
    let ports = ToolbarItemId::Tool(ToolRailToolId::Ports);
    let context = ToolbarItemId::Tool(ToolRailToolId::Context);

    let zone_items = |rail: &ToolRailSettings, zone: ToolbarZone| -> Vec<ToolbarItemId> {
        rail.order
            .iter()
            .copied()
            .filter(|item| !rail.is_hidden(*item) && rail.effective_zone(*item) == zone)
            .collect()
    };

    let mut rail = ToolRailSettings::default();

    // 1. 非空区同区前项拖到末尾：移至当前末项之后。
    assert!(rail.reorder_drop_at_zone_end(sftp_wb, ToolbarZone::TopRight));
    assert_eq!(
        zone_items(&rail, ToolbarZone::TopRight),
        vec![palette, sftp_wb]
    );

    // 2. 已是目标区最后可见项再拖到同区末尾：无变更返回 false。
    let before_noop = rail.clone();
    assert!(!rail.reorder_drop_at_zone_end(sftp_wb, ToolbarZone::TopRight));
    assert!(!rail.reorder_drop_at_zone_end(toggle, ToolbarZone::TopLeft));
    assert_eq!(rail, before_noop);

    // 3. 跨区拖入非空区末尾：插到该区最后一个可见项之后。
    assert!(rail.reorder_drop_at_zone_end(logs, ToolbarZone::LeftBottomRight));
    assert_eq!(rail.effective_zone(logs), ToolbarZone::LeftBottomRight);
    assert_eq!(
        zone_items(&rail, ToolbarZone::LeftBottomRight),
        vec![create_host, logs]
    );

    // 4. 拖入空区末尾（RightBottom 此时为空）：追加到 order 末尾并归入目标区。
    assert!(zone_items(&rail, ToolbarZone::RightBottom).is_empty());
    assert!(rail.reorder_drop_at_zone_end(ports, ToolbarZone::RightBottom));
    assert_eq!(rail.effective_zone(ports), ToolbarZone::RightBottom);
    assert_eq!(zone_items(&rail, ToolbarZone::RightBottom), vec![ports]);
    assert_eq!(rail.order.last(), Some(&ports));

    // 5. 隐藏项拖到末尾：取消隐藏并落入目标区。
    rail.hidden.push(ports);
    assert!(rail.reorder_drop_at_zone_end(ports, ToolbarZone::RightBottom));
    assert!(!rail.is_hidden(ports));
    assert_eq!(zone_items(&rail, ToolbarZone::RightBottom), vec![ports]);

    // 6. 拒绝 Context 与主机栏开关落入左底双区。
    let snapshot = rail.clone();
    assert!(!rail.reorder_drop_at_zone_end(context, ToolbarZone::RightMain));
    assert!(!rail.reorder_drop_at_zone_end(toggle, ToolbarZone::LeftBottom));
    assert!(!rail.reorder_drop_at_zone_end(toggle, ToolbarZone::LeftBottomRight));
    assert_eq!(rail, snapshot);
}

/// 遗留 TOML 中的 `bottom = ["ports"]` 在缺少显式 `zones` 时完整接管右底区并清空 `bottom`。
///
/// @author kongweiguang
#[test]
fn legacy_tool_rail_bottom_maps_into_zones_and_clears_bottom_field() -> AppResult<()> {
    let decoded: ToolRailSettings = toml::from_str(
        r#"
        order = ["sftp", "ports", "logs"]
        bottom = ["ports"]
        "#,
    )
    .expect("legacy toolRail TOML decodes");
    let snapshot = SettingsSnapshot {
        tool_rail: decoded,
        ..SettingsSnapshot::default()
    };
    let validated = snapshot.validated()?;

    assert!(validated.tool_rail.bottom.is_empty());
    assert_eq!(
        validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Ports)),
        ToolbarZone::RightBottom
    );
    assert_eq!(
        validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Logs)),
        ToolbarZone::RightMain
    );
    assert_eq!(
        validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Sftp)),
        ToolbarZone::RightMain
    );
    let encoded = toml::to_string(&validated.tool_rail).expect("encode normalized toolRail");
    assert!(!encoded.contains("bottom ="));
    Ok(())
}

/// 仅有 `bottom = ["sftp"]`（无 `zones`）的旧配置不会把 `logs` 强行拉回右底区；全新缺省配置保持 `logs` 默认在右底区。
///
/// @author kongweiguang
#[test]
fn legacy_tool_rail_bottom_replaces_default_right_bottom_without_pulling_logs_back() -> AppResult<()>
{
    let decoded: ToolRailSettings = toml::from_str(
        r#"
        bottom = ["sftp"]
        "#,
    )
    .expect("legacy bottom-only toolRail TOML decodes");
    assert!(decoded.zones.is_empty());
    let snapshot = SettingsSnapshot {
        tool_rail: decoded,
        ..SettingsSnapshot::default()
    };
    let validated = snapshot.validated()?;

    assert!(validated.tool_rail.bottom.is_empty());
    assert_eq!(
        validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Sftp)),
        ToolbarZone::RightBottom
    );
    assert_eq!(
        validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Logs)),
        ToolbarZone::RightMain
    );

    let fresh_empty: ToolRailSettings = toml::from_str("").expect("empty toolRail TOML decodes");
    assert!(fresh_empty.zones.is_empty());
    assert!(fresh_empty.bottom.is_empty());
    let fresh_snapshot = SettingsSnapshot {
        tool_rail: fresh_empty,
        ..SettingsSnapshot::default()
    };
    let fresh_validated = fresh_snapshot.validated()?;
    assert!(fresh_validated.tool_rail.bottom.is_empty());
    assert_eq!(
        fresh_validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Logs)),
        ToolbarZone::RightBottom
    );
    assert_eq!(
        fresh_validated
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Sftp)),
        ToolbarZone::RightMain
    );
    Ok(())
}

#[derive(Clone)]
struct SettingsState {
    settings: SettingsSnapshot,
    revision: Option<ConfigRevision>,
    next_revision: u64,
    saves: usize,
}

#[derive(Clone)]
struct MemoryConfigurationRepository {
    state: Arc<Mutex<SettingsState>>,
}

/// 快速打开、退出和终端搜索默认键位保留正确作用范围及平台修饰键。
///
/// @author kongweiguang
#[test]
fn defaults_include_quick_open_and_command_palette_bindings() {
    let settings = SettingsSnapshot::default();
    let quick_open = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "workspace.quickOpen")
        .expect("Quick Open default exists");
    let command_palette = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "workspace.commandPalette")
        .expect("Command Palette default exists");
    let terminal_search = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "terminal.search")
        .expect("Terminal Search default exists");
    let terminal_clear_scrollback = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "terminal.clearScrollback")
        .expect("Terminal Clear Scrollback default exists");
    let application_quit = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "application.quit")
        .expect("application quit default exists");

    assert_eq!(quick_open.scope, KeybindingScope::Workspace);
    assert_eq!(quick_open.windows_binding, "Ctrl+P");
    assert_eq!(quick_open.mac_binding, "Cmd+P");
    assert_eq!(command_palette.scope, KeybindingScope::Workspace);
    assert_eq!(command_palette.windows_binding, "Ctrl+Shift+P");
    assert_eq!(command_palette.mac_binding, "Cmd+Shift+P");
    assert_eq!(terminal_search.scope, KeybindingScope::Terminal);
    assert_eq!(terminal_search.windows_binding, "Ctrl+F");
    assert_eq!(terminal_search.mac_binding, "Cmd+F");
    assert_eq!(terminal_clear_scrollback.scope, KeybindingScope::Terminal);
    assert_eq!(terminal_clear_scrollback.binding, "Ctrl+Shift+K");
    assert_eq!(terminal_clear_scrollback.windows_binding, "Ctrl+Shift+K");
    assert_eq!(terminal_clear_scrollback.mac_binding, "Cmd+K");
    assert_eq!(application_quit.scope, KeybindingScope::Global);
    assert_eq!(application_quit.windows_binding, "Ctrl+Shift+Q");
    assert_eq!(application_quit.mac_binding, "Cmd+Q");

    let terminal_paste = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "terminal.paste")
        .expect("terminal paste default exists");
    assert_eq!(terminal_paste.binding, "");
    assert_eq!(terminal_paste.windows_binding, "Ctrl+V");
    assert_eq!(
        terminal_paste.linux_binding.as_deref(),
        Some("Ctrl+Shift+V")
    );
    assert_eq!(terminal_paste.mac_binding, "Cmd+V");
    assert_eq!(terminal_paste.scope, KeybindingScope::Terminal);
}

/// 正常校验保留缺失动作和显式空列表，避免把用户移除动作误当成旧数据。
///
/// @author kongweiguang
#[test]
fn validated_settings_preserves_missing_actions_and_empty_keybindings() {
    let mut settings = SettingsSnapshot::default();
    settings.keybindings.retain(|binding| {
        !matches!(
            binding.action.as_str(),
            "application.quit" | "terminal.paste"
        )
    });
    let validated = settings.validated().expect("partial settings validate");
    assert!(validated.keybindings.iter().all(|binding| !matches!(
        binding.action.as_str(),
        "application.quit" | "terminal.paste"
    )));

    let mut intentionally_empty = SettingsSnapshot::default();
    intentionally_empty.keybindings.clear();
    assert!(
        intentionally_empty
            .validated()
            .expect("empty keybindings remain valid")
            .keybindings
            .is_empty()
    );
}

/// 用户已显式配置的 paste 行优先于升级默认值，包括逐平台禁用状态。
///
/// @author kongweiguang
#[test]
fn validated_settings_preserves_explicitly_disabled_paste_bindings() {
    let mut settings = SettingsSnapshot::default();
    let paste = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.paste")
        .expect("paste default exists");
    paste.binding.clear();
    paste.windows_binding.clear();
    paste.linux_binding = Some(String::new());
    paste.mac_binding.clear();

    let validated = settings.validated().expect("explicit disable validates");
    let paste = validated
        .keybindings
        .iter()
        .find(|binding| binding.action == "terminal.paste")
        .expect("explicit paste row remains");

    assert!(paste.binding.is_empty());
    assert!(paste.windows_binding.is_empty());
    assert_eq!(paste.linux_binding.as_deref(), Some(""));
    assert!(paste.mac_binding.is_empty());
}

/// 新字段仍遵守既有输入长度上限，防止设置投影保存无法解析的超长绑定。
///
/// @author kongweiguang
#[test]
fn optional_platform_bindings_obey_the_existing_length_limit() {
    let mut settings = SettingsSnapshot::default();
    let paste = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.paste")
        .expect("paste default exists");
    paste.linux_binding = Some("x".repeat(129));
    assert!(settings.validated().is_err());
}

/// 布局尺寸只钳制用户持久意图，不将窗口响应式尺寸带入设置快照。
///
/// @author kongweiguang
#[test]
fn validated_workbench_layout_bounds_logical_content_dimensions() {
    let mut settings = SettingsSnapshot::default();
    assert_eq!(settings.workbench_layout.top_panel_height, 240);
    assert_eq!(settings.workbench_layout.bottom_panel_height, 240);
    settings.workbench_layout.host_sidebar_width = 1;
    settings
        .workbench_layout
        .dock_panel_widths
        .insert(ToolRailToolId::Sftp, u16::MAX);
    settings
        .workbench_layout
        .dock_panel_widths
        .insert(ToolRailToolId::Containers, 1);
    settings.workbench_layout.top_panel_height = u16::MAX;
    settings.workbench_layout.bottom_panel_height = 0;

    let validated = settings.validated().expect("布局偏好保持可用");
    assert_eq!(validated.workbench_layout.host_sidebar_width, 168);
    assert_eq!(
        validated.workbench_layout.dock_panel_widths[&ToolRailToolId::Sftp],
        1_360
    );
    assert_eq!(
        validated.workbench_layout.dock_panel_widths[&ToolRailToolId::Containers],
        130
    );
    assert_eq!(validated.workbench_layout.top_panel_height, 4_000);
    assert_eq!(validated.workbench_layout.bottom_panel_height, 180);
    assert!(!validated.workbench_layout.host_sidebar_collapsed);
}

impl MemoryConfigurationRepository {
    /// 初始化纯 typed 内存端口，避免应用测试维护第二份 TOML 编解码器。
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SettingsState {
                settings: SettingsSnapshot::default(),
                revision: None,
                next_revision: 1,
                saves: 0,
            })),
        }
    }

    /// 模拟外部应用已经提交新 revision，供用例验证 stale CAS 不会覆盖它。
    fn replace_externally(&self, settings: SettingsSnapshot) {
        let mut state = self.state.lock().expect("settings state is not poisoned");
        state.settings = settings;
        state.revision = Some(ConfigRevision::from_sha256("external-revision".to_owned()));
    }
}

#[async_trait]
impl SettingsRepository for MemoryConfigurationRepository {
    /// 返回当前内存投影及其 revision，不通过序列化模拟磁盘读写。
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        let state = self.state.lock().expect("settings state is not poisoned");
        Ok(VersionedSettings {
            settings: state.settings.clone(),
            revision: state.revision.clone(),
        })
    }

    /// 仅在 revision 匹配时替换内存快照，使应用层保留仓储冲突语义。
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        let mut state = self.state.lock().expect("settings state is not poisoned");
        if state.revision != expected_revision {
            return Err(AppError::conflict("测试设置 revision 冲突"));
        }
        let revision =
            ConfigRevision::from_sha256(format!("typed-settings-{}", state.next_revision));
        state.next_revision += 1;
        state.saves += 1;
        state.settings = settings.clone();
        state.revision = Some(revision.clone());
        Ok(VersionedSettings {
            settings,
            revision: Some(revision),
        })
    }
}

#[async_trait]
impl ConfigurationRepository for MemoryConfigurationRepository {
    /// 测试配置恒为可写状态，隔离启动恢复逻辑以专测应用用例。
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    /// 设置专用 fake 不承接原文编辑，避免测试重新引入 TOML parsing 路径。
    async fn read(&self, _path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        Err(AppError::unsupported("设置用例测试只允许 typed 仓储访问"))
    }

    /// 设置专用 fake 不模拟原始文件写入，CAS 由 typed 端口直接验证。
    async fn write(
        &self,
        _path: ConfigDocumentPath,
        _source: String,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported("设置用例测试只允许 typed 仓储访问"))
    }

    /// 测试仓储不播种应用指南，沿用当前版本状态。
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationGuideStatus::Current
    }
}

/// 成功保存只在应用验证后转发 typed 快照，并返回仓储发出的新 revision。
#[tokio::test]
async fn settings_use_case_saves_typed_projection_with_revision() {
    let repository = MemoryConfigurationRepository::new();
    let service = PreferencesService::new(Arc::new(repository.clone()));
    let initial = service
        .load_settings()
        .await
        .expect("typed default settings load");
    let mut changed = initial.settings;
    changed.theme_mode = ThemeMode::Light;

    let saved = service
        .save_settings(changed.clone(), initial.revision)
        .await
        .expect("typed settings save succeeds");
    let reloaded = service
        .load_settings()
        .await
        .expect("typed settings reload succeeds");

    assert_eq!(saved.settings, changed);
    assert_eq!(reloaded.settings, changed);
    assert!(saved.revision.is_some());
}

/// 非法快照在 application 边界拒绝，仓储写入次数与当前值均保持不变。
#[tokio::test]
async fn invalid_settings_are_rejected_before_repository_write() {
    let repository = MemoryConfigurationRepository::new();
    let service = PreferencesService::new(Arc::new(repository.clone()));
    let loaded = service
        .load_settings()
        .await
        .expect("typed default settings load");
    let mut invalid = loaded.settings.clone();
    invalid.terminal.font_size = 9;

    assert!(
        service
            .save_settings(invalid, loaded.revision)
            .await
            .is_err()
    );
    assert_eq!(
        repository
            .state
            .lock()
            .expect("settings state is not poisoned")
            .saves,
        0
    );
}

/// 外部 revision 替換後保存返回衝突，原快照不被舊頁面內容覆蓋。
#[tokio::test]
async fn stale_settings_revision_is_returned_without_overwriting_external_change() {
    let repository = MemoryConfigurationRepository::new();
    let service = PreferencesService::new(Arc::new(repository.clone()));
    let loaded = service
        .load_settings()
        .await
        .expect("typed default settings load");
    let mut external = loaded.settings.clone();
    external.theme_mode = ThemeMode::Light;
    repository.replace_externally(external.clone());

    service
        .save_settings(loaded.settings, loaded.revision)
        .await
        .expect_err("stale settings revision must conflict");
    assert_eq!(
        service
            .load_settings()
            .await
            .expect("external typed value remains readable")
            .settings,
        external
    );
}

/// Agent 终端命令路由默认可见执行，旧设置缺少字段时仍保持既有交互。
///
/// 该开关由 MCP 在每次请求时读取已提交值，因此序列化字段名也是外部配置契约的一部分。
///
/// @author kongweiguang
#[test]
fn terminal_agent_command_routing_defaults_to_visible_and_uses_camel_case() {
    let default = SettingsSnapshot::default();
    assert!(default.terminal.agent_commands_in_terminal);

    let encoded = serde_json::to_value(&default).expect("encode settings snapshot");
    assert_eq!(
        encoded["terminal"]["agentCommandsInTerminal"],
        serde_json::json!(true)
    );

    let mut legacy = encoded;
    legacy["terminal"]
        .as_object_mut()
        .expect("terminal settings are an object")
        .remove("agentCommandsInTerminal");
    let restored: SettingsSnapshot =
        serde_json::from_value(legacy).expect("legacy settings can omit the routing field");
    assert!(
        restored.terminal.agent_commands_in_terminal,
        "missing field keeps the pre-change visible terminal behavior"
    );
}

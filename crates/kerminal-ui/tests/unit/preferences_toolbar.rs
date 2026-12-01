//! 设置页「工具栏」分类的核心纯逻辑编辑回归：分区切换、5 方向面板位置、显隐、全部显示与恢复默认。
//!
//! @author kongweiguang

use kerminal_application::preferences::{
    ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone,
    WorkbenchActionItemId,
};

use super::{
    ToolbarBucket, apply_drop_item_onto, apply_restore_default_editable, apply_set_item_visible,
    apply_set_item_zone, apply_set_tool_placement, apply_show_all_editable, bucket_items,
    editable_toolbar_items,
};

/// 切换分区遵循每项合法分区约束：`ToggleHostSidebar` 拒绝放入 `LeftBottom` 与 `LeftBottomRight`，其余项可自由移动。
///
/// @author kongweiguang
#[test]
fn toolbar_settings_zone_switch_enforces_toggle_sidebar_constraint() {
    let editable = editable_toolbar_items(&[]);
    let mut settings = ToolRailSettings::default();
    let toggle = ToolbarItemId::Action(WorkbenchActionItemId::ToggleHostSidebar);
    let settings_action = ToolbarItemId::Action(WorkbenchActionItemId::Settings);
    let logs = ToolbarItemId::Tool(ToolRailToolId::Logs);

    assert!(!apply_set_item_zone(
        &mut settings,
        &editable,
        toggle,
        ToolbarZone::LeftBottom
    ));
    assert!(!apply_set_item_zone(
        &mut settings,
        &editable,
        toggle,
        ToolbarZone::LeftBottomRight
    ));
    assert_eq!(settings.effective_zone(toggle), ToolbarZone::TopLeft);

    assert!(apply_set_item_zone(
        &mut settings,
        &editable,
        settings_action,
        ToolbarZone::LeftBottomRight
    ));
    assert_eq!(
        settings.effective_zone(settings_action),
        ToolbarZone::LeftBottomRight
    );

    assert!(apply_set_item_zone(
        &mut settings,
        &editable,
        logs,
        ToolbarZone::LeftBottom
    ));
    assert_eq!(settings.effective_zone(logs), ToolbarZone::LeftBottom);
}

/// 同组两项向后拖拽直接互换顺序（含可见区与已隐藏区），跨区拖入插入目标前。
///
/// @author kongweiguang
#[test]
fn toolbar_settings_drop_onto_swaps_two_items_forward_and_supports_hidden_bucket() {
    let editable = editable_toolbar_items(&[]);
    let mut settings = ToolRailSettings::default();
    let sftp = ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench);
    let palette = ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette);
    let top_right = ToolbarBucket::Zone(ToolbarZone::TopRight);

    assert_eq!(
        bucket_items(&settings, &editable, top_right),
        [sftp, palette]
    );
    // 前项拖到后项上：必须插到目标之后，完成两项互换而不是原地不动。
    assert!(apply_drop_item_onto(
        &mut settings,
        &editable,
        sftp,
        palette,
        top_right
    ));
    assert_eq!(
        bucket_items(&settings, &editable, top_right),
        [palette, sftp]
    );

    // 反向拖回原位。
    assert!(apply_drop_item_onto(
        &mut settings,
        &editable,
        sftp,
        palette,
        top_right
    ));
    assert_eq!(
        bucket_items(&settings, &editable, top_right),
        [sftp, palette]
    );

    // 已隐藏区同组两项向后拖拽同样支持互换。
    assert!(apply_set_item_visible(
        &mut settings,
        &editable,
        sftp,
        false
    ));
    assert!(apply_set_item_visible(
        &mut settings,
        &editable,
        palette,
        false
    ));
    assert_eq!(
        bucket_items(&settings, &editable, ToolbarBucket::Hidden),
        [sftp, palette]
    );
    assert!(apply_drop_item_onto(
        &mut settings,
        &editable,
        sftp,
        palette,
        ToolbarBucket::Hidden
    ));
    assert_eq!(
        bucket_items(&settings, &editable, ToolbarBucket::Hidden),
        [palette, sftp]
    );
}

/// 工具项支持完整 5 方向面板打开位置（上/下/左/右/悬浮框），切换立即生效且不损坏其它工具配置。
///
/// @author kongweiguang
#[test]
fn toolbar_settings_supports_all_five_panel_placements() {
    let editable = editable_toolbar_items(&[]);
    let mut settings = ToolRailSettings::default();
    for placement in [
        ToolRailPanelPlacement::Top,
        ToolRailPanelPlacement::Bottom,
        ToolRailPanelPlacement::Left,
        ToolRailPanelPlacement::Center,
        ToolRailPanelPlacement::Attached,
    ] {
        assert!(apply_set_tool_placement(
            &mut settings,
            &editable,
            ToolRailToolId::Logs,
            placement
        ));
        assert_eq!(
            settings.effective_panel_placement(ToolRailToolId::Logs),
            placement
        );
    }
}

/// 隐藏、全部显示与恢复默认闭环：允许隐藏全部可编辑项，全部显示恢复可见，恢复默认重置顺序、分区与方向。
///
/// @author kongweiguang
#[test]
fn toolbar_settings_visibility_show_all_and_restore_default() {
    let editable = editable_toolbar_items(&[]);
    let mut settings = ToolRailSettings::default();
    let sftp = ToolbarItemId::Tool(ToolRailToolId::Sftp);
    let palette = ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette);

    assert!(apply_set_item_visible(
        &mut settings,
        &editable,
        sftp,
        false
    ));
    assert!(apply_set_item_visible(
        &mut settings,
        &editable,
        palette,
        false
    ));
    assert!(settings.is_hidden(sftp));
    assert!(settings.is_hidden(palette));

    assert!(apply_set_item_zone(
        &mut settings,
        &editable,
        sftp,
        ToolbarZone::TopLeft
    ));
    assert!(apply_set_tool_placement(
        &mut settings,
        &editable,
        ToolRailToolId::Sftp,
        ToolRailPanelPlacement::Top
    ));

    assert!(apply_show_all_editable(&mut settings, &editable));
    assert!(!settings.is_hidden(sftp));
    assert!(!settings.is_hidden(palette));
    // 全部显示只恢复显隐，不重置用户的分区与方向偏好。
    assert_eq!(settings.effective_zone(sftp), ToolbarZone::TopLeft);
    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Sftp),
        ToolRailPanelPlacement::Top
    );

    assert!(apply_restore_default_editable(&mut settings, &editable));
    assert_eq!(settings.effective_zone(sftp), ToolbarZone::RightMain);
    assert_eq!(
        settings.effective_panel_placement(ToolRailToolId::Sftp),
        ToolRailPanelPlacement::Attached
    );
    assert!(settings.hidden.is_empty());
}

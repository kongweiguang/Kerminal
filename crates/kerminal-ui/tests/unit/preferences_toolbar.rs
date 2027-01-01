//! In the "Toolbar" category of the settings page, the core logical operations for regression include: switching between partitions, adjusting the position of the 5-direction panel, enabling or disabling certain functions, displaying all options, and restoring default settings.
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

/// Switching between partitions follows the rules applicable to each type of valid partition: `ToggleHostSidebar` cannot be placed in `LeftBottom` or `LeftBottomRight`. Other partitions can be moved freely.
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

/// The two items in the same group can be directly swapped by dragging them backward. This includes both visible and hidden items. Drag these items into the target area before inserting them there.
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
    // The previous item must be moved after the subsequent item. It’s necessary to insert itself behind the target item, thereby completing the exchange between both items, rather than staying in place unchanged.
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

    // Drag it back to its original position.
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

    // In the hidden area, two items in the same group can be swapped by dragging them towards each other.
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

/// The tool menu supports opening the panel in all five directions: up/down/left/right, or by hovering over the panel. This change takes effect immediately, and does not affect other tool configurations.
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

/// Hide, display all items, and restore the default end-to-end settings: Allows hiding all editable items, displays all items again, and restores the default order, partitions, and directions.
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
    // All settings are displayed. Only the visibility of items is restored; user preferences for partitions and directions are not reset.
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

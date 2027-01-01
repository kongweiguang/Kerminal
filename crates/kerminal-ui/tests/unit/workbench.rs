//! Test the layout of the workbench and tools; do not create GPUI Entities or actual terminal processes.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use gpui_kit::px;
use kerminal_application::preferences::{
    InterfaceDensity, SettingsSnapshot, ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId,
    ToolbarItemId, ToolbarZone, WorkbenchLayoutSettings,
};
use kerminal_application::workspace::{WorkspaceSessionSnapshot, WorkspaceSessionTab};
use kerminal_domain::{
    identity::{PaneId, TabId},
    workspace::{SplitDirection, TerminalLayoutNode},
};

use crate::root::workbench::{
    ToolRailPanelSlots, ToolRailPanelState, attached_dock_default_width,
    compact_tool_drawer_should_be_visible, focused_workspace_pane, forward_form_status_bottom,
    forward_form_status_on_top, sidebar_expansion_needs_drawer, tool_rail_button_height,
    tool_rail_label,
};

/// Notification is displayed only when the original tunnel form is at its topmost level. Other, higher-priority interfaces such as those related to authentication continue to be obscured, and notifications are paused during their operation.
///
/// @author kongweiguang
#[test]
fn forward_form_status_respects_modal_ownership_and_priority() {
    assert!(forward_form_status_on_top(true, true, false));
    assert!(!forward_form_status_on_top(false, true, false));
    assert!(!forward_form_status_on_top(true, false, false));
    assert!(!forward_form_status_on_top(true, true, true));
}

/// The status overlay avoids the single-line form and the double-line footer in narrow windows, without changing the height of the form layout.
///
/// @author kongweiguang
#[test]
fn forward_form_status_clears_the_footer_in_wide_and_narrow_layouts() {
    assert_eq!(forward_form_status_bottom(988.), 80.);
    assert_eq!(forward_form_status_bottom(360.), 124.);
}

/// When there is not enough space to expand the host column, the directory drawer must be displayed immediately. Any attempt to collapse the column or use a wider window will not resolve the issue.
///
/// @author kongweiguang
#[test]
fn sidebar_expansion_in_compact_budget_opens_a_reachable_drawer() {
    assert!(sidebar_expansion_needs_drawer(false, true));
    assert!(!sidebar_expansion_needs_drawer(true, true));
    assert!(!sidebar_expansion_needs_drawer(false, false));
    assert!(!sidebar_expansion_needs_drawer(true, false));
}

/// The narrow window tool drawer will use the recorded width, and will be constrained to a maximum of 440px. This does not require any changes to user preferences.
///
/// @author kongweiguang
#[test]
fn compact_drawer_keeps_side_width_and_fits_the_actual_viewport() {
    use crate::root::workbench_drawers::tool_drawer_width;
    assert_eq!(tool_drawer_width(832., 52., 44., 324.), 324.);
    assert_eq!(tool_drawer_width(300., 52., 44., 324.), 204.);
    assert_eq!(tool_drawer_width(40., 52., 44., 324.), 0.);
    assert_eq!(tool_drawer_width(1200., 52., 44., 1000.), 440.);
    assert_eq!(tool_drawer_width(832., 52., 44., f32::NAN), 364.);
    assert_eq!(tool_drawer_width(832., 52., 44., 40.), 134.);
    assert_eq!(tool_drawer_width(2000., 52., 44., 2000.), 440.);
}

/// Files and containers retain the old configuration, allowing users to place them in any of the supported locations.
///
/// @author kongweiguang
#[test]
fn file_and_container_tools_follow_the_configured_panel_slot_without_rewriting_settings() {
    for tool in [ToolRailToolId::Sftp, ToolRailToolId::Containers] {
        for placement in [
            ToolRailPanelPlacement::Center,
            ToolRailPanelPlacement::Left,
            ToolRailPanelPlacement::Bottom,
            ToolRailPanelPlacement::Attached,
        ] {
            let mut settings = ToolRailSettings::default();
            settings.panel_placements.insert(tool, placement);
            let original = settings.clone();
            let mut state = ToolRailPanelState::default();
            state.toggle(&settings, tool);
            let panels = state.reproject(&settings);
            assert_eq!(
                panels.attached,
                (placement == ToolRailPanelPlacement::Attached).then_some(tool)
            );
            assert_eq!(
                panels.left,
                (placement == ToolRailPanelPlacement::Left).then_some(tool)
            );
            assert_eq!(
                panels.bottom,
                (placement == ToolRailPanelPlacement::Bottom).then_some(tool)
            );
            assert_eq!(
                panels.center,
                (placement == ToolRailPanelPlacement::Center).then_some(tool)
            );
            assert_eq!(settings, original);
        }
    }
}

/// Create a recursive layout with two leaves, and verify that the positioning of the toolbar depends on focus rather than the order of the panes.
fn split_layout(first: PaneId, second: PaneId) -> TerminalLayoutNode {
    TerminalLayoutNode::Split {
        id: "workbench-test-split".to_owned(),
        direction: SplitDirection::Horizontal,
        children: vec![
            TerminalLayoutNode::Pane { pane_id: first },
            TerminalLayoutNode::Pane { pane_id: second },
        ],
        sizes: None,
    }
}

/// Create a terminal tab and a snapshot of the typed workspace used in testing, to avoid implementing codec logic through JSON.
fn terminal_tab(id: TabId, layout: TerminalLayoutNode) -> WorkspaceSessionTab {
    WorkspaceSessionTab::Terminal {
        id,
        tab_group_id: None,
        title: "Terminal".to_owned(),
        machine_id: "local".to_owned(),
        layout,
    }
}

/// Only the minimum snapshot required for focus parsing is created; other application verifications are handled by WorkspaceSessionDocument.
/// @author kongweiguang
fn snapshot(
    active_tab_id: Option<TabId>,
    focused_pane_id: Option<PaneId>,
    terminal_tabs: Vec<WorkspaceSessionTab>,
) -> WorkspaceSessionSnapshot {
    WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id,
        focused_pane_id,
        selected_machine_id: None,
        terminal_tabs,
        terminal_panes: Vec::new(),
        tab_groups: BTreeMap::new(),
    }
}

/// The file tools use protocol-neutral names, but the internal SFTP ToolId remains unchanged to ensure compatibility with the saved layout.
///
/// @author kongweiguang
#[test]
fn file_tool_rail_label_is_transport_neutral() {
    let label = tool_rail_label(ToolRailToolId::Sftp).to_string();
    assert!(matches!(label.as_str(), "文件" | "Files"));
}

/// The container's entry point uses a separate, accessible identity, custom icons, and the same 360px default content width as those used for Files.
///
/// @author kongweiguang
#[test]
fn container_tool_rail_uses_container_identity_and_default_width() {
    assert_eq!(
        super::tool_rail_button_id(ToolRailToolId::Containers),
        "workbench-tool-containers"
    );
    assert!(matches!(
        crate::plugins::tools::builtin_presentation(ToolRailToolId::Containers)
            .expect("built-in container presentation")
            .icon(),
        crate::plugins::tools::ToolIcon::Builtin(gpui_kit::assets::IconName::Container)
    ));
    let label = tool_rail_label(ToolRailToolId::Containers).to_string();
    assert!(matches!(label.as_str(), "容器" | "Containers"));
    assert_eq!(attached_dock_default_width(1500.0), px(320.));
}

/// The default width of the dock’s outer border is set to 24% of the main panel’s total width. Additionally, the units used for the rail and gutter elements are retained separately.
///
/// @author kongweiguang
#[test]
fn tool_panel_default_width_uses_main_viewport_ratio_and_bounds() {
    use crate::root::workbench_layout::{
        initial_tool_panel_width, main_attached_dock_total_to_gpui_content_width,
    };

    assert_eq!(initial_tool_panel_width(1200.0), 340.0);
    assert_eq!(initial_tool_panel_width(1500.0), 360.0);
    assert_eq!(initial_tool_panel_width(2000.0), 444.0);
    assert_eq!(attached_dock_default_width(1200.0), px(300.));
    assert_eq!(attached_dock_default_width(1500.0), px(320.));
    assert_eq!(attached_dock_default_width(2000.0), px(404.));
    assert_eq!(main_attached_dock_total_to_gpui_content_width(300.0), 256.0);
    assert_eq!(main_attached_dock_total_to_gpui_content_width(360.0), 316.0);
}

/// The explicitly focused pane of the split active terminal should exclusively occupy the bottom tools, and should not switch back to the first pane during the render process.
#[test]
fn focused_pane_selects_matching_leaf_in_active_terminal_tab() {
    let tab_id = TabId::parse("tab-active").expect("valid tab ID");
    let first = PaneId::parse("pane-first").expect("valid pane ID");
    let focused = PaneId::parse("pane-focused").expect("valid pane ID");
    let state = snapshot(
        Some(tab_id.clone()),
        Some(focused.clone()),
        vec![terminal_tab(tab_id, split_layout(first, focused.clone()))],
    );

    assert_eq!(focused_workspace_pane(&state), Some(focused));
}

/// If the focus is on a non-active tab, the bottom toolbar should not accidentally be attached to another visible tab or from a previous session.
#[test]
fn focus_from_another_tab_is_not_reused() {
    let active_tab = TabId::parse("tab-active").expect("valid tab ID");
    let inactive_tab = TabId::parse("tab-inactive").expect("valid tab ID");
    let active_pane = PaneId::parse("pane-active").expect("valid pane ID");
    let inactive_pane = PaneId::parse("pane-inactive").expect("valid pane ID");
    let state = snapshot(
        Some(active_tab.clone()),
        Some(inactive_pane.clone()),
        vec![
            terminal_tab(active_tab, TerminalLayoutNode::pane(active_pane)),
            terminal_tab(inactive_tab, TerminalLayoutNode::pane(inactive_pane)),
        ],
    );

    assert_eq!(focused_workspace_pane(&state), None);
}

/// The file/SFTP activity tab doesn’t have any focus area, which means the old terminal toolbar cannot be displayed at the bottom.
#[test]
fn nonterminal_active_tab_has_no_terminal_tools_focus() {
    let active_tab = TabId::parse("tab-files").expect("valid tab ID");
    let stale_pane = PaneId::parse("pane-stale").expect("valid pane ID");
    let state = snapshot(
        Some(active_tab.clone()),
        Some(stale_pane.clone()),
        vec![WorkspaceSessionTab::SftpTransfer {
            id: active_tab,
            tab_group_id: None,
            title: "Files".to_owned(),
            machine_id: "local".to_owned(),
            left_host_id: None,
            locked_left_host_id: None,
            right_host_id: None,
            external_launch_id: None,
            initial_left_path: None,
            initial_right_path: None,
            initial_right_selection: None,
        }],
    );

    assert_eq!(focused_workspace_pane(&state), None);
}

/// If the focusedPaneId is not specified, a default panel will be used to avoid causing tool actions to be applied to the wrong terminal.
#[test]
fn missing_focus_does_not_fall_back_to_first_pane() {
    let tab_id = TabId::parse("tab-active").expect("valid tab ID");
    let pane_id = PaneId::parse("pane-first").expect("valid pane ID");
    let state = snapshot(
        Some(tab_id.clone()),
        None,
        vec![terminal_tab(tab_id, TerminalLayoutNode::pane(pane_id))],
    );

    assert_eq!(focused_workspace_pane(&state), None);
}

/// The order of tool entries, as well as whether they are hidden or placed at the bottom, take effect separately for the four-way host. The file location is explicitly configured, and does not rely on the old version's mandatory right-side behavior.
///
/// @author kongweiguang
#[test]
fn tool_rail_settings_project_entries_and_distinct_panel_hosts() {
    let mut settings = ToolRailSettings {
        order: vec![
            ToolbarItemId::Tool(ToolRailToolId::Sftp),
            ToolbarItemId::Tool(ToolRailToolId::System),
            ToolbarItemId::Tool(ToolRailToolId::Logs),
            ToolbarItemId::Tool(ToolRailToolId::Tmux),
            ToolbarItemId::Tool(ToolRailToolId::Snippets),
            ToolbarItemId::Tool(ToolRailToolId::Ports),
            ToolbarItemId::Tool(ToolRailToolId::AgentLauncher),
        ],
        hidden: vec![ToolbarItemId::Tool(ToolRailToolId::Snippets)],
        bottom: vec![ToolRailToolId::Logs, ToolRailToolId::Tmux],
        ..ToolRailSettings::default()
    };
    settings.zones.insert(
        ToolbarItemId::Tool(ToolRailToolId::Logs),
        ToolbarZone::RightBottom,
    );
    settings.zones.insert(
        ToolbarItemId::Tool(ToolRailToolId::Tmux),
        ToolbarZone::RightBottom,
    );
    settings
        .panel_placements
        .insert(ToolRailToolId::Sftp, ToolRailPanelPlacement::Attached);
    settings
        .panel_placements
        .insert(ToolRailToolId::System, ToolRailPanelPlacement::Left);
    settings
        .panel_placements
        .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Center);
    settings
        .panel_placements
        .insert(ToolRailToolId::Tmux, ToolRailPanelPlacement::Bottom);
    settings
        .panel_placements
        .insert(ToolRailToolId::Ports, ToolRailPanelPlacement::Top);

    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, ToolRailToolId::Sftp);
    state.toggle(&settings, ToolRailToolId::System);
    state.toggle(&settings, ToolRailToolId::Logs);
    state.toggle(&settings, ToolRailToolId::Tmux);
    state.toggle(&settings, ToolRailToolId::Ports);
    let layout = state.project(&settings);
    let entries = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );

    assert_eq!(
        entries.right_main,
        [
            ToolbarItemId::Tool(ToolRailToolId::Sftp),
            ToolbarItemId::Tool(ToolRailToolId::System),
            ToolbarItemId::Tool(ToolRailToolId::Ports),
            ToolbarItemId::Tool(ToolRailToolId::AgentLauncher),
        ]
    );
    assert_eq!(
        entries.right_bottom,
        [
            ToolbarItemId::Tool(ToolRailToolId::Logs),
            ToolbarItemId::Tool(ToolRailToolId::Tmux),
        ]
    );
    assert_eq!(
        layout.panels,
        ToolRailPanelSlots {
            attached: Some(ToolRailToolId::Sftp),
            left: Some(ToolRailToolId::System),
            top: Some(ToolRailToolId::Ports),
            bottom: Some(ToolRailToolId::Tmux),
            center: Some(ToolRailToolId::Logs),
        }
    );
    assert!(
        !entries
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Snippets))
    );
}

/// Files are projected to their normal positions. After the movement is performed, only the most recently opened items will be retained in the same direction. The replaced items will not be hidden on the right side.
///
/// @author kongweiguang
#[test]
fn tool_rail_reprojects_open_panels_after_settings_move() {
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(ToolRailToolId::Sftp, ToolRailPanelPlacement::Left);
    settings
        .panel_placements
        .insert(ToolRailToolId::Snippets, ToolRailPanelPlacement::Center);
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, ToolRailToolId::Sftp);
    state.toggle(&settings, ToolRailToolId::Snippets);

    assert_eq!(
        state.project(&settings).panels.left,
        Some(ToolRailToolId::Sftp)
    );
    // When two opened tools are moved in the same direction, the newer one will be retained; no new host will be created.
    settings
        .panel_placements
        .insert(ToolRailToolId::Sftp, ToolRailPanelPlacement::Left);
    settings
        .panel_placements
        .insert(ToolRailToolId::Snippets, ToolRailPanelPlacement::Left);
    let slots = state.reproject(&settings);

    assert_eq!(slots.left, Some(ToolRailToolId::Snippets));
    assert_eq!(slots.attached, None);
    assert_eq!(slots.center, None);
    assert_eq!(state.open_order, [ToolRailToolId::Snippets]);
}

/// Files and other tools are replaced in the same direction. Closing the current tool does not restore the panel that has been replaced; this has no impact on other directions.
///
/// @author kongweiguang
#[test]
fn tool_rail_toggle_preserves_other_zones_and_closes_current() {
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(ToolRailToolId::Sftp, ToolRailPanelPlacement::Left);
    settings
        .panel_placements
        .insert(ToolRailToolId::System, ToolRailPanelPlacement::Left);
    settings
        .panel_placements
        .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Center);
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, ToolRailToolId::Logs);
    state.toggle(&settings, ToolRailToolId::Sftp);
    state.toggle(&settings, ToolRailToolId::System);

    let slots = state.reproject(&settings);
    assert_eq!(slots.center, Some(ToolRailToolId::Logs));
    assert_eq!(slots.left, Some(ToolRailToolId::System));
    assert_eq!(slots.attached, None);
    assert!(!state.open_order.contains(&ToolRailToolId::Sftp));

    state.toggle(&settings, ToolRailToolId::System);
    assert_eq!(state.reproject(&settings).left, None);
    assert_eq!(
        state.reproject(&settings).center,
        Some(ToolRailToolId::Logs)
    );
}

/// After the user hides the panel entry, the already opened tools can still be seen in the list of entries and can be closed using the same action.
///
/// @author kongweiguang
#[test]
fn hidden_open_tool_remains_projected_until_closed() {
    let mut settings = ToolRailSettings::default();
    settings
        .hidden
        .push(ToolbarItemId::Tool(ToolRailToolId::Sftp));
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, ToolRailToolId::Sftp);

    let layout = state.project(&settings);
    let entries = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );
    assert!(
        entries
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Sftp))
    );
    assert_eq!(layout.panels.attached, Some(ToolRailToolId::Sftp));

    state.toggle(&settings, ToolRailToolId::Sftp);
    let after_close = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );
    assert!(
        !after_close
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Sftp))
    );
}

/// When entering the workspace for the first time, the terminal is isolated from the central space. The Agent remains in the Rail and can be activated by the user at any time.
///
/// @author kongweiguang
#[test]
fn default_tool_rail_starts_terminal_first_without_attached_panel() {
    let settings = ToolRailSettings::default();
    let mut state = ToolRailPanelState::default();
    let layout = state.project(&settings);
    let entries = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );

    assert_eq!(layout.panels.attached, None);
    assert!(
        entries
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::AgentLauncher))
    );
    assert!(
        !entries
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Context))
    );
}

/// The Context tool credentials from the old configuration can still be used, but users will not be able to access the UI or open any panels.
///
/// @author kongweiguang
#[test]
fn context_tool_is_ignored_in_legacy_rail_settings() {
    let mut settings = ToolRailSettings::default();
    let mut state = ToolRailPanelState::default();

    state.toggle(&settings, ToolRailToolId::Context);
    let layout = state.project(&settings);
    let entries = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );

    assert!(
        !entries
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Context))
    );
    assert!(
        !entries
            .right_bottom
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Context))
    );
    assert!(
        ![
            layout.panels.attached,
            layout.panels.left,
            layout.panels.top,
            layout.panels.bottom,
            layout.panels.center,
        ]
        .contains(&Some(ToolRailToolId::Context))
    );

    settings
        .order
        .insert(0, ToolbarItemId::Tool(ToolRailToolId::Context));
    settings.bottom.push(ToolRailToolId::Context);
    settings
        .panel_placements
        .insert(ToolRailToolId::Context, ToolRailPanelPlacement::Center);
    let layout = state.project(&settings);
    let entries = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );
    assert!(
        !entries
            .right_main
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Context))
    );
    assert!(
        !entries
            .right_bottom
            .contains(&ToolbarItemId::Tool(ToolRailToolId::Context))
    );
    assert_eq!(layout.panels.center, None);
}

/// When all toolbar items are hidden or removed from the right rail, the right rail becomes empty, allowing the right rail to automatically hide and restore its width to the workspace, without changing user preferences.
///
/// @author kongweiguang
#[test]
fn hiding_all_right_rail_tools_projects_empty_rail_without_mutating_settings() {
    let mut settings = ToolRailSettings::default();
    settings
        .order
        .retain(|item| *item != ToolbarItemId::Tool(ToolRailToolId::AgentLauncher));
    settings.hidden = settings.order.clone();
    let hidden_before_projection = settings.hidden.clone();
    let state = ToolRailPanelState::default();
    let entries = super::super::toolbar_chrome::project_toolbar_zones(
        &settings,
        |tool| state.contains_open_tool(tool),
        |_| true,
    );

    assert!(entries.right_main.is_empty());
    assert!(entries.right_bottom.is_empty());
    assert!(entries.right_rail_is_empty());
    assert_eq!(settings.hidden, hidden_before_projection);
}

/// All tools on the right side share a default width, and changes in the running state of the Agent do not affect the geometry of the workspace.
///
/// @author kongweiguang
#[test]
fn attached_tool_defaults_keep_sftp_and_agent_width_rules() {
    assert_eq!(attached_dock_default_width(1500.0), px(320.));
    assert_eq!(attached_dock_default_width(1500.0), px(320.));
    assert_eq!(attached_dock_default_width(1500.0), px(320.));
    assert_eq!(attached_dock_default_width(1500.0), px(320.));
}

/// The density token also determines the height of the buttons on the right side of the interface. This height is kept consistent with the budget allocated for overflow slots.
///
/// @author kongweiguang
#[test]
fn rail_button_height_matches_density_and_overflow_budgets() {
    for (density, expected_height) in [
        (InterfaceDensity::Compact, 28.0),
        (InterfaceDensity::Comfortable, 32.0),
        (InterfaceDensity::Spacious, 36.0),
    ] {
        let button_height = tool_rail_button_height(density);
        assert_eq!(button_height, expected_height);
        let (main_budget, bottom_budget) =
            crate::root::workbench_layout::right_rail_toolbar_slot_budgets(
                400.0,
                8.0,
                button_height,
                4.0,
                5,
                2,
            );
        assert!(main_budget >= 1);
        assert!(bottom_budget >= 1);
    }
}

/// The custom width is shared among all hosts. Changing the host does not affect the size, and dragging back to the default value will clear any shared overrides.
///
/// @author kongweiguang
#[test]
fn attached_width_memory_is_shared_across_tools_and_default_resets_it() {
    let mut state = ToolRailPanelState::default();
    let sftp_default = attached_dock_default_width(1500.0);
    let containers_default = attached_dock_default_width(1500.0);
    let agent_default = attached_dock_default_width(1500.0);

    state.remember_attached_width(ToolRailToolId::Sftp, sftp_default, sftp_default);
    state.remember_attached_width(ToolRailToolId::Containers, px(604.), containers_default);
    state.remember_attached_width(ToolRailToolId::AgentLauncher, px(392.), agent_default);
    state.remember_attached_width(ToolRailToolId::Sftp, px(548.), sftp_default);

    let mut settings = ToolRailSettings::default();
    settings.order.reverse();
    state.project(&settings);
    for tool in [
        ToolRailToolId::Sftp,
        ToolRailToolId::Containers,
        ToolRailToolId::AgentLauncher,
    ] {
        assert_eq!(state.attached_width(tool), Some(px(548.)));
    }

    state.remember_attached_width(ToolRailToolId::Sftp, sftp_default, sftp_default);
    assert_eq!(state.attached_width(ToolRailToolId::Sftp), None);
    assert_eq!(state.attached_width(ToolRailToolId::Containers), None);
    assert_eq!(state.attached_width(ToolRailToolId::AgentLauncher), None);
}

/// Each workspace tab remembers the tools it has opened. When switching between tabs, the original order is restored, and any cached data from closed tabs is cleared.
///
/// @author kongweiguang
#[test]
fn tool_open_order_is_cached_per_tab_and_pruned_when_tabs_close() {
    let first_tab = TabId::parse("tab-first").expect("valid tab ID");
    let second_tab = TabId::parse("tab-second").expect("valid tab ID");
    let live_tabs = [first_tab.clone(), second_tab.clone()];
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Bottom);
    let mut state = ToolRailPanelState::default();

    assert_eq!(
        state.activate_tab(Some(first_tab.clone()), &live_tabs, false),
        Some(false)
    );
    state.toggle(&settings, ToolRailToolId::Sftp);
    state.toggle(&settings, ToolRailToolId::Logs);
    let first_panels = state.project(&settings).panels;
    assert_eq!(first_panels.attached, Some(ToolRailToolId::Sftp));
    assert_eq!(first_panels.bottom, Some(ToolRailToolId::Logs));

    assert_eq!(
        state.activate_tab(Some(second_tab.clone()), &live_tabs, false),
        Some(false)
    );
    assert_eq!(
        state.project(&settings).panels,
        ToolRailPanelSlots {
            attached: Some(ToolRailToolId::Sftp),
            bottom: Some(ToolRailToolId::Logs),
            ..ToolRailPanelSlots::default()
        }
    );
    state.toggle(&settings, ToolRailToolId::Containers);
    assert_eq!(
        state.project(&settings).panels.attached,
        Some(ToolRailToolId::Containers)
    );

    assert_eq!(
        state.activate_tab(Some(first_tab.clone()), &live_tabs, true),
        Some(false)
    );
    let first_panels = state.project(&settings).panels;
    assert_eq!(first_panels.attached, Some(ToolRailToolId::Sftp));
    assert_eq!(first_panels.bottom, Some(ToolRailToolId::Logs));
    assert_eq!(
        state.activate_tab(Some(second_tab.clone()), &live_tabs, false),
        Some(true)
    );
    assert_eq!(
        state.project(&settings).panels.attached,
        Some(ToolRailToolId::Containers)
    );

    assert_eq!(
        state.activate_tab(Some(first_tab.clone()), &[first_tab], true),
        Some(false)
    );
    assert!(
        !state
            .tab_open_orders
            .contains_key(&Some(second_tab.clone()))
    );
    assert!(
        !state
            .tab_right_dock_collapsed
            .contains_key(&Some(second_tab))
    );
}

/// The narrow-screen drawer follows the activities of the current Tab. Whether the screen switches from wide to narrow, the Tab is restored to its original state, or it is explicitly closed—all of these actions are determined by the same opening mechanism.
///
/// @author kongweiguang
#[test]
fn compact_tool_drawer_tracks_viewport_tab_and_explicit_close_state() {
    use crate::root::workbench_layout::{WorkbenchLayoutInput, resolve_workbench_layout};

    let first_tab = TabId::parse("drawer-first").expect("valid tab ID");
    let second_tab = TabId::parse("drawer-second").expect("valid tab ID");
    let live_tabs = [first_tab.clone(), second_tab.clone()];
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(ToolRailToolId::Sftp, ToolRailPanelPlacement::Attached);
    settings
        .panel_placements
        .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Left);
    let mut state = ToolRailPanelState::default();
    assert_eq!(
        state.activate_tab(Some(first_tab.clone()), &live_tabs, false),
        Some(false)
    );
    state.toggle(&settings, ToolRailToolId::Sftp);
    state.toggle(&settings, ToolRailToolId::Logs);

    let compact_target = |state: &mut ToolRailPanelState, width: f32| {
        let panels = state.project(&settings).panels;
        let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
            viewport_width: width,
            viewport_height: 900.0,
            host_sidebar_collapsed: false,
            right_dock_collapsed: false,
            host_sidebar_preferred_width: 220.0,
            attached_dock_preferred_width: 420.0,
            left_tool_panel_preferred_width: 320.0,
            left_tool_open: panels.left.is_some(),
            attached_tool_open: panels.attached.is_some(),
            top_tool_open: panels.top.is_some(),
            bottom_tool_open: panels.bottom.is_some(),
            right_rail_visible: true,
            focused_tools_height: 0.0,
            focused_tools_expanded_height: 0.0,
            status_bar_height: 26.0,
            reserved_vertical_height: 0.0,
            open_tool_order: &state.open_order,
        });
        let active = plan.compact_active_tool;
        compact_tool_drawer_should_be_visible(plan.compact_panels, active, false)
            .then_some(active)
            .flatten()
    };

    assert_eq!(compact_target(&mut state, 1_800.0), None);
    assert_eq!(
        compact_target(&mut state, 832.0),
        Some(ToolRailToolId::Logs)
    );
    assert!(!compact_tool_drawer_should_be_visible(
        true,
        Some(ToolRailToolId::Logs),
        true,
    ));

    assert_eq!(
        state.activate_tab(Some(second_tab.clone()), &live_tabs, false),
        Some(false)
    );
    state.toggle(&settings, ToolRailToolId::Logs);
    assert_eq!(
        compact_target(&mut state, 832.0),
        Some(ToolRailToolId::Sftp)
    );
    assert_eq!(
        state.activate_tab(Some(first_tab.clone()), &live_tabs, false),
        Some(false)
    );
    assert_eq!(
        compact_target(&mut state, 832.0),
        Some(ToolRailToolId::Logs)
    );

    assert!(state.close(&settings, ToolRailToolId::Logs));
    assert_eq!(
        compact_target(&mut state, 832.0),
        Some(ToolRailToolId::Sftp)
    );
    assert!(state.close(&settings, ToolRailToolId::Sftp));
    assert_eq!(compact_target(&mut state, 832.0), None);
}

/// The floating window of Main is centered within the Shell. When it is dragged beyond the visible area, the title bar and panel edges remain intact.
///
/// @author kongweiguang
#[test]
fn floating_panel_starts_centered_and_drag_stays_inside_the_workbench() {
    use crate::root::workbench_layout::{
        FloatingPanelPosition, floating_panel_geometry, initial_floating_panel_position,
    };

    let geometry = floating_panel_geometry(1440.0, 864.0);
    assert_eq!(geometry.width, 760.0);
    assert_eq!(geometry.height, 720.0);
    let initial = initial_floating_panel_position(1440.0, 864.0, geometry);
    assert_eq!(initial, FloatingPanelPosition { x: 340, y: 76 });

    let tool = ToolRailToolId::Snippets;
    let mut keyboard_state = ToolRailPanelState::default();
    assert!(keyboard_state.nudge_floating_position(
        tool,
        initial,
        (12, -12),
        1440.0,
        864.0,
        geometry
    ));
    assert_eq!(
        keyboard_state.floating_position(tool),
        Some(FloatingPanelPosition { x: 352, y: 64 })
    );
    assert!(keyboard_state.nudge_floating_position(
        tool,
        initial,
        (40, 40),
        1440.0,
        864.0,
        geometry
    ));
    assert_eq!(
        keyboard_state.floating_position(tool),
        Some(FloatingPanelPosition { x: 392, y: 104 })
    );
    keyboard_state.set_floating_position(tool, FloatingPanelPosition { x: 672, y: 136 });
    assert!(!keyboard_state.nudge_floating_position(
        tool,
        initial,
        (12, 12),
        1440.0,
        864.0,
        geometry
    ));

    let mut state = ToolRailPanelState::default();
    state.set_floating_position(tool, initial);
    state.begin_floating_drag(tool, 400.0, 100.0, initial);
    assert!(state.update_floating_drag(3_000.0, 900.0, 1440.0, 864.0, geometry));
    assert_eq!(
        state.floating_position(tool),
        Some(FloatingPanelPosition { x: 672, y: 136 })
    );
    assert!(state.finish_floating_drag());
    assert!(!state.floating_drag_is_active());

    state.begin_floating_drag(tool, 400.0, 100.0, initial);
    assert!(state.update_floating_drag(460.0, 160.0, 1440.0, 864.0, geometry));
    assert!(state.cancel_floating_drag());
    assert_eq!(state.floating_position(tool), Some(initial));
    assert!(!state.floating_drag_is_active());

    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Center);
    state.toggle(&settings, tool);
    state.begin_floating_drag(tool, 400.0, 100.0, initial);
    assert!(state.close(&settings, tool));
    assert!(!state.floating_drag_is_active());
}

/// Only the explicitly dragged data of the current active host can be written into the memory width. The late callbacks from older tools will not contaminate another tool.
///
/// @author kongweiguang
#[test]
fn attached_width_memory_accepts_only_current_user_resize() {
    let mut state = ToolRailPanelState::default();
    let agent_width = px(392.);
    state.set_attached_tool(
        Some(ToolRailToolId::AgentLauncher),
        Some(attached_dock_default_width(1500.0)),
    );

    assert!(!state.remember_user_resize(ToolRailToolId::Sftp, px(548.)));
    assert_eq!(state.attached_width(ToolRailToolId::Sftp), None);

    assert!(state.remember_user_resize(ToolRailToolId::AgentLauncher, agent_width));
    assert_eq!(
        state.attached_width(ToolRailToolId::AgentLauncher),
        Some(agent_width)
    );

    state.set_attached_tool(
        Some(ToolRailToolId::Sftp),
        Some(attached_dock_default_width(1500.0)),
    );
    assert!(!state.remember_user_resize(ToolRailToolId::AgentLauncher, px(420.)));
    assert_eq!(
        state.attached_width(ToolRailToolId::AgentLauncher),
        Some(agent_width)
    );
    assert_eq!(
        state.attached_width(ToolRailToolId::Sftp),
        Some(agent_width)
    );
}

/// The changes in the agent's lifecycle no longer affect the size of the right rail. The user settings and default values remain consistent.
///
/// @author kongweiguang
#[test]
fn agent_default_width_updates_without_erasing_custom_widths() {
    let mut state = ToolRailPanelState::default();
    let empty_default = attached_dock_default_width(1500.0);
    let running_default = attached_dock_default_width(1500.0);
    state.set_attached_tool(Some(ToolRailToolId::AgentLauncher), Some(empty_default));

    state.remember_attached_width(ToolRailToolId::AgentLauncher, px(392.), empty_default);
    assert!(!state.update_attached_default_width(ToolRailToolId::AgentLauncher, running_default));
    assert_eq!(state.attached_tool, Some(ToolRailToolId::AgentLauncher));
    assert_eq!(state.attached_default_width, Some(empty_default));
    assert_eq!(
        state.attached_width(ToolRailToolId::AgentLauncher),
        Some(px(392.))
    );

    state.remember_attached_width(
        ToolRailToolId::AgentLauncher,
        running_default,
        running_default,
    );
    assert!(!state.update_attached_default_width(ToolRailToolId::AgentLauncher, running_default));
    assert_eq!(state.attached_width(ToolRailToolId::AgentLauncher), None);
}

/// The width of the tools is set uniformly by default. Changes during operation will no longer trigger reallocation of dimensions; however, dragging the elements will still update the shared dimensions.
///
/// @author kongweiguang
#[test]
fn agent_content_width_transition_requests_one_default_restore() {
    let mut state = ToolRailPanelState::default();
    let tool = ToolRailToolId::AgentLauncher;
    let empty = attached_dock_default_width(1500.0);
    let running = attached_dock_default_width(1500.0);
    state.set_attached_tool(Some(tool), Some(empty));

    assert!(!state.update_attached_default_width(tool, running));
    assert!(!state.update_attached_default_width(tool, running));
    assert!(!state.update_attached_default_width(ToolRailToolId::Sftp, empty));
    assert_eq!(state.attached_default_width, Some(running));

    assert!(state.remember_user_resize(tool, px(392.)));
    assert!(!state.update_attached_default_width(tool, empty));
    assert_eq!(state.attached_width(tool), Some(px(392.)));
}

/// The persistent dimensions are specified in pixels. Four pixels are removed on both sides, while no reduction is applied to the bottom side. Any illegal measurements cannot be accepted as valid for storage purposes.
///
/// @author kongweiguang
#[test]
fn persisted_layout_dimensions_exclude_only_horizontal_gutters() {
    use crate::root::workbench::workbench_content_dimension;
    assert_eq!(
        workbench_content_dimension(px(224.), 4.0, 168, 360),
        Some(220)
    );
    assert_eq!(
        workbench_content_dimension(px(424.), 4.0, 130, 1_360),
        Some(420)
    );
    assert_eq!(
        workbench_content_dimension(px(134.), 4.0, 130, 1_360),
        Some(130)
    );
    assert_eq!(
        workbench_content_dimension(px(1_364.), 4.0, 130, 1_360),
        Some(1_360)
    );
    assert_eq!(
        workbench_content_dimension(px(240.), 0.0, 180, 4_000),
        Some(240)
    );
    assert_eq!(
        workbench_content_dimension(px(4_000.), 0.0, 180, 4_000),
        Some(4_000)
    );
    for width in [f32::NAN, f32::INFINITY, 171.0, 365.0] {
        assert_eq!(workbench_content_dimension(px(width), 4.0, 168, 360), None);
    }
}

/// The old A receipts are simply pushed to the configuration baseline, without being downloaded as new B. Other settings and fields remain unchanged from the original plan.
///
/// @author kongweiguang
#[test]
fn old_layout_receipt_updates_only_baseline_until_latest_receipt() {
    use crate::root::workbench::{
        PendingWorkbenchLayout, accept_workbench_layout_baseline,
        workbench_layout_receipts_complete,
    };
    let mut settings = Some(SettingsSnapshot::default());
    let original_terminal = settings.as_ref().expect("baseline").terminal.clone();
    let a = WorkbenchLayoutSettings {
        host_sidebar_width: 200,
        ..Default::default()
    };
    let b = WorkbenchLayoutSettings {
        host_sidebar_width: 280,
        ..Default::default()
    };
    let mut pending = Some(PendingWorkbenchLayout {
        request_id: 2,
        layout: b.clone(),
    });
    assert!(!accept_workbench_layout_baseline(
        &mut settings,
        &mut pending,
        1,
        a.clone()
    ));
    assert_eq!(settings.as_ref().expect("confirmed A").workbench_layout, a);
    assert_eq!(pending.as_ref().expect("RAM B").layout, b);
    assert_eq!(pending.as_ref().expect("RAM B").request_id, 2);
    assert!(
        !workbench_layout_receipts_complete(&pending, false),
        "owner 完成也要等 B 收据"
    );
    assert_eq!(
        settings.as_ref().expect("baseline").terminal,
        original_terminal
    );

    assert!(accept_workbench_layout_baseline(
        &mut settings,
        &mut pending,
        2,
        b.clone()
    ));
    assert_eq!(settings.as_ref().expect("confirmed B").workbench_layout, b);
    assert!(pending.is_none());
    assert!(workbench_layout_receipts_complete(&pending, false));
    assert!(!workbench_layout_receipts_complete(&pending, true));
}

/// The layout can be restored by starting the process and performing external read-back operations. However, any unconfirmed local gestures will take precedence over the old, complete settings responses.
///
/// @author kongweiguang
#[test]
fn settings_layout_restore_never_overwrites_pending_ram_intent() {
    use crate::root::workbench::should_restore_workbench_layout;
    let a = WorkbenchLayoutSettings::default();
    let b = WorkbenchLayoutSettings {
        bottom_panel_height: 500,
        ..Default::default()
    };
    assert!(should_restore_workbench_layout(None, &a, false));
    assert!(!should_restore_workbench_layout(Some(&a), &a, false));
    assert!(should_restore_workbench_layout(Some(&a), &b, false));
    assert!(!should_restore_workbench_layout(Some(&a), &b, true));
    assert!(!should_restore_workbench_layout(None, &a, true));
}

/// The secondary window only inherits the disk layout when it is loaded for the first time and no gestures have been performed on this window yet. Any changes to the main window’s layout should not affect the secondary window.
///
/// @author kongweiguang
#[test]
fn secondary_window_only_restores_initial_workbench_layout_before_local_gesture() {
    use crate::root::{WindowRole, workbench::should_restore_workbench_layout_for_window};
    let a = WorkbenchLayoutSettings::default();
    let b = WorkbenchLayoutSettings {
        host_sidebar_collapsed: true,
        ..Default::default()
    };
    let secondary = WindowRole::Secondary { window_id: 1 };

    assert!(should_restore_workbench_layout_for_window(
        WindowRole::Primary,
        Some(&a),
        &b,
        false,
        false,
    ));
    assert!(should_restore_workbench_layout_for_window(
        secondary, None, &a, false, false,
    ));
    assert!(!should_restore_workbench_layout_for_window(
        secondary, None, &a, false, true,
    ));
    assert!(!should_restore_workbench_layout_for_window(
        secondary,
        Some(&a),
        &b,
        false,
        false,
    ));
    assert!(!should_restore_workbench_layout_for_window(
        secondary,
        Some(&a),
        &b,
        false,
        true,
    ));
}

/// The recovery process only converts the logical width of sparse configurations into the appropriate format for Kit slots. Any dynamic defaults that were not set by tools will be ignored.
///
/// @author kongweiguang
#[test]
fn persisted_dock_widths_restore_sparse_overrides_with_one_gutter() {
    let mut state = ToolRailPanelState::default();
    let widths = BTreeMap::from([
        (ToolRailToolId::Sftp, 500),
        (ToolRailToolId::AgentLauncher, 388),
    ]);
    state.restore_attached_widths(&widths);
    assert_eq!(state.attached_width(ToolRailToolId::Sftp), Some(px(504.)));
    assert_eq!(
        state.attached_width(ToolRailToolId::AgentLauncher),
        Some(px(504.))
    );
    assert_eq!(state.attached_width(ToolRailToolId::Logs), Some(px(504.)));
    state.restore_attached_widths(&BTreeMap::new());
    assert_eq!(state.attached_width(ToolRailToolId::Sftp), None);
}

#[cfg(target_os = "windows")]
mod windows_title_bar_hitboxes {
    use crate::{root::windows_title_bar::windows_workbench_title_bar, theme::ThemeTokens};
    use gpui::{
        AppContext as _, Context, InteractiveElement as _, IntoElement, Render, Styled as _,
        TestAppContext, VisualTestContext, Window, div, px, size,
    };
    use gpui_kit as gpui;

    struct TitleBarHarness;

    impl Render for TitleBarHarness {
        /// Use the scalable content fixture to separate the dragging of the title bar itself from the geometry of system controls.
        ///
        /// @author kongweiguang
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = ThemeTokens::current(window, cx);
            let content = div()
                .id("windows-workbench-test-content")
                .debug_selector(|| "windows-workbench-test-content".to_owned())
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .into_any_element();
            let right_toolbar = div()
                .id("windows-workbench-test-right-toolbar")
                .debug_selector(|| "windows-workbench-test-right-toolbar".to_owned())
                .w(px(60.))
                .h_full()
                .flex_shrink_0()
                .into_any_element();
            windows_workbench_title_bar(
                content,
                Some(right_toolbar),
                theme.materials.chrome,
                theme,
                window,
            )
        }
    }

    /// Use the production title bar component and GPUI test windows to ensure that the hit area regresses to reading the actual layout boundaries.
    ///
    /// @author kongweiguang
    fn fixture(cx: &mut TestAppContext) -> &mut VisualTestContext {
        cx.update(|app| {
            gpui::init(app);
            app.set_reduce_motion(true);
        });
        let (_, visual) = cx.add_window_view(|window, cx| {
            let harness = cx.new(|_| TitleBarHarness);
            gpui::base::Root::new(harness, window, cx)
        });
        draw(visual);
        visual
    }

    /// After drawing, read the debug selector to avoid misjudging unmounted or unmeasured areas as having zero size.
    ///
    /// @author kongweiguang
    fn draw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear(app));
    }

    /// The narrow window first compresses the title content. The minimum drag area and system buttons are still maintained as separate, distinct areas with clear boundaries.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn fallback_drag_region_stays_separate_from_window_controls(cx: &mut TestAppContext) {
        let visual = fixture(cx);
        let wide_content = visual
            .debug_bounds("windows-workbench-test-content")
            .expect("test content is measured");

        visual.simulate_resize(size(px(320.), px(180.)));
        draw(visual);

        let drag = visual
            .debug_bounds("windows-workbench-title-bar-drag-space")
            .expect("fallback drag region is measured");
        let right_toolbar = visual
            .debug_bounds("windows-workbench-test-right-toolbar")
            .expect("right toolbar is measured");
        let narrow_content = visual
            .debug_bounds("windows-workbench-test-content")
            .expect("narrow content is measured");
        let mut controls = [
            "windows-workbench-minimize",
            "windows-workbench-maximize",
            "windows-workbench-close",
        ]
        .into_iter()
        .filter_map(|selector| visual.debug_bounds(selector))
        .collect::<Vec<_>>();

        assert_eq!(drag.size.width.as_f32(), 64.);
        assert_eq!(right_toolbar.size.width.as_f32(), 60.);
        assert!(narrow_content.size.width < wide_content.size.width);
        assert_eq!(
            controls.len(),
            3,
            "test window exposes all three system controls"
        );
        controls.sort_by(|left, right| left.origin.x.partial_cmp(&right.origin.x).unwrap());
        assert!(
            drag.origin.x + drag.size.width <= right_toolbar.origin.x,
            "fallback drag area must end before the right toolbar"
        );
        assert!(
            right_toolbar.origin.x + right_toolbar.size.width <= controls[0].origin.x,
            "right toolbar must end before the minimize hitbox"
        );
        assert!(
            (controls[0].origin.x - (right_toolbar.origin.x + right_toolbar.size.width))
                .as_f32()
                .abs()
                <= 1.0,
            "right toolbar must sit immediately adjacent to window controls"
        );
        for pair in controls.windows(2) {
            assert!(
                pair[0].origin.x + pair[0].size.width <= pair[1].origin.x,
                "adjacent system control hitboxes must not overlap"
            );
            assert_eq!(pair[0].size.width.as_f32(), 34.);
        }
        assert_eq!(controls[2].size.width.as_f32(), 34.);
    }
}

/// The Agent terminal must always be connected to the uniquely actual Mounted Launcher host. It cannot be moved to the left/lower/floating window or narrow window drawer without losing its connection to the host.
///
/// @author kongweiguang
#[test]
fn agent_terminal_follows_every_launcher_dock_and_compact_drawer() {
    use crate::root::workbench::{AgentTerminalHost, resolve_agent_terminal_host};

    let launcher = ToolRailToolId::AgentLauncher;
    for (panels, expected) in [
        (
            ToolRailPanelSlots {
                attached: Some(launcher),
                ..ToolRailPanelSlots::default()
            },
            Some(AgentTerminalHost::Attached),
        ),
        (
            ToolRailPanelSlots {
                left: Some(launcher),
                ..ToolRailPanelSlots::default()
            },
            Some(AgentTerminalHost::Left),
        ),
        (
            ToolRailPanelSlots {
                bottom: Some(launcher),
                ..ToolRailPanelSlots::default()
            },
            Some(AgentTerminalHost::Bottom),
        ),
        (
            ToolRailPanelSlots {
                center: Some(launcher),
                ..ToolRailPanelSlots::default()
            },
            Some(AgentTerminalHost::Center),
        ),
    ] {
        assert_eq!(
            resolve_agent_terminal_host(false, false, None, panels, false),
            expected
        );
    }
    assert_eq!(
        resolve_agent_terminal_host(
            false,
            false,
            None,
            ToolRailPanelSlots {
                attached: Some(launcher),
                ..ToolRailPanelSlots::default()
            },
            true,
        ),
        None,
        "a collapsed right dock must not keep the terminal mounted"
    );
    assert_eq!(
        resolve_agent_terminal_host(
            true,
            true,
            Some(launcher),
            ToolRailPanelSlots::default(),
            false
        ),
        Some(AgentTerminalHost::Drawer)
    );
    assert_eq!(
        resolve_agent_terminal_host(
            true,
            true,
            Some(ToolRailToolId::Sftp),
            ToolRailPanelSlots::default(),
            false
        ),
        None
    );
}

/// The Agent docking stack still maintains the entrance area according to its content when there is no right rail. The terminal occupies the remaining space, rather than leaving only the title visible.
///
/// @author kongweiguang
#[gpui_kit::test]
fn agent_launcher_host_reserves_terminal_height(app: &mut gpui_kit::TestAppContext) {
    use crate::theme::ThemeTokens;
    use gpui_kit::{
        AppContext as _, Context, IntoElement as _, Render, Window, div, prelude::*, px, size,
    };

    struct Probe;

    impl Render for Probe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = ThemeTokens::current(window, cx);
            crate::root::workbench::agent_launcher_tool_panel(
                div()
                    .debug_selector(|| "probe-launcher-content".into())
                    .h(px(60.))
                    .into_any_element(),
                Some(
                    div()
                        .debug_selector(|| "probe-terminal-content".into())
                        .size_full()
                        .into_any_element(),
                ),
                theme.materials.terminal_header,
            )
        }
    }

    app.update(|app| {
        crate::init(app);
        app.set_reduce_motion(true);
    });
    let (_, visual) = app.add_window_view(|window, cx| {
        let probe = cx.new(|_| Probe);
        gpui_kit::base::Root::new(probe, window, cx)
    });
    visual.simulate_resize(size(px(400.), px(600.)));
    visual.update(|window, app| window.draw(app).clear(app));

    let launcher = visual
        .debug_bounds("probe-launcher-content")
        .expect("launcher content is mounted");
    let terminal = visual
        .debug_bounds("probe-terminal-content")
        .expect("terminal content follows the launcher");
    assert!(
        terminal.origin.y >= launcher.bottom(),
        "terminal must start below the launcher chrome: launcher={launcher:?}, terminal={terminal:?}"
    );
    assert!(
        terminal.size.height > px(400.),
        "terminal must own the remaining host height: terminal={terminal:?}"
    );
}

/// The hover prompts in the top command panel reflect the currently active shortcut keys. When a user disables a shortcut key, only the name of the action is displayed.
///
/// @author kongweiguang
#[test]
fn command_palette_tooltip_reflects_live_and_disabled_shortcut() {
    let default_tooltip = super::workbench_command_palette_tooltip(Some("Ctrl+Shift+P"));
    assert!(
        default_tooltip.contains("(Ctrl+Shift+P)"),
        "active shortcut tooltip should include the effective binding: {default_tooltip}"
    );

    let custom_tooltip = super::workbench_command_palette_tooltip(Some("Cmd+K"));
    assert!(
        custom_tooltip.contains("(Cmd+K)"),
        "custom shortcut tooltip should reflect user override: {custom_tooltip}"
    );

    for disabled in [None, Some(""), Some("   ")] {
        let tooltip = super::workbench_command_palette_tooltip(disabled);
        assert!(
            !tooltip.contains('(') && !tooltip.contains(')'),
            "disabled shortcut tooltip must omit empty parentheses: {tooltip}"
        );
    }
}

/// The docking of hosts above supports independent slot projection, directionally aligned replacement, Agent terminal following, and vertical minimum height rules.
///
/// @author kongweiguang
#[test]
fn top_panel_host_projects_slot_follows_agent_terminal_and_vertical_min_height() {
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(ToolRailToolId::AgentLauncher, ToolRailPanelPlacement::Top);
    settings
        .panel_placements
        .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Bottom);
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, ToolRailToolId::AgentLauncher);
    state.toggle(&settings, ToolRailToolId::Logs);

    let panels = state.project(&settings).panels;
    assert_eq!(panels.top, Some(ToolRailToolId::AgentLauncher));
    assert_eq!(panels.bottom, Some(ToolRailToolId::Logs));
    assert!(super::tool_is_in_panel_slots(
        ToolRailToolId::AgentLauncher,
        panels
    ));
    assert_eq!(
        super::resolve_agent_terminal_host(false, false, None, panels, false),
        Some(super::AgentTerminalHost::Top)
    );
    assert_eq!(
        super::resolve_agent_terminal_host(
            true,
            true,
            Some(ToolRailToolId::AgentLauncher),
            panels,
            false
        ),
        Some(super::AgentTerminalHost::Drawer)
    );
    assert_eq!(super::vertical_tool_min_height(ToolRailToolId::Sftp), 320.0);
    assert_eq!(super::vertical_tool_min_height(ToolRailToolId::Logs), 180.0);
}

/// The real-time toolbar's drag-and-drop cancel function becomes ineffective immediately after releasing the preview entity. Even if subsequent drag-and-drop operations involving tags/hosts/split panes occur, they will not be misidentified as toolbar drag-and-drop operations.
///
/// @author kongweiguang
#[gpui_kit::test]
fn cancelled_toolbar_drag_does_not_leak_into_subsequent_unrelated_drags(
    cx: &mut gpui_kit::TestAppContext,
) {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use gpui_kit::{AppContext as _, Entity, WindowAppearance, assets::IconName};
    use kerminal_application::preferences::{
        AppColorScheme, ThemeMode, ToolbarItemId, WorkbenchActionItemId,
    };

    use crate::{
        plugins::tools::ToolIcon,
        root::{toolbar_chrome::ToolbarChromeDragPreview, workbench::ActiveToolbarDrag},
        theme::ThemeTokens,
    };

    struct DragObserver {
        active: Option<ActiveToolbarDrag>,
        released: Arc<AtomicBool>,
    }

    let released = Arc::new(AtomicBool::new(false));
    let released_for_observer = Arc::clone(&released);
    let (observer, preview): (
        Entity<DragObserver>,
        Option<Entity<ToolbarChromeDragPreview>>,
    ) = cx.update(|app| {
        gpui_kit::init(app);
        let theme = ThemeTokens::for_scheme(
            WindowAppearance::Dark,
            ThemeMode::Dark,
            AppColorScheme::Kerminal,
        );
        let preview = app.new(|_| {
            ToolbarChromeDragPreview::new(
                ToolIcon::Builtin(IconName::Settings),
                "Settings".into(),
                theme,
            )
        });
        let preview_id = preview.entity_id();
        let weak_preview = preview.downgrade();
        let observer = app.new(|cx| {
            let release_flag = Arc::clone(&released_for_observer);
            let subscription =
                cx.observe_release(&preview, move |state: &mut DragObserver, _, _| {
                    if state
                        .active
                        .as_ref()
                        .is_some_and(|active| active.preview_id == preview_id)
                    {
                        state.active = None;
                        release_flag.store(true, Ordering::SeqCst);
                    }
                });
            DragObserver {
                active: Some(ActiveToolbarDrag {
                    item: ToolbarItemId::Action(WorkbenchActionItemId::Settings),
                    preview_id,
                    preview: weak_preview,
                    _release_subscription: subscription,
                }),
                released: released_for_observer,
            }
        });
        (observer, Some(preview))
    });

    cx.read(|app| {
        let active = observer.read(app).active.as_ref().expect("drag active");
        assert!(active.is_live(true));
        assert!(!active.is_live(false));
    });

    // Canceling the simulation of GPUI while dragging and releasing the preview entity: 1) The weak
    // reference becomes invalid immediately before flush_effects, and the old state cannot be
    // restored even if there are other unrelated drag operations (`has_active_drag = true`). 2)
    // After entering the next App update cycle, `observe_release` will automatically clean up and
    // notify re-drawing.
    drop(preview);
    cx.read(|app| {
        let active = observer
            .read(app)
            .active
            .as_ref()
            .expect("before flush_effects, active handle still awaits release callback");
        assert!(!active.is_live(true));
    });
    cx.update(|_| {});
    cx.run_until_parked();

    cx.read(|app| {
        let state = observer.read(app);
        assert!(state.released.load(Ordering::SeqCst));
        assert!(state.active.is_none());
    });
}

//! Testing the deduplication rules of the host sharing entities with Root ToolRail.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window,
    base::TestSupportExt as _, div, prelude::*, px, size,
};
use kerminal_core::model::{
    connections::RemoteShellDialect,
    files::FileEndpoint,
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::{LocalSessionTarget, SessionOwner, SessionTarget, SshSessionTarget, TerminalSize},
    workspace::{SplitDirection, TerminalLayoutNode},
};
use kerminal_core::{
    AppError, AppResult,
    plugins::{
        ContentDescriptor, ContentTypeId, PluginDescriptor, PluginId, PluginRegistry,
        PluginRegistryBuilder, ToolDescriptor, ToolId,
    },
    preferences::{SettingsSnapshot, ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId},
    sessions::{
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandUnavailableReason,
        UiSessionBinding,
    },
    workspace::{
        WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePaneMode,
        WorkspaceSessionPane, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};

use super::super::CenterPanel;
use super::{
    center_preserves_terminal_file_context, center_tool_panel_close_is_current,
    center_tool_panel_escape_target, center_tool_panel_focus_on_open,
    center_tool_placement_focus_is_current, commands_content_enabled,
    compact_drawer_close_is_current, compact_drawer_escape_is_current, contains_tool,
    disabled_tool_rail_tools, docked_tool_panel_escape_target, expanded_center_tool_panel,
    local_files_endpoint, ssh_files_endpoint, tool_rail_panel_is_visible, tool_rail_tool_enabled,
    ui_binding_matches_pane,
};
use crate::{
    features::{
        workspace_controller::WorkspaceController, workspace_panes::WorkspacePaneEvent,
        workspace_tabs::WorkspaceTabEvent,
    },
    plugins::tools::{
        ToolCloseFuture, ToolContext, ToolFactory, ToolInstance, ToolPresentation, ToolScope,
    },
    root::{
        keybinding_focus::classify_focus_scope,
        keybindings::KeybindingFocusScope,
        workbench::{
            ToolRailPanelSlots, ToolRailPanelState, compact_tool_panel_open_target,
            compact_tool_rail_panel_should_close,
        },
        workbench_layout::{WorkbenchLayoutInput, resolve_workbench_layout},
        workspace_render::WorkspaceRenderEvent,
        workspace_runtime::WorkspaceRuntime,
    },
};

// The SharedCommandService fixture should be declared only once at the root level of the crate. Using the `use` directive here prevents duplicate loading of the component.
use crate::features::agents::test_support::{FixtureAgentService, fixture_agent_view};
use crate::root_commands_service;

/// The production switch branch only migrates the focus when the centered host is explicitly enabled; normal renders, disabled states, and higher-level owners retain their original input controls.
///
/// @author kongweiguang
#[test]
fn center_tool_open_focus_requires_new_unblocked_center_owner() {
    let tool = ToolRailToolId::Snippets;
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Center);
    let mut state = ToolRailPanelState::default();
    let before = state.project(&settings).panels;
    state.toggle(&settings, tool);
    let after = state.project(&settings).panels;
    assert!(center_tool_panel_focus_on_open(before, after, tool, false));
    assert!(!center_tool_panel_focus_on_open(before, after, tool, true));
    assert!(!center_tool_panel_focus_on_open(after, after, tool, false));
    assert!(!center_tool_panel_focus_on_open(after, before, tool, false));
    assert!(!center_tool_panel_focus_on_open(
        before,
        ToolRailPanelSlots {
            attached: Some(tool),
            ..ToolRailPanelSlots::default()
        },
        tool,
        false,
    ));
}

/// In the actual open state, the configuration files can be directly uploaded to the Center without any need for toggling between states. However, the same configuration cannot be used to reopen tools that are currently closed.
///
/// @author kongweiguang
#[test]
fn center_placement_reprojects_open_but_does_not_open_hidden_tool() {
    let tool = ToolRailToolId::Snippets;
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Attached);
    let mut open = ToolRailPanelState::default();
    let mut closed = ToolRailPanelState::default();
    open.toggle(&settings, tool);
    assert_eq!(open.project(&settings).panels.attached, Some(tool));
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Center);
    assert_eq!(open.project(&settings).panels.center, Some(tool));
    assert_eq!(closed.project(&settings).panels.center, None);
}

/// The four types of rail hosts all belong to the tool panel; segments cannot be cut into central command workspace layouts at the bottom or in floating windows.
///
/// @author kongweiguang
#[test]
fn rail_tool_compact_projection_recognizes_every_panel_slot() {
    let tool = ToolRailToolId::Snippets;
    for panels in [
        ToolRailPanelSlots {
            attached: Some(tool),
            ..ToolRailPanelSlots::default()
        },
        ToolRailPanelSlots {
            left: Some(tool),
            ..ToolRailPanelSlots::default()
        },
        ToolRailPanelSlots {
            bottom: Some(tool),
            ..ToolRailPanelSlots::default()
        },
        ToolRailPanelSlots {
            center: Some(tool),
            ..ToolRailPanelSlots::default()
        },
    ] {
        assert!(contains_tool(panels, tool));
    }
    assert!(!contains_tool(ToolRailPanelSlots::default(), tool));
}

/// If the mount is successful, only the original navigation and focus source can be consumed. Substitutions of the owner, unmounted centers, and upper-level modalities are all rejected. This does not relax the requirements due to a successful CAS.
///
/// @author kongweiguang
#[test]
fn center_placement_late_focus_revalidates_navigation_owner_and_mount() {
    assert!(center_tool_placement_focus_is_current(
        7, 7, true, true, true, false
    ));
    for facts in [
        (7, 8, true, true, true, false),
        (7, 7, false, true, true, false),
        (7, 7, true, false, true, false),
        (7, 7, true, true, false, false),
        (7, 7, true, true, true, true),
    ] {
        assert!(!center_tool_placement_focus_is_current(
            facts.0, facts.1, facts.2, facts.3, facts.4, facts.5,
        ));
    }
}

/// The keyboard and clicks share the same compact active tool with the real layout; the narrow window opens first, then the drawer closes. The expanded layout still retains the original toggle-off semantics.
///
/// @author kongweiguang
#[test]
fn compact_tool_shortcut_uses_rendered_active_host_and_preserves_expanded_toggle() {
    let tool = ToolRailToolId::Snippets;
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Center);
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, tool);
    assert_eq!(state.project(&settings).panels.center, Some(tool));
    let tools = [tool];
    for width in [300.0, 1800.0] {
        let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
            viewport_width: width,
            viewport_height: 900.0,
            host_sidebar_collapsed: false,
            right_dock_collapsed: false,
            host_sidebar_preferred_width: 220.0,
            attached_dock_preferred_width: 420.0,
            left_tool_panel_preferred_width: 324.0,
            left_tool_open: false,
            attached_tool_open: false,
            top_tool_open: false,
            bottom_tool_open: false,
            right_rail_visible: true,
            focused_tools_height: 0.0,
            focused_tools_expanded_height: 0.0,
            status_bar_height: 26.0,
            reserved_vertical_height: 0.0,
            open_tool_order: &tools,
        });
        if width == 300.0 {
            assert!(plan.compact_panels);
            assert_eq!(plan.compact_active_tool, Some(tool));
            assert!(!compact_tool_rail_panel_should_close(
                false,
                plan.compact_active_tool,
                tool
            ));
            assert!(compact_tool_rail_panel_should_close(
                true,
                plan.compact_active_tool,
                tool
            ));
            assert!(!compact_tool_rail_panel_should_close(
                true,
                plan.compact_active_tool,
                ToolRailToolId::Logs,
            ));
            assert_eq!(
                expanded_center_tool_panel(state.project(&settings).panels, true),
                None
            );
        } else {
            assert!(!plan.compact_panels);
            assert_eq!(plan.compact_active_tool, None);
            state.toggle(&settings, tool);
            assert_eq!(state.project(&settings).panels.center, None);
        }
    }
}

/// When the tool is opened for the first time below the 900px breakpoint, it will immediately be projected into the compact drawer, without requiring a second click on the icon.
///
/// @author kongweiguang
#[test]
fn first_agent_open_in_compact_width_projects_its_requested_owner() {
    let tool = ToolRailToolId::AgentLauncher;
    let tools = [tool];
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Attached);
    let saved_placements = settings.panel_placements.clone();
    let mut state = ToolRailPanelState::default();
    let mut input = WorkbenchLayoutInput {
        viewport_width: 832.0,
        viewport_height: 833.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 324.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 26.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &[],
    };
    let before = resolve_workbench_layout(&input);
    assert!(before.compact_panels);
    assert!(before.effective_host_sidebar_collapsed);

    state.toggle(&settings, tool);
    let panels = state.project(&settings).panels;
    input.attached_tool_open = panels.attached.is_some();
    input.open_tool_order = &tools;
    let after = resolve_workbench_layout(&input);
    assert!(after.compact_panels);
    assert!(after.effective_host_sidebar_collapsed);
    assert_eq!(
        compact_tool_panel_open_target(tool, panels, after),
        Some(tool)
    );
    assert_eq!(
        state.project(&settings).panels,
        panels,
        "host selection must not toggle a second time"
    );
    assert_eq!(settings.panel_placements, saved_placements);

    assert!(compact_tool_rail_panel_should_close(
        true,
        after.compact_active_tool,
        tool
    ));
    assert!(state.close(&settings, tool));
    assert_eq!(
        compact_tool_panel_open_target(tool, state.project(&settings).panels, after),
        None
    );
}

/// Narrow windows or extremely short windows (where the vertical height is insufficient to
/// accommodate the central terminal, and the minimum height of the upper/lower panels is also
/// insufficient) will be downgraded to compact drawers. When they are high enough, they can remain
/// docked. Tools that are closed cannot be re-docked in any docking direction.
///
/// @author kongweiguang
#[test]
fn first_tool_open_uses_current_placement_geometry_and_never_reopens_a_closed_owner() {
    let tool = ToolRailToolId::AgentLauncher;
    let tools = [tool];
    for (placement, width, height, expected_compact) in [
        (ToolRailPanelPlacement::Attached, 1800.0, 833.0, false),
        (ToolRailPanelPlacement::Center, 832.0, 833.0, true),
        (ToolRailPanelPlacement::Left, 832.0, 833.0, true),
        (ToolRailPanelPlacement::Top, 1800.0, 400.0, true),
        (ToolRailPanelPlacement::Top, 1800.0, 460.0, false),
        (ToolRailPanelPlacement::Bottom, 1800.0, 400.0, true),
        (ToolRailPanelPlacement::Bottom, 1800.0, 460.0, false),
    ] {
        let mut settings = ToolRailSettings::default();
        settings.panel_placements.insert(tool, placement);
        let mut state = ToolRailPanelState::default();
        state.toggle(&settings, tool);
        let panels = state.project(&settings).panels;
        let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
            viewport_width: width,
            viewport_height: height,
            host_sidebar_collapsed: false,
            right_dock_collapsed: false,
            host_sidebar_preferred_width: 224.0,
            attached_dock_preferred_width: 324.0,
            left_tool_panel_preferred_width: 324.0,
            left_tool_open: panels.left.is_some(),
            attached_tool_open: panels.attached.is_some(),
            top_tool_open: panels.top.is_some(),
            bottom_tool_open: panels.bottom.is_some(),
            right_rail_visible: true,
            focused_tools_height: 0.0,
            focused_tools_expanded_height: 0.0,
            status_bar_height: 26.0,
            reserved_vertical_height: 0.0,
            open_tool_order: &tools,
        });
        assert_eq!(plan.compact_panels, expected_compact);
        assert_eq!(
            compact_tool_panel_open_target(tool, panels, plan),
            expected_compact.then_some(tool)
        );
        assert_eq!(
            compact_tool_panel_open_target(ToolRailToolId::Logs, panels, plan),
            None
        );
        assert!(state.close(&settings, tool));
        assert_eq!(
            compact_tool_panel_open_target(tool, state.project(&settings).panels, plan),
            None
        );
    }
}

/// When the original Dock is reopened, there may still be other items listed at the bottom. For the first time, it’s necessary to fixate on the requested tool, without switching to the last-open owner.
///
/// @author kongweiguang
#[test]
fn compact_first_open_keeps_requested_owner_when_another_tool_was_last_open() {
    let tool = ToolRailToolId::AgentLauncher;
    let other = ToolRailToolId::Logs;
    let tools = [tool, other];
    let panels = ToolRailPanelSlots {
        attached: Some(tool),
        center: Some(other),
        ..ToolRailPanelSlots::default()
    };
    let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 832.0,
        viewport_height: 833.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 424.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 26.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &tools,
    });
    assert_eq!(plan.compact_active_tool, Some(other));
    assert_eq!(
        compact_tool_panel_open_target(tool, panels, plan),
        Some(tool)
    );
}

/// When the Compact mode is activated for the first time, only the target panel is displayed. If multiple tools are already open, only their order of display changes; clicking on the current item again will hide the drawer.
///
/// @author kongweiguang
#[test]
fn compact_new_tool_replaces_other_open_placements_without_changing_activation_semantics() {
    let previous = ToolRailToolId::AgentLauncher;
    let other = ToolRailToolId::Logs;
    let target = ToolRailToolId::Containers;
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(previous, ToolRailPanelPlacement::Attached);
    settings
        .panel_placements
        .insert(other, ToolRailPanelPlacement::Center);
    settings
        .panel_placements
        .insert(target, ToolRailPanelPlacement::Left);
    let mut existing = ToolRailPanelState::default();
    existing.toggle(&settings, previous);
    existing.toggle(&settings, other);
    assert_eq!(existing.project(&settings).panels.attached, Some(previous));
    assert_eq!(existing.project(&settings).panels.center, Some(other));

    let mut compact = existing.clone();
    let mut conflict_settings = settings.clone();
    conflict_settings
        .panel_placements
        .insert(other, ToolRailPanelPlacement::Attached);
    loop {
        let panels = compact.project(&conflict_settings).panels;
        let open_tool = [panels.attached, panels.left, panels.bottom, panels.center]
            .into_iter()
            .flatten()
            .next();
        let Some(open_tool) = open_tool else {
            break;
        };
        compact.toggle(&conflict_settings, open_tool);
    }
    compact.toggle(&conflict_settings, target);
    assert_eq!(
        compact.project(&conflict_settings).panels,
        ToolRailPanelSlots {
            left: Some(target),
            ..ToolRailPanelSlots::default()
        }
    );

    let mut activated_previous = existing.clone();
    activated_previous.activate(previous);
    assert_eq!(
        activated_previous
            .project(&conflict_settings)
            .panels
            .attached,
        Some(previous)
    );
    assert!(!compact_tool_rail_panel_should_close(
        true,
        Some(other),
        previous
    ));
    let mut activated_other = existing.clone();
    activated_other.activate(other);
    assert_eq!(
        activated_other.project(&conflict_settings).panels.attached,
        Some(other)
    );
    assert!(compact_tool_rail_panel_should_close(
        true,
        Some(other),
        other
    ));
    assert_eq!(
        activated_other.project(&conflict_settings).panels.attached,
        Some(other)
    );
}

/// Using the real narrow layout projection allows the System host to turn it off. This disconnection from location does not require any toggle to alter the original tool’s persistence settings.
///
/// @author kongweiguang
#[test]
fn compact_tool_escape_requires_current_rendered_owner_and_surface() {
    let tool = ToolRailToolId::System;
    let tools = [tool];
    let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 602.0,
        viewport_height: 900.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 220.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 26.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &tools,
    });
    let projection = (plan.compact_panels, plan.compact_active_tool);
    assert!(compact_drawer_escape_is_current(
        "escape",
        Some(tool),
        projection,
        (false, true),
        true,
        false,
    ));
    for (key, projection, open, focused, blocked) in [
        ("enter", projection, (false, true), true, false),
        ("escape", (false, Some(tool)), (false, true), true, false),
        (
            "escape",
            (true, Some(ToolRailToolId::Sftp)),
            (false, true),
            true,
            false,
        ),
        ("escape", (true, None), (false, true), true, false),
        ("escape", projection, (false, false), true, false),
        ("escape", projection, (true, false), true, false),
        ("escape", projection, (true, true), true, false),
        ("escape", projection, (false, true), false, false),
        ("escape", projection, (false, true), true, true),
    ] {
        assert!(!compact_drawer_escape_is_current(
            key,
            Some(tool),
            projection,
            open,
            focused,
            blocked,
        ));
    }
    for context in ["Modal", "PopupMenu", "Popover"] {
        let contexts = [gpui_kit::KeyContext::parse(context).expect("valid context")];
        let blocked = classify_focus_scope(&contexts, false) == KeybindingFocusScope::Modal;
        assert!(blocked);
        assert!(!compact_drawer_escape_is_current(
            "escape",
            Some(tool),
            projection,
            (false, true),
            true,
            blocked,
        ));
    }
}

/// The host identity cannot be disabled while the tool drawer is still open. Repeatedly pressing Escape, restoring the wide layout, and searching for hosts/menus will not cause the tool drawer to be closed incorrectly.
///
/// @author kongweiguang
#[test]
fn compact_host_escape_does_not_retarget_tools_or_closed_drawer() {
    let projection = (true, Some(ToolRailToolId::System));
    assert!(compact_drawer_escape_is_current(
        "escape",
        None,
        projection,
        (true, false),
        true,
        false,
    ));
    for (projection, open, focused, blocked) in [
        (projection, (false, true), true, false),
        (projection, (false, false), true, false),
        (projection, (true, true), true, false),
        ((false, None), (true, false), true, false),
        (projection, (true, false), false, false),
        (projection, (true, false), true, true),
    ] {
        assert!(!compact_drawer_escape_is_current(
            "escape", None, projection, open, focused, blocked,
        ));
    }
}

/// X and the mask share the same real compact identity. The old tools, host/tools intersection, automatic expansion, and upper-level confirmation cannot be used to close a new host.
///
/// @author kongweiguang
#[test]
fn compact_pointer_close_requires_current_owner_and_unblocked_surface() {
    let tool = ToolRailToolId::Sftp;
    let projection = (true, Some(tool));
    assert!(compact_drawer_close_is_current(
        Some(tool),
        projection,
        (false, true),
        false,
    ));
    assert!(compact_drawer_close_is_current(
        None,
        projection,
        (true, false),
        false,
    ));
    for (owner, projection, open, blocked) in [
        (Some(tool), projection, (false, false), false),
        (Some(tool), projection, (true, false), false),
        (Some(tool), projection, (true, true), false),
        (Some(ToolRailToolId::Logs), projection, (false, true), false),
        (None, projection, (false, true), false),
        (Some(tool), (false, Some(tool)), (false, true), false),
        (Some(tool), projection, (false, true), true),
        (None, projection, (true, false), true),
    ] {
        assert!(!compact_drawer_close_is_current(
            owner, projection, open, blocked
        ));
    }
}

/// Explicitly disabling only removes the fact that the precise tool is enabled, while retaining other hosts, save locations, and the width that was dragged. Repeated disabling will not turn it back into an enabled state.
///
/// @author kongweiguang
#[test]
fn explicit_compact_close_preserves_placement_width_and_other_runtime_tools() {
    let tool = ToolRailToolId::Snippets;
    let other = ToolRailToolId::Logs;
    for placement in [
        ToolRailPanelPlacement::Attached,
        ToolRailPanelPlacement::Left,
        ToolRailPanelPlacement::Bottom,
        ToolRailPanelPlacement::Center,
    ] {
        let mut settings = ToolRailSettings::default();
        settings.panel_placements.insert(tool, placement);
        settings.panel_placements.insert(
            other,
            if placement == ToolRailPanelPlacement::Left {
                ToolRailPanelPlacement::Bottom
            } else {
                ToolRailPanelPlacement::Left
            },
        );
        let saved_placements = settings.panel_placements.clone();
        let mut state = ToolRailPanelState::default();
        state.restore_attached_widths(&BTreeMap::from([(tool, 384)]));
        state.toggle(&settings, other);
        state.toggle(&settings, tool);
        let original_width = state.attached_width(tool);
        assert!(original_width.is_some());

        assert!(state.close(&settings, tool));
        assert!(!state.close(&settings, tool));
        let panels = state.project(&settings).panels;
        let remaining = [panels.attached, panels.left, panels.bottom, panels.center];
        assert!(!remaining.contains(&Some(tool)));
        assert!(remaining.contains(&Some(other)));
        assert_eq!(settings.panel_placements, saved_placements);
        assert_eq!(state.attached_width(tool), original_width);
        assert_eq!(expanded_center_tool_panel(panels, false), None);
    }
}

/// Only through an explicit `close` operation can the runtime tool be removed. Continuous narrow/wide responsive projections cannot be changed in terms of save location, opening of the owner object, or width settings.
///
/// @author kongweiguang
#[test]
fn responsive_projection_keeps_open_center_owner_until_explicit_close() {
    let tool = ToolRailToolId::Snippets;
    let tools = [tool];
    let mut settings = ToolRailSettings::default();
    settings
        .panel_placements
        .insert(tool, ToolRailPanelPlacement::Center);
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, tool);
    state.restore_attached_widths(&BTreeMap::from([(tool, 384)]));
    let original_width = state.attached_width(tool);
    for width in [602.0, 1920.0, 602.0, 1920.0] {
        let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
            viewport_width: width,
            viewport_height: 900.0,
            host_sidebar_collapsed: false,
            right_dock_collapsed: false,
            host_sidebar_preferred_width: 220.0,
            attached_dock_preferred_width: 420.0,
            left_tool_panel_preferred_width: 324.0,
            left_tool_open: false,
            attached_tool_open: false,
            top_tool_open: false,
            bottom_tool_open: false,
            right_rail_visible: true,
            focused_tools_height: 0.0,
            focused_tools_expanded_height: 0.0,
            status_bar_height: 26.0,
            reserved_vertical_height: 0.0,
            open_tool_order: &tools,
        });
        assert_eq!(plan.compact_panels, width == 602.0);
        let panels = state.project(&settings).panels;
        assert_eq!(panels.center, Some(tool));
        assert_eq!(
            expanded_center_tool_panel(panels, plan.compact_panels),
            if plan.compact_panels {
                None
            } else {
                Some(tool)
            }
        );
        assert_eq!(state.attached_width(tool), original_width);
        assert_eq!(
            settings.panel_placements.get(&tool),
            Some(&ToolRailPanelPlacement::Center)
        );
    }
    assert!(state.close(&settings, tool));
    assert_eq!(
        expanded_center_tool_panel(state.project(&settings).panels, false),
        None
    );
}

/// The X coordinate of the center point, as well as the mask, do not depend on path inputs. This allows for the release of space at the “Escape” position. However, old owners, compact projections, and menu/modal fences are still rejected.
///
/// @author kongweiguang
#[test]
fn center_pointer_close_remains_available_without_bypassing_owner_or_modal_fences() {
    let tool = ToolRailToolId::Snippets;
    let panels = ToolRailPanelSlots {
        center: Some(tool),
        ..ToolRailPanelSlots::default()
    };
    assert!(center_tool_panel_close_is_current(
        tool, panels, false, false
    ));
    assert_eq!(
        center_tool_panel_escape_target("escape", tool, panels, false, false),
        None
    );
    assert!(!center_tool_panel_close_is_current(
        tool, panels, true, false
    ));
    assert!(!center_tool_panel_close_is_current(
        ToolRailToolId::Logs,
        panels,
        false,
        false
    ));
    assert!(!center_tool_panel_close_is_current(
        tool,
        ToolRailPanelSlots::default(),
        false,
        false
    ));
    for context in ["Modal", "PopupMenu", "Popover"] {
        let contexts = [gpui_kit::KeyContext::parse(context).expect("valid context")];
        let blocked = classify_focus_scope(&contexts, false) == KeybindingFocusScope::Modal;
        assert!(blocked);
        assert!(!center_tool_panel_close_is_current(
            tool, panels, false, blocked
        ));
    }
}

/// “Escape” only closes the current tool that is still in focus physically; menus/modal states, blur issues, old callbacks, and repeated key presses do not trigger any transitions to other panels.
///
/// @author kongweiguang
#[test]
fn center_tool_escape_revalidates_owner_focus_and_upper_surface() {
    let tool = ToolRailToolId::Snippets;
    let replacement = ToolRailToolId::Logs;
    let mut settings = ToolRailSettings::default();
    for candidate in [tool, replacement] {
        settings
            .panel_placements
            .insert(candidate, ToolRailPanelPlacement::Center);
    }
    let mut state = ToolRailPanelState::default();
    state.toggle(&settings, tool);
    let panels = state.project(&settings).panels;
    assert_eq!(
        center_tool_panel_escape_target("escape", tool, panels, true, false),
        Some(tool)
    );
    for (key, focus_in_surface, blocked) in [("enter", true, false), ("escape", false, false)] {
        assert_eq!(
            center_tool_panel_escape_target(key, tool, panels, focus_in_surface, blocked),
            None
        );
    }
    for context in ["Modal", "PopupMenu", "Popover"] {
        let contexts = [gpui_kit::KeyContext::parse(context).expect("valid context")];
        let blocked = classify_focus_scope(&contexts, false) == KeybindingFocusScope::Modal;
        assert!(blocked);
        assert_eq!(
            center_tool_panel_escape_target("escape", tool, panels, true, blocked),
            None
        );
    }
    let accepted = center_tool_panel_escape_target("escape", tool, panels, true, false)
        .expect("current center owns the unconsumed Escape");
    state.toggle(&settings, accepted);
    assert_eq!(
        center_tool_panel_escape_target(
            "escape",
            tool,
            state.project(&settings).panels,
            true,
            false,
        ),
        None,
        "a repeat/stale callback cannot reopen the hidden trap"
    );
    state.toggle(&settings, replacement);
    assert_eq!(
        center_tool_panel_escape_target(
            "escape",
            tool,
            state.project(&settings).panels,
            true,
            false,
        ),
        None,
        "the original callback cannot close a replacement tool"
    );
}

/// Docked Escape only accepts those cases where the component has actually been docked to the current owner. Cases such as compact mode, folded right dock, menu/modal states, and old-style callback mechanisms remain unprocessed.
///
/// @author kongweiguang
#[test]
fn docked_escape_revalidates_slot_owner_visibility_and_surface() {
    let tool = ToolRailToolId::Snippets;
    let replacement = ToolRailToolId::Logs;
    for (placement, panels) in [
        (
            ToolRailPanelPlacement::Attached,
            ToolRailPanelSlots {
                attached: Some(tool),
                ..ToolRailPanelSlots::default()
            },
        ),
        (
            ToolRailPanelPlacement::Left,
            ToolRailPanelSlots {
                left: Some(tool),
                ..ToolRailPanelSlots::default()
            },
        ),
        (
            ToolRailPanelPlacement::Bottom,
            ToolRailPanelSlots {
                bottom: Some(tool),
                ..ToolRailPanelSlots::default()
            },
        ),
    ] {
        assert_eq!(
            docked_tool_panel_escape_target("Escape", tool, placement, panels, false, false, false),
            Some(tool)
        );
        assert_eq!(
            docked_tool_panel_escape_target("enter", tool, placement, panels, false, false, false),
            None
        );
        assert_eq!(
            docked_tool_panel_escape_target(
                "Escape",
                replacement,
                placement,
                panels,
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            docked_tool_panel_escape_target("Escape", tool, placement, panels, true, false, false),
            None
        );
        assert_eq!(
            docked_tool_panel_escape_target("Escape", tool, placement, panels, false, false, true),
            None
        );
    }

    let attached_panels = ToolRailPanelSlots {
        attached: Some(tool),
        ..ToolRailPanelSlots::default()
    };
    assert_eq!(
        docked_tool_panel_escape_target(
            "Escape",
            tool,
            ToolRailPanelPlacement::Attached,
            attached_panels,
            false,
            true,
            false,
        ),
        None,
        "a stale right-dock callback cannot expand a panel that is already collapsed"
    );
    assert_eq!(
        docked_tool_panel_escape_target(
            "Escape",
            tool,
            ToolRailPanelPlacement::Center,
            ToolRailPanelSlots {
                center: Some(tool),
                ..ToolRailPanelSlots::default()
            },
            false,
            false,
            false,
        ),
        None,
        "center keeps its separate focus-owner path"
    );
}

/// Using a real, responsive budget ensures that the shared temporary handle will not be attached to both the center component and any of the compact drawers at the same time. This avoids relying on annotations to ensure mutual exclusion.
///
/// @author kongweiguang
#[test]
fn center_and_compact_drawers_have_mutually_exclusive_focus_hosts() {
    let panels = ToolRailPanelSlots {
        center: Some(ToolRailToolId::Snippets),
        ..ToolRailPanelSlots::default()
    };
    let tools = [ToolRailToolId::Snippets];
    let mut saw_expanded = false;
    let mut saw_compact = false;
    for width in [300.0, 800.0, 1800.0] {
        for height in [220.0, 900.0] {
            let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
                viewport_width: width,
                viewport_height: height,
                host_sidebar_collapsed: false,
                right_dock_collapsed: false,
                host_sidebar_preferred_width: 220.0,
                attached_dock_preferred_width: 420.0,
                left_tool_panel_preferred_width: 324.0,
                left_tool_open: true,
                attached_tool_open: true,
                top_tool_open: false,
                bottom_tool_open: true,
                right_rail_visible: true,
                focused_tools_height: 0.0,
                focused_tools_expanded_height: 0.0,
                status_bar_height: 26.0,
                reserved_vertical_height: 0.0,
                open_tool_order: &tools,
            });
            let expanded = expanded_center_tool_panel(panels, plan.compact_panels);
            assert!(!(plan.compact_width && expanded.is_some()));
            assert!(!(plan.compact_panels && expanded.is_some()));
            if plan.compact_panels {
                saw_compact = true;
                assert_eq!(expanded, None);
            } else {
                saw_expanded = true;
                assert_eq!(expanded, Some(ToolRailToolId::Snippets));
            }
        }
    }
    assert!(saw_expanded && saw_compact);
}

/// When the central editor switches modes, the original terminal pane is not released. Other central components also do not continue to operate based on the previous focus.
///
/// @author kongweiguang
#[test]
fn editor_center_preserves_only_the_current_terminal_file_context() {
    assert!(center_preserves_terminal_file_context(
        CenterPanel::Terminal
    ));
    assert!(center_preserves_terminal_file_context(CenterPanel::Editor));
    assert!(!center_preserves_terminal_file_context(
        CenterPanel::Commands
    ));
    assert!(!center_preserves_terminal_file_context(CenterPanel::Files));
    assert!(!center_preserves_terminal_file_context(
        CenterPanel::Connections
    ));
}

/// Fixed partitions that are hidden or folded should cease all polling operations. However, their individual entities can still be retained by the Root.
///
/// @author kongweiguang
#[test]
fn activity_tracks_the_actual_unique_panel_slot() {
    let attached = ToolRailPanelSlots {
        attached: Some(ToolRailToolId::System),
        ..ToolRailPanelSlots::default()
    };
    assert!(tool_rail_panel_is_visible(
        attached,
        false,
        ToolRailToolId::System,
    ));
    assert!(!tool_rail_panel_is_visible(
        attached,
        true,
        ToolRailToolId::System,
    ));
    assert!(!tool_rail_panel_is_visible(
        attached,
        false,
        ToolRailToolId::Tmux,
    ));

    let bottom = ToolRailPanelSlots {
        bottom: Some(ToolRailToolId::Ports),
        ..ToolRailPanelSlots::default()
    };
    assert!(tool_rail_panel_is_visible(
        bottom,
        true,
        ToolRailToolId::Ports,
    ));

    let agent = ToolRailPanelSlots {
        attached: Some(ToolRailToolId::AgentLauncher),
        ..ToolRailPanelSlots::default()
    };
    assert!(tool_rail_panel_is_visible(
        agent,
        false,
        ToolRailToolId::AgentLauncher,
    ));
    assert!(!tool_rail_panel_is_visible(
        agent,
        true,
        ToolRailToolId::AgentLauncher,
    ));
}

/// When projecting tickets, it is necessary to distinguish between different generations rather
/// than simply comparing values. After the sequence A→B→A, the old A effect cannot be
/// re-encountered. The same generation can only initiate the plugin lifecycle once. Only after an
/// explicit invalidate operation can the same value be tried again.
///
/// @author kongweiguang
#[test]
fn projection_ticket_rejects_stale_aba_and_deduplicates_lifecycle_attempts() {
    use crate::plugins::tools::{PluginTools, ToolContext, ToolProjection};

    let mut tools = PluginTools::default();
    let projection_a = ToolProjection {
        context: ToolContext::default(),
        visible: vec![ToolRailToolId::System],
        window_active: true,
    };
    let ticket_a = tools.stage_projection(projection_a.clone());
    assert!(tools.projection_is_current(ticket_a));
    assert!(tools.projection_lifecycle_needs_attempt(ticket_a));

    let mut projection_b = projection_a.clone();
    projection_b.visible = vec![ToolRailToolId::Ports];
    let ticket_b = tools.stage_projection(projection_b);
    assert!(!tools.projection_is_current(ticket_a));
    assert!(tools.projection_is_current(ticket_b));
    assert_ne!(ticket_a.generation(), ticket_b.generation());

    // The projected value should be replayed multiple times during the ABA process. Additionally,
    // the ToolProjection mechanism does not support cloning these values. Only the last instance of
    // stage_projection can directly consume the ownership of the value.
    let ticket_a_again = tools.stage_projection(projection_a.clone());
    assert!(!tools.projection_is_current(ticket_a));
    assert!(tools.projection_is_current(ticket_a_again));
    assert!(ticket_a_again.generation() > ticket_a.generation());

    tools.mark_projection_lifecycle_attempted(ticket_a_again);
    assert!(!tools.projection_lifecycle_needs_attempt(ticket_a_again));
    assert_eq!(
        tools.attempted_projection_generations_for_test(),
        vec![ticket_a_again.generation()]
    );

    tools.invalidate_projection();
    // ABA retry requires that the replayed projection value be exactly the same as the initial one. This is used in cases where ownership of the resource needs to be directly transferred.
    let ticket_retry = tools.stage_projection(projection_a);
    assert!(tools.projection_is_current(ticket_retry));
    assert!(tools.projection_lifecycle_needs_attempt(ticket_retry));
}

/// When the window is blurred or the tool is not mounted, the actual plugin projection cannot mark the tool as active.
///
/// @author kongweiguang
#[test]
fn activity_requires_window_focus_and_a_visible_host() {
    use crate::plugins::tools::{PluginTools, ToolContext, ToolProjection};

    let mut tools = PluginTools::default();
    let mut projection = ToolProjection {
        context: ToolContext::default(),
        visible: vec![ToolRailToolId::System],
        window_active: false,
    };
    tools.stage_projection(projection.clone());
    assert!(!tools.projected_tool_active(ToolRailToolId::System));

    projection.window_active = true;
    tools.stage_projection(projection);
    assert!(tools.projected_tool_active(ToolRailToolId::System));
    assert!(!tools.projected_tool_active(ToolRailToolId::Ports));
}

/// For activities involving UI-owned SSH targets, remote endpoints are generated based on the current directory. If there is any discrepancy between the target information and the actual directory, binding will be rejected.
///
/// @author kongweiguang
#[test]
fn active_ssh_files_target_uses_matching_workspace_target_and_current_directory() {
    let host_id = HostId::new();
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id: host_id.clone(),
        working_directory: Some(PathBuf::from("/configured")),
        command: None,
    });
    let persisted_target = WorkspaceTargetRef::Ssh {
        host_id: host_id.clone(),
    };

    let endpoint = ssh_files_endpoint(
        &target,
        Some(&persisted_target),
        Some(&host_id),
        Some("/current"),
        Some("/previous"),
    )
    .expect("matching active SSH should produce a files endpoint");
    assert_eq!(
        endpoint.remote_path().map(|path| path.as_str()),
        Some("/current")
    );

    let fallback_endpoint = ssh_files_endpoint(
        &target,
        Some(&persisted_target),
        None,
        None,
        Some("/previous"),
    )
    .expect("workspace cwd should be the next SSH directory fallback");
    assert_eq!(
        fallback_endpoint.remote_path().map(|path| path.as_str()),
        Some("/previous")
    );

    assert!(
        ssh_files_endpoint(
            &target,
            Some(&persisted_target),
            Some(&HostId::new()),
            Some("/current"),
            None,
        )
        .is_none()
    );
    assert!(
        ssh_files_endpoint(
            &target,
            Some(&WorkspaceTargetRef::Ssh {
                host_id: HostId::new(),
            }),
            None,
            Some("/current"),
            None,
        )
        .is_none()
    );
}

/// Prepare for processing local files by not accessing the process’s environment during the typed session target phase.
///
/// @author kongweiguang
fn local_session_target(working_directory: Option<&str>) -> SessionTarget {
    SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("pwsh.exe"),
        args: Vec::new(),
        working_directory: working_directory.map(PathBuf::from),
        environment: BTreeMap::new(),
    })
}

/// For local file targets, prioritize using the current/persistent CWD. If that fails, fall back to the Profile and explicit local starting directory. Do not attempt to guess the host’s current directory.
///
/// @author kongweiguang
#[test]
fn local_files_endpoint_prefers_current_path_and_requires_matching_local_target() {
    let target = local_session_target(Some("C:\\profile-start"));
    let local_target = WorkspaceTargetRef::Local {
        profile_id: Some("profile-a".to_owned()),
    };
    let initial_local = FileEndpoint::Local {
        path: PathBuf::from("C:\\Users\\24052"),
    };

    assert_eq!(
        local_files_endpoint(
            &target,
            Some(&local_target),
            None,
            Some("profile-a"),
            Some("C:\\session-current"),
            Some("C:\\saved-cwd"),
            Some(&initial_local),
        ),
        Some(FileEndpoint::Local {
            path: PathBuf::from("C:\\session-current"),
        })
    );
    assert_eq!(
        local_files_endpoint(
            &target,
            Some(&local_target),
            None,
            Some("profile-a"),
            None,
            Some("C:\\saved-cwd"),
            Some(&initial_local),
        ),
        Some(FileEndpoint::Local {
            path: PathBuf::from("C:\\saved-cwd"),
        })
    );
    assert_eq!(
        local_files_endpoint(
            &target,
            Some(&local_target),
            None,
            Some("profile-a"),
            None,
            None,
            Some(&initial_local),
        ),
        Some(FileEndpoint::Local {
            path: PathBuf::from("C:\\profile-start"),
        })
    );

    let target_without_directory = local_session_target(None);
    assert_eq!(
        local_files_endpoint(
            &target_without_directory,
            Some(&WorkspaceTargetRef::Local { profile_id: None }),
            None,
            None,
            None,
            None,
            Some(&initial_local),
        ),
        Some(initial_local.clone())
    );
    assert!(
        local_files_endpoint(
            &target_without_directory,
            Some(&WorkspaceTargetRef::Local { profile_id: None }),
            None,
            None,
            None,
            None,
            None,
        )
        .is_none()
    );
    assert!(
        local_files_endpoint(
            &target_without_directory,
            Some(&WorkspaceTargetRef::Ssh {
                host_id: HostId::new(),
            }),
            None,
            None,
            None,
            None,
            Some(&initial_local),
        )
        .is_none()
    );
    assert!(
        local_files_endpoint(
            &target_without_directory,
            Some(&local_target),
            None,
            Some("different-profile"),
            None,
            None,
            Some(&initial_local),
        )
        .is_none()
    );
    assert!(
        local_files_endpoint(
            &target_without_directory,
            Some(&WorkspaceTargetRef::Local { profile_id: None }),
            Some(&HostId::new()),
            None,
            None,
            None,
            Some(&initial_local),
        )
        .is_none()
    );
}

/// File targets can only be accepted from those UI bindings that completely match the actual tabs, panes, and sessions.
///
/// @author kongweiguang
#[test]
fn file_target_requires_the_exact_ui_session_binding() {
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
        session_generation: 3,
    };

    assert!(ui_binding_matches_pane(
        &binding,
        &session_id,
        &tab_id,
        &pane_id,
    ));
    assert!(!ui_binding_matches_pane(
        &binding,
        &session_id,
        &TabId::new(),
        &pane_id,
    ));
}

/// If the persistent SSH host is missing or does not match the specified value, it is not possible to determine the target file from the active terminal.
///
/// @author kongweiguang
#[test]
fn file_target_requires_persisted_ssh_host_identity() {
    let host_id = HostId::new();
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id: host_id.clone(),
        working_directory: None,
        command: None,
    });
    assert!(ssh_files_endpoint(&target, None, None, None, None).is_none());
    assert!(
        ssh_files_endpoint(
            &target,
            Some(&WorkspaceTargetRef::Local { profile_id: None }),
            None,
            None,
            None,
        )
        .is_none()
    );
}

/// Construct a frozen directory that combines internal and external contributions, ensuring that the gate only reads enabled views without modifying the declarations.
///
/// @author kongweiguang
/// Construction test freeze directory: Core components are registered under `kerminal`. Items that are being tested and disabled are assigned to the default external testing provider.
///
/// @author kongweiguang
fn gating_registry(disabled: &[&str]) -> PluginRegistry {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("valid core provider");
    let disabled_provider = PluginId::new("test.disabled").expect("valid disabled provider");
    builder.register_provider(PluginDescriptor::builtin(
        kerminal.clone(),
        "Kerminal",
        false,
    ));
    builder.register_provider(PluginDescriptor::new(
        disabled_provider.clone(),
        "Disabled",
        false,
    ));
    let commands_provider = if disabled.contains(&"commands") {
        disabled_provider.clone()
    } else {
        kerminal.clone()
    };
    builder.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("commands").expect("valid content id"),
        commands_provider,
        "Commands",
    ));
    for (id, name) in [
        ("agentLauncher", "Agent"),
        ("sftp", "SFTP"),
        ("snippets", "Snippets"),
        ("tmux", "tmux"),
        ("ports", "Port forwarding"),
        ("system", "System"),
        ("logs", "Logs"),
        ("containers", "Containers"),
        ("context", "Context"),
    ] {
        let provider = if disabled.contains(&id) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_tool(ToolDescriptor::new(
            ToolId::new(id).expect("valid tool id"),
            provider,
            name,
            None,
        ));
    }
    // External providers with the same name cover both enabled and disabled sources. Make sure the Plugin tool filters results based on the owner’s status.
    for (provider, enabled) in [("acme.panel", true), ("acme.off", false)] {
        let id = PluginId::new(provider).expect("valid provider");
        builder.register_provider(PluginDescriptor::new(id.clone(), provider, enabled));
        builder.register_tool(ToolDescriptor::new(
            ToolId::new(format!("{provider}/panel")).expect("valid tool"),
            id,
            "Panel",
            None,
        ));
    }
    builder.freeze().expect("valid registry")
}

/// The right rail manages the gate, covering both built-in and external tools. Disabling the gate
/// only affects the corresponding owner; other built-in tools and enabled external contributions
/// remain available.
///
/// @author kongweiguang
#[test]
fn rail_gate_reads_frozen_builtin_and_external_enablement() {
    let registry = gating_registry(&["sftp", "tmux"]);
    assert!(!tool_rail_tool_enabled(&registry, ToolRailToolId::Sftp));
    assert!(!tool_rail_tool_enabled(&registry, ToolRailToolId::Tmux));
    assert!(tool_rail_tool_enabled(&registry, ToolRailToolId::Snippets));
    assert!(tool_rail_tool_enabled(&registry, ToolRailToolId::Logs));

    let enabled_plugin =
        ToolRailToolId::from_id("acme.panel/panel").expect("valid namespaced tool id");
    let disabled_plugin =
        ToolRailToolId::from_id("acme.off/panel").expect("valid namespaced tool id");
    assert!(tool_rail_tool_enabled(&registry, enabled_plugin));
    assert!(!tool_rail_tool_enabled(&registry, disabled_plugin));
}

/// An empty directory represents a standalone interface/test environment in the unassembled state. It does not result in the deletion of all Rail entries due to lack of plugin services.
///
/// @author kongweiguang
#[test]
fn empty_registry_keeps_standalone_rail_entries_available() {
    let registry = PluginRegistry::default();
    assert!(tool_rail_tool_enabled(&registry, ToolRailToolId::Sftp));
    assert!(tool_rail_tool_enabled(&registry, ToolRailToolId::Logs));
    assert!(commands_content_enabled(&registry));
    assert!(disabled_tool_rail_tools(&registry).is_empty());
}

/// The tools related to ports and containers are controlled based on their owners. When a tool is disabled, only that specific tool will be affected, while all other tools remain available.
///
/// @author kongweiguang
#[test]
fn operations_owner_unit_still_required_when_ssh_enabled() {
    let registry = gating_registry(&["ports", "containers"]);
    assert!(!tool_rail_tool_enabled(&registry, ToolRailToolId::Ports));
    assert!(!tool_rail_tool_enabled(
        &registry,
        ToolRailToolId::Containers
    ));
    assert!(tool_rail_tool_enabled(&registry, ToolRailToolId::Tmux));
    assert!(tool_rail_tool_enabled(&registry, ToolRailToolId::System));
}

/// The content of this segment is carried by `commands`’s declaration. The programmatic access to
/// OpenSnippetPanel and the Rail icon are unavailable at `commands`/`snippets`, resulting in a
/// rejection semantic status. However, they remain allowed under the core static registration
/// mechanism.
///
/// @author kongweiguang
#[test]
fn commands_unit_gates_snippet_content_entry() {
    let registry = gating_registry(&["commands", "snippets"]);
    assert!(!commands_content_enabled(&registry));
    assert!(!tool_rail_tool_enabled(&registry, ToolRailToolId::Snippets));
    assert!(disabled_tool_rail_tools(&registry).contains(&ToolRailToolId::Snippets));
    assert!(tool_rail_tool_enabled(
        &gating_registry(&[]),
        ToolRailToolId::Snippets
    ));
    assert!(commands_content_enabled(&gating_registry(&[])));
}

/// In the real workspace, simulate keyboard events on the canvas to verify that pressing, holding
/// down, and releasing the button all follow the same rules regarding which session the action
/// belongs to. For multiple-paste operations, a confirmation dialog box will appear by default.
/// After each cancel operation, the focus will be restored, and the next independent gesture will
/// be checked.
///
/// @author kongweiguang
#[cfg(any(target_os = "windows", target_os = "linux"))]
#[gpui_kit::test]
fn standard_paste_gestures_dispatch_once_to_the_focused_terminal(app: &mut TestAppContext) {
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{ClipboardItem, KeyDownEvent, KeyUpEvent, Keystroke, component::WindowExt as _};
    use kerminal_terminal::{
        TerminalEngine, TerminalLimits,
        input::{KeyPhase, TerminalInputEvent, TerminalKey},
        snapshot::RenderSnapshotRequest,
    };

    use crate::root::pane_input::PaneTerminalInputEvent;

    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    visual.simulate_resize(size(px(1020.), px(720.)));
    settle_split_fixture(&runtime, visual);

    let tab = TabId::new();
    let pane = PaneId::new();
    let session = SessionId::new();
    let binding = split_binding(session.clone(), tab.clone(), pane.clone(), 1);
    let events = Rc::new(RefCell::new(Vec::new()));
    let observed = events.clone();
    let payload = "剪贴板\nsecond line";
    let _subscription = visual.update(|window, app| {
        window.activate_window();
        app.write_to_clipboard(ClipboardItem::new_string(payload.to_owned()));
        let input = root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().unwrap();
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    active_tab_id: Some(tab.clone()),
                    focused_pane_id: Some(pane.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![WorkspaceSessionTab::Terminal {
                        id: tab.clone(),
                        tab_group_id: None,
                        title: "shell".to_owned(),
                        machine_id: "local".to_owned(),
                        layout: TerminalLayoutNode::pane(pane.clone()),
                    }],
                    terminal_panes: vec![split_workspace_pane(pane.clone())],
                    pinned_containers: Vec::new(),
                    tab_groups: BTreeMap::new(),
                })
                .unwrap();
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).unwrap();
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            let size = TerminalSize::default();
            root.workspace_runtime
                .install_session(&pane, session.clone(), split_session_target(), size)
                .unwrap();
            let mut engine =
                TerminalEngine::new(session.clone(), size, TerminalLimits::default()).unwrap();
            let mut snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
            // Only when the “Full Key” option is enabled along with the event types, it becomes possible to detect instances where the “Insert” key is used for unintended purposes, or when the regular letter “v” is released instead of the intended key.
            snapshot.modes.kitty_keyboard_flags = 0b01011;
            snapshot.modes.bracketed_paste = true;
            assert!(
                root.workspace_runtime
                    .accept_initial_snapshot(&pane, &session, snapshot)
                    .unwrap()
            );
            root.install_pane_input_handler(
                binding.clone(),
                split_command_context(&binding),
                window,
                cx,
            );
            let input = root.pane_input_handlers[&session].entity.clone();
            window.focus(&input.read(cx).focus_handle(), cx);
            root.refresh_workspace_views(cx);
            input
        });
        window.draw(app).clear(app);
        app.subscribe(&input, move |_, event: &PaneTerminalInputEvent, _| {
            if !matches!(event.event, TerminalInputEvent::Focus(_)) {
                observed
                    .borrow_mut()
                    .push((event.binding.clone(), event.event.clone()));
            }
        })
    });

    // Reuse the same assertion for each gesture to avoid conditional compilation, which would leave Linux with only a single-element loop.
    let mut assert_paste_gesture = |gesture: &'static str, main_key: &'static str| {
        events.borrow_mut().clear();
        let released_modifiers = Keystroke::parse(main_key).unwrap();
        visual.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse(gesture).unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(KeyDownEvent {
            keystroke: released_modifiers.clone(),
            is_held: true,
            prefer_character_input: false,
        });
        visual.simulate_event(KeyUpEvent {
            keystroke: released_modifiers,
        });
        assert_eq!(
            events.borrow().as_slice(),
            &[(
                binding.clone(),
                TerminalInputEvent::Paste(payload.to_owned())
            )],
            "{gesture}"
        );
        visual.update(|window, app| {
            assert!(
                window.has_active_dialog(app),
                "{gesture} 应打开多行粘贴确认"
            );
        });
        visual.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("escape").expect("Escape 是有效按键"),
            is_held: false,
            prefer_character_input: false,
        });
        visual.update(|window, app| {
            assert!(!window.has_active_dialog(app), "Escape 应立即关闭确认");
            let focused = root
                .read(app)
                .pane_input_handlers
                .get(&session)
                .is_some_and(|registration| {
                    registration
                        .entity
                        .read(app)
                        .focus_handle()
                        .is_focused(window)
                });
            assert!(focused, "取消后应恢复原终端焦点");
        });
    };
    assert_paste_gesture("shift-insert", "insert");
    #[cfg(target_os = "windows")]
    assert_paste_gesture("ctrl-shift-v", "v");

    visual.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse("insert").unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    assert!(matches!(
        events.borrow().as_slice(),
        [_, (target, TerminalInputEvent::Key(event))]
            if target == &binding && event.key == TerminalKey::Insert && event.phase == KeyPhase::Press
    ));

    // Directly call the read-only route. Check that pressing Ctrl and holding down C does not replace the copy feedback with a reconnect prompt.
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let copy = KeyDownEvent {
                keystroke: Keystroke::parse("ctrl-shift-c").unwrap(),
                is_held: false,
                prefer_character_input: false,
            };
            assert!(root.handle_terminal_history_key_down(binding.clone(), &copy, window, cx));
            let copy_status = root.status.clone();
            let held = KeyDownEvent {
                keystroke: Keystroke::parse("c").unwrap(),
                is_held: true,
                prefer_character_input: false,
            };
            assert!(root.handle_terminal_history_key_down(binding.clone(), &held, window, cx));
            assert_eq!(root.status, copy_status);

            // After retiring, the root focus of the workbench is set as a read-only/reconnect anchor point. Hold down the Tab key to stay in the original focus, or use the Tab key to navigate the keyboard.
            root.retire_pane_input_handler_for_history(
                &binding.session_id,
                Some(binding.clone()),
                window,
                cx,
            );
            window.focus(&root.focus_handle, cx);
            let anchor_context = root.workspace_key_context(window, cx);
            assert!(anchor_context.contains(crate::terminal_input_handler::TERMINAL_INPUT_CONTEXT));

            let held_tab = KeyDownEvent {
                keystroke: Keystroke::parse("tab").unwrap(),
                is_held: true,
                prefer_character_input: false,
            };
            assert!(root.handle_terminal_history_key_down(binding.clone(), &held_tab, window, cx));
            assert!(
                root.focus_handle.is_focused(window),
                "长按 Tab 跨断线时不得从工作台只读锚点逃逸"
            );

            // After the connection is severed, regular character keys will no longer trigger any notifications. The floating window that appears in the lower right corner will no longer interrupt the display of the terminal’s text.
            root.status = None;
            let plain_char = KeyDownEvent {
                keystroke: Keystroke::parse("a").unwrap(),
                is_held: false,
                prefer_character_input: true,
            };
            assert!(root.handle_terminal_history_key_down(
                binding.clone(),
                &plain_char,
                window,
                cx
            ));
            assert_eq!(root.status, None);

            // Reconnects of the same read-only generation (such as automatic reconnection between Failed/Starting states) should retain the bindings and states idempotently.
            root.status = Some("终端会话当前不可写入".into());
            root.retire_pane_input_handler_for_history(
                &binding.session_id,
                Some(binding.clone()),
                window,
                cx,
            );
            assert_eq!(
                root.terminal_view_bindings.get(&binding.session_id),
                Some(&binding)
            );
            assert_eq!(root.status, Some("终端会话当前不可写入".into()));

            // When the focus is actively moved away by a user pressing Tab once, it should not revert to the previous focus state to prevent the system from reconnecting and taking back the focus.
            if let kerminal_core::model::sessions::SessionOwner::Ui { tab_id, pane_id } =
                &binding.owner
            {
                root.remember_reconnect_pane_focus_intent(
                    tab_id.clone(),
                    pane_id.clone(),
                    binding.session_id.clone(),
                    window,
                    cx,
                );
            }
            let single_tab = KeyDownEvent {
                keystroke: Keystroke::parse("tab").unwrap(),
                is_held: false,
                prefer_character_input: false,
            };
            assert!(root.handle_terminal_history_key_down(
                binding.clone(),
                &single_tab,
                window,
                cx
            ));
            assert!(
                root.pending_pane_focus_intent.is_none(),
                "稳定断开下单次 Tab 主动移开焦点后应取消旧回焦意图"
            );
        });
    });
}

/// The split pane is activated by the real Root’s `handle_workspace_render_event`, without
/// pre-mounting projections or altering effect scheduling. After the event returns, the deferred
/// effects are arranged manually for exactly one frame, and the Logs targets in the first element
/// tree are checked, along with retaining the plugin entities and rendering context. For successful
/// paths, B must have been submitted, A must not be mountable, and entities must not be recreated.
/// In case of failure, the `context_changed` of A is injected, and it is required that both old B
/// and new A cannot be mounted, with a partial retry surface displayed. If the attempt fails, the
/// real render entry will be repeated, requiring that the callback for display and hiding not be
/// triggered again from the same generation, with only explicit retries being retained. This only
/// proves the first draw tree within the headless App update, but does not prove the presence of
/// real windows, synthesis, or visual flickering.
///
/// @author kongweiguang
#[gpui_kit::test]
fn split_focus_switch_keeps_retained_plugin_tool_mounted(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            services.with_commands(Arc::new(commands))
        });
    visual.simulate_resize(size(px(1440.), px(900.)));
    settle_split_fixture(&runtime, visual);

    let tab_id = TabId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let session_a = SessionId::new();
    let session_b = SessionId::new();
    // After the session identifier is assigned, it must also be used to install runtime sessions for the two panes. The construction binding only borrows one copy of the clone.
    let binding_a = split_binding(session_a.clone(), tab_id.clone(), pane_a.clone(), 1);
    let binding_b = split_binding(session_b.clone(), tab_id.clone(), pane_b.clone(), 2);

    let tool = ToolRailToolId::from_id(SPLIT_TOOL_ID).expect("valid fixture tool id");
    let provider = PluginId::new("fixture.split-provider").expect("valid provider");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("valid builtins");
    builder.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    builder.register_tool(ToolDescriptor::new(
        ToolId::new(tool.as_str()).expect("valid fixture tool id"),
        provider,
        "Split fixture",
        None,
    ));
    let registry = builder.freeze().expect("valid registry");
    let state = Arc::new(SplitFixtureState::default());
    let created = Arc::new(Mutex::new(None));
    let factory = Arc::new(SplitFixtureFactory {
        state: state.clone(),
        created: created.clone(),
        tool_id: SPLIT_TOOL_ID,
    });

    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().expect("empty workspace");
            let layout = TerminalLayoutNode::pane(pane_a.clone())
                .split_pane(
                    &pane_a,
                    pane_b.clone(),
                    SplitDirection::Vertical,
                    "split-a-b",
                    false,
                )
                .expect("valid split layout");
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    pinned_containers: Vec::new(),
                    active_tab_id: Some(tab_id.clone()),
                    focused_pane_id: Some(pane_a.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![WorkspaceSessionTab::Terminal {
                        id: tab_id.clone(),
                        tab_group_id: None,
                        title: "split".to_owned(),
                        machine_id: "local".to_owned(),
                        layout,
                    }],
                    terminal_panes: vec![
                        split_workspace_pane(pane_a.clone()),
                        split_workspace_pane(pane_b.clone()),
                    ],
                    tab_groups: BTreeMap::new(),
                })
                .expect("valid split workspace");
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).expect("valid runtime");
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            for (pane, session) in [(&pane_a, session_a.clone()), (&pane_b, session_b.clone())] {
                root.workspace_runtime
                    .install_session(
                        pane,
                        session,
                        split_session_target(),
                        TerminalSize::default(),
                    )
                    .expect("fixture session");
            }
            root.install_pane_input_handler(
                binding_a.clone(),
                split_command_context(&binding_a),
                window,
                cx,
            );
            root.install_pane_input_handler(
                binding_b.clone(),
                split_command_context(&binding_b),
                window,
                cx,
            );
            root.plugin_tools
                .register(&registry, factory.clone())
                .expect("fixture factory");
            let mut tool_rail = ToolRailSettings::default();
            tool_rail
                .panel_placements
                .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Left);
            root.settings_snapshot = Some(SettingsSnapshot {
                tool_rail,
                ..Default::default()
            });
            root.toggle_tool_rail_panel(ToolRailToolId::Logs, window, cx);
            root.toggle_tool_rail_panel(tool, window, cx);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    for _ in 0..4 {
        visual.update(|window, app| window.draw(app).clear(app));
        settle_split_fixture(&runtime, visual);
    }

    let fixture_view = created
        .lock()
        .expect("fixture entity lock")
        .clone()
        .expect("factory must create the retained view");
    visual.update(|window, app| {
        let context = root.update(app, |root, cx| root.plugin_tool_context(cx));
        assert_eq!(
            context.active_terminal(),
            Some(&binding_a),
            "initial split focus must project pane A through the production logs target"
        );
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context, window.is_window_active())
                .is_some()),
            "the opened fixture tool must be mountable before the split switch"
        );
    });

    visual.update(|window, app| {
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clear();
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        let rendered_context = state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .last()
            .cloned()
            .flatten()
            .expect("the fixture must render before the split switch");
        assert_eq!(rendered_context.active_terminal(), Some(&binding_a));
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the opened fixture tool must already be mounted in the attached dock"
        );
    });

    let context_a =
        ToolContext::new(Some(tab_id.clone()), None).with_active_terminal(Some(binding_a.clone()));
    let context_b =
        ToolContext::new(Some(tab_id.clone()), None).with_active_terminal(Some(binding_b.clone()));
    let renders_before = state.renders.load(Ordering::SeqCst);
    // Actual Root Path: No pre-setting of projections, no changes to effect scheduling. After an
    // event is returned, the deferred effects are processed immediately. Only one frame is drawn
    // manually; the first element tree is checked directly, rather than waiting for GPUI to
    // converge before analyzing the results.
    visual.update(|window, app| {
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clear();
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Activate(pane_b.clone()),
                },
                window,
                cx,
            );
        });
        let logs_after_event =
            root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
        // These active notification-reserving entities generate the actual rendering only once. They do not participate in any projection or effect scheduling processes.
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        let logs_after_draw =
            root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
        let (mount_a, mount_b) = root.read_with(app, |root, _| {
            let window_active = window.is_window_active();
            (
                root.plugin_tools
                    .view_for_mount(tool, &context_a, window_active)
                    .is_some(),
                root.plugin_tools
                    .view_for_mount(tool, &context_b, window_active)
                    .is_some(),
            )
        });
        let first_draw_contexts = state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clone();
        let created_views = state
            .created_views
            .lock()
            .expect("created views lock")
            .clone();
        assert_eq!(
            logs_after_event
                .as_ref()
                .map(|target| target.binding().clone()),
            Some(binding_b.clone()),
            "the focus event must project pane B to the built-in Logs target before any draw"
        );
        assert_eq!(
            logs_after_draw
                .as_ref()
                .map(|target| target.binding().clone()),
            Some(binding_b.clone()),
            "the first draw must reuse the pane B Logs target without a stale A handoff"
        );
        assert!(
            mount_b && !mount_a,
            "the first draw may mount only the committed pane B context"
        );
        assert_eq!(
            created_views.len(),
            1,
            "the retained Tab tool entity must not be recreated by the focus handoff"
        );
        assert_eq!(
            created_views[0].entity_id(),
            fixture_view.entity_id(),
            "the mounted view must be the original retained entity"
        );
        assert!(
            !first_draw_contexts.is_empty()
                && first_draw_contexts.iter().all(|context| context
                    .as_ref()
                    .is_some_and(|context| context.active_terminal() == Some(&binding_b))),
            "the first draw must never render the old pane A target"
        );
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the first draw must mount the plugin content, not fallback"
        );
        assert!(
            !snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&retry_id)),
            "a successfully projected target must not show the local recovery surface"
        );
    });
    settle_split_fixture(&runtime, visual);
    assert!(
        state
            .committed_history
            .lock()
            .expect("context lock")
            .iter()
            .any(|context| context.active_terminal() == Some(&binding_b)),
        "the deferred projection must commit pane B to the retained tool instance"
    );
    visual.update(|window, app| {
        let context = root.update(app, |root, cx| root.plugin_tool_context(cx));
        assert_eq!(context.active_terminal(), Some(&binding_b));
        assert!(root.read_with(app, |root, _| {
            root.plugin_tools
                .view_for_mount(tool, &context, window.is_window_active())
                .is_some()
        }));
        assert!(root.read_with(app, |root, _| {
            root.plugin_tools
                .view_for_mount(tool, &context_a, window.is_window_active())
                .is_none()
        }));
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the retained tool content must be visible after the deferred apply"
        );
        assert!(
            !snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&retry_id)),
            "a successful context update must not leave the failure retry surface visible"
        );
    });
    assert!(
        state.renders.load(Ordering::SeqCst) > renders_before,
        "the retained view must render with the new context after the deferred apply"
    );
    assert!(
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .iter()
            .all(|context| {
                context
                    .as_ref()
                    .is_some_and(|context| context.active_terminal() == Some(&binding_b))
            }),
        "after the split switch the retained view must never render with pane A"
    );

    // Reactivation of a disabled window: In both directions, the first frame of drawing must
    // directly use the confirmed tool projection of the current window_active state. It is not
    // allowed to draw an unavailable placeholder first and then defer the restoration; the same
    // activation entity and target identity remain unchanged.
    let entity_before_reactivation = fixture_view.entity_id();
    let target_before_reactivation = visual.update(|_, app| {
        root.read_with(app, |root, _| root.projected_logs_target_for_test.clone())
    });
    visual.update(|_, app| {
        root.update(app, |root, _| {
            root.plugin_tools.reset_unavailable_fallback_renders()
        });
    });
    visual.deactivate_window();
    visual.update(|window, app| {
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clear();
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        assert!(
            !window.is_window_active(),
            "the deactivation first frame must project the inactive window"
        );
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        let live_visible = snapshots
            .iter()
            .any(|node| node.visible() && node.path().contains(&live_id));
        let retry_visible = snapshots
            .iter()
            .any(|node| node.visible() && node.path().contains(&retry_id));
        assert!(
            live_visible,
            "the first deactivation frame must mount the retained tool content"
        );
        assert!(
            !retry_visible,
            "deactivation must not flash the unavailable recovery surface"
        );
    });
    settle_split_fixture(&runtime, visual);
    visual.update(|window, _| window.activate_window());
    // Only the first frame after the animation starts is drawn; deferred effects are not processed yet. This fix ensures that all actions must be completed during the event phase (true, true).
    visual.run_until_parked();
    visual.update(|window, app| {
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clear();
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        assert!(
            window.is_window_active(),
            "the activation first frame must project the active window"
        );
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the first draw after reactivation must mount the retained tool content"
        );
        assert!(
            !snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&retry_id)),
            "reactivation must not flash the unavailable recovery surface"
        );
        let created_views = state
            .created_views
            .lock()
            .expect("created views lock")
            .clone();
        assert_eq!(
            created_views.len(),
            1,
            "reactivation must not recreate the retained tool"
        );
        assert_eq!(
            created_views[0].entity_id(),
            entity_before_reactivation,
            "reactivation must keep the original retained tool entity"
        );
        assert_eq!(
            root.read_with(app, |root, _| root.projected_logs_target_for_test.clone()),
            target_before_reactivation,
            "reactivation must not rebind the tool target"
        );
    });
    visual.update(|_, app| {
        let fallback_renders = root
            .read(app)
            .plugin_tools
            .unavailable_fallback_render_count();
        assert_eq!(
            fallback_renders, 0,
            "the deactivation/activation transition must never render the unavailable fallback"
        );
    });

    // Failure path: Attempting to return to A and causing the context of A to change failed. In
    // this case, if the host relaxes the gate restrictions, the user will continue to use tools
    // targeting the old B target. Regression requires that the old target cannot be mounted
    // immediately, and a real partial recovery scenario must be displayed.
    state
        .fail_terminals
        .lock()
        .expect("failure lock")
        .push(binding_a.clone());
    let renders_before_failure = state.renders.load(Ordering::SeqCst);
    // Real Root Path: After the injection fails, the deferred effect is rendered just one frame in
    // advance. Check whether the failed gate has prevented the old B view from entering the root
    // tree. Do not preset any projections or change the effect scheduling.
    visual.update(|window, app| {
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clear();
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Activate(pane_a.clone()),
                },
                window,
                cx,
            );
        });
        let logs_after_event =
            root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
        // Even if the failure view is notified, the old target cannot be re-rendered; only one potential render is created here.
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        let logs_after_draw =
            root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
        let window_active = window.is_window_active();
        let mount_a = root.read_with(app, |root, _| {
            root.plugin_tools
                .view_for_mount(tool, &context_a, window_active)
                .is_some()
        });
        let mount_b = root.read_with(app, |root, _| {
            root.plugin_tools
                .view_for_mount(tool, &context_b, window_active)
                .is_some()
        });
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        let live_visible = snapshots
            .iter()
            .any(|node| node.visible() && node.path().contains(&live_id));
        let retry_visible = snapshots
            .iter()
            .any(|node| node.visible() && node.path().contains(&retry_id));
        assert_eq!(
            logs_after_event
                .as_ref()
                .map(|target| target.binding().clone()),
            Some(binding_a.clone()),
            "the focus event must project pane A to Logs even when the plugin rejects it"
        );
        assert_eq!(
            logs_after_draw
                .as_ref()
                .map(|target| target.binding().clone()),
            Some(binding_a.clone()),
            "the failed first draw must not roll the Logs target back to pane B"
        );
        assert!(
            !mount_b && !mount_a,
            "the first draw must reject both the stale B and newly failed A plugin contexts"
        );
        assert!(
            !live_visible && retry_visible,
            "the first draw must show the local recovery surface instead of stale content"
        );
        assert!(
            state
                .rendered_contexts
                .lock()
                .expect("render context lock")
                .is_empty(),
            "a failed context update must not render a stale or rejected target"
        );
    });
    settle_split_fixture(&runtime, visual);
    let (committed_context, mount_a, mount_b, live_visible, retry_visible) =
        visual.update(|window, app| {
            let window_active = window.is_window_active();
            let committed_context = state
                .committed_context
                .lock()
                .expect("committed context lock")
                .clone();
            let mount_a = root.read_with(app, |root, _| {
                root.plugin_tools
                    .view_for_mount(tool, &context_a, window_active)
                    .is_some()
            });
            let mount_b = root.read_with(app, |root, _| {
                root.plugin_tools
                    .view_for_mount(tool, &context_b, window_active)
                    .is_some()
            });
            let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
            let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
            let snapshots = gpui_kit::base::test_support::snapshots(window);
            let live_visible = snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id));
            let retry_visible = snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&retry_id));
            (
                committed_context,
                mount_a,
                mount_b,
                live_visible,
                retry_visible,
            )
        });
    assert_eq!(
        state.renders.load(Ordering::SeqCst),
        renders_before_failure,
        "a failed context update must unmount the stale target instead of rendering old pane B"
    );
    assert!(
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .iter()
            .all(|context| context.is_none()),
        "a failed context update must never render the stale or newly rejected target"
    );
    assert!(
        !mount_b,
        "old pane B must not stay mountable after the failed update"
    );
    assert!(!mount_a, "the rejected pane A target must not be mountable");
    assert!(
        !live_visible && retry_visible,
        "a rejected context update must surface the local retry state, not the stale tool: \
         committed={committed_context:?}, live={live_visible}, retry={retry_visible}, mount_A={mount_a}, mount_B={mount_b}"
    );
    assert!(
        !state
            .failed_contexts
            .lock()
            .expect("failure history lock")
            .is_empty(),
        "the failure phase must exercise context_changed rather than only the mount gate"
    );

    // Same-generation duplicate focus: Projections with the same value cannot call the failed context_changed again, nor can they be added to the lifecycle generation.
    let failed_before_repeat = state
        .failed_contexts
        .lock()
        .expect("failure history lock")
        .len();
    let context_attempts_before_repeat = state
        .context_attempts
        .lock()
        .expect("context attempt lock")
        .len();
    let generations_before_repeat = visual.update(|_, app| {
        root.read_with(app, |root, _| {
            root.plugin_tools
                .attempted_projection_generations_for_test()
        })
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Activate(pane_a.clone()),
                },
                window,
                cx,
            );
        });
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
    });
    let (
        failed_after_repeat,
        context_attempts_after_repeat,
        generations_after_repeat,
        mount_after_repeat,
    ) = visual.update(|window, app| {
        let mount = root.read_with(app, |root, _| {
            root.plugin_tools
                .view_for_mount(tool, &context_a, window.is_window_active())
                .is_some()
        });
        (
            state
                .failed_contexts
                .lock()
                .expect("failure history lock")
                .len(),
            state
                .context_attempts
                .lock()
                .expect("context attempt lock")
                .len(),
            root.read_with(app, |root, _| {
                root.plugin_tools
                    .attempted_projection_generations_for_test()
            }),
            mount,
        )
    });
    assert!(
        !mount_after_repeat,
        "a failed context must stay unmountable on repeat focus"
    );
    assert_eq!(
        failed_after_repeat, failed_before_repeat,
        "the same projection generation must not retry a failed context_changed callback"
    );
    assert_eq!(
        context_attempts_after_repeat, context_attempts_before_repeat,
        "repeat focus must not reach the plugin context callback again"
    );
    assert_eq!(
        generations_after_repeat, generations_before_repeat,
        "repeat focus must not mark a new lifecycle attempt for the same projection"
    );

    // Explicit retry: After an injection failure, the entity is invalidated and the event is immediately submitted. The first frame in which the entity is rendered must restore its original state.
    state.fail_terminals.lock().expect("failure lock").clear();
    let context_attempts_before_retry = state
        .context_attempts
        .lock()
        .expect("context attempt lock")
        .len();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.prepare_plugin_tool(tool, window, cx),
                "explicit retry must reuse the retained Open instance"
            );
            root.sync_tool_projection_before_first_draw(window, cx);
        });
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        let committed_context = state
            .committed_context
            .lock()
            .expect("committed context lock")
            .clone();
        assert_eq!(
            committed_context
                .as_ref()
                .and_then(|context| context.active_terminal()),
            Some(&binding_a),
            "explicit retry must commit the current pane A target"
        );
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context_a, window.is_window_active())
                .is_some()),
            "explicit retry must restore the retained tool mount"
        );
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        let retry_id: gpui_kit::ElementId = "retry-plugin-tool-fixture.split-tool".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the retry first draw must mount the real plugin content"
        );
        assert!(
            !snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&retry_id)),
            "successful retry must remove the local recovery surface before first draw"
        );
    });
    assert_eq!(
        state
            .context_attempts
            .lock()
            .expect("context attempt lock")
            .len(),
        context_attempts_before_retry + 1,
        "explicit retry must invoke context_changed exactly once on the new generation"
    );

    // Hidden paths: The render process temporarily stores the hidden projection state, but no
    // callbacks are executed. Event handling must be applied regardless of the value of stage. If
    // “visibility_changed(false)” fails once, the object cannot be marked as hidden again.
    // Additionally, retrying at the same time step is not allowed.
    state
        .fail_visibility_once
        .lock()
        .expect("visibility failure lock")
        .push(binding_a.clone());
    let visibility_before_hide = state
        .visibility_attempts
        .lock()
        .expect("visibility attempt lock")
        .len();
    visual.update(|window, app| {
        let window_active = window.is_window_active();
        root.update(app, |root, cx| {
            root.right_dock_collapsed = true;
            let _ = root.workbench_tool_panels(window, cx);
            assert_eq!(
                state
                    .visibility_attempts
                    .lock()
                    .expect("visibility attempt lock")
                    .len(),
                visibility_before_hide,
                "render staging must not execute plugin visibility callbacks"
            );
            assert!(
                root.plugin_tools
                    .view_for_mount(tool, &context_a, window_active)
                    .is_some(),
                "a staged but unapplied hide must keep the last confirmed mount"
            );
            root.sync_tool_projection_before_first_draw(window, cx);
        });
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        let attempts = state
            .visibility_attempts
            .lock()
            .expect("visibility attempt lock")
            .clone();
        let status = root.read_with(app, |root, _| root.status.as_ref().map(ToString::to_string));
        assert_eq!(
            attempts.len(),
            visibility_before_hide + 1,
            "the event-phase apply must attempt the hide despite the render stage matching"
        );
        assert_eq!(
            attempts.last(),
            Some(&(binding_a.clone(), false, window_active)),
            "the hide callback must target the actually confirmed pane A"
        );
        assert!(status.as_deref().is_some_and(|status| {
            status.contains("未确认") && status.contains("重新打开")
        }));
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context_a, window_active)
                .is_none()),
            "a failed hide must make the unconfirmed tool unmountable"
        );
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        assert!(
            !gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "a failed hide must not keep rendering the tool content"
        );
    });

    // The render path defers the apply operation once per frame. Repeated applications of the same
    // generation can only refresh the built-in activities; no new plugin ensure/visibility actions
    // should be initiated. The unconfirmed state left after the hide attempt is retained. Repeated
    // real render entries are used instead of creating new projections. If the lifecycle gate only
    // covers event paths, these defers will immediately retry visibility_changed and increase the
    // count.
    let visibility_before_render_repeat = state
        .visibility_attempts
        .lock()
        .expect("visibility attempt lock")
        .len();
    let generations_before_render_repeat = visual.update(|_, app| {
        root.read_with(app, |root, _| {
            root.plugin_tools
                .attempted_projection_generations_for_test()
        })
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let _ = root.workbench_tool_panels(window, cx);
            let _ = root.workbench_tool_panels(window, cx);
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    assert_eq!(
        state
            .visibility_attempts
            .lock()
            .expect("visibility attempt lock")
            .len(),
        visibility_before_render_repeat,
        "repeated same-generation render applies must not resend plugin visibility"
    );
    assert_eq!(
        visual.update(|_, app| {
            root.read_with(app, |root, _| {
                root.plugin_tools
                    .attempted_projection_generations_for_test()
            })
        }),
        generations_before_render_repeat,
        "repeated same-generation render applies must not mark a new lifecycle attempt"
    );

    // Duplicate events within the same generation should not be implicitly retried for hidden failures; explicit retries should still be considered as independent new generations.
    let visibility_before_repeat = state
        .visibility_attempts
        .lock()
        .expect("visibility attempt lock")
        .len();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.sync_tool_projection_before_first_draw(window, cx);
        });
    });
    assert_eq!(
        state
            .visibility_attempts
            .lock()
            .expect("visibility attempt lock")
            .len(),
        visibility_before_repeat,
        "the same generation must not retry a failed hide callback"
    );

    // Capture the window activity state within the same update closure that triggers the callback:
    // The assertion must reflect the actual value of window_active at the moment when the callback
    // is triggered. References outside the closure may not be valid or may differ from the value at
    // the time of triggering.
    let hidden_retry_window_active = visual.update(|window, app| {
        let window_active = window.is_window_active();
        root.update(app, |root, cx| {
            assert!(root.prepare_plugin_tool(tool, window, cx));
            root.sync_tool_projection_before_first_draw(window, cx);
        });
        window_active
    });
    let attempts_after_hidden_retry = state
        .visibility_attempts
        .lock()
        .expect("visibility attempt lock")
        .clone();
    assert_eq!(
        attempts_after_hidden_retry.len(),
        visibility_before_repeat + 1,
        "explicit retry must call visibility_changed again even though the desired value is still hidden"
    );
    assert_eq!(
        attempts_after_hidden_retry.last(),
        Some(&(binding_a.clone(), false, hidden_retry_window_active)),
        "the hidden retry must use the last confirmed target, not a new pane"
    );

    // Reopening is a new explicit operation: Even if the visibility value returns to the old value,
    // it is necessary to notify again and resume the mount process. The reopening callback is
    // executed synchronously within this update, capturing the window activity state at the same
    // time for use in assertions outside the closure.
    let reopen_window_active = visual.update(|window, app| {
        let window_active = window.is_window_active();
        root.update(app, |root, cx| {
            root.right_dock_collapsed = false;
            root.sync_tool_projection_before_first_draw(window, cx);
        });
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context_a, window_active)
                .is_some()),
            "reopening after hide retry must remount the retained tool"
        );
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the reopened first draw must render the retained tool"
        );
        window_active
    });
    assert_eq!(
        state
            .visibility_attempts
            .lock()
            .expect("visibility attempt lock")
            .last(),
        Some(&(binding_a.clone(), true, reopen_window_active)),
        "reopening must explicitly re-confirm visibility instead of trusting the stale value"
    );

    // The real shutdown still involves using independent resource gateways: if the callback fails, the instance cannot remain in a non-shutdown state permanently.
    state
        .fail_visibility_once
        .lock()
        .expect("visibility failure lock")
        .push(binding_a.clone());
    visual.update(|window, app| {
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        root.update(app, |root, cx| {
            root.right_dock_collapsed = true;
            root.sync_tool_projection_before_first_draw(window, cx);
            assert!(
                root.plugin_tools
                    .view_for_mount(tool, &context_a, window.is_window_active())
                    .is_none(),
                "the failed hide must still leave the tool unmountable before close"
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            let (token, _future) = root
                .plugin_tools
                .begin_close(tool, &context_a, deadline, cx)
                .expect("close must not be blocked by an unconfirmed visibility callback");
            root.plugin_tools
                .complete_close(token, Ok(()))
                .expect("fixture close completion must be accepted");
            root.plugin_tools
                .finalize_close(tool, &context_a)
                .expect("closed fixture instance must release its owner");
            assert_eq!(root.plugin_tools.phase(tool, &context_a), None);
        });
        window.draw(app).clear(app);
        assert!(
            !gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "a closed tool must not render its retained content"
        );
    });
}

/// The built-in AgentLauncher must not render or restore its placeholder during the transition
/// between window inactivity and activation. The first frame still mounts the same AgentsPanel
/// entity. Use the visible fallback count from the production render to cover up the first frame
/// that is not visible in the final snapshot after running until_parked.
///
/// @author kongweiguang
#[gpui_kit::test]
fn agent_launcher_builtin_survives_window_activation_round_trip(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            let agent_runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let agents =
                Arc::new(agent_runtime.block_on(FixtureAgentService::new(fixture_agent_view())));
            services
                .with_commands(Arc::new(commands))
                .with_agents(agents)
        });
    visual.simulate_resize(size(px(1440.), px(900.)));
    settle_split_fixture(&runtime, visual);
    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let mut tool_rail = ToolRailSettings::default();
            tool_rail.panel_placements.insert(
                ToolRailToolId::AgentLauncher,
                ToolRailPanelPlacement::Attached,
            );
            root.settings_snapshot = Some(SettingsSnapshot {
                tool_rail,
                ..Default::default()
            });
            root.toggle_tool_rail_panel(ToolRailToolId::AgentLauncher, window, cx);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    let entity_before =
        visual.update(|_, app| root.read(app).agents_panel.as_ref().map(Entity::entity_id));
    assert!(
        entity_before.is_some(),
        "AgentLauncher must mount the production AgentsPanel entity"
    );
    visual.update(|_, app| {
        root.update(app, |root, _| {
            root.plugin_tools.reset_unavailable_fallback_renders()
        });
    });

    visual.deactivate_window();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(!window.is_window_active());
        let unavailable: gpui_kit::ElementId = "tool-agent-launcher-unavailable".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            !snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&unavailable)),
            "deactivation must not render the AgentLauncher unavailable surface"
        );
    });
    settle_split_fixture(&runtime, visual);
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(window.is_window_active());
        let unavailable: gpui_kit::ElementId = "tool-agent-launcher-unavailable".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            !snapshots
                .iter()
                .any(|node| node.visible() && node.path().contains(&unavailable)),
            "activation must not render the AgentLauncher unavailable surface"
        );
        let entity_after = root.read(app).agents_panel.as_ref().map(Entity::entity_id);
        assert_eq!(
            entity_after, entity_before,
            "AgentLauncher must keep the same AgentsPanel entity across activation changes"
        );
        let fallback_renders = root
            .read(app)
            .plugin_tools
            .unavailable_fallback_render_count();
        assert_eq!(
            fallback_renders, 0,
            "the AgentLauncher activation transition must never render the unavailable fallback"
        );
    });
}

/// After the split pane focus changes, the real Root can reject outdated B receipts by using the
/// "generation" option. After the process of B→A→B, the projection value of the outdated receipt is
/// exactly the same as the current one. Therefore, the outdated lifecycle cannot be applied or
/// retried again. This only proves that there is no headless app update, but it does not mean that
/// the native window is still valid.
///
/// @author kongweiguang
#[gpui_kit::test]
fn stale_projection_ticket_is_rejected_after_aba_round_trip(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            services.with_commands(Arc::new(commands))
        });
    visual.simulate_resize(size(px(1440.), px(900.)));
    settle_split_fixture(&runtime, visual);

    let tab_id = TabId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let session_a = SessionId::new();
    let session_b = SessionId::new();
    let binding_a = split_binding(session_a.clone(), tab_id.clone(), pane_a.clone(), 1);
    let binding_b = split_binding(session_b.clone(), tab_id.clone(), pane_b.clone(), 2);
    let context_a =
        ToolContext::new(Some(tab_id.clone()), None).with_active_terminal(Some(binding_a.clone()));
    let context_b =
        ToolContext::new(Some(tab_id.clone()), None).with_active_terminal(Some(binding_b.clone()));

    let tool = ToolRailToolId::from_id(SPLIT_TOOL_ID).expect("valid fixture tool id");
    let provider = PluginId::new("fixture.split-provider").expect("valid provider");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("valid builtins");
    builder.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    builder.register_tool(ToolDescriptor::new(
        ToolId::new(tool.as_str()).expect("valid fixture tool id"),
        provider,
        "Split fixture",
        None,
    ));
    let registry = builder.freeze().expect("valid registry");
    let state = Arc::new(SplitFixtureState::default());
    let created = Arc::new(Mutex::new(None));
    let factory = Arc::new(SplitFixtureFactory {
        state: state.clone(),
        created: created.clone(),
        tool_id: SPLIT_TOOL_ID,
    });

    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().expect("empty workspace");
            let layout = TerminalLayoutNode::pane(pane_a.clone())
                .split_pane(
                    &pane_a,
                    pane_b.clone(),
                    SplitDirection::Vertical,
                    "split-a-b",
                    false,
                )
                .expect("valid split layout");
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    pinned_containers: Vec::new(),
                    active_tab_id: Some(tab_id.clone()),
                    focused_pane_id: Some(pane_a.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![WorkspaceSessionTab::Terminal {
                        id: tab_id.clone(),
                        tab_group_id: None,
                        title: "split".to_owned(),
                        machine_id: "local".to_owned(),
                        layout,
                    }],
                    terminal_panes: vec![
                        split_workspace_pane(pane_a.clone()),
                        split_workspace_pane(pane_b.clone()),
                    ],
                    tab_groups: BTreeMap::new(),
                })
                .expect("valid split workspace");
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).expect("valid runtime");
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            for (pane, session) in [(&pane_a, session_a.clone()), (&pane_b, session_b.clone())] {
                root.workspace_runtime
                    .install_session(
                        pane,
                        session,
                        split_session_target(),
                        TerminalSize::default(),
                    )
                    .expect("fixture session");
            }
            root.install_pane_input_handler(
                binding_a.clone(),
                split_command_context(&binding_a),
                window,
                cx,
            );
            root.install_pane_input_handler(
                binding_b.clone(),
                split_command_context(&binding_b),
                window,
                cx,
            );
            root.plugin_tools
                .register(&registry, factory.clone())
                .expect("fixture factory");
            let mut tool_rail = ToolRailSettings::default();
            tool_rail
                .panel_placements
                .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Left);
            root.settings_snapshot = Some(SettingsSnapshot {
                tool_rail,
                ..Default::default()
            });
            root.toggle_tool_rail_panel(ToolRailToolId::Logs, window, cx);
            root.toggle_tool_rail_panel(tool, window, cx);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);

    let fixture_view = created
        .lock()
        .expect("fixture entity lock")
        .clone()
        .expect("factory must create the retained view");
    visual.update(|window, app| {
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context_a, window.is_window_active())
                .is_some()),
            "fixture must start mounted on pane A"
        );
    });

    // Capture the old tickets related to projection B, then leave B and return to B again. The
    // values of the old tickets are exactly equal to those of the new projection. Only “generation”
    // can reject them. If we continue with value comparisons, the old deferred effects will be
    // executed again.
    let (stale_b_ticket, stale_b_projection) = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Activate(pane_b.clone()),
                },
                window,
                cx,
            );
            let projection = root
                .plugin_tools
                .current_projection_for_test()
                .expect("pane B must have a staged projection");
            let ticket = root.plugin_tools.stage_projection(projection.clone());
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Activate(pane_a.clone()),
                },
                window,
                cx,
            );
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Activate(pane_b.clone()),
                },
                window,
                cx,
            );
            (ticket, projection)
        })
    });
    let attempts_before_stale = state
        .context_attempts
        .lock()
        .expect("context attempt lock")
        .len();
    let generations_before_stale = visual.update(|_, app| {
        root.read_with(app, |root, _| {
            root.plugin_tools
                .attempted_projection_generations_for_test()
        })
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let current = root
                .plugin_tools
                .current_projection_for_test()
                .expect("pane B must be staged after returning");
            assert_eq!(
                current, stale_b_projection,
                "the stale ticket must match the current value, leaving generation as the only guard"
            );
            assert!(
                !root.plugin_tools.projection_is_current(stale_b_ticket),
                "B→A→B must invalidate the old B ticket even though its value matches again"
            );
            root.apply_tool_projection(stale_b_ticket, stale_b_projection.clone(), window, cx);
        });
        fixture_view.update(app, |_, cx| cx.notify());
        window.draw(app).clear(app);
    });
    assert_eq!(
        state
            .context_attempts
            .lock()
            .expect("context attempt lock")
            .len(),
        attempts_before_stale,
        "a stale deferred ticket must not reach context_changed"
    );
    assert_eq!(
        visual.update(|_, app| {
            root.read_with(app, |root, _| {
                root.plugin_tools
                    .attempted_projection_generations_for_test()
            })
        }),
        generations_before_stale,
        "a stale deferred ticket must not mark a new lifecycle attempt"
    );
    visual.update(|window, app| {
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context_b, window.is_window_active())
                .is_some()),
            "returning to B must mount the current B target"
        );
        assert!(
            root.read_with(app, |root, _| root
                .plugin_tools
                .view_for_mount(tool, &context_a, window.is_window_active())
                .is_none()),
            "the stale effect must not keep the old A target mountable"
        );
        let live_id: gpui_kit::ElementId = "fixture-split-tool-live".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|node| node.visible() && node.path().contains(&live_id)),
            "the current B projection must stay mounted after rejecting stale B"
        );
    });
}

/// It represents the first draw of a single frame. The assertion states that each time the Logs are
/// drawn, the target and plugin context belong to the current tab. Additionally, the plugin entity,
/// Logs entity, and command entity retained by A/B remain unchanged when switching back. Fixtures
/// without AgentService are not used to overwrite the Agent panel entity or CLI lifecycle, thereby
/// avoiding the use of irrelevant reconstruction paths to impersonate this evidence. It only proves
/// the first draw of the tree within the headless App update, but does not prove the presence of
/// real windows, synthesis, or visual flickering.
///
/// @author kongweiguang
#[gpui_kit::test]
fn tab_activation_projects_tools_before_first_draw_and_retains_tab_entities(
    app: &mut TestAppContext,
) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            services.with_commands(Arc::new(commands))
        });
    visual.simulate_resize(size(px(1440.), px(900.)));
    settle_split_fixture(&runtime, visual);

    let tab_a = TabId::new();
    let tab_b = TabId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let session_a = SessionId::new();
    let session_b = SessionId::new();
    let binding_a = split_binding(session_a.clone(), tab_a.clone(), pane_a.clone(), 1);
    let binding_b = split_binding(session_b.clone(), tab_b.clone(), pane_b.clone(), 2);
    let context_a =
        ToolContext::new(Some(tab_a.clone()), None).with_active_terminal(Some(binding_a.clone()));
    let context_b =
        ToolContext::new(Some(tab_b.clone()), None).with_active_terminal(Some(binding_b.clone()));

    let tool = ToolRailToolId::from_id(TAB_TOOL_ID).expect("valid fixture tool id");
    let provider = PluginId::new("fixture.tab-provider").expect("valid provider");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("valid builtins");
    builder.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    builder.register_tool(ToolDescriptor::new(
        ToolId::new(tool.as_str()).expect("valid fixture tool id"),
        provider,
        "Tab fixture",
        None,
    ));
    let registry = builder.freeze().expect("valid registry");
    let state = Arc::new(SplitFixtureState::default());
    let created = Arc::new(Mutex::new(None));
    let factory = Arc::new(SplitFixtureFactory {
        state: state.clone(),
        created: created.clone(),
        tool_id: TAB_TOOL_ID,
    });

    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().expect("empty workspace");
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    pinned_containers: Vec::new(),
                    active_tab_id: Some(tab_a.clone()),
                    focused_pane_id: Some(pane_a.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![
                        WorkspaceSessionTab::Terminal {
                            id: tab_a.clone(),
                            tab_group_id: None,
                            title: "tab-a".to_owned(),
                            machine_id: "local".to_owned(),
                            layout: TerminalLayoutNode::pane(pane_a.clone()),
                        },
                        WorkspaceSessionTab::Terminal {
                            id: tab_b.clone(),
                            tab_group_id: None,
                            title: "tab-b".to_owned(),
                            machine_id: "local".to_owned(),
                            layout: TerminalLayoutNode::pane(pane_b.clone()),
                        },
                    ],
                    terminal_panes: vec![
                        split_workspace_pane(pane_a.clone()),
                        split_workspace_pane(pane_b.clone()),
                    ],
                    tab_groups: BTreeMap::new(),
                })
                .expect("valid two-tab workspace");
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).expect("valid runtime");
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            for (pane, session) in [(&pane_a, session_a.clone()), (&pane_b, session_b.clone())] {
                root.workspace_runtime
                    .install_session(
                        pane,
                        session,
                        split_session_target(),
                        TerminalSize::default(),
                    )
                    .expect("fixture session");
            }
            root.install_pane_input_handler(
                binding_a.clone(),
                split_command_context(&binding_a),
                window,
                cx,
            );
            root.install_pane_input_handler(
                binding_b.clone(),
                split_command_context(&binding_b),
                window,
                cx,
            );
            root.plugin_tools
                .register(&registry, factory.clone())
                .expect("fixture factory");
            let mut tool_rail = ToolRailSettings::default();
            tool_rail
                .panel_placements
                .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Left);
            root.settings_snapshot = Some(SettingsSnapshot {
                tool_rail,
                ..Default::default()
            });
            root.toggle_tool_rail_panel(ToolRailToolId::Logs, window, cx);
            root.toggle_tool_rail_panel(tool, window, cx);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);

    let (logs_a, commands_a) = visual.update(|window, app| {
        let logs = root.read_with(app, |root, _| {
            root.logs_view.as_ref().map(|view| view.entity_id())
        });
        let commands = root.read_with(app, |root, _| {
            root.commands_view.as_ref().map(|view| view.entity_id())
        });
        assert!(logs.is_some() && commands.is_some());
        let window_active = window.is_window_active();
        assert!(root.read_with(app, |root, _| {
            root.plugin_tools
                .view_for_mount(tool, &context_a, window_active)
                .is_some()
        }));
        (logs, commands)
    });
    assert_eq!(
        state
            .created_views
            .lock()
            .expect("created views lock")
            .len(),
        1,
        "opening the first Tab must create exactly one Tab-scoped tool instance"
    );
    let a_tool_entity = state.created_views.lock().expect("created views lock")[0].entity_id();

    let switch_and_draw = |visual: &mut gpui_kit::VisualTestContext,
                           target: &TabId,
                           context: &ToolContext,
                           binding: &UiSessionBinding|
     -> (Option<gpui_kit::EntityId>, Option<gpui_kit::EntityId>) {
        let mut result: Option<(Option<gpui_kit::EntityId>, Option<gpui_kit::EntityId>)> = None;
        visual.update(|window, app| {
            state
                .rendered_contexts
                .lock()
                .expect("render context lock")
                .clear();
            root.update(app, |root, cx| {
                assert!(root.handle_workspace_tab_event(
                    &WorkspaceTabEvent::Activate(target.to_owned()),
                    window,
                    cx,
                ));
                root.activate_workspace_tab(target, window, cx);
            });
            let logs_after_event =
                root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
            assert_eq!(
                logs_after_event
                    .as_ref()
                    .map(|target| target.binding().clone()),
                Some(binding.to_owned()),
                "tab activation must project the target Tab before the first draw"
            );
            let views = state
                .created_views
                .lock()
                .expect("created views lock")
                .clone();
            for view in views {
                view.update(app, |_, cx| cx.notify());
            }
            window.draw(app).clear(app);
            let logs_after_draw =
                root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
            assert_eq!(
                logs_after_draw
                    .as_ref()
                    .map(|target| target.binding().clone()),
                Some(binding.to_owned()),
                "the first draw must keep the target Tab Logs handoff stable"
            );
            let rendered = state
                .rendered_contexts
                .lock()
                .expect("render context lock")
                .clone();
            assert!(
                !rendered.is_empty()
                    && rendered.iter().all(|rendered| {
                        rendered.as_ref().is_some_and(|rendered| {
                            rendered.active_terminal() == context.active_terminal()
                        })
                    }),
                "the first draw after tab activation must render only the current Tab target"
            );
            let window_active = window.is_window_active();
            let (mount_current, mount_other) = root.read_with(app, |root, _| {
                let other = if context.active_tab() == Some(target) {
                    if target == &tab_a {
                        &context_b
                    } else {
                        &context_a
                    }
                } else {
                    &context_a
                };
                (
                    root.plugin_tools
                        .view_for_mount(tool, context, window_active)
                        .is_some(),
                    root.plugin_tools
                        .view_for_mount(tool, other, window_active)
                        .is_some(),
                )
            });
            assert!(
                mount_current && !mount_other,
                "the first draw must mount only the current Tab tool instance"
            );
            // The Option layer of the “result” field is used solely to carry a flag indicating whether the operation is completed across closures. The entity itself always exists.
            result = Some(root.read_with(app, |root, _| {
                (
                    root.logs_view.as_ref().map(|view| view.entity_id()),
                    root.commands_view.as_ref().map(|view| view.entity_id()),
                )
            }));
        });

        result.expect("switch draw completed")
    };

    let (logs_b, commands_b) = switch_and_draw(visual, &tab_b, &context_b, &binding_b);
    assert_ne!(logs_a, logs_b, "each Tab must keep its own Logs entity");
    assert_ne!(
        commands_a, commands_b,
        "each Tab must keep its own commands entity"
    );
    assert_eq!(
        state
            .created_views
            .lock()
            .expect("created views lock")
            .len(),
        2,
        "switching to B must create only B's Tab-scoped tool instance"
    );

    let (logs_a_again, commands_a_again) = switch_and_draw(visual, &tab_a, &context_a, &binding_a);
    assert_eq!(
        logs_a_again, logs_a,
        "returning to A must restore A's original Logs entity"
    );
    assert_eq!(
        commands_a_again, commands_a,
        "returning to A must restore A's original commands entity"
    );
    assert_eq!(
        state
            .created_views
            .lock()
            .expect("created views lock")
            .len(),
        2,
        "returning to A must reuse the retained Tab tool entity instead of rebuilding it"
    );
    assert_eq!(
        state.created_views.lock().expect("created views lock")[0].entity_id(),
        a_tool_entity,
        "the original A tool entity must retain its identity"
    );
    settle_split_fixture(&runtime, visual);
}

/// The content of the tab has been moved to the new label during the previous reconciliation
/// process. However, when the request_focus is set to false and there is no focus event on any
/// panel, it is not possible to misinterpret the situation as “the cached label is exactly the
/// current label”. After the event ends, only one frame is drawn before the deferred effects are
/// applied. The assertion indicates that the first drawing rejected the old Tab’s Logs/plugins, and
/// mounted the current Tab’s instance instead. This only overrides the initial drawing process
/// without a headless rendering tree, and does not affect the native present or desktop synthesis.
///
/// @author kongweiguang
#[gpui_kit::test]
fn tab_activation_without_pane_focus_projects_before_first_draw_when_contents_are_current(
    app: &mut TestAppContext,
) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            services.with_commands(Arc::new(commands))
        });
    visual.simulate_resize(size(px(1440.), px(900.)));
    settle_split_fixture(&runtime, visual);

    let tab_a = TabId::new();
    let tab_b = TabId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let session_a = SessionId::new();
    let session_b = SessionId::new();
    let binding_a = split_binding(session_a.clone(), tab_a.clone(), pane_a.clone(), 1);
    let binding_b = split_binding(session_b.clone(), tab_b.clone(), pane_b.clone(), 2);
    let context_a =
        ToolContext::new(Some(tab_a.clone()), None).with_active_terminal(Some(binding_a.clone()));
    let context_b =
        ToolContext::new(Some(tab_b.clone()), None).with_active_terminal(Some(binding_b.clone()));

    let tool = ToolRailToolId::from_id(TAB_TOOL_ID).expect("valid fixture tool id");
    let provider = PluginId::new("fixture.tab-provider").expect("valid provider");
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("valid builtins");
    builder.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    builder.register_tool(ToolDescriptor::new(
        ToolId::new(tool.as_str()).expect("valid fixture tool id"),
        provider,
        "Tab fixture",
        None,
    ));
    let registry = builder.freeze().expect("valid registry");
    let state = Arc::new(SplitFixtureState::default());
    let created = Arc::new(Mutex::new(None));
    let factory = Arc::new(SplitFixtureFactory {
        state: state.clone(),
        created: created.clone(),
        tool_id: TAB_TOOL_ID,
    });

    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().expect("empty workspace");
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    pinned_containers: Vec::new(),
                    active_tab_id: Some(tab_a.clone()),
                    focused_pane_id: Some(pane_a.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![
                        WorkspaceSessionTab::Terminal {
                            id: tab_a.clone(),
                            tab_group_id: None,
                            title: "tab-a".to_owned(),
                            machine_id: "local".to_owned(),
                            layout: TerminalLayoutNode::pane(pane_a.clone()),
                        },
                        WorkspaceSessionTab::Terminal {
                            id: tab_b.clone(),
                            tab_group_id: None,
                            title: "tab-b".to_owned(),
                            machine_id: "local".to_owned(),
                            layout: TerminalLayoutNode::pane(pane_b.clone()),
                        },
                    ],
                    terminal_panes: vec![
                        split_workspace_pane(pane_a.clone()),
                        split_workspace_pane(pane_b.clone()),
                    ],
                    tab_groups: BTreeMap::new(),
                })
                .expect("valid two-tab workspace");
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).expect("valid runtime");
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            for (pane, session) in [(&pane_a, session_a.clone()), (&pane_b, session_b.clone())] {
                root.workspace_runtime
                    .install_session(
                        pane,
                        session,
                        split_session_target(),
                        TerminalSize::default(),
                    )
                    .expect("fixture session");
            }
            root.install_pane_input_handler(
                binding_a.clone(),
                split_command_context(&binding_a),
                window,
                cx,
            );
            root.install_pane_input_handler(
                binding_b.clone(),
                split_command_context(&binding_b),
                window,
                cx,
            );
            root.plugin_tools
                .register(&registry, factory.clone())
                .expect("fixture factory");
            let mut tool_rail = ToolRailSettings::default();
            tool_rail
                .panel_placements
                .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Left);
            root.settings_snapshot = Some(SettingsSnapshot {
                tool_rail,
                ..Default::default()
            });
            root.toggle_tool_rail_panel(ToolRailToolId::Logs, window, cx);
            root.toggle_tool_rail_panel(tool, window, cx);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);

    visual.update(|window, app| {
        let window_active = window.is_window_active();
        state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clear();
        root.update(app, |root, cx| {
            assert!(root.tab_tool_contents_are_current());
            assert!(root.handle_workspace_tab_event(
                &WorkspaceTabEvent::Activate(tab_b.clone()),
                window,
                cx,
            ));
            // First, switch the content caching to mode B. This creates a state where the content is cached, but the synchronization has not been completed with the pane’s focus.
            root.reconcile_tab_tool_contents(window, cx);
            assert!(root.tab_tool_contents_are_current());
            assert_eq!(
                root.projected_logs_target_for_test
                    .as_ref()
                    .map(|target| target.binding().clone()),
                Some(binding_a.clone()),
                "the fixture must start from A's committed projection"
            );
            assert!(
                root.plugin_tools
                    .view_for_mount(tool, &context_a, window_active)
                    .is_some()
            );
            assert!(
                root.plugin_tools
                    .view_for_mount(tool, &context_b, window_active)
                    .is_none()
            );

            root.activate_workspace_tab_surface(&tab_b, false, window, cx);
            assert_eq!(
                root.projected_logs_target_for_test
                    .as_ref()
                    .map(|target| target.binding().clone()),
                Some(binding_b.clone()),
                "request_focus=false must still project the current Tab before the first draw"
            );
            assert!(
                root.plugin_tools
                    .view_for_mount(tool, &context_b, window_active)
                    .is_some()
            );
            assert!(
                root.plugin_tools
                    .view_for_mount(tool, &context_a, window_active)
                    .is_none()
            );
        });
        let views = state
            .created_views
            .lock()
            .expect("created views lock")
            .clone();
        for view in views {
            view.update(app, |_, cx| cx.notify());
        }
        window.draw(app).clear(app);

        let logs_after_draw =
            root.read_with(app, |root, _| root.projected_logs_target_for_test.clone());
        assert_eq!(
            logs_after_draw
                .as_ref()
                .map(|target| target.binding().clone()),
            Some(binding_b.clone()),
            "the first draw must keep the current Tab Logs handoff stable"
        );
        let rendered = state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .clone();
        assert!(
            !rendered.is_empty()
                && rendered.iter().all(|rendered| {
                    rendered.as_ref().is_some_and(|rendered| {
                        rendered.active_terminal() == context_b.active_terminal()
                    })
                }),
            "the first draw must render only the current Tab plugin context"
        );
    });
    settle_split_fixture(&runtime, visual);
}

/// The real Root projection binds the SFTP activity status to the visibility of the docked items
/// and window activation, rather than the physical existence of these items. The cached SFTP panel
/// is disabled when the items are folded or blurred. When they become visible again, the same items
/// are re-activated, without any need for rehydration or triggering directory I/O operations.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sftp_panel_activity_tracks_dock_and_window_visibility(app: &mut TestAppContext) {
    let (runtime, _file_runtime, root, visual) = sftp_activity_fixture(app);
    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            root.toggle_tool_rail_panel(ToolRailToolId::Sftp, window, cx);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    let pane = visual
        .update(|_, app| root.read_with(app, |root, _| root.sftp_panel.clone()))
        .expect("SFTP panel is created when its tool is visible");
    assert!(
        visual.update(|_, app| pane.read(app).is_active_for_test()),
        "visible SFTP panel must be active"
    );

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.right_dock_collapsed = true;
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    assert!(
        !visual.update(|_, app| pane.read(app).is_active_for_test()),
        "collapsing the right dock must deactivate the cached SFTP panel"
    );

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.right_dock_collapsed = false;
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    assert!(
        visual.update(|_, app| pane.read(app).is_active_for_test()),
        "restoring the dock must reactivate the same SFTP entity"
    );

    visual.deactivate_window();
    visual.update(|window, app| {
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    assert!(
        !visual.update(|_, app| pane.read(app).is_active_for_test()),
        "an inactive window must stop driving the SFTP entrance"
    );

    visual.update(|window, app| {
        window.activate_window();
        window.draw(app).clear(app);
    });
    settle_split_fixture(&runtime, visual);
    assert!(
        visual.update(|_, app| pane.read(app).is_active_for_test()),
        "window activation must restore SFTP activity without a new entity"
    );
}

/// For SFTP's right rail regression, a real FilesPane is required. Memory files and transmission
/// ports should be injected into the isolated Root assembly, allowing `sftp_panel` to be truly
/// created during construction, rather than relying on plugin gateways or post-fixation methods.
/// The file service uses a separate runtime; the caller must hold it during testing to prevent
/// queue workers from being destroyed prematurely along with the fixture.
///
/// @author kongweiguang
fn sftp_activity_fixture(
    app: &mut TestAppContext,
) -> (
    tokio::runtime::Runtime,
    tokio::runtime::Runtime,
    Entity<crate::root::RootView>,
    &mut gpui_kit::VisualTestContext,
) {
    let (file_runtime, files, transfers, _, _) =
        crate::features::files::action_test_support::services();
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |mut services| {
            services.files = Some(files);
            services.transfers = Some(transfers);
            services.initial_file_endpoint = Some(FileEndpoint::Local {
                path: "C:/sftp-activity-fixture".into(),
            });
            services
        });
    (runtime, file_runtime, root, visual)
}

/// The initialization of the real Root fixture includes preferences and workspace notifications; after alternating between GPUI and Tokio, it is then asserted.
///
/// @author kongweiguang
fn settle_split_fixture(
    runtime: &tokio::runtime::Runtime,
    visual: &mut gpui_kit::VisualTestContext,
) {
    for _ in 0..5 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
}

/// Binding an identity must match the session, Tab, and pane simultaneously. Only then will the right-click context of the tool be applied to the correct split pane.
///
/// @author kongweiguang
fn split_binding(
    session_id: SessionId,
    tab_id: TabId,
    pane_id: PaneId,
    session_generation: u64,
) -> UiSessionBinding {
    UiSessionBinding {
        session_id,
        owner: SessionOwner::Ui { tab_id, pane_id },
        session_generation,
    }
}

/// During the installation process, the handler will verify that the binding information matches
/// the command context. Here, only the necessary stable memory values are provided for the
/// “let-else” validation purposes; no actual shell is launched during this process.
///
/// @author kongweiguang
fn split_command_context(binding: &UiSessionBinding) -> TerminalCommandContext {
    TerminalCommandContext {
        session_id: binding.session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation,
        prompt_epoch: 0,
        input_generation: 0,
        shell_dialect: RemoteShellDialect::Posix,
        prompt_ready: false,
        prompt_line_empty: false,
        alternate_screen: false,
        screen_epoch: 0,
        availability: TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::PromptNotReady,
        ),
    }
}

/// The workspace snapshot uses a locally visible pane, ensuring that the recovery target remains in the same state as the runtime installation target.
///
/// @author kongweiguang
fn split_workspace_pane(id: PaneId) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id,
        title: "shell".to_owned(),
        machine_id: "local".to_owned(),
        mode: WorkspacePaneMode::Local,
        target: Some(WorkspaceTargetRef::Local { profile_id: None }),
        remote_host_id: None,
        container_id: None,
        profile_id: None,
        shell: None,
        args: None,
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Online,
        latency_ms: None,
        local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
        output_history: None,
    }
}

/// The local target only needs to meet the requirements of the persistent target verification conducted during runtime. Tests will not actually send any commands to the port.
///
/// @author kongweiguang
fn split_session_target() -> SessionTarget {
    SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    })
}

/// Instances, views, and test observation points share the same commit status; render only samples the context that the host has accepted during actual mounting.
///
/// @author kongweiguang
#[derive(Default)]
struct SplitFixtureState {
    renders: AtomicUsize,
    committed_context: Mutex<Option<ToolContext>>,
    rendered_contexts: Mutex<Vec<Option<ToolContext>>>,
    committed_history: Mutex<Vec<ToolContext>>,
    /// Each Tab scope instance is created only once. When switching back to the previous Tab, this mechanism is used to determine whether the entity has been recreated.
    created_views: Mutex<Vec<Entity<SplitFixtureView>>>,
    /// It is necessary for the context callback on the specified terminal to fail, to ensure that the failed path still adheres to strict mount gate regulations.
    fail_terminals: Mutex<Vec<UiSessionBinding>>,
    failed_contexts: Mutex<Vec<ToolContext>>,
    /// Every call where the actual context changes is recorded, thereby proving that no implicit retries occur for duplicate events of the same generation.
    context_attempts: Mutex<Vec<ToolContext>>,
    /// Each time the `visibility_changed` event is triggered, it records the target, visibility, and window activity status.
    visibility_attempts: Mutex<Vec<(UiSessionBinding, bool, bool)>>,
    /// Only the next callback attempt for the specified terminal will succeed. Subsequent attempts must also be successful.
    fail_visibility_once: Mutex<Vec<UiSessionBinding>>,
}

/// The snapshot retains the actual entities with observable text; the render count is used to distinguish between elements that are still in the element tree and those remnants from the previous snapshot.
///
/// @author kongweiguang
struct SplitFixtureView {
    state: Arc<SplitFixtureState>,
    /// Each Tab instance only monitors the context related to itself, thereby avoiding contamination from the last submission made by other instances when switching back to the previous Tab.
    committed_context: Option<ToolContext>,
}

impl Render for SplitFixtureView {
    /// The render is only executed when the host actually contains that entity. During the period
    /// when it is not mounted, neither sampling nor counting is performed. What is read here is the
    /// context that has been successfully submitted by the instance, rather than the state of the
    /// current controller or query moment.
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.state.renders.fetch_add(1, Ordering::SeqCst);
        self.state
            .rendered_contexts
            .lock()
            .expect("render context lock")
            .push(self.committed_context.clone());
        div()
            .size_full()
            .id("fixture-split-tool-live")
            .test_support()
            .child("split tool live")
    }
}

/// The Tab scope allows A and B to share the same instance key. Any changes in the context must be reflected by updating the target using the context_changed method.
///
/// @author kongweiguang
struct SplitFixtureInstance {
    view: Entity<SplitFixtureView>,
    state: Arc<SplitFixtureState>,
    /// The terminal that successfully received the record data has been identified. If there was a failure during the process, it cannot be reallocated to another target.
    binding: UiSessionBinding,
}

impl ToolInstance for SplitFixtureInstance {
    /// Each frame borrows the same entity handle to ensure that the host does not reconstruct the view.
    ///
    /// @author kongweiguang
    fn view(&self) -> AnyView {
        self.view.clone().into()
    }

    /// Only the submission context that is successfully callbacked by the host will be updated to
    /// be visible in the view. If it fails, the old state will be retained, allowing the host to
    /// continue rejecting the mount, rather than having the test state unilaterally claim that the
    /// target has been switched.
    ///
    /// @author kongweiguang
    fn context_changed(&mut self, context: &ToolContext, cx: &mut App) -> AppResult<()> {
        self.state
            .context_attempts
            .lock()
            .expect("context attempt lock")
            .push(context.clone());
        // The specified terminal returned an error, simulating a plugin refusal to switch; the host cannot fall back to the old target’s available state as a result.
        if self
            .state
            .fail_terminals
            .lock()
            .expect("failure lock")
            .iter()
            .any(|binding| context.active_terminal() == Some(binding))
        {
            self.state
                .failed_contexts
                .lock()
                .expect("failure history lock")
                .push(context.clone());
            return Err(AppError::infrastructure("fixture split context failure"));
        }
        if let Some(binding) = context.active_terminal() {
            self.binding = binding.clone();
        }
        *self
            .state
            .committed_context
            .lock()
            .expect("committed context lock") = Some(context.clone());
        self.state
            .committed_history
            .lock()
            .expect("context history lock")
            .push(context.clone());
        self.view.update(cx, |view, cx| {
            view.committed_context = Some(context.clone());
            cx.notify();
        });
        Ok(())
    }

    /// Only one failed injection is consumed at a time. If the same event is repeated without
    /// re-initigating the callback, the failure history will not increase. However, explicit
    /// retries require calling the same target again and resuming the mount only after success.
    ///
    /// @author kongweiguang
    fn visibility_changed(
        &mut self,
        visible: bool,
        window_active: bool,
        _: &mut App,
    ) -> AppResult<()> {
        self.state
            .visibility_attempts
            .lock()
            .expect("visibility attempt lock")
            .push((self.binding.clone(), visible, window_active));
        let should_fail = {
            let mut failures = self
                .state
                .fail_visibility_once
                .lock()
                .expect("visibility failure lock");
            failures
                .iter()
                .position(|binding| binding == &self.binding)
                .map(|index| failures.remove(index))
                .is_some()
        };
        if should_fail {
            return Err(AppError::infrastructure("fixture split visibility failure"));
        }
        Ok(())
    }

    /// Closing the receipt will complete the process immediately. The test only covers the mounting process, without involving resource reclaiming timing.
    ///
    /// @author kongweiguang
    fn begin_close(&mut self, _: Instant, _: &mut App) -> AppResult<ToolCloseFuture> {
        Ok(Box::pin(async { Ok(()) }))
    }
}

/// The split pane use case shares the same contribution identity as the factory; centralizing it
/// into a constant prevents the directory declaration and `ToolFactory::tool_id` from evolving
/// separately. Only by registering through the gate can it be processed in the same `register`.
///
/// @author kongweiguang
const SPLIT_TOOL_ID: &str = "fixture.split-tool";

/// The identity of the contributor for the use case must be completely consistent with the declaration in the `Tab fixture` directory and the factory return value.
///
/// @author kongweiguang
const TAB_TOOL_ID: &str = "fixture.tab-tool";

/// The factory retains the created entity handles. Testing can be performed by switching frames to force re-drawing and comparing the render counts.
///
/// @author kongweiguang
struct SplitFixtureFactory {
    state: Arc<SplitFixtureState>,
    created: Arc<Mutex<Option<Entity<SplitFixtureView>>>>,
    /// The freeze directory and the factory must use the same contribution identity:
    /// `PluginTools::register`. Only tools explicitly declared in the directory are accepted.
    /// Assigning a fixed ID will cause the `fixture.tab-tool` declared in the Tab use case to fail
    /// during the registration process, preventing further testing from proceeding. The identity is
    /// explicitly provided by the use case, and both split pane and Tab use cases use their own
    /// declarations.
    tool_id: &'static str,
}

impl ToolFactory for SplitFixtureFactory {
    /// The frozen directory uses the same stable identity as the factory.
    ///
    /// @author kongweiguang
    fn tool_id(&self) -> &str {
        self.tool_id
    }

    /// Use the real Kit icon to bring the test into the same Rail host as regular plugin tools.
    ///
    /// @author kongweiguang
    fn presentation(&self) -> ToolPresentation {
        ToolPresentation::new(
            "Split fixture",
            "Split fixture",
            gpui_kit::assets::IconName::FileText,
        )
    }

    /// Changes in active terminals only update the same instance within the Tab scope, allowing them to override the split pane switching path.
    ///
    /// @author kongweiguang
    fn scope(&self) -> ToolScope {
        ToolScope::Tab
    }

    /// When created, the window is already assembled, and the entity will maintain its same
    /// identity throughout all subsequent split pane transitions. The creation context refers to
    /// the context that the host accepts for the first time. This can be used to distinguish
    /// between A and subsequent transitions.
    ///
    /// @author kongweiguang
    fn create(
        &self,
        context: &ToolContext,
        _: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>> {
        *self
            .state
            .committed_context
            .lock()
            .expect("committed context lock") = Some(context.clone());
        let view = cx.new(|_| SplitFixtureView {
            state: self.state.clone(),
            committed_context: Some(context.clone()),
        });
        self.state
            .created_views
            .lock()
            .expect("created views lock")
            .push(view.clone());
        *self.created.lock().expect("created lock") = Some(view.clone());
        Ok(Box::new(SplitFixtureInstance {
            view,
            state: self.state.clone(),
            binding: context
                .active_terminal()
                .cloned()
                .expect("fixture create context must carry a terminal binding"),
        }))
    }
}

/// Regression verification: The terminal can be opened stably using Ctrl+F, the right rail's ToggleSearch function, or by returning to the read-only history after disconnecting. It can also accept input and trigger a search with the Enter key.
///
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_search_opens_via_ctrl_f_and_toggle_event_and_works_after_history_retire(
    app: &mut TestAppContext,
) {
    use crate::features::terminal_tools::{TerminalSearchEvent, TerminalToolsEvent};
    use crate::keybindings::KeybindingAction;
    use gpui_kit::{KeyDownEvent, KeyUpEvent, Keystroke, Modifiers};
    use kerminal_core::preferences::SettingsSnapshot;
    use kerminal_terminal::{
        engine::{TerminalEngine, TerminalLimits},
        snapshot::RenderSnapshotRequest,
    };
    use std::{cell::RefCell, rc::Rc};

    app.update(crate::init);
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    visual.simulate_resize(size(px(1020.), px(720.)));
    settle_split_fixture(&runtime, visual);

    let tab = TabId::new();
    let pane = PaneId::new();
    let session = SessionId::new();
    let binding = split_binding(session.clone(), tab.clone(), pane.clone(), 1);
    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            root.keybinding_runtime
                .update(&SettingsSnapshot::default().keybindings);
            let mut controller = WorkspaceController::from_missing().unwrap();
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    active_tab_id: Some(tab.clone()),
                    focused_pane_id: Some(pane.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![WorkspaceSessionTab::Terminal {
                        id: tab.clone(),
                        tab_group_id: None,
                        title: "shell".to_owned(),
                        machine_id: "local".to_owned(),
                        layout: TerminalLayoutNode::pane(pane.clone()),
                    }],
                    terminal_panes: vec![split_workspace_pane(pane.clone())],
                    pinned_containers: Vec::new(),
                    tab_groups: BTreeMap::new(),
                })
                .unwrap();
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).unwrap();
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            let size = TerminalSize::default();
            root.workspace_runtime
                .install_session(&pane, session.clone(), split_session_target(), size)
                .unwrap();
            let mut engine =
                TerminalEngine::new(session.clone(), size, TerminalLimits::default()).unwrap();
            let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
            assert!(
                root.workspace_runtime
                    .accept_initial_snapshot(&pane, &session, snapshot)
                    .unwrap()
            );
            root.install_pane_input_handler(
                binding.clone(),
                split_command_context(&binding),
                window,
                cx,
            );
            let input = root.pane_input_handlers[&session].entity.clone();
            window.focus(&input.read(cx).focus_handle(), cx);
            root.refresh_workspace_views(cx);
        });
        window.draw(app).clear(app);
        window.draw(app).clear(app);
    });

    // 1. The platform uses a default shortcut key for searching: on macOS, it’s Cmd+F; on Windows/Linux, it’s Ctrl+F. To initiate the search, simply press these keys, and the first frame will be displayed, allowing you to input characters or press Enter to complete the search.
    let search_shortcut = if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-f"
    };
    visual.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse(search_shortcut).unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("f").unwrap(),
    });
    settle_split_fixture(&runtime, visual);
    visual.update(|window, app| window.draw(app).clear(app));
    assert!(
        visual
            .debug_bounds("terminal-search-overlay-card-bounds")
            .is_some(),
        "Ctrl+F must mount the floating search card immediately"
    );

    let search_events = Rc::new(RefCell::new(Vec::new()));
    let recorded_search_events = search_events.clone();
    let _search_sub = visual.update(|window, app| {
        let search = root
            .read(app)
            .workspace_tools
            .get(&session)
            .and_then(|tools| tools.read(app).search_overlay())
            .expect("search overlay mounted");
        assert!(
            search.read(app).query_focus_handle(app).is_focused(window),
            "Ctrl+F must focus the search query input"
        );
        app.subscribe(&search, move |_, event: &TerminalSearchEvent, _| {
            recorded_search_events.borrow_mut().push(event.clone());
        })
    });

    let keydown_result = visual.update(|window, app| {
        window.dispatch_event(
            gpui_kit::PlatformInput::KeyDown(KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: Modifiers::default(),
                    key: "a".to_owned(),
                    key_char: Some("a".to_owned()),
                },
                is_held: false,
                prefer_character_input: false,
            }),
            app,
        )
    });
    assert!(
        keydown_result.propagate,
        "plain character KeyDown in search input must propagate for TranslateMessage/WM_CHAR"
    );

    visual.simulate_input("abc");
    visual.simulate_keystrokes("enter");
    settle_split_fixture(&runtime, visual);
    assert!(
        search_events.borrow().iter().any(|event| matches!(
            event,
            TerminalSearchEvent::Search {
                request,
                navigate: true,
                ..
            } if request.query == "abc"
        )),
        "Enter in search input must emit navigating Search event, got {:?}",
        search_events.borrow()
    );

    // 2. The ToggleSearch function in the right rail is closed and reopened through the Root, without bypassing the Root's state coordination.
    visual.update(|window, app| {
        let tools = root.read(app).workspace_tools[&session].clone();
        root.update(app, |root, cx| {
            root.handle_terminal_tools_event_from(
                tools.clone(),
                &TerminalToolsEvent::ToggleSearch {
                    session_id: session.clone(),
                },
                window,
                cx,
            );
        });
        window.draw(app).clear(app);
    });
    assert!(
        visual
            .debug_bounds("terminal-search-overlay-card-bounds")
            .is_none(),
        "ToggleSearch must close an open search overlay via Root"
    );

    visual.update(|window, app| {
        let tools = root.read(app).workspace_tools[&session].clone();
        root.update(app, |root, cx| {
            root.handle_terminal_tools_event_from(
                tools,
                &TerminalToolsEvent::ToggleSearch {
                    session_id: session.clone(),
                },
                window,
                cx,
            );
        });
        window.draw(app).clear(app);
    });
    assert!(
        visual
            .debug_bounds("terminal-search-overlay-card-bounds")
            .is_some(),
        "ToggleSearch must reopen search overlay via Root"
    );

    // After closing, return to the read-only history, and immediately call KeybindingAction::TerminalSearch (without rendering the workbench in the process).
    visual.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse("escape").unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    settle_split_fixture(&runtime, visual);

    search_events.borrow_mut().clear();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.retire_pane_input_handler_for_history(&session, Some(binding.clone()), window, cx);
            assert!(
                root.dispatch_keybinding_action(KeybindingAction::TerminalSearch, window, cx),
                "TerminalSearch keybinding action must support retired read-only history terminals"
            );
        });
        window.draw(app).clear(app);
    });
    assert!(
        visual
            .debug_bounds("terminal-search-overlay-card-bounds")
            .is_some(),
        "retired history terminal search must open immediately after retirement"
    );
    visual.simulate_input("hist");
    visual.simulate_keystrokes("enter");
    settle_split_fixture(&runtime, visual);
    assert!(
        search_events.borrow().iter().any(|event| matches!(
            event,
            TerminalSearchEvent::Search {
                request,
                navigate: true,
                ..
            } if request.query == "hist"
        )),
        "retired history terminal search must not stay suspended and must submit on Enter, got {:?}",
        search_events.borrow()
    );
}

/// Regression verification: In the split pane, clicking the × button on the search bar of a non-focus pane does not take away the keyboard focus from the currently active pane.
///
/// @author kongweiguang
#[gpui_kit::test]
fn closing_unfocused_split_pane_search_does_not_steal_active_pane_focus(app: &mut TestAppContext) {
    use kerminal_core::model::workspace::SplitDirection;
    use kerminal_terminal::{
        engine::{TerminalEngine, TerminalLimits},
        snapshot::RenderSnapshotRequest,
    };

    app.update(crate::init);
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    visual.simulate_resize(size(px(1020.), px(720.)));
    settle_split_fixture(&runtime, visual);

    let tab = TabId::new();
    let pane_a = PaneId::new();
    let pane_b = PaneId::new();
    let session_a = SessionId::new();
    let session_b = SessionId::new();
    let binding_a = split_binding(session_a.clone(), tab.clone(), pane_a.clone(), 1);
    let binding_b = split_binding(session_b.clone(), tab.clone(), pane_b.clone(), 1);
    let layout = TerminalLayoutNode::pane(pane_a.clone())
        .split_pane(
            &pane_a,
            pane_b.clone(),
            SplitDirection::Horizontal,
            "split-search-focus",
            false,
        )
        .unwrap();

    let focus_a = visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().unwrap();
            controller
                .synchronize_snapshot(WorkspaceSessionSnapshot {
                    active_tab_id: Some(tab.clone()),
                    focused_pane_id: Some(pane_a.clone()),
                    selected_machine_id: Some("local".to_owned()),
                    terminal_tabs: vec![WorkspaceSessionTab::Terminal {
                        id: tab.clone(),
                        tab_group_id: None,
                        title: "split".to_owned(),
                        machine_id: "local".to_owned(),
                        layout,
                    }],
                    terminal_panes: vec![
                        split_workspace_pane(pane_a.clone()),
                        split_workspace_pane(pane_b.clone()),
                    ],
                    pinned_containers: Vec::new(),
                    tab_groups: BTreeMap::new(),
                })
                .unwrap();
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).unwrap();
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            let size = TerminalSize::default();
            for (pane, session, binding) in [
                (&pane_a, &session_a, &binding_a),
                (&pane_b, &session_b, &binding_b),
            ] {
                root.workspace_runtime
                    .install_session(pane, session.clone(), split_session_target(), size)
                    .unwrap();
                let mut engine =
                    TerminalEngine::new(session.clone(), size, TerminalLimits::default()).unwrap();
                let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
                assert!(
                    root.workspace_runtime
                        .accept_initial_snapshot(pane, session, snapshot)
                        .unwrap()
                );
                root.install_pane_input_handler(
                    binding.clone(),
                    split_command_context(binding),
                    window,
                    cx,
                );
            }
            root.refresh_workspace_views(cx);
        });
        window.draw(app).clear(app);
        let focus_a = root.update(app, |root, cx| {
            assert!(root.open_terminal_search_for_binding(&binding_b, window, cx));
            let input_a = root.pane_input_handlers[&session_a].entity.clone();
            let focus_a = input_a.read(cx).focus_handle();
            window.focus(&focus_a, cx);
            root.refresh_workspace_views(cx);
            focus_a
        });
        window.draw(app).clear(app);
        focus_a
    });

    // Simulate the actual click on the × button in the search bar of pane_b. Verify that during both MouseDown and MouseUp events, the focus remains on pane_a, and the search bar is closed.
    let close_bounds = visual
        .debug_bounds("terminal-search-close")
        .expect("pane_b search close button bounds");
    let close_center = gpui_kit::point(
        close_bounds.origin.x + close_bounds.size.width / 2.0,
        close_bounds.origin.y + close_bounds.size.height / 2.0,
    );
    visual.update(|window, _| assert!(focus_a.is_focused(window)));
    visual.simulate_mouse_down(
        close_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    visual.simulate_mouse_up(
        close_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    settle_split_fixture(&runtime, visual);
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(
            focus_a.is_focused(window),
            "clicking × on an unfocused split pane's search bar must not steal focus from the active pane"
        );
        assert!(
            root.read(app).workspace_tools[&session_b]
                .read(app)
                .search_overlay()
                .is_none(),
            "clicking × must still close pane_b's search overlay"
        );
    });
}

/// The upper docking panel supports both visibility determination and precise closure via the “Escape” function.
///
/// @author kongweiguang
#[test]
fn top_panel_escape_and_visibility_match_docked_rules() {
    let top_panels = ToolRailPanelSlots {
        top: Some(ToolRailToolId::Logs),
        ..ToolRailPanelSlots::default()
    };
    assert!(tool_rail_panel_is_visible(
        top_panels,
        true,
        ToolRailToolId::Logs
    ));
    assert_eq!(
        docked_tool_panel_escape_target(
            "escape",
            ToolRailToolId::Logs,
            ToolRailPanelPlacement::Top,
            top_panels,
            false,
            false,
            false,
        ),
        Some(ToolRailToolId::Logs)
    );
    assert_eq!(
        docked_tool_panel_escape_target(
            "escape",
            ToolRailToolId::Ports,
            ToolRailPanelPlacement::Top,
            top_panels,
            false,
            false,
            false,
        ),
        None
    );
}

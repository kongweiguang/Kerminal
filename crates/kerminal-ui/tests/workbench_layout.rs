//! Testing the external contract for a responsive budget on the workbench.
//!
//! @author kongweiguang

#[path = "../src/root/workbench_layout.rs"]
mod workbench_layout;

use kerminal_application::preferences::ToolRailToolId;
use workbench_layout::{WorkbenchLayoutInput, resolve_workbench_layout};

/// The normal window retains the dimensions of both the user sidebar and the right rail, while ensuring that the central terminal uses the minimum readable width of the product.
///
/// @author kongweiguang
#[test]
fn expanded_layout_keeps_user_panel_widths_and_center_minimum() {
    let open_tools = [ToolRailToolId::AgentLauncher];
    let input = WorkbenchLayoutInput {
        viewport_width: 1440.0,
        viewport_height: 900.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 24.0,
        open_tool_order: &open_tools,
    };

    let plan = resolve_workbench_layout(&input);

    assert!(!plan.compact_width);
    assert!(!plan.compact_panels);
    assert_eq!(plan.center_min_width, 360.0);
    assert_eq!(input.host_sidebar_preferred_width, 224.0);
    assert_eq!(input.attached_dock_preferred_width, 420.0);
}

/// When the left-hand toolbar, the host sidebar, the right Dock, and the bottom tools are all open at the same time, the drawer will use the last active tool for projection purposes, thereby maintaining user preferences.
///
/// @author kongweiguang
#[test]
fn narrow_layout_projects_last_open_tool_without_mutating_preferences() {
    let open_tools = [
        ToolRailToolId::AgentLauncher,
        ToolRailToolId::Context,
        ToolRailToolId::Logs,
    ];
    let input = WorkbenchLayoutInput {
        viewport_width: 820.0,
        viewport_height: 800.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 384.0,
        attached_dock_preferred_width: 604.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: true,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: true,
        right_rail_visible: true,
        focused_tools_height: 180.0,
        focused_tools_expanded_height: 180.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 32.0,
        open_tool_order: &open_tools,
    };

    let plan = resolve_workbench_layout(&input);

    assert!(plan.compact_width);
    assert!(plan.compact_panels);
    assert!(plan.effective_host_sidebar_collapsed);
    assert_eq!(plan.compact_active_tool, Some(ToolRailToolId::Logs));
    assert_eq!(plan.center_min_width, 360.0);
    assert_eq!(input.host_sidebar_preferred_width, 384.0);
    assert_eq!(input.attached_dock_preferred_width, 604.0);
    assert_eq!(input.open_tool_order, open_tools.as_slice());
}

/// The extremely narrow window only compresses the width of the central area. It’s ensured that there is still enough space for the host track and the fixed area, allowing visible areas to remain intact.
///
/// @author kongweiguang
#[test]
fn very_narrow_window_keeps_center_terminal_visible() {
    let open_tools = [ToolRailToolId::AgentLauncher];
    let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 280.0,
        viewport_height: 720.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: true,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 32.0,
        open_tool_order: &open_tools,
    });

    assert!(plan.compact_width);
    assert_eq!(plan.center_min_width, 216.0);
    assert_eq!(
        plan.compact_active_tool,
        Some(ToolRailToolId::AgentLauncher)
    );
    assert_eq!(plan.compact_drawer_left_inset, 8.0);
}

/// Users who prefer to have their tools folded towards the right side of the dock should not lose their ability to access these tools when they need them. The compact drawer still provides an explicit way to access this panel.
///
/// @author kongweiguang
#[test]
fn compact_projection_keeps_collapsed_attached_tool_in_open_order() {
    let open_tools = [ToolRailToolId::Context, ToolRailToolId::AgentLauncher];
    let input = WorkbenchLayoutInput {
        viewport_width: 700.0,
        viewport_height: 720.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: true,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 24.0,
        open_tool_order: &open_tools,
    };

    let plan = resolve_workbench_layout(&input);

    assert!(plan.compact_panels);
    assert_eq!(
        plan.compact_active_tool,
        Some(ToolRailToolId::AgentLauncher)
    );
    assert!(input.right_dock_collapsed);
    assert_eq!(input.open_tool_order, open_tools.as_slice());
}

/// The bottom panel of the short window takes the smaller value between the 55% limit specified in the main Shell settings and the space reserved at the edge of the window.
///
/// @author kongweiguang
#[test]
fn short_window_caps_bottom_panel_before_terminal_area() {
    let open_tools = [ToolRailToolId::Logs];
    let input = WorkbenchLayoutInput {
        viewport_width: 1200.0,
        viewport_height: 644.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: true,
        right_rail_visible: true,
        focused_tools_height: 180.0,
        focused_tools_expanded_height: 180.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 32.0,
        open_tool_order: &open_tools,
    };

    let plan = resolve_workbench_layout(&input);

    assert!(!plan.compact_panels);
    assert!(!plan.compact_focused_tools);
    assert!((plan.bottom_panel_max_height - 316.8).abs() < 0.01);
    assert_eq!(plan.compact_active_tool, None);
}

/// When there is a shortage in the vertical budget, the focus tool is temporarily hidden. However, the height of 500px itself does not affect the horizontal docking layout or preferences.
///
/// @author kongweiguang
#[test]
fn short_window_projects_focused_tools_without_changing_user_collapse_state() {
    let input = WorkbenchLayoutInput {
        viewport_width: 1200.0,
        viewport_height: 500.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 228.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 180.0,
        focused_tools_expanded_height: 180.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 205.0,
        open_tool_order: &[],
    };

    let plan = resolve_workbench_layout(&input);

    assert!(plan.compact_focused_tools);
    assert!(!plan.compact_panels);
    assert_eq!(plan.compact_drawer_left_inset, 236.0);
    assert_eq!(input.focused_tools_height, 180.0);
    assert_eq!(input.reserved_vertical_height, 205.0);
}

/// Even when the user folds the toolbar, the temporary drawer still maintains its maximum height. The upper limit at the bottom of the drawer is calculated independently based on the height of the shell.
///
/// @author kongweiguang
#[test]
fn collapsed_tools_use_temporary_drawer_on_first_click_when_terminal_space_is_tight() {
    let input = WorkbenchLayoutInput {
        viewport_width: 1200.0,
        viewport_height: 500.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 228.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 180.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 205.0,
        open_tool_order: &[],
    };

    let plan = resolve_workbench_layout(&input);

    assert!(plan.compact_focused_tools);
    assert_eq!(plan.bottom_panel_max_height, 180.0);
    assert_eq!(input.focused_tools_height, 0.0);
    assert_eq!(input.focused_tools_expanded_height, 180.0);
}

/// The center area is still sufficient to accommodate the toolbar when it is expanded. For the first click during the folded state, the user’s preference will still be applied; the height at the bottom remains determined by the upper limit of the main window.
///
/// @author kongweiguang
#[test]
fn collapsed_tools_keep_persistent_expand_path_when_terminal_space_is_available() {
    let input = WorkbenchLayoutInput {
        viewport_width: 1200.0,
        viewport_height: 500.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 228.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 180.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &[],
    };

    let plan = resolve_workbench_layout(&input);

    assert!(!plan.compact_focused_tools);
    assert_eq!(plan.bottom_panel_max_height, 244.0);
    assert_eq!(input.focused_tools_height, 0.0);
}

/// After the user manually hides the left sidebar, the compact width budget no longer retains the old thumbnail track. The tool drawer is now positioned at the border of the main content area.
///
/// @author kongweiguang
#[test]
fn manually_collapsed_sidebar_releases_width_from_compact_budget() {
    let input = WorkbenchLayoutInput {
        viewport_width: 340.0,
        viewport_height: 720.0,
        host_sidebar_collapsed: true,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 320.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 32.0,
        open_tool_order: &[],
    };

    let plan = resolve_workbench_layout(&input);

    assert!(plan.compact_width);
    assert!(plan.effective_host_sidebar_collapsed);
    assert_eq!(plan.center_min_width, 276.0);
    assert_eq!(plan.compact_drawer_left_inset, 8.0);
}

/// The compact layout of the main element is determined based on a logical pixel threshold of 900px, and this setting only affects the window view projection.
///
/// @author kongweiguang
#[test]
fn compact_breakpoint_is_900_logical_pixels() {
    let mut input = WorkbenchLayoutInput {
        viewport_width: 899.0,
        viewport_height: 720.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &[],
    };

    assert!(resolve_workbench_layout(&input).compact_width);
    input.viewport_width = 900.0;
    assert!(!resolve_workbench_layout(&input).compact_width);
}

/// The width of the first tool panel should be maintained within a readable range of 340–444px. Any abnormal measurements of the window should be reset to zero width as a fallback solution.
///
/// @author kongweiguang
#[test]
fn initial_tool_panel_width_clamps_default_size_and_ratio() {
    assert_eq!(workbench_layout::initial_tool_panel_width(1000.0), 340.0);
    assert_eq!(workbench_layout::initial_tool_panel_width(1500.0), 360.0);
    assert_eq!(workbench_layout::initial_tool_panel_width(2500.0), 444.0);
    assert_eq!(workbench_layout::initial_tool_panel_width(-10.0), 340.0);
    assert_eq!(workbench_layout::initial_tool_panel_width(f32::NAN), 340.0);
}

/// The right pane’s width is determined by projecting the main panel’s total width once. The left pane’s budget is adjusted accordingly, with any excess amount being carried over to the right-side rail. Finally, the minimum width required at the end of the panel is deducted from this amount.
///
/// @author kongweiguang
#[test]
fn attached_dock_budget_maps_main_total_through_rail_and_gutter_once() {
    let open_tools = [ToolRailToolId::AgentLauncher, ToolRailToolId::Snippets];
    let plan = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 2000.0,
        viewport_height: 900.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: false,
        host_sidebar_preferred_width: 220.0,
        attached_dock_preferred_width: 956.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: true,
        attached_tool_open: true,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });

    assert_eq!(plan.attached_dock_max_width, 956.0);
    assert_eq!(plan.left_tool_panel_max_width, 404.0);
}

/// The total width of the main element is reduced by the width required for the Rail component to accommodate the GPUI content. A separate gutter is added around the outer border, ensuring that the minimum width remains consistent regardless of whether the element is used in one direction or both directions.
///
/// @author kongweiguang
#[test]
fn attached_dock_minimum_and_main_width_round_trip_keep_units_explicit() {
    let content_minimum = workbench_layout::ATTACHED_DOCK_CONTENT_MIN_WIDTH;
    let main_minimum = workbench_layout::TOOL_PANEL_MIN_TOTAL_WIDTH;
    let minimum_panel_width =
        workbench_layout::main_attached_dock_total_to_gpui_panel_width(main_minimum);

    assert_eq!(content_minimum, 256.0);
    assert_eq!(
        workbench_layout::main_attached_dock_total_to_gpui_content_width(main_minimum),
        content_minimum
    );
    assert_eq!(minimum_panel_width, 260.0);
    assert_eq!(
        workbench_layout::gpui_attached_dock_panel_width_to_main_total(minimum_panel_width),
        main_minimum
    );

    for main_total_width in [340.0, 360.0, 444.0] {
        let panel_width =
            workbench_layout::main_attached_dock_total_to_gpui_panel_width(main_total_width);
        assert_eq!(
            panel_width,
            main_total_width - workbench_layout::TOOL_RAIL_WIDTH
                + workbench_layout::RESIZABLE_EDGE_GUTTER
        );
        assert_eq!(
            panel_width - workbench_layout::RESIZABLE_EDGE_GUTTER,
            workbench_layout::main_attached_dock_total_to_gpui_content_width(main_total_width)
        );
        assert_eq!(
            workbench_layout::gpui_attached_dock_panel_width_to_main_total(panel_width),
            main_total_width
        );
    }
}

/// The floating window geometry retains the visible padding, and the size of the window is limited to within the upper boundary of the element.
///
/// @author kongweiguang
#[test]
fn floating_panel_geometry_applies_insets_and_size_caps() {
    assert_eq!(
        workbench_layout::floating_panel_geometry(640.0, 500.0),
        workbench_layout::FloatingPanelGeometry {
            width: 608.0,
            height: 476.0,
        }
    );
    assert_eq!(
        workbench_layout::floating_panel_geometry(1200.0, 1000.0),
        workbench_layout::FloatingPanelGeometry {
            width: 760.0,
            height: 720.0,
        }
    );
    assert_eq!(
        workbench_layout::floating_panel_geometry(20.0, 10.0),
        workbench_layout::FloatingPanelGeometry {
            width: 0.0,
            height: 0.0,
        }
    );
}

/// The floating window is centered at the first position. When the position is restored, it will be clamped within the visible range of the window to prevent the title bar from leaving the workspace.
///
/// @author kongweiguang
#[test]
fn floating_panel_positions_center_and_clamp_inside_viewport() {
    let geometry = workbench_layout::floating_panel_geometry(1200.0, 900.0);
    assert_eq!(
        workbench_layout::initial_floating_panel_position(1200.0, 900.0, geometry),
        workbench_layout::FloatingPanelPosition { x: 220, y: 94 }
    );

    assert_eq!(
        workbench_layout::clamp_floating_panel_position(
            workbench_layout::FloatingPanelPosition { x: -100, y: 2000 },
            1200.0,
            900.0,
            geometry,
        ),
        workbench_layout::FloatingPanelPosition { x: 8, y: 172 }
    );
    assert_eq!(
        workbench_layout::clamp_floating_panel_position(
            workbench_layout::FloatingPanelPosition { x: 2000, y: -100 },
            1200.0,
            900.0,
            geometry,
        ),
        workbench_layout::FloatingPanelPosition { x: 432, y: 8 }
    );
}

/// After the right-side toolbars are cleared and hidden, their width returns to zero. Additionally, the original budget of 44px is fully restored, allowing for a more compact layout of elements on the center panel and other relevant areas.
///
/// @author kongweiguang
#[test]
fn hidden_right_rail_reclaims_44px_width_for_center_and_dock() {
    let open_tools = [ToolRailToolId::AgentLauncher];
    let with_rail = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 280.0,
        viewport_height: 720.0,
        host_sidebar_collapsed: true,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });
    let without_rail = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 280.0,
        viewport_height: 720.0,
        host_sidebar_collapsed: true,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: false,
        bottom_tool_open: false,
        right_rail_visible: false,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });

    assert_eq!(
        with_rail.right_rail_width,
        workbench_layout::TOOL_RAIL_WIDTH
    );
    assert_eq!(without_rail.right_rail_width, 0.0);
    assert_eq!(
        without_rail.center_min_width - with_rail.center_min_width,
        workbench_layout::TOOL_RAIL_WIDTH
    );
    assert_eq!(
        without_rail.attached_dock_max_width - with_rail.attached_dock_max_width,
        workbench_layout::TOOL_RAIL_WIDTH
    );
}

/// When both the upper and lower panels are opened simultaneously, the tall window will divide the remaining vertical space evenly, with a minimum size of 220px. The short window will automatically transform into a compact drawer.
///
/// @author kongweiguang
#[test]
fn dual_top_and_bottom_panels_share_vertical_budget_and_fall_back_to_compact_drawer() {
    let open_tools = [ToolRailToolId::Logs, ToolRailToolId::Ports];
    let tall = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 1280.0,
        viewport_height: 1000.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: true,
        bottom_tool_open: true,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });
    assert!(!tall.compact_width);
    assert!(!tall.compact_panels);
    assert!(tall.top_panel_max_height >= workbench_layout::TOP_TOOL_MIN_HEIGHT);
    assert!(tall.bottom_panel_max_height >= workbench_layout::BOTTOM_TOOL_MIN_HEIGHT);
    assert!(
        tall.top_panel_max_height + tall.bottom_panel_max_height
            <= (1000.0 - 36.0) - workbench_layout::CENTER_MIN_HEIGHT + 0.1
    );

    let short = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 1280.0,
        viewport_height: 600.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: true,
        bottom_tool_open: true,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });
    assert!(!short.compact_width);
    assert!(short.compact_panels);
    assert_eq!(short.compact_active_tool, Some(ToolRailToolId::Ports));
}

/// The four physical toolbar buttons share the same IDEA fragmentation rules. The budgets for the top bar, left-bottom bar, and right slot are calculated separately based on actual dimensions.
///
/// @author kongweiguang
#[test]
fn toolbar_overflow_partition_and_four_bar_slot_budgets() {
    assert_eq!(
        workbench_layout::partition_toolbar_overflow(&[1, 2, 3], 3),
        (&[1, 2, 3][..], &[][..])
    );
    assert_eq!(
        workbench_layout::partition_toolbar_overflow(&[1, 2, 3, 4], 3),
        (&[1, 2][..], &[3, 4][..])
    );
    assert_eq!(
        workbench_layout::partition_toolbar_overflow(&[1, 2], 1),
        (&[][..], &[1, 2][..])
    );

    // Top bar left/right sections: When there is sufficient space, both sections are displayed fully; in cases of overcrowding, one slot is allocated to each side proportionally. The empty sides do not occupy any slots at all.
    assert_eq!(
        workbench_layout::top_bar_toolbar_slot_budgets(1200.0, 166.0, 30.0, 0, 0),
        (0, 0)
    );
    assert_eq!(
        workbench_layout::top_bar_toolbar_slot_budgets(1200.0, 166.0, 30.0, 2, 3),
        (2, 3)
    );
    let (tight_left, tight_right) =
        workbench_layout::top_bar_toolbar_slot_budgets(520.0, 166.0, 30.0, 4, 4);
    assert!(tight_left >= 1 && tight_right >= 1);
    assert!(tight_left + tight_right <= 4);
    assert_eq!(
        workbench_layout::top_bar_toolbar_slot_budgets(520.0, 166.0, 30.0, 0, 6),
        (0, 4)
    );

    // Bottom bar of the sidebar: This section dynamically adjusts in size according to the width of the sidebar. Both sides share the same number of slots, with one side being available while the other side is exclusively used for certain purposes.
    assert_eq!(
        workbench_layout::left_bottom_toolbar_slot_budget(220.0, 14.0, 28.0, 4.0),
        6
    );
    assert_eq!(
        workbench_layout::left_bottom_toolbar_slot_budget(80.0, 14.0, 28.0, 4.0),
        1
    );
    assert_eq!(
        workbench_layout::left_bottom_toolbar_slot_budgets(220.0, 14.0, 28.0, 4.0, 0, 0),
        (0, 0)
    );
    assert_eq!(
        workbench_layout::left_bottom_toolbar_slot_budgets(220.0, 14.0, 28.0, 4.0, 2, 2),
        (2, 2)
    );
    assert_eq!(
        workbench_layout::left_bottom_toolbar_slot_budgets(220.0, 14.0, 28.0, 4.0, 0, 8),
        (0, 6)
    );
    let (lb_left, lb_right) =
        workbench_layout::left_bottom_toolbar_slot_budgets(220.0, 14.0, 28.0, 4.0, 5, 5);
    assert_eq!(lb_left + lb_right, 6);
    assert!(lb_left >= 1 && lb_right >= 1);

    // Right tool rail: Spares the entire height in a single area. When used in two areas, the bottom area should not exceed 40% of the total height, and at least one slot must be reserved.
    assert_eq!(
        workbench_layout::right_rail_toolbar_slot_budgets(600.0, 8.0, 32.0, 4.0, 8, 0),
        (8, 0)
    );
    let (main_slots, bottom_slots) =
        workbench_layout::right_rail_toolbar_slot_budgets(200.0, 8.0, 32.0, 4.0, 8, 6);
    assert!(main_slots >= 1 && bottom_slots >= 1);
    assert!(bottom_slots <= main_slots);

    // Critical height regression: When the total height of the two regions exactly equals N buttons
    // (without a 1px separator line and without any spacing from the top of the bottom region), one
    // less slot must be used to trigger overflow. This ensures that the bottom icons are not
    // truncated at all. 4 buttons of 32px each, plus 3 buttons with a 4px spacing between them,
    // plus 2*8px padding = 128 + 12 + 16 = 156px. The additional cost of adding a 1px and 4px
    // separator line in the two regions amounts to 161px.
    let (critical_main, critical_bottom) =
        workbench_layout::right_rail_toolbar_slot_budgets(156.0, 8.0, 32.0, 4.0, 3, 1);
    assert_eq!(critical_main + critical_bottom, 3);
    assert_eq!(
        workbench_layout::right_rail_toolbar_slot_budgets(161.0, 8.0, 32.0, 4.0, 3, 1),
        (3, 1)
    );
}

/// Even individual top or bottom panels in extremely small windows (less than 180+220 pixels, after removing the title bar and retaining the banner) will automatically be transformed into compact drawers.
///
/// @author kongweiguang
#[test]
fn single_vertical_panel_falls_back_to_compact_drawer_in_very_short_viewport() {
    let open_tools = [ToolRailToolId::Logs];
    let short_top = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 1280.0,
        viewport_height: 430.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: true,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });
    assert!(!short_top.compact_width);
    assert!(short_top.compact_panels);
    assert_eq!(short_top.compact_active_tool, Some(ToolRailToolId::Logs));

    let enough_top = resolve_workbench_layout(&WorkbenchLayoutInput {
        viewport_width: 1280.0,
        viewport_height: 440.0,
        host_sidebar_collapsed: false,
        right_dock_collapsed: true,
        host_sidebar_preferred_width: 224.0,
        attached_dock_preferred_width: 420.0,
        left_tool_panel_preferred_width: 324.0,
        left_tool_open: false,
        attached_tool_open: false,
        top_tool_open: true,
        bottom_tool_open: false,
        right_rail_visible: true,
        focused_tools_height: 0.0,
        focused_tools_expanded_height: 0.0,
        status_bar_height: 0.0,
        reserved_vertical_height: 0.0,
        open_tool_order: &open_tools,
    });
    assert!(!enough_top.compact_panels);
}

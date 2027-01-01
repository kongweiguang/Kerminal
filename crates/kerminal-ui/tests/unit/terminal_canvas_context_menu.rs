//! Right-click on Terminal Canvas and select the entry policy for regression testing.
//!
//! @author kongweiguang

use kerminal_application::preferences::{TerminalRightClickBehavior, TerminalSettings};
use kerminal_terminal::snapshot::{MouseTrackingMode, TerminalSelectionKind};

use gpui_kit::{MouseButton, bounds, point, px, size};

use crate::terminal_canvas::{
    context_menu_should_attach, mouse_down_should_focus_target, right_click_action,
    selection_edge_direction, selection_kind_for_gesture,
};
use crate::terminal_interaction::TerminalRightClickAction;
use crate::terminal_metrics::TerminalMetrics;

/// Verified that the three types of user settings maintain distinct behaviors. Errors related to Menu/Paste operations are not consolidated into a single category.
///
/// @author kongweiguang
#[test]
fn right_click_behavior_maps_to_the_configured_action() {
    assert_eq!(
        right_click_action(TerminalRightClickBehavior::None),
        TerminalRightClickAction::FocusOnly
    );
    assert_eq!(
        right_click_action(TerminalRightClickBehavior::Paste),
        TerminalRightClickAction::Paste
    );
    assert_eq!(
        right_click_action(TerminalRightClickBehavior::Menu),
        TerminalRightClickAction::Menu
    );
}

/// First, activate the terminal pane, then use the TUI interface. For mouse clicks, right-click on the menu item; keep the focus and viewport position unchanged during this process.
///
/// @author kongweiguang
#[test]
fn mouse_down_focuses_only_interactions_that_need_an_active_terminal() {
    let menu = TerminalRightClickAction::Menu;
    let focus = TerminalRightClickAction::FocusOnly;
    let paste = TerminalRightClickAction::Paste;

    assert!(mouse_down_should_focus_target(
        MouseButton::Left,
        false,
        menu
    ));
    assert!(!mouse_down_should_focus_target(
        MouseButton::Right,
        false,
        menu
    ));
    assert!(mouse_down_should_focus_target(
        MouseButton::Right,
        false,
        focus
    ));
    assert!(mouse_down_should_focus_target(
        MouseButton::Right,
        false,
        paste
    ));
    assert!(!mouse_down_should_focus_target(
        MouseButton::Middle,
        false,
        menu
    ));

    assert!(mouse_down_should_focus_target(
        MouseButton::Left,
        true,
        menu
    ));
    assert!(mouse_down_should_focus_target(
        MouseButton::Right,
        true,
        menu
    ));
    assert!(mouse_down_should_focus_target(
        MouseButton::Middle,
        true,
        menu
    ));
}

/// The Kit context menu is only displayed on non-TUI terminals where there are visible view bindings. This prevents interference with the DEC mouse tracking mechanism.
///
/// @author kongweiguang
#[test]
fn context_menu_requires_menu_policy_snapshot_and_view_binding() {
    assert!(context_menu_should_attach(
        TerminalRightClickBehavior::Menu,
        Some(MouseTrackingMode::None),
        true
    ));
    assert!(!context_menu_should_attach(
        TerminalRightClickBehavior::Menu,
        Some(MouseTrackingMode::Click),
        true
    ));
    assert!(!context_menu_should_attach(
        TerminalRightClickBehavior::Menu,
        None,
        true
    ));
    assert!(!context_menu_should_attach(
        TerminalRightClickBehavior::Paste,
        Some(MouseTrackingMode::None),
        true
    ));
    assert!(!context_menu_should_attach(
        TerminalRightClickBehavior::Menu,
        Some(MouseTrackingMode::None),
        false
    ));
}

/// The automatic scrolling only occurs when the pointer leaves the visible text area (outside the vertical or horizontal margins, or beyond the canvas boundary). It won’t cause unnecessary scrolling when the user is selecting the first or last line of text.
///
/// @author kongweiguang
#[test]
fn selection_autoscroll_only_triggers_outside_visible_text_grid() {
    let metrics = TerminalMetrics::from_settings(&TerminalSettings::default(), &[]);
    let canvas_bounds = bounds(point(px(10.0), px(20.0)), size(px(400.0), px(200.0)));
    let top = 20.0 + metrics.inset;
    let bottom = 220.0 - metrics.inset;

    // Neither the first nor the last line of the text will trigger any automatic scrolling.
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(top))),
        0
    );
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(top + 2.0))),
        0
    );
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(bottom - 1.0))),
        0
    );

    // Scroll up/down by adjusting the vertical padding or by dragging the border of the canvas.
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(top - 1.0))),
        -1
    );
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(0.0))),
        -1
    );
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(bottom))),
        1
    );
    assert_eq!(
        selection_edge_direction(canvas_bounds, &metrics, point(px(50.0), px(300.0))),
        1
    );
}

/// For multiple attacks, press characters → words → lines in sequence. This helps prevent any unresponsive behavior after three attacks (click_count=4).
///
/// @author kongweiguang
#[test]
fn selection_kind_cycles_across_rapid_clicks_and_alt_forces_block() {
    assert_eq!(selection_kind_for_gesture(0, false), None);
    assert_eq!(
        selection_kind_for_gesture(1, false),
        Some(TerminalSelectionKind::Character)
    );
    assert_eq!(
        selection_kind_for_gesture(2, false),
        Some(TerminalSelectionKind::Word)
    );
    assert_eq!(
        selection_kind_for_gesture(3, false),
        Some(TerminalSelectionKind::Line)
    );
    assert_eq!(
        selection_kind_for_gesture(4, false),
        Some(TerminalSelectionKind::Character)
    );
    assert_eq!(
        selection_kind_for_gesture(1, true),
        Some(TerminalSelectionKind::Block)
    );
    assert_eq!(
        selection_kind_for_gesture(4, true),
        Some(TerminalSelectionKind::Block)
    );
}

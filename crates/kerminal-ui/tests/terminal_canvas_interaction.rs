//! Testing the mouse click on the terminal canvas with sparse snapshot contracts.
//!
//! @author kongweiguang

#[path = "../src/terminal_canvas/interaction.rs"]
mod interaction;

mod features {
    pub mod terminal_tools {
        pub mod selection {
            #[derive(Clone, Copy, Debug, Eq, PartialEq)]
            pub struct ViewportCell {
                pub row: u16,
                pub column: u16,
            }
        }
    }
}

use std::sync::Arc;

use features::terminal_tools::selection::ViewportCell;
use interaction::{
    allows_osc8_click, clamp_viewport_cell, should_defer_selection_clear_on_mouse_down,
};
use kerminal_terminal::snapshot::TerminalRow;

/// The process of picking up objects relies solely on the row identity. The boundaries between different links are handled during production testing, thereby avoiding the need to maintain another set of mappings.
///
/// @author kongweiguang
fn row(viewport_row: u16) -> TerminalRow {
    TerminalRow {
        viewport_row,
        absolute_line: 100 + i64::from(viewport_row),
        wrapped: false,
        runs: Arc::from([]),
    }
}

/// The sparse snapshot only accepts the actual viewport lines; it cannot guess missing lines as adjacent absolute lines.
///
/// @author kongweiguang
#[test]
fn pointer_cell_clamps_column_but_requires_exact_viewport_row() {
    let rows = [row(2), row(8)];

    assert_eq!(
        clamp_viewport_cell(&rows, 5, ViewportCell { row: 2, column: 9 }),
        Some(ViewportCell { row: 2, column: 4 })
    );
    assert_eq!(
        clamp_viewport_cell(&rows, 5, ViewportCell { row: 5, column: 1 }),
        None
    );
    assert_eq!(
        clamp_viewport_cell(&rows, 0, ViewportCell { row: 2, column: 1 }),
        None
    );
}

/// Normal click and drag operations do not open links; explicit modifier keys must override any default click gestures.
///
/// @author kongweiguang
#[test]
fn osc8_links_require_modifier_for_press_and_release_and_single_click() {
    assert!(!allows_osc8_click(false, false, 1));
    assert!(!allows_osc8_click(true, false, 1));
    assert!(!allows_osc8_click(false, true, 1));
    assert!(!allows_osc8_click(true, true, 2));
    assert!(allows_osc8_click(true, true, 1));
}

/// For regular, unmodified clicks, no delay occurs whether the click is on a character or on an empty area. The TUI is handled by another mouse event route.
///
/// @author kongweiguang
#[test]
fn ordinary_mouse_down_clear_intent_requires_existing_selection_and_plain_click() {
    assert!(should_defer_selection_clear_on_mouse_down(true, true));
    assert!(!should_defer_selection_clear_on_mouse_down(true, false));
    assert!(!should_defer_selection_clear_on_mouse_down(false, true));
}

//! Cell hit mapping for terminal pointer interactions; never guesses terminal columns from UTF-8 text width.
//!
//! @author kongweiguang

use crate::features::terminal_tools::selection::ViewportCell;
use kerminal_terminal::snapshot::TerminalRow;

/// Clamps the column within the grid and requires the viewport row to actually exist; sparse damage snapshots do not guess absolute row numbers.
///
/// @author kongweiguang
pub(crate) fn clamp_viewport_cell(
    rows: &[TerminalRow],
    columns: u16,
    cell: ViewportCell,
) -> Option<ViewportCell> {
    if columns == 0 {
        return None;
    }

    let row = rows.iter().find(|row| row.viewport_row == cell.row)?;
    Some(ViewportCell {
        row: row.viewport_row,
        column: cell.column.min(columns.saturating_sub(1)),
    })
}

/// A plain click only records the intent to clear, deferred until verified on MouseUp, so it cannot overwrite a new selection formed in the meantime.
///
/// @author kongweiguang
pub(crate) fn should_defer_selection_clear_on_mouse_down(
    plain_single_left_click: bool,
    has_selection: bool,
) -> bool {
    plain_single_left_click && has_selection
}

/// A terminal click is only interpreted as opening a link when both press and release hold the explicit modifier keys and it is a single click.
///
/// @author kongweiguang
pub(crate) fn allows_osc8_click(
    modifier_was_held_on_press: bool,
    modifier_is_held_on_release: bool,
    click_count: usize,
) -> bool {
    modifier_was_held_on_press && modifier_is_held_on_release && click_count == 1
}

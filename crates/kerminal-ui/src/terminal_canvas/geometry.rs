//! Computes the PTY grid from the terminal canvas's real layout dimensions.
//!
//! @author kongweiguang

use gpui_kit::{Bounds, Pixels, Point};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::snapshot::{TerminalRow, TerminalSelectionSide};

use crate::features::terminal_tools::selection::ViewportCell;
use crate::terminal_metrics::TerminalMetrics;

const MIN_SCROLLBAR_THUMB_HEIGHT: f32 = 22.0;

/// Pure geometric projection of the visible scroll track and thumb, so Canvas events and painting do not each derive their own offset ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TerminalScrollbarGeometry {
    pub track_top: f32,
    pub track_height: f32,
    pub thumb_top: f32,
    pub thumb_height: f32,
    pub max_offset: usize,
}

/// Maps window points for IME/selection/links onto real snapshot rows using the same inset, monospace columns and line height.
///
/// @author kongweiguang
pub(crate) fn canvas_pointer_to_cell(
    rows: &[TerminalRow],
    columns: u16,
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    position: Point<Pixels>,
    cell_width: Pixels,
) -> Option<ViewportCell> {
    if columns == 0 || rows.is_empty() {
        return None;
    }
    let grid_rows = rows.len().min(usize::from(u16::MAX)) as u16;
    let cell =
        metrics.point_to_clamped_cell(bounds.origin, position, cell_width, columns, grid_rows)?;
    crate::terminal_canvas::interaction::clamp_viewport_cell(rows, columns, cell)
}

/// Builds on `canvas_pointer_to_cell` and additionally returns which horizontal half (Left/Right) of the cell the pointer hit.
///
/// A pointer in the left padding or off the canvas's left edge clamps to column 0 `Left`; beyond the last column's right edge it clamps to the last column `Right`.
/// Inside a cell the horizontal midpoint splits the halves, so forward/backward selection of edge characters and single-character drags feel consistent with mainstream terminals.
///
/// @author kongweiguang
pub(crate) fn canvas_pointer_to_cell_and_side(
    rows: &[TerminalRow],
    columns: u16,
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    position: Point<Pixels>,
    cell_width: Pixels,
) -> Option<(ViewportCell, TerminalSelectionSide)> {
    let cell = canvas_pointer_to_cell(rows, columns, bounds, metrics, position, cell_width)?;
    let cell_width_f32 = cell_width.as_f32();
    let local_x = (position.x - bounds.origin.x).as_f32() - metrics.inset;
    let side = if local_x <= 0.0 {
        TerminalSelectionSide::Left
    } else if local_x >= cell_width_f32 * f32::from(columns) {
        TerminalSelectionSide::Right
    } else {
        let cell_left = cell_width_f32 * f32::from(cell.column);
        if local_x - cell_left < cell_width_f32 * 0.5 {
            TerminalSelectionSide::Left
        } else {
            TerminalSelectionSide::Right
        }
    };
    Some((cell, side))
}

/// Computes the draggable thumb from total history and viewport rows; offset=0 anchors the bottom, maximum offset anchors the top.
///
/// @author kongweiguang
pub(crate) fn terminal_scrollbar_geometry(
    track_top: f32,
    track_height: f32,
    viewport_rows: u16,
    max_offset: usize,
    offset: usize,
) -> Option<TerminalScrollbarGeometry> {
    if !track_top.is_finite()
        || !track_height.is_finite()
        || track_height <= 0.0
        || viewport_rows == 0
        || max_offset == 0
    {
        return None;
    }
    let history_rows = max_offset as f64;
    let total_rows = history_rows + f64::from(viewport_rows);
    let proportional_height = track_height * (f64::from(viewport_rows) / total_rows) as f32;
    let thumb_height = proportional_height
        .max(MIN_SCROLLBAR_THUMB_HEIGHT.min(track_height))
        .min(track_height);
    let travel = (track_height - thumb_height).max(0.0);
    let clamped_offset = offset.min(max_offset);
    let bottom_distance = max_offset - clamped_offset;
    let thumb_top = track_top + travel * (bottom_distance as f64 / history_rows) as f32;
    Some(TerminalScrollbarGeometry {
        track_top,
        track_height,
        thumb_top,
        thumb_height,
        max_offset,
    })
}

/// Converts scrollbar thumb displacement into a scrollback offset, increasing the amount of history upward and clamped within engine bounds.
///
/// @author kongweiguang
pub(crate) fn scrollbar_drag_offset(
    initial_offset: usize,
    pointer_delta_y: f32,
    max_offset: usize,
    thumb_travel: f32,
) -> Option<usize> {
    if !pointer_delta_y.is_finite() || !thumb_travel.is_finite() || thumb_travel <= 0.0 {
        return None;
    }
    if max_offset == 0 {
        return Some(0);
    }
    let offset_delta = f64::from(pointer_delta_y) * max_offset as f64 / f64::from(thumb_travel);
    let offset = initial_offset as f64 - offset_delta;
    Some(offset.round().clamp(0.0, max_offset as f64) as usize)
}

/// Immutable resize request sent to Root after the Canvas's first layout or a split change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CanvasResizeRequest {
    pub binding: UiSessionBinding,
    pub size: TerminalSize,
}

/// A late Canvas request is only accepted when it matches the same pane, session owner and reconnect generation.
///
/// @author kongweiguang
pub(crate) fn binding_matches_current(
    request: &CanvasResizeRequest,
    current: &UiSessionBinding,
) -> bool {
    &request.binding == current
}

/// Derives the grid from Canvas logical bounds and converts the drawable pixel size into device pixels for the PTY.
///
/// @author kongweiguang
pub(crate) fn terminal_size_for_canvas(
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    cell_width: Pixels,
    scale_factor: f32,
) -> Option<TerminalSize> {
    terminal_size_for_canvas_dimensions(
        bounds.size.width.as_f32(),
        bounds.size.height.as_f32(),
        cell_width.as_f32(),
        metrics.line_height,
        metrics.inset,
        scale_factor,
    )
}

/// The grid stays computed in GPUI logical pixels; only the PTY's drawable pixel fields are converted to device pixels per DPI.
///
/// @author kongweiguang
pub(crate) fn terminal_size_for_canvas_dimensions(
    width: f32,
    height: f32,
    cell_width: f32,
    line_height: f32,
    inset: f32,
    scale_factor: f32,
) -> Option<TerminalSize> {
    if !width.is_finite()
        || !height.is_finite()
        || !cell_width.is_finite()
        || !line_height.is_finite()
        || !inset.is_finite()
        || !scale_factor.is_finite()
        || width <= 0.0
        || height <= 0.0
        || cell_width <= 0.0
        || line_height <= 0.0
        || inset < 0.0
        || scale_factor <= 0.0
    {
        return None;
    }

    let content_width = width - inset * 2.0;
    let content_height = height - inset * 2.0;
    if content_width < cell_width || content_height < line_height {
        return None;
    }

    let columns = (content_width / cell_width)
        .floor()
        .clamp(1.0, f32::from(u16::MAX)) as u16;
    let rows = (content_height / line_height)
        .floor()
        .clamp(1.0, f32::from(u16::MAX)) as u16;
    let pixel_width = device_pixel_extent(content_width, scale_factor)?;
    let pixel_height = device_pixel_extent(content_height, scale_factor)?;

    TerminalSize::new(columns, rows, pixel_width, pixel_height).ok()
}

/// Converts the logical drawable extent into physical device pixels; rounding matches GPUI's `to_device_pixels`.
///
/// @author kongweiguang
fn device_pixel_extent(logical_extent: f32, scale_factor: f32) -> Option<u16> {
    let device_extent = logical_extent * scale_factor;
    if !device_extent.is_finite() || device_extent <= 0.0 {
        return None;
    }

    Some(device_extent.round().clamp(1.0, f32::from(u16::MAX)) as u16)
}

#[cfg(test)]
#[path = "../../tests/unit/terminal_canvas_geometry.rs"]
mod tests;

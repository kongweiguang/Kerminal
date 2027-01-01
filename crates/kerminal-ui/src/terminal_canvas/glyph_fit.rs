//! Overflow clipping and ink-proportional scaling/positioning for single-column non-ASCII / private-use icons.
//!
//! Borrowing one extra column of clipping is allowed only when the right neighbor is confirmed to be an explicit single-column ASCII space;
//! otherwise the glyph is scaled by the minimum ratio of its actual ink bounding box and centered inside its original cell.
//! On Linux the rasterized ink box is additionally re-measured at the final font size and the baseline is aligned to device pixels,
//! preventing hint rounding under fractional DPI from causing edge-touching clipping.
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::{
    Bounds, FontId, GlyphId, Pixels, Point, ShapedLine, TextRun, Window, point, px, size,
};
use kerminal_terminal::snapshot::TerminalRow;

use super::paint::{TerminalPaintGrid, shape_cached_line};

/// Single-column non-ASCII glyphs (including single-column clusters whose base character carries combining marks) only relax
/// clipping one column to the right when the right neighbor is confirmed as an explicit single-column ASCII space;
/// single-column private-use icons with no space to borrow are proportionally shrunk in place by `fit_private_use_glyph`.
/// Wide glyphs, neighbors carrying combining marks, partially visible cells and the viewport's last column keep their original clipping;
/// logical column widths, backgrounds, selections, cursor occupancy and hit geometry are never modified — no patching by font name, icon or fixed pixels.
///
/// @author kongweiguang
pub(crate) fn glyph_clip_columns(
    row: &TerminalRow,
    glyph: &str,
    glyph_columns: Range<u16>,
    visible_glyph_columns: Range<u16>,
    viewport_columns: u16,
) -> Range<u16> {
    let single_cell = glyph_columns.end == glyph_columns.start.saturating_add(1);
    if glyph.is_ascii()
        || !single_cell
        || visible_glyph_columns != glyph_columns
        || glyph_columns.end >= viewport_columns
        || !terminal_cell_is_blank(row, glyph_columns.end)
    {
        return visible_glyph_columns;
    }
    visible_glyph_columns.start
        ..visible_glyph_columns
            .end
            .saturating_add(1)
            .min(viewport_columns)
}

/// Real snapshots produce column-ordered, non-overlapping runs/spans via `push_cell_run`; whitespace only counts when the right neighbor's span
/// covers exactly one column and its bytes are exactly an ASCII space. Combining characters inherit the base character's column width,
/// a space carrying combining marks does not equal a plain space, and both wide-glyph trailing columns and missing spans are treated as occupied,
/// preventing adjacent icons, CJK characters or combining clusters from being overwritten.
///
/// @author kongweiguang
pub(crate) fn terminal_cell_is_blank(row: &TerminalRow, column: u16) -> bool {
    let run_index = row.runs.partition_point(|run| run.end_column <= column);
    let Some(run) = row.runs.get(run_index) else {
        return false;
    };
    if !(run.start_column..run.end_column).contains(&column) {
        return false;
    }
    let span_index = run
        .cell_spans
        .partition_point(|span| span.column_range.end <= column);
    let Some(span) = run.cell_spans.get(span_index) else {
        return false;
    };
    span.column_range.start == column
        && span.column_range.end == column.saturating_add(1)
        && run.text.as_bytes().get(span.byte_range.clone()) == Some(b" ")
}

/// Only single-codepoint icons in the general Unicode private use areas join the extra ink measurement, covering the BMP and supplementary planes 15/16;
/// Powerline separators are excluded because terminals conventionally splice them across cells and their seams must be protected.
///
/// @author kongweiguang
pub(crate) fn is_private_use_icon(glyph: &str) -> bool {
    let mut chars = glyph.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    let code = ch as u32;
    let in_private_use = (0xE000..=0xF8FF).contains(&code)
        || (0xF0000..=0xFFFFD).contains(&code)
        || (0x100000..=0x10FFFD).contains(&code);
    in_private_use && !(0xE0B0..=0xE0D7).contains(&code)
}

/// Computes the minimum necessary uniform scale from the actual ink bounding box relative to the cell's top-left origin;
/// returns None when the glyph fully fits inside the cell or the dimensions are invalid.
/// Only decides the glyph paint ratio — logical column width, background, selection, cursor occupancy and hit geometry are untouched.
///
/// @author kongweiguang
pub(crate) fn fit_icon_scale(
    ink: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> Option<f32> {
    let width = ink.size.width.as_f32();
    let height = ink.size.height.as_f32();
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || !cell_width.as_f32().is_finite()
        || !line_height.as_f32().is_finite()
        || cell_width <= px(0.0)
        || line_height <= px(0.0)
    {
        return None;
    }
    let epsilon = px(0.01);
    if ink.origin.x >= -epsilon
        && ink.origin.y >= -epsilon
        && ink.right() <= cell_width + epsilon
        && ink.bottom() <= line_height + epsilon
    {
        return None;
    }
    let scale = (cell_width.as_f32() / width)
        .min(line_height.as_f32() / height)
        .min(1.0);
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

/// Preserves the pre-scale ink center clamped inside the cell and returns the target position of the scaled ink relative to the cell's top-left corner.
/// Only translates the minimum necessary distance when touching an edge, so the scaled icon does not drift from its visual center of gravity;
/// Linux positions in device pixels instead, while this function still serves other platforms and cross-platform unit tests.
///
/// @author kongweiguang
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn fitted_icon_target(
    ink: Bounds<Pixels>,
    scaled_size: gpui_kit::Size<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> Point<Pixels> {
    let center_x = ink.origin.x.as_f32() + ink.size.width.as_f32() * 0.5;
    let center_y = ink.origin.y.as_f32() + ink.size.height.as_f32() * 0.5;
    let left = (center_x - scaled_size.width.as_f32() * 0.5).clamp(
        0.0,
        (cell_width.as_f32() - scaled_size.width.as_f32()).max(0.0),
    );
    let top = (center_y - scaled_size.height.as_f32() * 0.5).clamp(
        0.0,
        (line_height.as_f32() - scaled_size.height.as_f32()).max(0.0),
    );
    point(px(left), px(top))
}

/// Reads shaped single-glyph information; multi-run, multi-glyph or emoji content never joins icon fitting.
///
/// @author kongweiguang
fn single_shaped_glyph(line: &ShapedLine) -> Option<(FontId, GlyphId, Pixels, Point<Pixels>)> {
    let [run] = line.runs.as_slice() else {
        return None;
    };
    let [glyph] = &*run.glyphs else {
        return None;
    };
    (!glyph.is_emoji).then_some((run.font_id, glyph.id, line.font_size, glyph.position))
}

/// Returns the actual ink bounding box of a shaped single glyph (logical pixels, same coordinate convention as typographic_bounds).
/// Linux reuses the GPUI raster cache to measure by the real glyph_id; other platforms keep typographic_bounds.
///
/// @author kongweiguang
fn measure_glyph_ink_bounds(
    window: &mut Window,
    _glyph: &str,
    line: &ShapedLine,
) -> Option<Bounds<Pixels>> {
    let (font_id, glyph_id, font_size, _) = single_shaped_glyph(line)?;
    #[cfg(target_os = "linux")]
    let scale_factor = window.scale_factor();
    let text_system = window.text_system();
    #[cfg(target_os = "linux")]
    let bounds = text_system
        .glyph_ink_bounds(font_id, glyph_id, font_size, scale_factor)
        .ok()?;
    #[cfg(not(target_os = "linux"))]
    let bounds = {
        let _ = glyph_id;
        let ch = _glyph.chars().next()?;
        text_system
            .typographic_bounds(font_id, font_size, ch)
            .ok()?
    };
    let finite = [
        bounds.origin.x,
        bounds.origin.y,
        bounds.size.width,
        bounds.size.height,
    ]
    .iter()
    .all(|value| value.as_f32().is_finite());
    (finite && bounds.size.width > px(0.0) && bounds.size.height > px(0.0)).then_some(bounds)
}

/// Converts the ink box into screen coordinates relative to the cell's top-left corner and returns the baseline's vertical offset from the origin.
///
/// @author kongweiguang
fn shaped_glyph_ink_rect(
    line: &ShapedLine,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
) -> Option<(Bounds<Pixels>, Pixels)> {
    let (_, _, _, position) = single_shaped_glyph(line)?;
    let baseline = (line_height - line.ascent - line.descent) / 2.0 + line.ascent + position.y;
    let ink = Bounds {
        origin: point(
            position.x + bounds.origin.x,
            baseline - bounds.origin.y - bounds.size.height,
        ),
        size: bounds.size,
    };
    Some((ink, baseline))
}

/// Positions a Linux scaled glyph within the cell's safe device-pixel interval: returns the integer baseline absolute device coordinate plus ink pixel width/height;
/// returns the next shrink ratio when it cannot fit, and 0 on invalid input. Ceil on left/top and floor on right/bottom preserve device-pixel
/// quantization margins; an integer baseline eliminates width offsets caused by subpixel variants; other platforms keep this pure function for unit-test coverage.
///
/// @author kongweiguang
#[cfg(any(target_os = "linux", test))]
pub(crate) fn place_linux_scaled_ink(
    measured: Bounds<Pixels>,
    scale_factor: f32,
    cell_origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    original_center: Point<Pixels>,
) -> Result<(i32, i32, i32, i32), f32> {
    let finite = [
        measured.origin.x,
        measured.origin.y,
        measured.size.width,
        measured.size.height,
    ]
    .iter()
    .all(|value| value.as_f32().is_finite())
        && scale_factor.is_finite();
    if !finite
        || scale_factor <= 0.0
        || measured.size.width <= px(0.0)
        || measured.size.height <= px(0.0)
    {
        return Err(0.0);
    }
    let min_x_dev = (cell_origin.x.as_f32() * scale_factor).ceil() as i32;
    let max_x_dev = ((cell_origin.x.as_f32() + cell_width.as_f32()) * scale_factor).floor() as i32;
    let min_y_dev = (cell_origin.y.as_f32() * scale_factor).ceil() as i32;
    let max_y_dev = ((cell_origin.y.as_f32() + line_height.as_f32()) * scale_factor).floor() as i32;
    let available_width = max_x_dev - min_x_dev;
    let available_height = max_y_dev - min_y_dev;
    if available_width <= 0 || available_height <= 0 {
        return Err(0.0);
    }
    let left_dev = (measured.origin.x.as_f32() * scale_factor).round() as i32;
    let top_dev = (-(measured.origin.y.as_f32() + measured.size.height.as_f32()) * scale_factor)
        .round() as i32;
    let width_dev = (measured.size.width.as_f32() * scale_factor)
        .round()
        .max(1.0) as i32;
    let height_dev = (measured.size.height.as_f32() * scale_factor)
        .round()
        .max(1.0) as i32;
    if width_dev > available_width || height_dev > available_height {
        let ratio = (available_width as f32 / width_dev as f32)
            .min(available_height as f32 / height_dev as f32);
        return Err(if ratio.is_finite() && ratio > 0.0 && ratio < 1.0 {
            ratio
        } else {
            0.0
        });
    }
    let scaled_width = width_dev as f32 / scale_factor;
    let scaled_height = height_dev as f32 / scale_factor;
    let target_left = (original_center.x.as_f32() - scaled_width * 0.5)
        .clamp(0.0, (cell_width.as_f32() - scaled_width).max(0.0));
    let target_top = (original_center.y.as_f32() - scaled_height * 0.5)
        .clamp(0.0, (line_height.as_f32() - scaled_height).max(0.0));
    let desired_baseline_x =
        ((cell_origin.x.as_f32() + target_left) * scale_factor - left_dev as f32).round() as i32;
    let min_baseline_x = min_x_dev - left_dev;
    let max_baseline_x = max_x_dev - left_dev - width_dev;
    let desired_baseline_y =
        ((cell_origin.y.as_f32() + target_top) * scale_factor - top_dev as f32).round() as i32;
    let min_baseline_y = min_y_dev - top_dev;
    let max_baseline_y = max_y_dev - top_dev - height_dev;
    Ok((
        desired_baseline_x.clamp(min_baseline_x, max_baseline_x),
        desired_baseline_y.clamp(min_baseline_y, max_baseline_y),
        width_dev,
        height_dev,
    ))
}

/// On Linux the actual rasterized ink box is re-measured at the final font size after scaling; if hint pixel rounding still overflows, up to two more corrections are applied,
/// then the baseline is aligned to the device-pixel grid and clamped to the cell's pixel range — avoiding unbounded loops, over-shrinking,
/// or edge-touching clipping caused by subpixel variants.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn fit_linux_scaled_glyph(
    window: &mut Window,
    glyph: &str,
    text_run: &TextRun,
    font_size: Pixels,
    initial_scale: f32,
    original_ink: Bounds<Pixels>,
    cell_origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> Option<(Point<Pixels>, ShapedLine)> {
    let scale_factor = window.scale_factor();
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    let original_center = point(
        px(original_ink.origin.x.as_f32() + original_ink.size.width.as_f32() * 0.5),
        px(original_ink.origin.y.as_f32() + original_ink.size.height.as_f32() * 0.5),
    );
    let mut scale = initial_scale;
    for _ in 0..3 {
        let scaled_font_size = px(font_size.as_f32() * scale);
        if !scaled_font_size.as_f32().is_finite() || scaled_font_size <= px(0.0) {
            return None;
        }
        let scaled_line = shape_cached_line(
            window,
            glyph,
            scaled_font_size,
            std::slice::from_ref(text_run),
            None,
        );
        let (font_id, glyph_id, line_font_size, glyph_position) =
            single_shaped_glyph(&scaled_line)?;
        let measured = window
            .text_system()
            .glyph_ink_bounds(font_id, glyph_id, line_font_size, scale_factor)
            .ok()?;
        match place_linux_scaled_ink(
            measured,
            scale_factor,
            cell_origin,
            cell_width,
            line_height,
            original_center,
        ) {
            Ok((baseline_x, baseline_y, _, _)) => {
                let baseline_offset = (line_height - scaled_line.ascent - scaled_line.descent)
                    / 2.0
                    + scaled_line.ascent
                    + glyph_position.y;
                let origin = point(
                    px(baseline_x as f32 / scale_factor) - glyph_position.x,
                    px(baseline_y as f32 / scale_factor) - baseline_offset,
                );
                return Some((origin, scaled_line));
            }
            Err(ratio) if ratio.is_finite() && ratio > 0.0 && ratio < 1.0 => {
                scale *= ratio;
            }
            Err(_) => return None,
        }
    }
    None
}

/// Single-column private-use icons with no space to borrow are uniformly shrunk by the shaped glyph's actual ink extent and centered inside their own cell;
/// normal painting and block-cursor inversion call the same function, guaranteeing consistent size and position. On Linux the final size's actual ink box
/// is re-measured after scaling for pixel-grid positioning; any platform/shaping anomaly safely falls back to the original size and position.
///
/// Returns `(origin, line, did_fit)` so the row cache can decide whether it needs to track the origin phase.
///
/// @author kongweiguang
pub(crate) fn fit_private_use_glyph(
    window: &mut Window,
    glyph: &str,
    text_run: &TextRun,
    line: ShapedLine,
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> (Point<Pixels>, ShapedLine, bool) {
    let Some(bounds) = measure_glyph_ink_bounds(window, glyph, &line) else {
        return (origin, line, false);
    };
    let Some((ink, _)) = shaped_glyph_ink_rect(&line, bounds, line_height) else {
        return (origin, line, false);
    };
    let Some(scale) = fit_icon_scale(ink, cell_width, line_height) else {
        return (origin, line, false);
    };
    #[cfg(target_os = "linux")]
    {
        match fit_linux_scaled_glyph(
            window,
            glyph,
            text_run,
            line.font_size,
            scale,
            ink,
            origin,
            cell_width,
            line_height,
        ) {
            Some((fitted_origin, fitted_line)) => (fitted_origin, fitted_line, true),
            None => (origin, line, false),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let scaled_font_size = px(line.font_size.as_f32() * scale);
        if !scaled_font_size.as_f32().is_finite() || scaled_font_size <= px(0.0) {
            return (origin, line, false);
        }
        let scaled_line = shape_cached_line(
            window,
            glyph,
            scaled_font_size,
            std::slice::from_ref(text_run),
            None,
        );
        let Some((_, _, _, scaled_position)) = single_shaped_glyph(&scaled_line) else {
            return (origin, line, false);
        };
        let scaled_bounds = bounds.map(|value| value * scale);
        let scaled_baseline = (line_height - scaled_line.ascent - scaled_line.descent) / 2.0
            + scaled_line.ascent
            + scaled_position.y;
        let scaled_ink_left = scaled_position.x + scaled_bounds.origin.x;
        let scaled_ink_top = scaled_baseline - scaled_bounds.origin.y - scaled_bounds.size.height;
        let target = fitted_icon_target(ink, scaled_bounds.size, cell_width, line_height);
        (
            origin + point(target.x - scaled_ink_left, target.y - scaled_ink_top),
            scaled_line,
            true,
        )
    }
}

/// Uses the frame's single authoritative grid to clamp the paint range within the inset, visible cell columns and Canvas bounds, keeping the original clipping coordinates of wide glyphs and half columns.
///
/// @author kongweiguang
pub(crate) fn cell_clip(
    grid: &TerminalPaintGrid<'_>,
    row: u16,
    columns: Range<u16>,
) -> Option<Bounds<Pixels>> {
    let TerminalPaintGrid {
        canvas_bounds,
        metrics,
        cell_width,
        line_height,
        inset,
    } = *grid;
    if columns.end <= columns.start {
        return None;
    }
    let row_origin = metrics.cell_origin(canvas_bounds.origin, row, 0, cell_width);
    let left = metrics
        .cell_origin(canvas_bounds.origin, row, columns.start, cell_width)
        .x
        .max(canvas_bounds.origin.x + inset);
    let right = (metrics
        .cell_origin(canvas_bounds.origin, row, columns.end, cell_width)
        .x)
        .min(canvas_bounds.origin.x + canvas_bounds.size.width - inset);
    let top = row_origin.y.max(canvas_bounds.origin.y + inset);
    let bottom = (row_origin.y + line_height)
        .min(canvas_bounds.origin.y + canvas_bounds.size.height - inset);
    (right > left && bottom > top)
        .then(|| gpui_kit::bounds(point(left, top), size(right - left, bottom - top)))
}

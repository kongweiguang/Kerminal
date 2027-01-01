//! Pure geometry for terminal enhancement overlays: only uses the current snapshot identity and the visible grid.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{LineLayout, Pixels, Point, ShapedLine, ShapedRun, px};
use kerminal_terminal::snapshot::{TerminalPoint, TerminalRow};

use crate::terminal_metrics::TerminalMetrics;

/// Snapshot absolute rows are not guaranteed to start at zero; only cells that actually exist and still fall inside the clipped viewport are accepted.
///
/// @author kongweiguang
pub(super) fn visible_cell(
    rows: &[TerminalRow],
    point: TerminalPoint,
    visible_rows: u16,
    visible_columns: u16,
) -> Option<(u16, u16)> {
    if point.column >= visible_columns {
        return None;
    }
    rows.iter()
        .find(|row| row.absolute_line == point.line && row.viewport_row < visible_rows)
        .map(|row| (row.viewport_row, point.column))
}

/// Confirms visible cells against the snapshot identity first, then reuses terminal metrics to compute paint points; both overlay kinds share this path.
///
/// @author kongweiguang
pub(super) fn visible_cell_origin(
    rows: &[TerminalRow],
    point: TerminalPoint,
    visible_rows: u16,
    visible_columns: u16,
    canvas_origin: Point<Pixels>,
    cell_width: Pixels,
    metrics: &TerminalMetrics,
) -> Option<(Point<Pixels>, u16)> {
    let (row, column) = visible_cell(rows, point, visible_rows, visible_columns)?;
    Some((
        metrics.cell_origin(canvas_origin, row, column, cell_width),
        column,
    ))
}

/// GPUI advances fixed width per glyph count; once a ligature swallows multiple ASCII bytes, subsequent columns must be corrected by the cluster byte index.
///
/// Only copies the cached layout when consecutive index jumps are detected and actual positions diverge; multiple glyphs of the same cluster keep their relative positions.
///
/// @author kongweiguang
pub(super) fn align_ascii_ligatures(line: &mut ShapedLine, cell_width: Pixels) {
    if !ascii_ligatures_need_alignment(&line.runs, cell_width) {
        return;
    }
    let mut layout = LineLayout {
        font_size: line.font_size,
        width: line.width,
        ascent: line.ascent,
        descent: line.descent,
        runs: line.runs.clone(),
        len: line.len,
    };
    align_ascii_ligature_runs(&mut layout.runs, cell_width);
    **line = Arc::new(layout);
}

/// Non-monotonic clusters never guess a direction; plain ASCII rows do not copy the layout already cached by GPUI.
///
/// @author kongweiguang
pub(super) fn ascii_ligatures_need_alignment(runs: &[ShapedRun], cell_width: Pixels) -> bool {
    let width = cell_width.as_f32();
    if !width.is_finite() || width <= 0.0 {
        return false;
    }
    let mut previous = None;
    let mut skipped = false;
    let mut needed = false;
    for glyph in runs.iter().flat_map(|run| &run.glyphs) {
        if let Some(index) = previous {
            if glyph.index < index {
                return false;
            }
            if glyph.index == index {
                continue;
            }
            skipped |= glyph.index > index + 1;
        } else {
            skipped = glyph.index > 0;
        }
        previous = Some(glyph.index);
        let actual_cell = (glyph.position.x.as_f32() / width).round();
        needed |= skipped && (actual_cell - glyph.index as f32).abs() >= 1.0;
    }
    needed
}

/// Only translates the whole cluster while preserving intra-glyph offsets, so plain characters after a ligature do not get squeezed into occupied cells.
///
/// `gpui 0.3`'s `ShapedGlyphs` does not expose `&mut [ShapedGlyph]` directly in order to protect the
/// `GlyphIndexOrder` invariant; here we only translate `position.x` (leaving `index` unchanged) and rebuild in original order, keeping zero extra upstream patches.
///
/// @author kongweiguang
pub(super) fn align_ascii_ligature_runs(runs: &mut [ShapedRun], cell_width: Pixels) {
    let width = cell_width.as_f32();
    let mut previous = None;
    let mut skipped = false;
    let mut shift = px(0.0);
    for run in runs.iter_mut() {
        run.glyphs = run
            .glyphs
            .iter()
            .cloned()
            .map(|mut glyph| {
                if previous != Some(glyph.index) {
                    if let Some(index) = previous {
                        skipped |= glyph.index > index + 1;
                    } else {
                        skipped = glyph.index > 0;
                    }
                    previous = Some(glyph.index);
                    if skipped {
                        let actual_cell = (glyph.position.x.as_f32() / width).round();
                        shift = px((glyph.index as f32 - actual_cell) * width);
                    }
                }
                glyph.position.x += shift;
                glyph
            })
            .collect();
    }
}

/// The track represents the full history plus the active screen, not the thumb's movable distance; out-of-range markers are discarded outright.
///
/// @author kongweiguang
pub(super) fn prompt_marker_offset(
    absolute_line: i64,
    history_size: usize,
    screen_rows: u16,
    track_height: f32,
    marker_height: f32,
) -> Option<f32> {
    if screen_rows == 0
        || !track_height.is_finite()
        || !marker_height.is_finite()
        || track_height <= 0.0
        || marker_height <= 0.0
    {
        return None;
    }
    let first = -(history_size as i128);
    let last = i128::from(screen_rows) - 1;
    let line = i128::from(absolute_line);
    if line < first || line > last {
        return None;
    }
    let span = last - first;
    let fraction = if span == 0 {
        0.0
    } else {
        (line - first) as f64 / span as f64
    };
    Some((track_height - marker_height).max(0.0) * fraction as f32)
}

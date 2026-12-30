//! 终端增强覆盖层的纯几何：只使用当前快照身份和可见网格。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{LineLayout, Pixels, Point, ShapedLine, ShapedRun, px};
use kerminal_terminal::snapshot::{TerminalPoint, TerminalRow};

use crate::terminal_metrics::TerminalMetrics;

/// 快照绝对行不保证从零开始；只接受真实存在且仍位于裁剪视口内的 cell。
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

/// 先以快照身份确认可见 cell，再复用终端度量计算绘制点；两种覆盖层共享此路径。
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

/// GPUI 固定宽度按字形数推进；连字吞掉多个 ASCII 字节后须按 cluster 字节索引纠正后续列。
///
/// 仅在发现连续索引跳跃且实际位置偏离时复制缓存布局；同一 cluster 的多个字形保持相对位置。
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

/// 非单调 cluster 不猜测方向；普通 ASCII 行不复制 GPUI 已缓存的布局。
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

/// 只平移整个 cluster 并保留字形内偏移，避免连字后的普通字挤到已占用的格子。
///
/// `gpui 0.3` 的 `ShapedGlyphs` 不直接暴露 `&mut [ShapedGlyph]` 以保护 `GlyphIndexOrder`
/// 不变量；这里仅平移 `position.x`（不改 `index`）并按原序重建，保持零额外上游补丁。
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

/// 轨道表示完整历史加活动屏幕，而非 thumb 的可移动距离；越界标记直接丢弃。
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

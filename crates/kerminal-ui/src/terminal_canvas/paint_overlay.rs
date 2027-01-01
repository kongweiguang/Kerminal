//! 终端画布易变覆盖层准备：IME 组合预览、快捷提示徽标、光标闪烁层与滚动条。
//!
//! 这些状态变化（尤其是高频光标闪烁与视觉响铃）与稳定行布局缓存彻底解耦：
//! 块光标反色字形、回底箭头与快捷提示徽标均独立缓存，确保闪烁周期零文本塑形。
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::{
    Bounds, FontWeight, Hsla, Pixels, Point, ShapedLine, SharedString, TextRun, TextStyle,
    UnderlineStyle as GpuiUnderlineStyle, Window, point, px, size,
};
use kerminal_terminal::snapshot::{
    RenderSnapshot, TerminalColor, TerminalCursorShape, TerminalPoint,
};

use super::enhancements::{prompt_marker_offset, visible_cell_origin};
use super::glyph_fit::{cell_clip, fit_private_use_glyph, glyph_clip_columns, is_private_use_icon};
use super::paint::{TerminalPaintGrid, shape_cached_line, shape_cached_line_shared};
use super::pointer::terminal_scroll_control_layout;
use super::row_cache::{
    CachedCursorGlyph, CachedHintGlyph, CachedScrollArrow, MetricsCacheKey, PaintedRun,
    TerminalCanvasPersistentState,
};
use super::style::{apply_terminal_style, readable_foreground, terminal_rgb};
use crate::terminal_metrics::{TerminalMetrics, cursor_visible_in_phase, effective_cursor_shape};
use crate::theme::{ThemeTokens, enforce_minimum_contrast};

pub(crate) const VISUAL_BELL_BORDER_OPACITY: f32 = 0.35;
const PROMPT_MARKER_HEIGHT: f32 = 2.0;
const PROMPT_MARKER_NORMAL_WIDTH_RATIO: f32 = 0.5;
const PROMPT_MARKER_MUTED_OPACITY: f32 = 0.55;
const HINT_UNMATCHED_OPACITY: f32 = 0.4;
pub(crate) const HINT_MINIMUM_CONTRAST: f32 = 4.5;
/// 徽标两侧各留一个光学像素，避免等宽粗体紧贴圆角。
const HINT_HORIZONTAL_PADDING: f32 = 1.0;
const MAX_HINT_GLYPH_CACHE: usize = 128;

/// 标签背景与字形共用一次定位，防止快照滚动后分离。
pub(crate) struct TerminalHintPaint {
    pub bounds: Bounds<Pixels>,
    pub background: Hsla,
    pub glyph: ShapedLine,
    pub origin: Point<Pixels>,
    pub line_height: Pixels,
}

/// 绘制期缓存细滚动条与回到底部按钮的形状，所有 hit-test 复用同一份 bounds。
pub(crate) struct TerminalScrollChromePaint {
    pub track: Bounds<Pixels>,
    pub thumb: Bounds<Pixels>,
    pub return_button: Option<Bounds<Pixels>>,
    pub return_arrow: Option<(ShapedLine, Point<Pixels>, Pixels)>,
    pub track_color: Hsla,
    pub thumb_color: Hsla,
    pub button_color: Hsla,
}

/// 准备 IME marked range 预览 run；组合文本始终叠加在最新正文之上。
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_ime_preview(
    state: &mut TerminalCanvasPersistentState,
    snapshot: &RenderSnapshot,
    ime_preview: Option<&(String, Range<usize>)>,
    grid: &TerminalPaintGrid<'_>,
    text_style: &TextStyle,
    font_size: Pixels,
    row_limit: u16,
    visible_columns: u16,
    window: &mut Window,
) {
    let Some((text, selection)) = ime_preview else {
        return;
    };
    if text.is_empty() || snapshot.cursor.row >= row_limit {
        return;
    }
    let cell_background_rgb = snapshot
        .palette
        .resolve(ime_preview_cell_background(snapshot));
    let background = terminal_rgb(cell_background_rgb);
    let foreground = terminal_rgb(enforce_minimum_contrast(
        snapshot.palette.resolve(TerminalColor::DefaultForeground),
        cell_background_rgb,
        grid.metrics.minimum_contrast,
    ));
    let selected_background = terminal_rgb(snapshot.palette.resolve(TerminalColor::Cursor));
    let selected_foreground = terminal_rgb(enforce_minimum_contrast(
        cell_background_rgb,
        snapshot.palette.resolve(TerminalColor::Cursor),
        grid.metrics.minimum_contrast,
    ));
    let (selection_start, selection_end) = utf8_safe_range(text, selection.clone());
    let mut preview_runs = Vec::with_capacity(3);
    if selection_start > 0 {
        preview_runs.push(ime_preview_run(
            text_style.to_run(selection_start),
            foreground,
            Some(background),
        ));
    }
    if selection_end > selection_start {
        preview_runs.push(ime_preview_run(
            text_style.to_run(selection_end - selection_start),
            selected_foreground,
            Some(selected_background),
        ));
    }
    if selection_end < text.len() {
        preview_runs.push(ime_preview_run(
            text_style.to_run(text.len() - selection_end),
            foreground,
            Some(background),
        ));
    }
    if preview_runs.is_empty() {
        preview_runs.push(ime_preview_run(
            text_style.to_run(text.len()),
            foreground,
            Some(background),
        ));
    }
    let line = shape_cached_line(window, text, font_size, &preview_runs, None);
    let raw_origin = grid.metrics.cell_origin(
        grid.canvas_bounds.origin,
        snapshot.cursor.row,
        snapshot.cursor.column,
        grid.cell_width,
    );
    let row_left = grid
        .metrics
        .cell_origin(
            grid.canvas_bounds.origin,
            snapshot.cursor.row,
            0,
            grid.cell_width,
        )
        .x;
    let row_right = row_left + grid.cell_width * usize::from(visible_columns);
    let beam_width = px(crate::terminal_metrics::IME_PREEDIT_CARET_WIDTH_PX);
    let caret_offset = line.x_for_index(selection_start);
    let (origin_x, caret_x) = crate::terminal_metrics::layout_ime_preedit_x(
        raw_origin.x,
        line.width(),
        caret_offset,
        beam_width,
        row_left,
        row_right,
    );
    if let Some(clip) = cell_clip(grid, snapshot.cursor.row, 0..visible_columns) {
        state.volatile.ime_runs.push(PaintedRun {
            origin: point(origin_x, raw_origin.y),
            clip,
            line_height: grid.line_height,
            line,
            #[cfg(feature = "acceptance-metrics")]
            echo_target: None,
        });
    }
    if selection_start == selection_end && visible_columns > 0 {
        let available_width = (row_right - row_left).max(px(0.0));
        state.volatile.cursor_marks.push((
            gpui_kit::bounds(
                point(caret_x, raw_origin.y),
                size(beam_width.min(available_width), grid.line_height),
            ),
            selected_background,
        ));
    }
}

/// Resolves the non-inverted cell background under the cursor so IME preedit blends into tinted
/// TUI input boxes while still masking fake reverse-video cursors on non-Windows terminals.
///
/// @author kongweiguang
fn ime_preview_cell_background(snapshot: &RenderSnapshot) -> TerminalColor {
    snapshot
        .rows
        .iter()
        .find(|row| row.viewport_row == snapshot.cursor.row)
        .and_then(|row| {
            row.runs.iter().find(|run| {
                snapshot.cursor.column >= run.start_column
                    && snapshot.cursor.column < run.end_column
            })
        })
        .map(|run| run.style.background)
        .unwrap_or(TerminalColor::DefaultBackground)
}

/// 准备快捷选择标签覆盖层，并复用字形缓存避免静止帧重复塑形相同徽标。
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_quick_select_hints(
    state: &mut TerminalCanvasPersistentState,
    snapshot: &RenderSnapshot,
    quick_select_matches: &[kerminal_terminal::QuickSelectMatch],
    quick_select_prefix: &str,
    grid: &TerminalPaintGrid<'_>,
    text_style: &TextStyle,
    row_limit: u16,
    visible_columns: u16,
    theme: ThemeTokens,
    window: &mut Window,
) {
    if quick_select_matches.is_empty() {
        return;
    }
    let hint_foreground = readable_foreground(
        theme.primary_foreground,
        theme.accent,
        HINT_MINIMUM_CONTRAST,
    );
    let font_size = px(grid.metrics.font_size.min(theme.text_xs.as_f32()));
    let font_size_bits = font_size.as_f32().to_bits();
    for item in quick_select_matches {
        let Some((origin, column)) = visible_cell_origin(
            &snapshot.rows,
            item.range.start,
            row_limit,
            visible_columns,
            grid.canvas_bounds.origin,
            grid.cell_width,
            grid.metrics,
        ) else {
            continue;
        };
        let matched = item.hint.starts_with(quick_select_prefix);
        let opacity = if matched { 1.0 } else { HINT_UNMATCHED_OPACITY };
        let color = hint_foreground.opacity(opacity);
        let glyph = if let Some(cached) = state.hint_glyphs.iter().find(|entry| {
            entry.text == item.hint
                && entry.font_family == grid.metrics.font_family
                && entry.font_size_bits == font_size_bits
                && entry.color == color
        }) {
            cached.line.clone()
        } else {
            let mut hint_style = text_style.clone();
            hint_style.font_weight = FontWeight::BOLD;
            hint_style.color = color;
            let line = shape_cached_line(
                window,
                &item.hint,
                font_size,
                &[hint_style.to_run(item.hint.len())],
                None,
            );
            if state.hint_glyphs.len() >= MAX_HINT_GLYPH_CACHE {
                state.hint_glyphs.clear();
            }
            state.hint_glyphs.push(CachedHintGlyph {
                text: item.hint.clone(),
                font_family: grid.metrics.font_family.clone(),
                font_size_bits,
                color,
                line: line.clone(),
            });
            line
        };
        let available_width = grid.cell_width * usize::from(visible_columns - column);
        let width = (glyph.width() + px(HINT_HORIZONTAL_PADDING * 2.0)).min(available_width);
        let height = (font_size + px(2.0)).min(grid.line_height);
        if width > px(0.0) && height > px(0.0) {
            state.volatile.hints.push(TerminalHintPaint {
                bounds: gpui_kit::bounds(origin, size(width, height)),
                background: theme.accent.opacity(opacity),
                glyph,
                origin: point(origin.x + px(HINT_HORIZONTAL_PADDING), origin.y),
                line_height: height,
            });
        }
    }
}

/// 准备轻量光标闪烁层；块光标反色字形经独立缓存复用，闪烁周期零文本塑形。
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_cursor_overlay(
    state: &mut TerminalCanvasPersistentState,
    snapshot: &RenderSnapshot,
    ime_preview: Option<&(String, Range<usize>)>,
    copy_mode_cursor: Option<TerminalPoint>,
    cursor_blink_phase_visible: bool,
    grid: &TerminalPaintGrid<'_>,
    text_style: &TextStyle,
    metrics_key: &MetricsCacheKey,
    font_size: Pixels,
    row_limit: u16,
    visible_columns: u16,
    window: &mut Window,
) {
    let ime_is_active = ime_preview.is_some_and(|(text, _)| !text.is_empty());
    if !snapshot.cursor.visible
        || copy_mode_cursor.is_some()
        || !cursor_visible_in_phase(
            &snapshot.cursor,
            grid.metrics.cursor_blink,
            cursor_blink_phase_visible,
        )
        || snapshot.scrollback_offset != 0
        || ime_is_active
        || snapshot.cursor.row >= row_limit
        || snapshot.cursor.column >= visible_columns
    {
        return;
    }
    let mut cursor_column = snapshot.cursor.column;
    let mut cursor_columns = 1usize;
    if let Some(cell) = snapshot.cursor_cell.as_ref() {
        cursor_column = cell.start_column;
        cursor_columns = usize::from(cell.columns.max(1));
    }
    cursor_columns = cursor_columns.min(usize::from(visible_columns.saturating_sub(cursor_column)));
    let origin = grid.metrics.cell_origin(
        grid.canvas_bounds.origin,
        snapshot.cursor.row,
        cursor_column,
        grid.cell_width,
    );
    let remaining_width =
        (grid.canvas_bounds.origin.x + grid.canvas_bounds.size.width - grid.inset - origin.x)
            .max(px(0.0));
    if cursor_columns == 0 || remaining_width <= px(0.0) {
        return;
    }
    let cursor_color = terminal_rgb(snapshot.palette.resolve(TerminalColor::Cursor));
    let cursor_shape = effective_cursor_shape(
        grid.metrics.cursor_style,
        snapshot.cursor.shape,
        snapshot.cursor.style_from_terminal,
    );
    match cursor_shape {
        TerminalCursorShape::Block => {
            let width = (grid.cell_width * cursor_columns).min(remaining_width);
            state.volatile.cursor_backgrounds.push((
                gpui_kit::bounds(origin, size(width, grid.line_height)),
                cursor_color,
            ));
            if let Some(cell) = snapshot.cursor_cell.as_ref() {
                let origin_phase_bits = (origin.x.as_f32().to_bits(), origin.y.as_f32().to_bits());
                let (glyph_origin, glyph) = if let Some(cached) = state.cursor_glyph.as_ref()
                    && cached.cell == *cell
                    && cached.shape == cursor_shape
                    && cached.cursor_row == snapshot.cursor.row
                    && cached.cursor_column == cursor_column
                    && cached.visible_columns == visible_columns
                    && cached.metrics == *metrics_key
                    && cached.palette == snapshot.palette
                    && cached.origin_phase_bits == origin_phase_bits
                {
                    state.row_cache.stats.cursor_glyph_hits =
                        state.row_cache.stats.cursor_glyph_hits.saturating_add(1);
                    (origin + cached.origin_offset, cached.line.clone())
                } else {
                    let mut glyph_run = text_style.to_run(cell.text.len());
                    apply_terminal_style(&mut glyph_run, cell.style, &snapshot.palette);
                    if !cell.style.attributes.hidden {
                        let original_background = if cell.style.attributes.inverse {
                            cell.style.foreground
                        } else {
                            cell.style.background
                        };
                        glyph_run.color = terminal_rgb(enforce_minimum_contrast(
                            snapshot.palette.resolve(original_background),
                            snapshot.palette.resolve(TerminalColor::Cursor),
                            grid.metrics.minimum_contrast,
                        ));
                        glyph_run.background_color = None;
                    }
                    let cursor_icon_columns = cursor_column..cursor_column.saturating_add(1);
                    let fit_icon = cell.columns == 1
                        && cursor_columns == 1
                        && is_private_use_icon(&cell.text)
                        && snapshot.rows.iter().any(|row| {
                            row.viewport_row == snapshot.cursor.row
                                && glyph_clip_columns(
                                    row,
                                    &cell.text,
                                    cursor_icon_columns.clone(),
                                    cursor_icon_columns.clone(),
                                    visible_columns,
                                ) == cursor_icon_columns
                        });
                    let glyph = shape_cached_line_shared(
                        window,
                        SharedString::from(cell.text.clone()),
                        font_size,
                        std::slice::from_ref(&glyph_run),
                        None,
                    );
                    let (glyph_origin, glyph) = if fit_icon {
                        let (fitted_origin, fitted_line, _) = fit_private_use_glyph(
                            window,
                            &cell.text,
                            &glyph_run,
                            glyph,
                            origin,
                            grid.cell_width,
                            grid.line_height,
                        );
                        (fitted_origin, fitted_line)
                    } else {
                        (origin, glyph)
                    };
                    state.cursor_glyph = Some(CachedCursorGlyph {
                        cell: cell.clone(),
                        shape: cursor_shape,
                        cursor_row: snapshot.cursor.row,
                        cursor_column,
                        visible_columns,
                        metrics: metrics_key.clone(),
                        palette: snapshot.palette,
                        origin_phase_bits,
                        line: glyph.clone(),
                        origin_offset: glyph_origin - origin,
                    });
                    state.row_cache.stats.cursor_glyph_shapes =
                        state.row_cache.stats.cursor_glyph_shapes.saturating_add(1);
                    (glyph_origin, glyph)
                };
                if let Some(clip) = cell_clip(
                    grid,
                    snapshot.cursor.row,
                    cursor_column..cursor_column.saturating_add(cursor_columns as u16),
                ) {
                    state.volatile.cursor_glyphs.push(PaintedRun {
                        origin: glyph_origin,
                        clip,
                        line_height: grid.line_height,
                        line: glyph,
                        #[cfg(feature = "acceptance-metrics")]
                        echo_target: None,
                    });
                }
            }
        }
        TerminalCursorShape::Beam => {
            state.volatile.cursor_marks.push((
                gpui_kit::bounds(origin, size(px(1.5).min(remaining_width), grid.line_height)),
                cursor_color,
            ));
        }
        TerminalCursorShape::Underline => {
            let height = px(2.0).min(grid.line_height);
            state.volatile.cursor_marks.push((
                gpui_kit::bounds(
                    point(origin.x, origin.y + grid.line_height - height),
                    size(grid.cell_width.min(remaining_width), height),
                ),
                cursor_color,
            ));
        }
    }
}

/// 准备细滚动条、prompt 刻度与回到底部箭头；复用箭头字形缓存和刻度数组容量。
///
/// @author kongweiguang
pub(crate) fn prepare_scroll_chrome(
    state: &mut TerminalCanvasPersistentState,
    snapshot: &RenderSnapshot,
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    theme: ThemeTokens,
    window: &mut Window,
) {
    let Some(layout) = terminal_scroll_control_layout(bounds, snapshot, metrics) else {
        return;
    };
    let arrow = layout.return_button.map(|button| {
        let line = if let Some(cached) = state.scroll_arrow.as_ref()
            && cached.font_family == metrics.font_family
            && cached.color == theme.foreground
        {
            cached.line.clone()
        } else {
            let mut style = window.text_style();
            style.font_family = metrics.font_family.clone();
            style.font_size = px(13.0).into();
            style.color = theme.foreground;
            let line = shape_cached_line_shared(
                window,
                SharedString::from("↓"),
                px(13.0),
                &[style.to_run(3)],
                None,
            );
            state.scroll_arrow = Some(CachedScrollArrow {
                font_family: metrics.font_family.clone(),
                color: theme.foreground,
                line: line.clone(),
            });
            line
        };
        let origin = point(
            button.origin.x + (button.size.width - line.width()) / 2.0,
            button.origin.y + px(3.0),
        );
        (line, origin, px(18.0))
    });
    state.volatile.prompt_markers.clear();
    for marker in snapshot.prompt_markers.iter() {
        let Some(y) = prompt_marker_offset(
            marker.absolute_line,
            snapshot.history_size,
            snapshot.size.rows(),
            layout.track.size.height.as_f32(),
            PROMPT_MARKER_HEIGHT,
        ) else {
            continue;
        };
        let failed = marker.exit_code.is_some_and(|code| code != 0);
        // 失败刻度覆盖整条轨道，其他刻度只占半宽；即使不能辨色也有形状区别。
        let width = if failed {
            layout.track.size.width
        } else {
            layout.track.size.width * PROMPT_MARKER_NORMAL_WIDTH_RATIO
        };
        let marker_bounds = gpui_kit::bounds(
            point(
                layout.track.origin.x + layout.track.size.width - width,
                layout.track.origin.y + px(y),
            ),
            size(
                width,
                px(PROMPT_MARKER_HEIGHT).min(layout.track.size.height),
            ),
        );
        let color = if failed {
            theme.error
        } else {
            theme.muted.opacity(PROMPT_MARKER_MUTED_OPACITY)
        };
        state.volatile.prompt_markers.push((marker_bounds, color));
    }
    state.volatile.scroll_chrome = Some(TerminalScrollChromePaint {
        track: layout.track,
        thumb: layout.thumb,
        return_button: layout.return_button,
        return_arrow: arrow,
        track_color: theme.border.opacity(0.24),
        thumb_color: theme.muted.opacity(0.72),
        button_color: theme.panel,
    });
}

/// 组合文本整段带下划线，输入法当前候选选区额外反色显示以匹配系统 marked range。
///
/// @author kongweiguang
fn ime_preview_run(mut run: TextRun, foreground: Hsla, background: Option<Hsla>) -> TextRun {
    run.color = foreground;
    run.background_color = background;
    run.underline = Some(GpuiUnderlineStyle {
        thickness: px(1.0),
        color: Some(foreground),
        wavy: false,
    });
    run
}

/// 将 UTF-16 映射后的候选区再次收敛到 UTF-8 字符边界，阻止错误平台事件切开 grapheme 字节。
///
/// @author kongweiguang
fn utf8_safe_range(text: &str, range: Range<usize>) -> (usize, usize) {
    let floor_boundary = |mut index: usize| {
        index = index.min(text.len());
        while !text.is_char_boundary(index) {
            index -= 1;
        }
        index
    };
    let start = floor_boundary(range.start);
    let end = floor_boundary(range.end.max(range.start)).max(start);
    (start, end)
}

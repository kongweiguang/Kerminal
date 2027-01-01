//! 终端画布增量行布局与轻量覆盖层绘制。
//!
//! 将稳定行内容（背景、高亮、连续选区轮廓、正文字形）与易变覆盖层（光标闪烁、视觉响铃、
//! 拷贝光标、快捷提示、IME 组合预览与滚动条）彻底分离：
//! - 稳态或仅闪烁/响铃帧直接复用 `CachedRowLayer`，跳过整轮行迭代与文本塑形；
//! - 单行更新仅重塑该脏行，其余行经 `RowLayoutCache` 以 O(1) 复用；
//! - 整段 `TerminalRun::text` 复用已有 `Arc<str>` 构造 `SharedString`，消除无意义堆复制。
//!
//! @author kongweiguang

use std::ops::Range;
use std::sync::Arc;
#[cfg(feature = "acceptance-metrics")]
use std::time::Instant;

use gpui_kit::{
    App, BorderStyle, Bounds, ContentMask, Hsla, Pixels, Point, ShapedLine, SharedString,
    TextAlign, TextRun, TextStyle, Window, fill, point, px, size,
};
#[cfg(feature = "acceptance-metrics")]
use kerminal_application::sessions::UiSessionBinding;
use kerminal_terminal::snapshot::{
    RenderSnapshot, TerminalColor, TerminalPalette, TerminalPoint, TerminalRow, TerminalRun,
    TerminalStyle,
};

use super::enhancements::{align_ascii_ligatures, visible_cell_origin};
use super::glyph_fit::{cell_clip, fit_private_use_glyph, glyph_clip_columns, is_private_use_icon};
use super::overlay::{
    CellOverlayPaint, CellOverlaySpan, TerminalCellOverlay, TerminalOverlayKind,
    spans_for_row_into, style_sort_key, text_overlay_segments_into,
};
use super::paint_overlay::{
    HINT_MINIMUM_CONTRAST, VISUAL_BELL_BORDER_OPACITY, prepare_cursor_overlay, prepare_ime_preview,
    prepare_quick_select_hints, prepare_scroll_chrome,
};
use super::row_cache::{
    CachedRowLayout, LocalPaintedRun, LocalRect, MetricsCacheKey, PaintedRun, RowCacheEpoch,
    RowLayerCacheKey, SelectionPathStyle, TerminalCanvasPersistentState, TerminalCanvasScratch,
    first_selection_span,
};
use super::selection_geometry::{SelectionRowSpan, selection_paths};
use super::style::{
    apply_minimum_contrast, apply_overlay_paint, apply_terminal_style, hide_text, highlight_colors,
    readable_foreground, terminal_rgb,
};
#[cfg(feature = "acceptance-metrics")]
use crate::acceptance_metrics::{
    TerminalEchoPaintObservation, TerminalEchoTarget, terminal_echo_probe_registry,
};
use crate::terminal_metrics::TerminalMetrics;
use crate::theme::{TerminalSelectionStyle, ThemeTokens, terminal_selection_style};

/// Paint 候选只保存 session 代次、目标 cell 与门禁观测，不缓存终端行文本。
#[cfg(feature = "acceptance-metrics")]
#[derive(Clone, Copy)]
pub(crate) struct TerminalPaintEchoCandidate {
    pub target: TerminalEchoTarget,
    pub cursor_visible: bool,
    pub cursor_row: u16,
    pub cursor_column: u16,
    pub at_bottom: bool,
}

/// 一次 prepaint 测得的网格几何供各批次借用，避免背景、字形和裁剪重复解释同一组尺寸。
pub(crate) struct TerminalPaintGrid<'a> {
    pub canvas_bounds: Bounds<Pixels>,
    pub metrics: &'a TerminalMetrics,
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub inset: Pixels,
}

struct TextBatch {
    byte_range: Range<usize>,
    columns: Range<u16>,
    text_runs: Vec<TextRun>,
    last_paint: Option<Option<CellOverlayPaint>>,
}

/// `prepare_terminal_frame` 所需的只读帧输入集合；避免长参数列表并让缓存层可独立复测。
pub(crate) struct PrepareFrameInput<'a> {
    pub bounds: Bounds<Pixels>,
    pub snapshot: Option<&'a RenderSnapshot>,
    pub ime_preview: Option<&'a (String, Range<usize>)>,
    pub metrics: &'a TerminalMetrics,
    pub overlays: &'a Arc<[TerminalCellOverlay]>,
    pub cursor_blink_phase_visible: bool,
    pub visual_bell_active: bool,
    pub quick_select_matches: &'a [kerminal_terminal::QuickSelectMatch],
    pub quick_select_prefix: &'a str,
    pub copy_mode_cursor: Option<TerminalPoint>,
    pub scroll_chrome_enabled: bool,
    pub theme: ThemeTokens,
    #[cfg(feature = "acceptance-metrics")]
    pub echo_binding: Option<&'a UiSessionBinding>,
}

/// 仅凭快照 cell span 证明目标恰为单字节 `x`，允许同一 run 前面包含中文等 Unicode 文本。
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
pub(crate) fn snapshot_cell_is_probe_character(row: &TerminalRow, target_column: u16) -> bool {
    let Some(target_end) = target_column.checked_add(1) else {
        return false;
    };
    row.runs.iter().any(|run| {
        !run.style.attributes.hidden
            && run.cell_spans.iter().any(|span| {
                span.column_range == (target_column..target_end)
                    && run.text.as_bytes().get(span.byte_range.clone()) == Some(&b"x"[..])
            })
    })
}

/// 只给实际覆盖目标终端列的可绘制批次附加 probe 标识，避免相邻背景或 cursor run 误报。
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
pub(crate) fn echo_target_for_painted_columns(
    candidate: Option<TerminalPaintEchoCandidate>,
    viewport_row: u16,
    columns: &Range<u16>,
) -> Option<TerminalEchoTarget> {
    let target = candidate?.target;
    (target.viewport_row == viewport_row && columns.contains(&target.column)).then_some(target)
}

/// 只从当前 primary 可见网格挑选已入队的单字符目标；最终光标门禁仍由 registry 校验。
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
fn terminal_echo_candidate(
    snapshot: &RenderSnapshot,
    binding: &UiSessionBinding,
    row_limit: u16,
    visible_columns: u16,
) -> Option<TerminalPaintEchoCandidate> {
    if snapshot.session_id != binding.session_id
        || snapshot.modes.alternate_screen
        || snapshot.scrollback_offset != 0
    {
        return None;
    }
    let target = terminal_echo_probe_registry()
        .paint_target(binding.session_id.as_str(), binding.session_generation)?;
    if target.viewport_row >= row_limit || target.column >= visible_columns {
        return None;
    }
    let row = snapshot
        .rows
        .iter()
        .find(|row| row.viewport_row == target.viewport_row)?;
    if !snapshot_cell_is_probe_character(row, target.column) {
        return None;
    }
    Some(TerminalPaintEchoCandidate {
        target,
        cursor_visible: snapshot.cursor.visible,
        cursor_row: snapshot.cursor.row,
        cursor_column: snapshot.cursor.column,
        at_bottom: snapshot.scrollback_offset == 0,
    })
}

/// 准备本帧绘制状态：稳定行层与易变覆盖层分开更新，最大化跨帧缓存复用。
///
/// @author kongweiguang
pub(crate) fn prepare_terminal_frame(
    state: &mut TerminalCanvasPersistentState,
    input: PrepareFrameInput<'_>,
    window: &mut Window,
) {
    let PrepareFrameInput {
        bounds,
        snapshot,
        ime_preview,
        metrics,
        overlays,
        cursor_blink_phase_visible,
        visual_bell_active,
        quick_select_matches,
        quick_select_prefix,
        copy_mode_cursor,
        scroll_chrome_enabled,
        theme,
        #[cfg(feature = "acceptance-metrics")]
        echo_binding,
    } = input;

    state.volatile.clear();
    state.volatile.visual_bell_active = visual_bell_active;
    #[cfg(feature = "acceptance-metrics")]
    {
        state.echo_candidate = None;
    }

    let Some(snapshot) = snapshot else {
        state.row_layer.key = None;
        state.row_layer.clear();
        state.selection_paths.clear();
        return;
    };

    let font_size = px(metrics.font_size);
    let line_height = px(metrics.line_height);
    let inset = px(metrics.inset);
    let cell_width = metrics.cell_width(window);
    let scale_factor = window.scale_factor();
    let content_width = (bounds.size.width - inset * 2.0).max(px(0.0));
    let content_height = (bounds.size.height - inset * 2.0).max(px(0.0));
    let row_limit = (content_height / line_height)
        .floor()
        .clamp(0.0, f32::from(u16::MAX)) as u16;
    let column_limit = (content_width / cell_width)
        .floor()
        .clamp(0.0, f32::from(u16::MAX)) as u16;
    let visible_columns = snapshot.size.columns().min(column_limit);
    let metrics_key = MetricsCacheKey::from_metrics(metrics, cell_width, scale_factor);
    let text_style = metrics.text_style(window);
    let grid = TerminalPaintGrid {
        canvas_bounds: bounds,
        metrics,
        cell_width,
        line_height,
        inset,
    };

    #[cfg(feature = "acceptance-metrics")]
    let echo_candidate = echo_binding
        .and_then(|binding| terminal_echo_candidate(snapshot, binding, row_limit, visible_columns));
    #[cfg(feature = "acceptance-metrics")]
    {
        state.echo_candidate = echo_candidate;
    }
    #[cfg(feature = "acceptance-metrics")]
    let echo_probe_active = echo_candidate.is_some();
    #[cfg(not(feature = "acceptance-metrics"))]
    let echo_probe_active = false;

    let layer_key = RowLayerCacheKey {
        session_id: snapshot.session_id.clone(),
        revision: snapshot.revision,
        scrollback_offset: snapshot.scrollback_offset,
        selection: snapshot.selection,
        overlays: overlays.clone(),
        row_limit,
        visible_columns,
        bounds_origin_bits: (
            bounds.origin.x.as_f32().to_bits(),
            bounds.origin.y.as_f32().to_bits(),
        ),
        bounds_size_bits: (
            bounds.size.width.as_f32().to_bits(),
            bounds.size.height.as_f32().to_bits(),
        ),
        metrics: metrics_key.clone(),
        palette: snapshot.palette,
    };

    // 光标闪烁、视觉响铃或拷贝光标移动不改变 row_layer 键；命中后直接跳过整轮行迭代。
    if !echo_probe_active && state.row_layer.key.as_ref() == Some(&layer_key) {
        state.row_cache.stats.row_layer_hits =
            state.row_cache.stats.row_layer_hits.saturating_add(1);
    } else {
        let selection_style = terminal_selection_style(&snapshot.palette);
        let epoch = RowCacheEpoch {
            metrics: metrics_key.clone(),
            palette: snapshot.palette,
            selection_style_rgb: (
                selection_style.background,
                selection_style.foreground_fallback,
            ),
            visible_columns,
        };
        state.row_cache.begin_frame(&epoch);
        rebuild_row_layer(
            state,
            snapshot,
            overlays,
            &grid,
            &text_style,
            font_size,
            row_limit,
            visible_columns,
            selection_style,
            #[cfg(feature = "acceptance-metrics")]
            echo_candidate,
            window,
        );
        state.row_layer.key = Some(layer_key);
    }

    prepare_ime_preview(
        state,
        snapshot,
        ime_preview,
        &grid,
        &text_style,
        font_size,
        row_limit,
        visible_columns,
        window,
    );
    if let Some(point) = copy_mode_cursor
        && let Some((origin, _)) = visible_cell_origin(
            &snapshot.rows,
            point,
            row_limit,
            visible_columns,
            bounds.origin,
            cell_width,
            metrics,
        )
    {
        state.volatile.copy_cursor = Some(gpui_kit::bounds(origin, size(cell_width, line_height)));
    }
    prepare_quick_select_hints(
        state,
        snapshot,
        quick_select_matches,
        quick_select_prefix,
        &grid,
        &text_style,
        row_limit,
        visible_columns,
        theme,
        window,
    );
    prepare_cursor_overlay(
        state,
        snapshot,
        ime_preview,
        copy_mode_cursor,
        cursor_blink_phase_visible,
        &grid,
        &text_style,
        &metrics_key,
        font_size,
        row_limit,
        visible_columns,
        window,
    );
    if scroll_chrome_enabled {
        prepare_scroll_chrome(state, snapshot, bounds, metrics, theme, window);
    }
}

/// 按行增量刷新稳定行层：命中 `RowLayoutCache` 的行仅做 O(1) 坐标平移，零重塑零分配。
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
fn rebuild_row_layer(
    state: &mut TerminalCanvasPersistentState,
    snapshot: &RenderSnapshot,
    overlays: &[TerminalCellOverlay],
    grid: &TerminalPaintGrid<'_>,
    text_style: &TextStyle,
    font_size: Pixels,
    row_limit: u16,
    visible_columns: u16,
    selection_style: TerminalSelectionStyle,
    #[cfg(feature = "acceptance-metrics")] echo_candidate: Option<TerminalPaintEchoCandidate>,
    window: &mut Window,
) {
    state.row_layer.clear();
    state.scratch.clear();
    let content_left = grid.canvas_bounds.origin.x + grid.inset;
    let content_right = grid.canvas_bounds.origin.x + grid.canvas_bounds.size.width - grid.inset;
    let content_top = grid.canvas_bounds.origin.y + grid.inset;
    let content_bottom = grid.canvas_bounds.origin.y + grid.canvas_bounds.size.height - grid.inset;
    let has_any_overlays = snapshot.selection.is_some() || !overlays.is_empty();

    for row in snapshot.rows.iter() {
        if row.viewport_row >= row_limit {
            continue;
        }
        let row_origin = grid.metrics.cell_origin(
            grid.canvas_bounds.origin,
            row.viewport_row,
            0,
            grid.cell_width,
        );
        let row_top = row_origin.y.max(content_top);
        let row_bottom = (row_origin.y + grid.line_height).min(content_bottom);
        if has_any_overlays {
            spans_for_row_into(
                row,
                visible_columns,
                snapshot.selection,
                overlays,
                &mut state.scratch.row_spans,
            );
        } else {
            state.scratch.row_spans.clear();
        }
        let origin_phase = (
            row_origin.x.as_f32().to_bits(),
            row_origin.y.as_f32().to_bits(),
        );
        let slot = if let Some(slot) =
            state
                .row_cache
                .lookup_row(row, &state.scratch.row_spans, origin_phase)
        {
            slot
        } else {
            let row_spans = std::mem::take(&mut state.scratch.row_spans);
            let layout = build_cached_row_layout(
                row,
                &row_spans,
                visible_columns,
                row_origin,
                grid,
                text_style,
                font_size,
                &snapshot.palette,
                selection_style,
                &mut state.scratch,
                &mut state.row_cache.stats.shapes_performed,
                window,
            );
            state.scratch.row_spans = row_spans;
            state
                .row_cache
                .insert_row(row.viewport_row, row_limit, layout)
        };

        let Some(entry) = state.row_cache.entry(slot) else {
            continue;
        };
        if let Some((start_column, end_column)) = entry.selection_span {
            state.scratch.selection_spans.push(SelectionRowSpan {
                viewport_row: row.viewport_row,
                start_column,
                end_column,
            });
        }
        for &(rect, color) in &entry.terminal_backgrounds {
            if let Some(bounds) = rect.to_bounds(content_left, row_top, content_right, row_bottom) {
                state.row_layer.terminal_backgrounds.push((bounds, color));
            }
        }
        for &(rect, color) in &entry.overlay_backgrounds {
            if let Some(bounds) = rect.to_bounds(content_left, row_top, content_right, row_bottom) {
                state.row_layer.overlay_backgrounds.push((bounds, color));
            }
        }
        for local_run in &entry.painted_runs {
            let clip_left = (content_left + px(local_run.clip_left)).max(content_left);
            let clip_right = (content_left + px(local_run.clip_right)).min(content_right);
            if clip_right <= clip_left || row_bottom <= row_top {
                continue;
            }
            state.row_layer.runs.push(PaintedRun {
                origin: point(
                    row_origin.x + px(local_run.origin_offset_x),
                    row_origin.y + px(local_run.origin_offset_y),
                ),
                clip: gpui_kit::bounds(
                    point(clip_left, row_top),
                    size(clip_right - clip_left, row_bottom - row_top),
                ),
                line_height: grid.line_height,
                line: local_run.line.clone(),
                #[cfg(feature = "acceptance-metrics")]
                echo_target: echo_target_for_painted_columns(
                    echo_candidate,
                    row.viewport_row,
                    &local_run.columns,
                ),
            });
        }
    }

    if state.scratch.selection_spans.is_empty() {
        state.selection_paths.clear();
    } else {
        let background = terminal_rgb(selection_style.background);
        let path_style = SelectionPathStyle {
            bounds: grid.canvas_bounds,
            cell_width: grid.cell_width,
            line_height: grid.line_height,
            inset: grid.inset,
            color: background,
        };
        if state
            .selection_paths
            .matches(&state.scratch.selection_spans, path_style)
        {
            state.row_cache.stats.selection_path_hits =
                state.row_cache.stats.selection_path_hits.saturating_add(1);
        } else {
            let paths = selection_paths(
                &state.scratch.selection_spans,
                grid.canvas_bounds,
                grid.cell_width,
                grid.line_height,
                grid.inset,
            )
            .into_iter()
            .map(|path| (path, background))
            .collect();
            state
                .selection_paths
                .update(&state.scratch.selection_spans, path_style, paths);
            state.row_cache.stats.selection_path_rebuilds = state
                .row_cache
                .stats
                .selection_path_rebuilds
                .saturating_add(1);
        }
        state
            .row_layer
            .selection_backgrounds
            .extend(state.selection_paths.paths.iter().cloned());
    }
}

/// 为单个脏行生成位置无关的局部布局缓存条目，仅在内容或覆盖状态变更时执行塑形。
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
fn build_cached_row_layout(
    row: &TerminalRow,
    row_spans: &[CellOverlaySpan],
    visible_columns: u16,
    row_origin: Point<Pixels>,
    grid: &TerminalPaintGrid<'_>,
    text_style: &TextStyle,
    font_size: Pixels,
    palette: &TerminalPalette,
    selection_style: TerminalSelectionStyle,
    scratch: &mut TerminalCanvasScratch,
    shapes_performed: &mut u64,
    window: &mut Window,
) -> CachedRowLayout {
    let cell_w = grid.cell_width.as_f32();
    let max_width = cell_w * f32::from(visible_columns);
    let mut terminal_backgrounds = Vec::new();
    let mut overlay_backgrounds = Vec::new();
    let mut painted_runs = Vec::new();
    let mut has_fitted_icon = false;

    if !row_spans.is_empty() {
        scratch.overlay_spans_sorted.clear();
        scratch.overlay_spans_sorted.extend_from_slice(row_spans);
        scratch
            .overlay_spans_sorted
            .sort_by_key(|span| (span.kind, style_sort_key(span.style)));
        for span in &scratch.overlay_spans_sorted {
            if span.kind == TerminalOverlayKind::Selection {
                continue;
            }
            let background = match span.style {
                Some(style) => style.background,
                None => highlight_colors(span.kind, palette).map(|(_, bg)| bg),
            };
            let Some(background) = background else {
                continue;
            };
            let x = cell_w * f32::from(span.start_column);
            let right = (cell_w * f32::from(span.end_column)).min(max_width);
            if right > x {
                overlay_backgrounds.push((
                    LocalRect {
                        x,
                        width: right - x,
                    },
                    terminal_rgb(background),
                ));
            }
        }
    }

    for run in row.runs.iter() {
        if run.start_column < visible_columns {
            let inverse = run.style.attributes.inverse;
            let background = if inverse {
                run.style.foreground
            } else {
                run.style.background
            };
            if inverse || background != TerminalColor::DefaultBackground {
                let end_col = run.end_column.min(visible_columns);
                if end_col > run.start_column {
                    let x = cell_w * f32::from(run.start_column);
                    let width = (cell_w * f32::from(end_col) - x).min(max_width - x);
                    if width > 0.0 {
                        terminal_backgrounds.push((
                            LocalRect { x, width },
                            terminal_rgb(palette.resolve(background)),
                        ));
                    }
                }
            }
        }
        if run.text.is_empty() || run.start_column >= visible_columns {
            continue;
        }
        let run_end_column = run.end_column.min(visible_columns);
        if run_end_column <= run.start_column {
            continue;
        }
        text_overlay_segments_into(
            &run.text,
            &run.cell_spans,
            run.start_column,
            run_end_column,
            row_spans,
            &mut scratch.text_segments,
            &mut scratch.active_spans,
        );
        let mut ascii_batch = None;
        for segment in &scratch.text_segments {
            if segment.byte_range.is_empty() {
                continue;
            }
            let grapheme = &run.text[segment.byte_range.clone()];
            let is_single_ascii_cell = grapheme.len() == 1
                && grapheme.is_ascii()
                && segment
                    .column_range
                    .end
                    .saturating_sub(segment.column_range.start)
                    == 1
                && segment.visible_columns == segment.column_range;
            if is_single_ascii_cell {
                let can_extend = ascii_batch.as_ref().is_some_and(|batch: &TextBatch| {
                    batch.byte_range.end == segment.byte_range.start
                        && batch.columns.end == segment.column_range.start
                });
                if !can_extend {
                    flush_ascii_batch_local(
                        ascii_batch.take(),
                        run,
                        grid,
                        font_size,
                        shapes_performed,
                        window,
                        &mut painted_runs,
                    );
                    ascii_batch = Some(TextBatch {
                        byte_range: segment.byte_range.clone(),
                        columns: segment.column_range.clone(),
                        text_runs: Vec::new(),
                        last_paint: None,
                    });
                }
                if let Some(batch) = ascii_batch.as_mut() {
                    append_text_segment(
                        batch,
                        segment,
                        text_style,
                        run.style,
                        palette,
                        selection_style,
                        grid.metrics.minimum_contrast,
                    );
                }
                continue;
            }

            flush_ascii_batch_local(
                ascii_batch.take(),
                run,
                grid,
                font_size,
                shapes_performed,
                window,
                &mut painted_runs,
            );
            let text_run = text_run_for_segment(
                text_style,
                segment.byte_range.len(),
                run.style,
                segment.paint,
                palette,
                selection_style,
                grid.metrics.minimum_contrast,
            );
            let clip_columns = glyph_clip_columns(
                row,
                grapheme,
                segment.column_range.clone(),
                segment.visible_columns.clone(),
                visible_columns,
            );
            let fit_icon = segment.column_range.end == segment.column_range.start.saturating_add(1)
                && segment.visible_columns == segment.column_range
                && clip_columns == segment.visible_columns
                && is_private_use_icon(grapheme);
            if clip_columns.end > clip_columns.start {
                let line = if segment.byte_range == (0..run.text.len()) {
                    shape_cached_line_shared(
                        window,
                        SharedString::from(run.text.clone()),
                        font_size,
                        std::slice::from_ref(&text_run),
                        None,
                    )
                } else {
                    shape_cached_line(
                        window,
                        grapheme,
                        font_size,
                        std::slice::from_ref(&text_run),
                        None,
                    )
                };
                *shapes_performed = shapes_performed.saturating_add(1);
                let base_origin = point(
                    row_origin.x + grid.cell_width * usize::from(segment.column_range.start),
                    row_origin.y,
                );
                let (origin, line, did_fit) = if fit_icon {
                    let (origin, line, did_fit) = fit_private_use_glyph(
                        window,
                        grapheme,
                        &text_run,
                        line,
                        base_origin,
                        grid.cell_width,
                        grid.line_height,
                    );
                    if did_fit {
                        *shapes_performed = shapes_performed.saturating_add(1);
                    }
                    (origin, line, did_fit)
                } else {
                    (base_origin, line, false)
                };
                has_fitted_icon |= did_fit;
                painted_runs.push(LocalPaintedRun {
                    origin_offset_x: (origin.x - row_origin.x).as_f32(),
                    origin_offset_y: (origin.y - row_origin.y).as_f32(),
                    clip_left: cell_w * f32::from(clip_columns.start),
                    clip_right: cell_w * f32::from(clip_columns.end),
                    line,
                    #[cfg(feature = "acceptance-metrics")]
                    columns: segment.visible_columns.clone(),
                });
            }
        }
        flush_ascii_batch_local(
            ascii_batch,
            run,
            grid,
            font_size,
            shapes_performed,
            window,
            &mut painted_runs,
        );
    }

    CachedRowLayout {
        runs_arc: row.runs.clone(),
        row_spans: row_spans.to_vec(),
        selection_span: first_selection_span(row_spans),
        terminal_backgrounds,
        overlay_backgrounds,
        painted_runs,
        has_fitted_icon,
        icon_origin_phase_bits: has_fitted_icon.then_some((
            row_origin.x.as_f32().to_bits(),
            row_origin.y.as_f32().to_bits(),
        )),
        last_used_frame: 0,
    }
}

/// 从持久状态直接借用行层与易变覆盖层完成绘制；稳态帧零 `Vec` 或 `ShapedLine` 克隆。
///
/// @author kongweiguang
pub(crate) fn paint_terminal_frame(
    bounds: Bounds<Pixels>,
    state: &mut TerminalCanvasPersistentState,
    theme: ThemeTokens,
    #[cfg(feature = "acceptance-metrics")] echo_binding: Option<&UiSessionBinding>,
    #[cfg(feature = "acceptance-metrics")] echo_snapshot: Option<&RenderSnapshot>,
    window: &mut Window,
    cx: &mut App,
) {
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        #[cfg(feature = "acceptance-metrics")]
        let echo_candidate = state.echo_candidate;
        for &(background, color) in &state.row_layer.terminal_backgrounds {
            window.paint_quad(fill(background, color));
        }
        for &(background, color) in &state.row_layer.overlay_backgrounds {
            window.paint_quad(fill(background, color));
        }
        for (path, color) in &state.row_layer.selection_backgrounds {
            window.paint_path(path.clone(), *color);
        }
        for run in &state.row_layer.runs {
            #[cfg(feature = "acceptance-metrics")]
            let echo_target = run.echo_target;
            let paint_result =
                window.with_content_mask(Some(ContentMask { bounds: run.clip }), |window| {
                    run.line.paint(
                        run.origin,
                        run.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                });
            #[cfg(not(feature = "acceptance-metrics"))]
            let _ = paint_result;
            #[cfg(feature = "acceptance-metrics")]
            if paint_result.is_ok()
                && let (Some(candidate), Some(target), Some(binding), Some(snapshot)) =
                    (echo_candidate, echo_target, echo_binding, echo_snapshot)
                && target == candidate.target
            {
                let painted_at = Instant::now();
                let observation = TerminalEchoPaintObservation {
                    target_cell_is_character: true,
                    painted_run_covers_target: true,
                    cursor_visible: candidate.cursor_visible,
                    cursor_row: candidate.cursor_row,
                    cursor_column: candidate.cursor_column,
                    at_bottom: candidate.at_bottom,
                    window_active_at_paint: window.is_window_active(),
                };
                terminal_echo_probe_registry().record_canvas_character_paint(
                    binding.session_id.as_str(),
                    binding.session_generation,
                    snapshot.revision,
                    target,
                    observation,
                    painted_at,
                );
            }
        }
        for run in &state.volatile.ime_runs {
            window.with_content_mask(Some(ContentMask { bounds: run.clip }), |window| {
                // GPUI's `ShapedLine::paint` omits `TextRun::background_color`, so paint the
                // opaque preedit/clause background explicitly before drawing glyphs over terminal cells.
                let _ = run.line.paint_background(
                    run.origin,
                    run.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
                let _ = run.line.paint(
                    run.origin,
                    run.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            });
        }
        for &(cursor, color) in &state.volatile.cursor_backgrounds {
            window.paint_quad(fill(cursor, color));
        }
        for run in &state.volatile.cursor_glyphs {
            window.with_content_mask(Some(ContentMask { bounds: run.clip }), |window| {
                let _ = run.line.paint(
                    run.origin,
                    run.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            });
        }
        for &(cursor, color) in &state.volatile.cursor_marks {
            window.paint_quad(fill(cursor, color));
        }
        if let Some(chrome) = state.volatile.scroll_chrome.take() {
            window.paint_quad(fill(chrome.track, chrome.track_color));
            window.paint_quad(fill(chrome.thumb, chrome.thumb_color));
            for &(marker, color) in &state.volatile.prompt_markers {
                window.paint_quad(fill(marker, color));
            }
            if let Some(button) = chrome.return_button {
                window.paint_quad(fill(button, chrome.button_color));
            }
            if let Some((arrow, origin, line_height)) = chrome.return_arrow {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    let _ = arrow.paint(origin, line_height, TextAlign::Center, None, window, cx);
                });
            }
        }
        if state.volatile.visual_bell_active {
            let inset = px(1.0);
            let inner_size = size(
                (bounds.size.width - inset * 2.0).max(px(0.0)),
                (bounds.size.height - inset * 2.0).max(px(0.0)),
            );
            if inner_size.width > px(0.0) && inner_size.height > px(0.0) {
                let ring = gpui_kit::bounds(
                    point(bounds.origin.x + inset, bounds.origin.y + inset),
                    inner_size,
                );
                window.paint_quad(
                    gpui_kit::outline(
                        ring,
                        theme.accent.opacity(VISUAL_BELL_BORDER_OPACITY),
                        BorderStyle::default(),
                    )
                    .corner_radii(theme.radius_sm),
                );
            }
        }
        if let Some(cursor) = state.volatile.copy_cursor {
            window.paint_quad(gpui_kit::outline(
                cursor,
                theme.accent,
                BorderStyle::default(),
            ));
            let inset = px(1.0);
            let inner_size = size(
                (cursor.size.width - inset * 2.0).max(px(0.0)),
                (cursor.size.height - inset * 2.0).max(px(0.0)),
            );
            if inner_size.width > px(0.0) && inner_size.height > px(0.0) {
                let inner = gpui_kit::bounds(
                    point(cursor.origin.x + inset, cursor.origin.y + inset),
                    inner_size,
                );
                window.paint_quad(gpui_kit::outline(
                    inner,
                    readable_foreground(
                        theme.primary_foreground,
                        theme.accent,
                        HINT_MINIMUM_CONTRAST,
                    ),
                    BorderStyle::default(),
                ));
            }
        }
        for hint in &state.volatile.hints {
            window.paint_quad(fill(hint.bounds, hint.background).corner_radii(theme.radius_sm));
            window.with_content_mask(
                Some(ContentMask {
                    bounds: hint.bounds,
                }),
                |window| {
                    let _ = hint.glyph.paint(
                        hint.origin,
                        hint.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                },
            );
        }
    });
}

/// 零拷贝版本：直接复用 `SharedString`（如 `Arc<str>` 克隆或静态字面量），消除多余堆分配。
///
/// @author kongweiguang
#[inline]
pub(crate) fn shape_cached_line_shared(
    window: &mut Window,
    text: SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    force_width: Option<Pixels>,
) -> ShapedLine {
    window
        .text_system()
        .shape_line(text, font_size, runs, force_width)
}

/// 仅对子切片文本分配一次 `SharedString`，完整 run 应优先走 `shape_cached_line_shared`。
///
/// @author kongweiguang
#[inline]
pub(crate) fn shape_cached_line(
    window: &mut Window,
    text: &str,
    font_size: Pixels,
    runs: &[TextRun],
    force_width: Option<Pixels>,
) -> ShapedLine {
    shape_cached_line_shared(
        window,
        SharedString::from(Arc::<str>::from(text)),
        font_size,
        runs,
        force_width,
    )
}

/// 从同一终端样式和覆盖层创建 GPUI glyph run，隐藏属性最后应用以防高亮重新显示文本。
///
/// @author kongweiguang
fn text_run_for_segment(
    text_style: &TextStyle,
    byte_len: usize,
    terminal_style: TerminalStyle,
    paint: Option<CellOverlayPaint>,
    palette: &TerminalPalette,
    selection: TerminalSelectionStyle,
    minimum_contrast: f32,
) -> TextRun {
    let mut run = text_style.to_run(byte_len);
    apply_terminal_style(&mut run, terminal_style, palette);
    if let Some(paint) = paint {
        let effective_foreground =
            super::style::effective_terminal_foreground(terminal_style, palette);
        apply_overlay_paint(&mut run, paint, palette, effective_foreground, selection);
    }
    apply_minimum_contrast(
        &mut run,
        terminal_style,
        paint,
        palette,
        selection,
        minimum_contrast,
    );
    if terminal_style.attributes.hidden {
        hide_text(&mut run);
    }
    run
}

/// 合并连续 ASCII cell 的同色样式 run，让 GPUI 一次 shape 长文本并按等宽列数布局。
///
/// @author kongweiguang
fn append_text_segment(
    batch: &mut TextBatch,
    segment: &super::overlay::CellTextSegment,
    text_style: &TextStyle,
    terminal_style: TerminalStyle,
    palette: &TerminalPalette,
    selection: TerminalSelectionStyle,
    minimum_contrast: f32,
) {
    let length = segment.byte_range.len();
    if batch.last_paint == Some(segment.paint) {
        if let Some(last) = batch.text_runs.last_mut() {
            last.len += length;
        }
    } else {
        batch.text_runs.push(text_run_for_segment(
            text_style,
            length,
            terminal_style,
            segment.paint,
            palette,
            selection,
            minimum_contrast,
        ));
        batch.last_paint = Some(segment.paint);
    }
    batch.byte_range.end = segment.byte_range.end;
    batch.columns.end = segment.column_range.end;
}

/// 结束连续 ASCII 批次并写入行局部坐标；整段覆盖 `run.text` 时零拷贝复用 `Arc<str>`。
///
/// @author kongweiguang
fn flush_ascii_batch_local(
    batch: Option<TextBatch>,
    run: &TerminalRun,
    grid: &TerminalPaintGrid<'_>,
    font_size: Pixels,
    shapes_performed: &mut u64,
    window: &mut Window,
    painted_runs: &mut Vec<LocalPaintedRun>,
) {
    let Some(batch) = batch else {
        return;
    };
    if batch.columns.end <= batch.columns.start {
        return;
    }
    let mut line = if batch.byte_range == (0..run.text.len()) {
        shape_cached_line_shared(
            window,
            SharedString::from(run.text.clone()),
            font_size,
            &batch.text_runs,
            Some(grid.cell_width),
        )
    } else {
        shape_cached_line(
            window,
            &run.text[batch.byte_range],
            font_size,
            &batch.text_runs,
            Some(grid.cell_width),
        )
    };
    *shapes_performed = shapes_performed.saturating_add(1);
    if grid.metrics.font_ligatures {
        align_ascii_ligatures(&mut line, grid.cell_width);
    }
    let cell_w = grid.cell_width.as_f32();
    painted_runs.push(LocalPaintedRun {
        origin_offset_x: cell_w * f32::from(batch.columns.start),
        origin_offset_y: 0.0,
        clip_left: cell_w * f32::from(batch.columns.start),
        clip_right: cell_w * f32::from(batch.columns.end),
        line,
        #[cfg(feature = "acceptance-metrics")]
        columns: batch.columns,
    });
}

/// 只为非默认或 inverse 后非透明背景绘制 rect；供单测直接核对逻辑列宽不随字形裁剪扩张。
///
/// @author kongweiguang
#[allow(dead_code, reason = "供字形裁剪回归测试校验逻辑列背景宽度")]
pub(crate) fn collect_terminal_background(
    run: &TerminalRun,
    viewport_row: u16,
    visible_columns: u16,
    grid: &TerminalPaintGrid<'_>,
    palette: &TerminalPalette,
    backgrounds: &mut Vec<(Bounds<Pixels>, Hsla)>,
) {
    if run.start_column >= visible_columns {
        return;
    }
    let inverse = run.style.attributes.inverse;
    let background = if inverse {
        run.style.foreground
    } else {
        run.style.background
    };
    if !inverse && background == TerminalColor::DefaultBackground {
        return;
    }
    let columns = run.start_column..run.end_column.min(visible_columns);
    if let Some(clip) = cell_clip(grid, viewport_row, columns) {
        backgrounds.push((clip, terminal_rgb(palette.resolve(background))));
    }
}

/// 依据同一帧网格补齐搜索和关键词背景；选区由连续轮廓单独绘制，供单测直接校验。
///
/// @author kongweiguang
#[allow(dead_code, reason = "供字形裁剪回归测试校验覆盖层背景宽度")]
pub(crate) fn collect_overlay_backgrounds(
    spans: &[CellOverlaySpan],
    row_origin: Point<Pixels>,
    grid: &TerminalPaintGrid<'_>,
    palette: &TerminalPalette,
    backgrounds: &mut Vec<(Bounds<Pixels>, Hsla)>,
) {
    let TerminalPaintGrid {
        canvas_bounds,
        cell_width,
        line_height,
        inset,
        ..
    } = *grid;
    let right_edge = canvas_bounds.origin.x + canvas_bounds.size.width - inset;
    let bottom_edge = canvas_bounds.origin.y + canvas_bounds.size.height - inset;
    let mut spans = spans.to_vec();
    spans.sort_by_key(|span| (span.kind, style_sort_key(span.style)));
    for span in spans {
        if span.kind == TerminalOverlayKind::Selection {
            continue;
        }
        let background = match span.style {
            Some(style) => style.background,
            None => highlight_colors(span.kind, palette).map(|(_, background)| background),
        };
        let Some(background) = background else {
            continue;
        };
        let x = row_origin.x + cell_width * usize::from(span.start_column);
        let right = (row_origin.x + cell_width * usize::from(span.end_column)).min(right_edge);
        let bottom = (row_origin.y + line_height).min(bottom_edge);
        if right <= x || bottom <= row_origin.y {
            continue;
        }
        backgrounds.push((
            gpui_kit::bounds(
                point(x, row_origin.y),
                size(right - x, bottom - row_origin.y),
            ),
            terminal_rgb(background),
        ));
    }
}

//! 终端画布持久 `RowLayoutCache`、scratch 复用与零分配覆盖层回归测试。
//!
//! 覆盖：稳态 100% 命中、单行变更精确失效、滚动 `Arc` 指针重定位、字体/调色板/选区/覆盖层
//! 失效、容量有界淘汰、Linux 原点相位校验、`*_into` 缓冲与旧 API 等价性以及 `TerminalPaneView`
//! 稳定身份与状态去重。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{FontWeight, SharedString, WindowAppearance, bounds, point, px, size};
use kerminal_application::preferences::{TerminalColorScheme, TerminalSettings, ThemeMode};
use kerminal_domain::identity::{PaneId, SessionId};
use kerminal_terminal::snapshot::{
    TerminalAttributes, TerminalColor, TerminalPalette, TerminalPoint, TerminalRgb, TerminalRow,
    TerminalRun, TerminalSelection, TerminalSelectionKind, TerminalStyle, TerminalTextCellSpan,
};

use super::overlay::{
    CellOverlaySpan, TerminalCellOverlay, TerminalOverlayKind, TerminalOverlayStyle, spans_for_row,
    spans_for_row_into, text_overlay_segments, text_overlay_segments_into,
};
use super::pane_view::TerminalPaneView;
use super::row_cache::{
    CachedRowLayout, CachedSelectionPaths, LocalPaintedRun, LocalRect, MetricsCacheKey,
    RowCacheEpoch, RowLayoutCache, SelectionPathStyle, TerminalCanvasScratch,
};
use super::selection_geometry::SelectionRowSpan;
use crate::terminal_metrics::TerminalMetrics;
use crate::theme::{terminal_palette_for_mode, terminal_selection_style};

/// 构造包含指定 ASCII 文本的单行快照，保留完整 `cell_spans` 以匹配真实引擎契约。
///
/// @author kongweiguang
fn make_row(viewport_row: u16, absolute_line: i64, text: &str) -> TerminalRow {
    let spans: Vec<TerminalTextCellSpan> = text
        .bytes()
        .enumerate()
        .map(|(index, _)| TerminalTextCellSpan {
            byte_range: index..index + 1,
            column_range: index as u16..index as u16 + 1,
        })
        .collect();
    TerminalRow {
        viewport_row,
        absolute_line,
        wrapped: false,
        runs: Arc::from([TerminalRun {
            start_column: 0,
            end_column: text.len() as u16,
            text: Arc::from(text),
            cell_spans: spans.into(),
            style: TerminalStyle {
                foreground: TerminalColor::DefaultForeground,
                background: TerminalColor::DefaultBackground,
                underline_color: None,
                attributes: TerminalAttributes::default(),
            },
            hyperlink: None,
        }]),
    }
}

/// 构造测试用缓存条目，无需原生字体系统即可验证查找、失效、滚动复用与淘汰边界。
///
/// @author kongweiguang
fn make_cached_entry(
    row: &TerminalRow,
    row_spans: Vec<CellOverlaySpan>,
    has_fitted_icon: bool,
    icon_origin_phase_bits: Option<(u32, u32)>,
) -> CachedRowLayout {
    CachedRowLayout {
        runs_arc: row.runs.clone(),
        row_spans,
        selection_span: None,
        terminal_backgrounds: vec![(
            LocalRect {
                x: 0.0,
                width: 80.0,
            },
            gpui_kit::black(),
        )],
        overlay_backgrounds: Vec::new(),
        painted_runs: vec![LocalPaintedRun {
            origin_offset_x: 0.0,
            origin_offset_y: 0.0,
            clip_left: 0.0,
            clip_right: 80.0,
            line: gpui_kit::ShapedLine::default(),
            #[cfg(feature = "acceptance-metrics")]
            columns: 0..10,
        }],
        has_fitted_icon,
        icon_origin_phase_bits,
        last_used_frame: 0,
    }
}

/// 生成稳定基准 `RowCacheEpoch`，供多场景复用并只替换单一失效维度。
///
/// @author kongweiguang
fn base_epoch(columns: u16, palette: TerminalPalette) -> RowCacheEpoch {
    let metrics = MetricsCacheKey {
        font_family: SharedString::from("monospace"),
        font_fallbacks: None,
        font_size_bits: 14.0_f32.to_bits(),
        line_height_bits: 20.0_f32.to_bits(),
        cell_width_bits: 8.0_f32.to_bits(),
        font_weight: kerminal_application::preferences::TerminalFontWeight::Normal,
        font_ligatures: true,
        minimum_contrast_bits: 1.0_f32.to_bits(),
        inset_bits: 12.0_f32.to_bits(),
        scale_factor_bits: 1.0_f32.to_bits(),
    };
    let selection_style = terminal_selection_style(&palette);
    RowCacheEpoch {
        metrics,
        palette,
        selection_style_rgb: (
            selection_style.background,
            selection_style.foreground_fallback,
        ),
        visible_columns: columns,
    }
}

/// 稳态帧下所有未变行通过 `viewport_row -> Arc::ptr_eq` 100% 命中，零未命中零重置。
///
/// @author kongweiguang
#[test]
fn row_cache_hits_steady_state_and_invalidates_only_dirty_row() {
    let palette = terminal_palette_for_mode(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        TerminalColorScheme::Kerminal,
    );
    let epoch = base_epoch(80, palette);
    let mut cache = RowLayoutCache::default();
    let rows: Vec<TerminalRow> = (0..40)
        .map(|index| {
            make_row(
                index,
                i64::from(index),
                &format!("line-{index:02}-steady-content"),
            )
        })
        .collect();

    cache.begin_frame(&epoch);
    for row in &rows {
        assert!(cache.lookup_row(row, &[], (0, 0)).is_none());
        cache.insert_row(
            row.viewport_row,
            40,
            make_cached_entry(row, Vec::new(), false, None),
        );
    }
    assert_eq!(cache.stats.row_misses, 40);
    assert_eq!(cache.stats.row_ptr_hits, 0);

    // 稳态帧：全部 40 行零未命中直接指针命中。
    cache.begin_frame(&epoch);
    for row in &rows {
        assert!(cache.lookup_row(row, &[], (0, 0)).is_some());
    }
    assert_eq!(cache.stats.row_ptr_hits, 40);
    assert_eq!(cache.stats.row_misses, 40);

    // 模拟单字符输入：只有第 17 行替换为新 Arc，其余 39 行继续指针命中。
    let mut next_rows = rows.clone();
    next_rows[17] = make_row(17, 17, "line-17-typed-character!");
    cache.begin_frame(&epoch);
    let mut misses_this_frame = 0usize;
    for row in &next_rows {
        if cache.lookup_row(row, &[], (0, 0)).is_none() {
            misses_this_frame += 1;
            cache.insert_row(
                row.viewport_row,
                40,
                make_cached_entry(row, Vec::new(), false, None),
            );
        }
    }
    assert_eq!(misses_this_frame, 1);
    assert_eq!(cache.stats.row_ptr_hits, 79);
}

/// 垂直滚动一行后，上移的 39 行通过 `Arc::as_ptr` 索引直接命中，仅新底行需要重建。
///
/// @author kongweiguang
#[test]
fn row_cache_reuses_scrolled_rows_by_arc_pointer() {
    let palette = terminal_palette_for_mode(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        TerminalColorScheme::Kerminal,
    );
    let epoch = base_epoch(80, palette);
    let mut cache = RowLayoutCache::default();
    let initial: Vec<TerminalRow> = (0..10)
        .map(|index| make_row(index, i64::from(index), &format!("scroll-row-{index:02}")))
        .collect();

    cache.begin_frame(&epoch);
    for row in &initial {
        assert!(cache.lookup_row(row, &[], (0, 0)).is_none());
        cache.insert_row(
            row.viewport_row,
            10,
            make_cached_entry(row, Vec::new(), false, None),
        );
    }

    // 整体上滚 1 行并保留原 `runs` Arc，仅底部出现新行。
    let mut scrolled: Vec<TerminalRow> = initial
        .iter()
        .skip(1)
        .enumerate()
        .map(|(new_row, old)| TerminalRow {
            viewport_row: new_row as u16,
            absolute_line: old.absolute_line,
            wrapped: old.wrapped,
            runs: old.runs.clone(),
        })
        .collect();
    scrolled.push(make_row(9, 10, "scroll-row-10-new"));

    cache.begin_frame(&epoch);
    let mut misses = 0usize;
    for row in &scrolled {
        if cache.lookup_row(row, &[], (0, 0)).is_none() {
            misses += 1;
            cache.insert_row(
                row.viewport_row,
                10,
                make_cached_entry(row, Vec::new(), false, None),
            );
        }
    }
    assert_eq!(misses, 1, "滚动 1 行时仅新进入视口的 1 行需要重塑");
    assert_eq!(cache.stats.row_ptr_hits, 9);
}

/// 字体度量、调色板或列数变化会立即重置 epoch；覆盖区间变化只失效对应单行。
///
/// @author kongweiguang
#[test]
fn row_cache_respects_epoch_overlay_and_content_fallback_invalidation() {
    let dark_palette = terminal_palette_for_mode(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        TerminalColorScheme::Kerminal,
    );
    let light_palette = terminal_palette_for_mode(
        WindowAppearance::Light,
        ThemeMode::Light,
        TerminalColorScheme::Kerminal,
    );
    let epoch = base_epoch(80, dark_palette);
    let mut cache = RowLayoutCache::default();
    let row = make_row(0, 0, "hello world");

    cache.begin_frame(&epoch);
    cache.insert_row(0, 24, make_cached_entry(&row, Vec::new(), false, None));

    // 不同 Arc 但内容字节一致：触发内容回退命中并升级强引用指针。
    let cloned_arc_row = make_row(0, 0, "hello world");
    cache.begin_frame(&epoch);
    assert!(cache.lookup_row(&cloned_arc_row, &[], (0, 0)).is_some());
    assert_eq!(cache.stats.row_content_hits, 1);
    cache.begin_frame(&epoch);
    assert!(cache.lookup_row(&cloned_arc_row, &[], (0, 0)).is_some());
    assert_eq!(
        cache.stats.row_ptr_hits, 1,
        "回退命中后应升级为下一帧 O(1) 指针命中"
    );

    // 同一行覆盖层改变必须失效。
    let overlay_span = vec![CellOverlaySpan {
        start_column: 0,
        end_column: 5,
        kind: TerminalOverlayKind::Search,
        style: None,
    }];
    cache.begin_frame(&epoch);
    assert!(
        cache
            .lookup_row(&cloned_arc_row, &overlay_span, (0, 0))
            .is_none()
    );

    // 调色板改变必须重置整个行缓存 epoch。
    let light_epoch = base_epoch(80, light_palette);
    cache.begin_frame(&light_epoch);
    assert_eq!(cache.live_entry_count(), 0);
    assert_eq!(cache.stats.epoch_resets, 2);

    // 含缩放 PUA 图标的行在原点相位变更时失效，普通行不受位移影响。
    let plain_row = make_row(1, 1, "plain");
    let icon_row = make_row(2, 2, "\u{f114}");
    cache.insert_row(
        1,
        24,
        make_cached_entry(&plain_row, Vec::new(), false, None),
    );
    cache.insert_row(
        2,
        24,
        make_cached_entry(&icon_row, Vec::new(), true, Some((100, 200))),
    );
    cache.begin_frame(&light_epoch);
    assert!(cache.lookup_row(&plain_row, &[], (999, 888)).is_some());
    assert!(cache.lookup_row(&icon_row, &[], (100, 200)).is_some());
    assert!(cache.lookup_row(&icon_row, &[], (101, 200)).is_none());
}

/// 连续大量新行流入时缓存规模严格受上限约束，不会随 scrollback 无界增长。
///
/// @author kongweiguang
#[test]
fn row_cache_eviction_keeps_entry_count_bounded() {
    let palette = terminal_palette_for_mode(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        TerminalColorScheme::Kerminal,
    );
    let epoch = base_epoch(80, palette);
    let mut cache = RowLayoutCache::default();

    for frame in 0..300u16 {
        cache.begin_frame(&epoch);
        let row = make_row(frame % 24, i64::from(frame), &format!("churn-{frame:04}"));
        assert!(cache.lookup_row(&row, &[], (0, 0)).is_none());
        cache.insert_row(
            row.viewport_row,
            24,
            make_cached_entry(&row, Vec::new(), false, None),
        );
    }

    assert!(
        cache.live_entry_count() <= 128,
        "缓存必须受 MIN_ROW_CACHE_ENTRIES(128) 上限约束，实际为 {}",
        cache.live_entry_count()
    );
}

/// `spans_for_row_into` 与 `text_overlay_segments_into` 复用缓冲后结果与原分配 API 完全一致。
///
/// @author kongweiguang
#[test]
fn reusable_overlay_helpers_match_allocating_api_and_keep_capacity() {
    let row = make_row(0, 5, "alpha界beta");
    let selection = TerminalSelection {
        start: TerminalPoint { line: 5, column: 2 },
        end: TerminalPoint { line: 5, column: 7 },
        kind: TerminalSelectionKind::Character,
    };
    let overlays = [TerminalCellOverlay {
        range: TerminalPoint { line: 5, column: 0 }..TerminalPoint { line: 5, column: 4 },
        kind: TerminalOverlayKind::Keyword,
        style: Some(TerminalOverlayStyle {
            foreground: None,
            background: Some(TerminalRgb::new(10, 20, 30)),
        }),
    }];
    let expected_spans = spans_for_row(&row, 16, Some(selection), &overlays);
    let mut scratch = TerminalCanvasScratch::default();
    spans_for_row_into(&row, 16, Some(selection), &overlays, &mut scratch.row_spans);
    assert_eq!(scratch.row_spans, expected_spans);

    let run = &row.runs[0];
    let expected_segments = text_overlay_segments(
        &run.text,
        &run.cell_spans,
        run.start_column,
        run.end_column,
        &expected_spans,
    );
    text_overlay_segments_into(
        &run.text,
        &run.cell_spans,
        run.start_column,
        run.end_column,
        &scratch.row_spans,
        &mut scratch.text_segments,
        &mut scratch.active_spans,
    );
    assert_eq!(scratch.text_segments, expected_segments);

    let cap_before = scratch.row_spans.capacity();
    scratch.clear();
    assert!(scratch.row_spans.is_empty());
    assert_eq!(scratch.row_spans.capacity(), cap_before);
}

/// 连续选区路径缓存命中判断覆盖区间、画布尺寸、字宽行高与颜色。
///
/// @author kongweiguang
#[test]
fn selection_path_cache_matches_only_exact_geometry_and_spans() {
    let mut cached = CachedSelectionPaths::default();
    let spans = [SelectionRowSpan {
        viewport_row: 1,
        start_column: 2,
        end_column: 10,
    }];
    let rect = bounds(point(px(0.0), px(0.0)), size(px(800.0), px(600.0)));
    let color = gpui_kit::rgb(0x336699).into();
    let style = SelectionPathStyle {
        bounds: rect,
        cell_width: px(8.0),
        line_height: px(18.0),
        inset: px(12.0),
        color,
    };
    let wider = SelectionPathStyle {
        cell_width: px(9.0),
        ..style
    };
    cached.update(&spans, style, Vec::new());

    assert!(cached.matches(&spans, style));
    assert!(!cached.matches(&spans, wider));
    assert!(!cached.matches(&[], style));
    cached.clear();
    assert!(!cached.matches(&spans, style));
}

/// `TerminalPaneView` 生成稳定元素 ID，并验证 `FontWeight` / `TerminalMetrics` 依赖完整可用。
///
/// @author kongweiguang
#[test]
fn terminal_pane_view_generates_stable_element_id() {
    let metrics = TerminalMetrics::from_settings(&TerminalSettings::default(), &[]);
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let view = TerminalPaneView::new(pane_id.clone(), session_id.clone(), None, metrics);
    let expected = format!("terminal-pane-{}-{}", pane_id.as_str(), session_id.as_str());
    assert_eq!(
        view.element_id(),
        gpui_kit::ElementId::Name(SharedString::from(expected))
    );
    assert!(view.snapshot().is_none());
    assert_eq!(view.last_cache_stats().shapes_performed, 0);
    let _ = FontWeight::NORMAL;
}

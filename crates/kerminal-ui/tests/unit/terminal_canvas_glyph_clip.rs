//! 单列非 ASCII 字形右侧溢出裁剪回归：真实引擎快照、run 边界与安全分支。
//!
//! @author kongweiguang

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{Bounds, bounds, point, px, size};
use kerminal_application::preferences::TerminalSettings;
use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    engine::{TerminalEngine, TerminalLimits},
    snapshot::{
        RenderSnapshot, RenderSnapshotRequest, TerminalAttributes, TerminalColor, TerminalPoint,
        TerminalRgb, TerminalRow, TerminalRun, TerminalSelection, TerminalSelectionKind,
        TerminalStyle, TerminalTextCellSpan,
    },
};

use super::overlay::{TerminalCellOverlay, TerminalOverlayKind, TerminalOverlayStyle};
use super::*;

const ICON_A: &str = "\u{f114}";
const ICON_B: &str = "\u{f017}";

/// 用真实终端引擎生成快照，确保空白、宽字尾列和 run 边界走与生产相同的解码路径。
///
/// @author kongweiguang
fn snapshot_with_output(output: &str, columns: u16) -> RenderSnapshot {
    let size = TerminalSize::new(columns, 2, 0, 0).expect("valid terminal size");
    let mut engine = TerminalEngine::new(SessionId::new(), size, TerminalLimits::default())
        .expect("bounded terminal engine");
    engine.process_output(output.as_bytes());
    engine.render_snapshot(RenderSnapshotRequest::default())
}

/// 读取指定 cell 列的真实文本 span，确认测试覆盖空白、宽字与组合簇分支。
///
/// @author kongweiguang
fn cell_text(row: &TerminalRow, column: u16) -> Option<&str> {
    row.runs.iter().find_map(|run| {
        run.cell_spans.iter().find_map(|span| {
            (span.column_range.start <= column && column < span.column_range.end)
                .then(|| &run.text[span.byte_range.clone()])
        })
    })
}

/// 构造与生产 `cell_clip` 同源的最小网格，避免重复几何脚手架遮盖裁剪规则断言。
///
/// @author kongweiguang
fn test_grid(metrics: &TerminalMetrics, columns: u16) -> TerminalPaintGrid<'_> {
    TerminalPaintGrid {
        canvas_bounds: bounds(
            point(px(0.0), px(0.0)),
            size(
                px(8.0) * f32::from(columns) + px(24.0),
                px(18.0) * 2.0 + px(24.0),
            ),
        ),
        metrics,
        cell_width: px(8.0),
        line_height: px(18.0),
        inset: px(12.0),
    }
}

/// 按单列字形调用生产裁剪判定，避免每个用例重复构造原始与可见列范围。
///
/// @author kongweiguang
fn clip_for(row: &TerminalRow, glyph: &str, column: u16, columns: u16) -> Range<u16> {
    let range = column..column.saturating_add(1);
    glyph_clip_columns(row, glyph, range.clone(), range, columns)
}

/// 单列图标只借用紧邻空白格；下一格有文字时停在图标右缘，ASCII 快路径不进入借用逻辑。
///
/// @author kongweiguang
#[test]
fn single_icon_borrows_one_blank_cell_without_covering_following_text() {
    let snapshot = snapshot_with_output(&format!("{ICON_A} x"), 8);
    let row = &snapshot.rows[0];
    assert_eq!(cell_text(row, 0), Some(ICON_A));
    assert_eq!(cell_text(row, 1), Some(" "));
    assert_eq!(cell_text(row, 2), Some("x"));

    let clip_columns = clip_for(row, ICON_A, 0, 8);
    assert_eq!(clip_columns, 0..2);
    assert_eq!(clip_for(row, "x", 2, 8), 2..3, "ASCII 不借用右侧格");

    let metrics = TerminalMetrics::from_settings(&TerminalSettings::default(), &[]);
    let grid = test_grid(&metrics, 8);
    let clip = cell_clip(&grid, 0, clip_columns).expect("visible clip");
    assert_eq!(
        clip.origin,
        metrics.cell_origin(grid.canvas_bounds.origin, 0, 0, grid.cell_width)
    );
    assert_eq!(
        clip.right(),
        metrics
            .cell_origin(grid.canvas_bounds.origin, 0, 2, grid.cell_width)
            .x
    );
    assert_eq!(clip.size.width, grid.cell_width * 2.0);
}

/// 相邻图标、ASCII、中文、组合字符和跨 run 样式都按真实占用判定，仅显式空格允许借用。
///
/// @author kongweiguang
#[test]
fn occupied_neighbors_and_run_boundaries_prevent_or_allow_overhang() {
    let icons = snapshot_with_output(&format!("{ICON_A}{ICON_B} "), 8);
    let row = &icons.rows[0];
    assert_eq!(cell_text(row, 0), Some(ICON_A));
    assert_eq!(cell_text(row, 1), Some(ICON_B));
    assert_eq!(clip_for(row, ICON_A, 0, 8), 0..1);
    assert_eq!(clip_for(row, ICON_B, 1, 8), 1..3);

    let ascii = snapshot_with_output(&format!("{ICON_A}x "), 8);
    assert_eq!(clip_for(&ascii.rows[0], ICON_A, 0, 8), 0..1);

    let wide = snapshot_with_output(&format!("{ICON_A}界 "), 8);
    let row = &wide.rows[0];
    assert_eq!(cell_text(row, 1), Some("界"));
    assert_eq!(clip_for(row, ICON_A, 0, 8), 0..1);
    assert_eq!(
        glyph_clip_columns(row, "界", 1..3, 1..3, 8),
        1..3,
        "宽字即使右邻为空也保持两列裁剪"
    );

    let combining = snapshot_with_output(&format!("{ICON_A} \u{301} "), 8);
    let row = &combining.rows[0];
    assert_eq!(cell_text(row, 1), Some(" \u{301}"));
    assert_eq!(clip_for(row, ICON_A, 0, 8), 0..1);

    let colored_blank = snapshot_with_output(&format!("\x1b[31m{ICON_A}\x1b[0m "), 8);
    let row = &colored_blank.rows[0];
    assert!(row.runs.len() >= 2, "颜色切换应形成独立 run");
    assert_eq!(clip_for(row, ICON_A, 0, 8), 0..2);

    let colored_text = snapshot_with_output(&format!("\x1b[31m{ICON_A}\x1b[0mx "), 8);
    let row = &colored_text.rows[0];
    assert!(row.runs.len() >= 2, "颜色切换应形成独立 run");
    assert_eq!(clip_for(row, ICON_A, 0, 8), 0..1);
}

/// 视口末列没有可确认右邻，缺失覆盖或宽字 spacer 不视为空白，扩展不越过可见列。
///
/// @author kongweiguang
#[test]
fn viewport_edge_and_unproven_blank_cells_stay_strict() {
    let last_column = snapshot_with_output(&format!("       {ICON_A}"), 8);
    let row = &last_column.rows[0];
    assert_eq!(cell_text(row, 7), Some(ICON_A));
    assert_eq!(clip_for(row, ICON_A, 7, 8), 7..8);

    let penultimate = snapshot_with_output(&format!("      {ICON_A} "), 8);
    let row = &penultimate.rows[0];
    assert_eq!(cell_text(row, 7), Some(" "));
    assert_eq!(clip_for(row, ICON_A, 6, 8), 6..8);
    assert_eq!(clip_for(row, ICON_A, 6, 7), 6..7);

    let metrics = TerminalMetrics::from_settings(&TerminalSettings::default(), &[]);
    let grid = test_grid(&metrics, 8);
    let clip = cell_clip(&grid, 0, 6..8).expect("capped viewport clip");
    assert_eq!(
        clip.right(),
        metrics
            .cell_origin(grid.canvas_bounds.origin, 0, 8, grid.cell_width)
            .x
    );

    let base_run = TerminalRun {
        start_column: 0,
        end_column: 1,
        text: Arc::from(ICON_A),
        cell_spans: Arc::from([TerminalTextCellSpan {
            byte_range: 0..ICON_A.len(),
            column_range: 0..1,
        }]),
        style: TerminalStyle {
            foreground: TerminalColor::DefaultForeground,
            background: TerminalColor::DefaultBackground,
            underline_color: None,
            attributes: TerminalAttributes::default(),
        },
        hyperlink: None,
    };
    let missing_neighbor = TerminalRow {
        viewport_row: 0,
        absolute_line: 0,
        wrapped: false,
        runs: Arc::from([base_run.clone()]),
    };
    assert_eq!(clip_for(&missing_neighbor, ICON_A, 0, 8), 0..1);
    assert!(!terminal_cell_is_blank(&missing_neighbor, 1));

    let spacer_neighbor = TerminalRow {
        runs: Arc::from([
            base_run.clone(),
            TerminalRun {
                start_column: 1,
                end_column: 2,
                text: Arc::from(""),
                cell_spans: Arc::from([]),
                style: base_run.style,
                hyperlink: None,
            },
        ]),
        ..missing_neighbor
    };
    assert_eq!(clip_for(&spacer_neighbor, ICON_A, 0, 8), 0..1);
    assert!(!terminal_cell_is_blank(&spacer_neighbor, 1));
}

/// 背景、选区与高亮仍严格按逻辑列绘制；字形裁剪放宽不扩张任何背景宽度。
///
/// @author kongweiguang
#[test]
fn backgrounds_selection_and_highlights_keep_logical_cell_width() {
    let snapshot = snapshot_with_output(&format!("\x1b[41m{ICON_A}\x1b[0m  "), 8);
    let row = &snapshot.rows[0];
    let metrics = TerminalMetrics::from_settings(&TerminalSettings::default(), &[]);
    let grid = test_grid(&metrics, 8);
    let origin = metrics.cell_origin(grid.canvas_bounds.origin, 0, 0, grid.cell_width);
    let mut terminal_backgrounds = Vec::new();
    collect_terminal_background(
        &row.runs[0],
        0,
        8,
        &grid,
        &snapshot.palette,
        &mut terminal_backgrounds,
    );
    assert_eq!(terminal_backgrounds.len(), 1);
    assert_eq!(terminal_backgrounds[0].0.origin, origin);
    assert_eq!(terminal_backgrounds[0].0.size.width, grid.cell_width);
    assert_eq!(
        terminal_backgrounds[0].0.right(),
        origin.x + grid.cell_width
    );

    let selection = TerminalSelection {
        start: TerminalPoint {
            line: row.absolute_line,
            column: 0,
        },
        end: TerminalPoint {
            line: row.absolute_line,
            column: 0,
        },
        kind: TerminalSelectionKind::Character,
    };
    let overlay = TerminalCellOverlay {
        range: TerminalPoint {
            line: row.absolute_line,
            column: 0,
        }..TerminalPoint {
            line: row.absolute_line,
            column: 1,
        },
        kind: TerminalOverlayKind::Keyword,
        style: Some(TerminalOverlayStyle {
            foreground: None,
            background: Some(TerminalRgb::new(200, 200, 0)),
        }),
    };
    let spans = spans_for_row(row, 8, Some(selection), &[overlay]);
    assert!(spans.iter().all(|span| span.end_column <= 1));
    assert!(
        spans
            .iter()
            .any(|span| span.kind == TerminalOverlayKind::Selection)
    );
    assert!(
        spans
            .iter()
            .any(|span| span.kind == TerminalOverlayKind::Keyword)
    );
    let mut overlay_backgrounds = Vec::new();
    collect_overlay_backgrounds(
        &spans,
        origin,
        &grid,
        &snapshot.palette,
        &mut overlay_backgrounds,
    );
    assert_eq!(overlay_backgrounds.len(), 1);
    assert_eq!(overlay_backgrounds[0].0.size.width, grid.cell_width);
    assert_eq!(overlay_backgrounds[0].0.right(), origin.x + grid.cell_width);
    assert_eq!(clip_for(row, ICON_A, 0, 8), 0..2);
}

/// 额外测量仅覆盖通用私用区单码位（含补充平面），Powerline 接缝段、多码位与普通字符均不参与。
///
/// @author kongweiguang
#[test]
fn private_use_gate_covers_supplementary_planes_and_excludes_powerline() {
    for glyph in ["\u{e000}", "\u{f114}", "\u{f0001}", "\u{10fffd}"] {
        assert!(is_private_use_icon(glyph), "expected PUA icon: {glyph:?}");
    }
    for glyph in [
        "",
        "A",
        "界",
        "\u{f114}\u{fe0f}",
        "\u{e0b0}",
        "\u{e0b2}",
        "\u{e0d7}",
        "\u{2500}",
    ] {
        assert!(!is_private_use_icon(glyph), "unexpected fit: {glyph:?}");
    }
}

/// 只有实际墨迹超出单元格才返回最小等比缩放；已装下、仅需平移与无效尺寸分支保持安全。
///
/// @author kongweiguang
#[test]
fn icon_fit_scale_uses_actual_ink_bounds_and_minimal_scale() {
    // 官方 Maple Mono NF 20px 下的 F114 墨迹框：宽 18.48px 高于 12px 单元格。
    let ink = Bounds {
        origin: point(px(0.0), px(6.92)),
        size: size(px(18.48), px(16.16)),
    };
    let scale = fit_icon_scale(ink, px(12.0), px(30.0)).expect("overflowing icon scales");
    assert!((scale - 12.0 / 18.48).abs() < 0.0001);
    let scaled_size = size(ink.size.width * scale, ink.size.height * scale);
    let target = fitted_icon_target(ink, scaled_size, px(12.0), px(30.0));
    assert_eq!(target.x, px(0.0));
    assert!((target.y.as_f32() - 9.7532).abs() < 0.001);

    let fits = Bounds {
        origin: point(px(3.8), px(7.52)),
        size: size(px(4.4), px(14.96)),
    };
    assert_eq!(fit_icon_scale(fits, px(12.0), px(30.0)), None);

    let tall = Bounds {
        origin: point(px(1.0), px(-2.0)),
        size: size(px(8.0), px(34.0)),
    };
    let tall_scale = fit_icon_scale(tall, px(12.0), px(30.0)).expect("tall icon scales");
    assert!((tall_scale - 30.0 / 34.0).abs() < 0.0001);
    let tall_target = fitted_icon_target(
        tall,
        size(tall.size.width * tall_scale, tall.size.height * tall_scale),
        px(12.0),
        px(30.0),
    );
    assert_eq!(tall_target.y, px(0.0));
    assert!(tall_target.x >= px(0.0) && tall_target.x + px(8.0) * tall_scale <= px(12.0));

    let shifted = Bounds {
        origin: point(px(-1.0), px(5.0)),
        size: size(px(8.0), px(10.0)),
    };
    let shifted_scale = fit_icon_scale(shifted, px(12.0), px(30.0)).expect("shifted icon aligns");
    assert_eq!(shifted_scale, 1.0);
    assert_eq!(
        fitted_icon_target(shifted, shifted.size, px(12.0), px(30.0)),
        point(px(0.0), px(5.0))
    );

    for invalid in [
        Bounds::default(),
        Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(f32::NAN), px(10.0)),
        },
    ] {
        assert_eq!(fit_icon_scale(invalid, px(12.0), px(30.0)), None);
    }
}

/// Linux 设备像素定位对 1×/1.5× 与分数格边界保留量化余量：放不下返回收缩比例，
/// 放得下时基线对齐整数设备像素并夹紧在格内安全区间。
///
/// @author kongweiguang
#[test]
fn linux_ink_placement_quantizes_to_device_pixels_with_margin() {
    let center = point(px(6.0), px(15.0));
    let too_wide = Bounds {
        origin: point(px(0.0), px(-1.0)),
        size: size(px(19.0), px(17.0)),
    };
    let ratio = place_linux_scaled_ink(
        too_wide,
        px(1.0).as_f32(),
        point(px(12.0), px(12.0)),
        px(12.0),
        px(30.0),
        center,
    )
    .expect_err("19px ink cannot fit a 12px cell");
    assert!((ratio - 12.0 / 19.0).abs() < 0.0001);

    let fitted = Bounds {
        origin: point(px(0.0), px(-1.0)),
        size: size(px(12.0), px(11.0)),
    };
    let (baseline_x, baseline_y, width_dev, height_dev) = place_linux_scaled_ink(
        fitted,
        1.0,
        point(px(12.0), px(12.0)),
        px(12.0),
        px(30.0),
        center,
    )
    .expect("12px ink fits 1x cell");
    assert_eq!(
        (baseline_x, baseline_y, width_dev, height_dev),
        (12, 32, 12, 11)
    );

    let (baseline_x, _, width_dev, _) = place_linux_scaled_ink(
        fitted,
        1.5,
        point(px(12.0), px(12.0)),
        px(12.0),
        px(30.0),
        center,
    )
    .expect("18 device px ink fits 1.5x cell");
    assert_eq!((baseline_x, width_dev), (18, 18));

    let fraction_ratio = place_linux_scaled_ink(
        fitted,
        1.5,
        point(px(12.2), px(12.0)),
        px(12.0),
        px(30.0),
        center,
    )
    .expect_err("fractional left edge leaves 17 safe device pixels");
    assert!((fraction_ratio - 17.0 / 18.0).abs() < 0.0001);
    let quantized = Bounds {
        origin: point(px(0.0), px(-1.0)),
        size: size(px(17.0 / 1.5), px(11.0)),
    };
    let (baseline_x, _, width_dev, _) = place_linux_scaled_ink(
        quantized,
        1.5,
        point(px(12.2), px(12.0)),
        px(12.0),
        px(30.0),
        center,
    )
    .expect("17 safe device pixels fit fractional cell");
    assert_eq!((baseline_x, width_dev), (19, 17));
}

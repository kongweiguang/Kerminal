//! Realistic conversion of Canvas sizes and the effectiveness of resize functionality were tested against various boundary conditions.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::snapshot::TerminalRow;
use std::sync::Arc;

/// Construct a simple viewport row in the sparse snapshot, verifying only the shared geometry without duplicating the terminal text mapping.
///
/// @author kongweiguang
fn viewport_row(viewport_row: u16) -> TerminalRow {
    TerminalRow {
        viewport_row,
        absolute_line: 90 + i64::from(viewport_row),
        wrapped: false,
        runs: Arc::from([]),
    }
}

/// Calculate the total number of cells using the snapshot, while retaining the actual available pixel area that is transmitted to PTY.
///
/// @author kongweiguang
#[test]
fn canvas_bounds_produce_the_drawable_terminal_grid() {
    let size = terminal_size_for_canvas_dimensions(640.0, 360.0, 8.0, 18.0, 12.0, 1.0)
        .expect("可见终端画布应产生有效网格");

    assert_eq!(size.columns(), 77);
    assert_eq!(size.rows(), 18);
    assert_eq!(size.pixel_width(), 616);
    assert_eq!(size.pixel_height(), 336);
}

/// For incomplete cells, round down to the nearest integer to avoid overflow in columns and rows caused by fractional amounts in split pane and font measurements.
///
/// @author kongweiguang
#[test]
fn partial_cells_are_excluded_from_the_grid() {
    let size = terminal_size_for_canvas_dimensions(644.0, 362.0, 8.5, 18.0, 12.0, 1.0)
        .expect("含完整 cell 的可见区域应有效");

    assert_eq!(size.columns(), 72);
    assert_eq!(size.rows(), 18);
    assert_eq!(size.pixel_width(), 620);
    assert_eq!(size.pixel_height(), 338);
}

/// Non-integer DPIs only scale the pixel area of PTY elements; the number of columns and rows remains determined by logical pixels and font metrics.
///
/// @author kongweiguang
#[test]
fn fractional_dpi_scales_drawable_pixels_without_changing_the_grid() {
    let size = terminal_size_for_canvas_dimensions(102.0, 62.0, 8.5, 18.0, 12.0, 1.25)
        .expect("非整数 DPI 下的完整逻辑 cell 应形成有效网格");

    assert_eq!(size.columns(), 9);
    assert_eq!(size.rows(), 2);
    assert_eq!(size.pixel_width(), 98);
    assert_eq!(size.pixel_height(), 48);
}

/// After being hidden or minimized, the canvas should not have its size reduced to less than one cell. Additionally, any still-running PTY processes should not have their size changed to 1×1.
///
/// @author kongweiguang
#[test]
fn hidden_or_too_small_canvas_does_not_request_resize() {
    assert_eq!(
        terminal_size_for_canvas_dimensions(23.0, 36.0, 8.0, 18.0, 12.0, 1.0),
        None
    );
    assert_eq!(
        terminal_size_for_canvas_dimensions(0.0, 360.0, 8.0, 18.0, 12.0, 1.0),
        None
    );
}

/// The layout results are not reliable. NaN and infinite values are not propagated to the PTY or domain dimension constructor.
///
/// @author kongweiguang
#[test]
fn invalid_layout_metrics_are_ignored() {
    for (width, height, cell, line, inset, scale_factor) in [
        (f32::NAN, 360.0, 8.0, 18.0, 12.0, 1.0),
        (640.0, f32::INFINITY, 8.0, 18.0, 12.0, 1.0),
        (640.0, 360.0, 0.0, 18.0, 12.0, 1.0),
        (640.0, 360.0, 8.0, 0.0, 12.0, 1.0),
        (640.0, 360.0, 8.0, 18.0, -1.0, 1.0),
        (640.0, 360.0, 8.0, 18.0, 12.0, f32::NAN),
        (640.0, 360.0, 8.0, 18.0, 12.0, f32::INFINITY),
        (640.0, 360.0, 8.0, 18.0, 12.0, 0.0),
        (640.0, 360.0, 8.0, 18.0, 12.0, -1.0),
    ] {
        assert_eq!(
            terminal_size_for_canvas_dimensions(width, height, cell, line, inset, scale_factor),
            None
        );
    }
}

/// The maximum window size is limited by the PTY u16 dimensions. Nevertheless, the domain boundaries still return the maximum permissible column and row sizes, along with the maximum pixel size that can be used.
///
/// @author kongweiguang
#[test]
fn oversized_canvas_is_clamped_to_pty_limits() {
    let size = terminal_size_for_canvas_dimensions(100_000.0, 100_000.0, 1.0, 1.0, 0.0, 2.0)
        .expect("超大窗口仍映射到协议允许的上界");

    assert_eq!(size.columns(), u16::MAX);
    assert_eq!(size.rows(), u16::MAX);
    assert_eq!(size.pixel_width(), u16::MAX);
    assert_eq!(size.pixel_height(), u16::MAX);
}

/// The mouse click uses the same cell_origin/point_to_cell transformation as IME. This transformation ensures that the coordinate entry does not split into multiple branches.
///
/// @author kongweiguang
#[test]
fn pointer_cell_inverse_matches_ime_cell_origin_and_clamps_at_grid_edges() {
    let settings = kerminal_application::preferences::TerminalSettings::default();
    let metrics = TerminalMetrics::from_settings(&settings, &[]);
    let origin = gpui_kit::point(gpui_kit::px(100.0), gpui_kit::px(50.0));
    let bounds = gpui_kit::bounds(
        origin,
        gpui_kit::size(gpui_kit::px(400.0), gpui_kit::px(200.0)),
    );
    let cell_width = gpui_kit::px(8.0);
    let rows = [viewport_row(0), viewport_row(1), viewport_row(2)];
    let ime_origin = metrics.cell_origin(origin, 1, 3, cell_width);

    assert_eq!(
        canvas_pointer_to_cell(&rows, 5, bounds, &metrics, ime_origin, cell_width,),
        Some(ViewportCell { row: 1, column: 3 })
    );
    assert_eq!(
        canvas_pointer_to_cell(
            &rows,
            5,
            bounds,
            &metrics,
            gpui_kit::point(gpui_kit::px(-100.0), gpui_kit::px(-100.0)),
            cell_width,
        ),
        Some(ViewportCell { row: 0, column: 0 })
    );
}

/// The horizontal half region of the pointer is defined by the left margin at row 0, and the right margin at the last row. The cells within this region are divided evenly along the middle line.
///
/// @author kongweiguang
#[test]
fn pointer_cell_and_side_maps_margins_midpoints_and_last_column_right_edge() {
    let settings = kerminal_application::preferences::TerminalSettings::default();
    let metrics = TerminalMetrics::from_settings(&settings, &[]);
    let origin = gpui_kit::point(gpui_kit::px(100.0), gpui_kit::px(50.0));
    let bounds = gpui_kit::bounds(
        origin,
        gpui_kit::size(gpui_kit::px(400.0), gpui_kit::px(200.0)),
    );
    let cell_width = gpui_kit::px(8.0);
    let rows = [viewport_row(0), viewport_row(1)];
    // The left boundary of the content is 100 + 12 = 112. Therefore, 5 columns are covered between 112 and 152. The y-coordinate at the center of row 0 is 50 + 12 + 4 = 66.
    let y = gpui_kit::px(66.0);
    let cases = [
        (40.0, 0, TerminalSelectionSide::Left),
        (106.0, 0, TerminalSelectionSide::Left),
        (112.0, 0, TerminalSelectionSide::Left),
        (115.9, 0, TerminalSelectionSide::Left),
        (116.0, 0, TerminalSelectionSide::Right),
        (119.9, 0, TerminalSelectionSide::Right),
        (120.0, 1, TerminalSelectionSide::Left),
        (144.0, 4, TerminalSelectionSide::Left),
        (147.9, 4, TerminalSelectionSide::Left),
        (148.0, 4, TerminalSelectionSide::Right),
        (152.0, 4, TerminalSelectionSide::Right),
        (300.0, 4, TerminalSelectionSide::Right),
    ];
    for (x, expected_col, expected_side) in cases {
        assert_eq!(
            canvas_pointer_to_cell_and_side(
                &rows,
                5,
                bounds,
                &metrics,
                gpui_kit::point(gpui_kit::px(x), y),
                cell_width,
            ),
            Some((
                ViewportCell {
                    row: 0,
                    column: expected_col,
                },
                expected_side,
            )),
            "x={x}"
        );
    }
}

/// For non-second-order powers, when cell_width/line_height and decimal coordinates are used, the
/// left/top margin, as well as the last column and row, can still be accurately determined. There
/// will be no loss of the selected area due to rounding errors caused by converting to f32 pixels.
/// Additionally, skipping the last row or column will not occur.
///
/// @author kongweiguang
#[test]
fn pointer_cell_and_side_survives_non_dyadic_metrics_and_fractional_origin() {
    let settings = kerminal_application::preferences::TerminalSettings::default();
    let metrics = TerminalMetrics::from_settings(&settings, &[]);
    let origin = gpui_kit::point(gpui_kit::px(250.3), gpui_kit::px(36.3));
    let bounds = gpui_kit::bounds(
        origin,
        gpui_kit::size(gpui_kit::px(900.0), gpui_kit::px(600.0)),
    );
    let rows: Vec<_> = (0..24).map(viewport_row).collect();
    let cell_width = gpui_kit::px(6.6);

    // 1) If the left/upper side of the decimal origin exceeds the boundary, it will not return None, as long as (origin + inset) – origin – inset < 0.
    assert_eq!(
        canvas_pointer_to_cell_and_side(
            &rows,
            100,
            bounds,
            &metrics,
            gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0)),
            cell_width,
        ),
        Some((
            ViewportCell { row: 0, column: 0 },
            TerminalSelectionSide::Left,
        ))
    );

    // 2) The last column (col=99) and the last row (row=23) can be accurately positioned within a column width of 6.6px and a row height of 18.9px, respectively.
    let last_col_right_x = origin.x.as_f32() + metrics.inset + 6.6 * 99.7;
    let last_row_y = origin.y.as_f32() + metrics.inset + metrics.line_height * 23.5;
    assert_eq!(
        canvas_pointer_to_cell_and_side(
            &rows,
            100,
            bounds,
            &metrics,
            gpui_kit::point(gpui_kit::px(last_col_right_x), gpui_kit::px(last_row_y)),
            cell_width,
        ),
        Some((
            ViewportCell {
                row: 23,
                column: 99,
            },
            TerminalSelectionSide::Right,
        ))
    );

    // 3) Even when dragging beyond the right-hand border, it still manages to accurately capture the last row and column. Right.
    assert_eq!(
        canvas_pointer_to_cell_and_side(
            &rows,
            100,
            bounds,
            &metrics,
            gpui_kit::point(gpui_kit::px(2000.0), gpui_kit::px(2000.0)),
            cell_width,
        ),
        Some((
            ViewportCell {
                row: 23,
                column: 99,
            },
            TerminalSelectionSide::Right,
        ))
    );
}

/// The scroll bar is scaled according to the overall historical data and the viewport size. The relationship between the bottom/top anchors and the direction of scrolling remains consistent.
///
/// @author kongweiguang
#[test]
fn scrollbar_geometry_maps_bottom_top_and_drag_offsets() {
    let bottom =
        terminal_scrollbar_geometry(10.0, 100.0, 25, 75, 0).expect("存在历史时应有可拖滚动条");
    let top =
        terminal_scrollbar_geometry(10.0, 100.0, 25, 75, 75).expect("存在历史时应有可拖滚动条");

    assert_eq!(bottom.thumb_height, 25.0);
    assert_eq!(bottom.thumb_top, 85.0);
    assert_eq!(top.thumb_top, 10.0);
    assert_eq!(scrollbar_drag_offset(0, -75.0, 75, 75.0), Some(75));
    assert_eq!(scrollbar_drag_offset(75, 75.0, 75, 75.0), Some(0));
    assert!(terminal_scrollbar_geometry(0.0, 100.0, 25, 0, 0).is_none());
    assert_eq!(scrollbar_drag_offset(0, f32::NAN, 75, 75.0), None);
}

/// Construct a resize request with a stable identity, ensuring that both the session generation and resource owner are involved in the comparison.
fn resize_request(binding: UiSessionBinding) -> CanvasResizeRequest {
    CanvasResizeRequest {
        binding,
        size: TerminalSize::new(100, 30, 800, 540).expect("测试尺寸有效"),
    }
}

/// The UI pane resizing request can only be executed when the entire session, pane, and connection generation remain consistent.
#[test]
fn resize_request_rejects_replaced_session_owner_or_generation() {
    let original = UiSessionBinding {
        session_id: SessionId::parse("session-a").expect("有效测试 id"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-a").expect("有效测试 id"),
            pane_id: PaneId::parse("pane-a").expect("有效测试 id"),
        },
        session_generation: 4,
    };
    let request = resize_request(original.clone());

    assert!(binding_matches_current(&request, &original));
    assert!(!binding_matches_current(
        &request,
        &UiSessionBinding {
            session_generation: 5,
            ..original.clone()
        }
    ));
    assert!(!binding_matches_current(
        &request,
        &UiSessionBinding {
            owner: SessionOwner::Ui {
                tab_id: TabId::parse("tab-a").expect("有效测试 id"),
                pane_id: PaneId::parse("pane-b").expect("有效测试 id"),
            },
            ..original.clone()
        }
    ));
    assert!(!binding_matches_current(
        &request,
        &UiSessionBinding {
            session_id: SessionId::parse("session-b").expect("有效测试 id"),
            ..original.clone()
        }
    ));
}

/// Agent Canvas uses the same binding verification, so it will not send the old dimensions to the new session when switching to the right rail.
#[test]
fn resize_request_preserves_agent_owner_identity() {
    let first = UiSessionBinding {
        session_id: SessionId::parse("session-agent-a").expect("有效测试 id"),
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::parse("agent-a").expect("有效测试 id"),
        },
        session_generation: 8,
    };
    let second = UiSessionBinding {
        session_id: SessionId::parse("session-agent-b").expect("有效测试 id"),
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::parse("agent-b").expect("有效测试 id"),
        },
        session_generation: 8,
    };
    let request = resize_request(first.clone());

    assert!(binding_matches_current(&request, &first));
    assert!(!binding_matches_current(&request, &second));
}

//! 真实 Canvas 尺寸换算与 resize 绑定失效边界测试。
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

/// 构造稀疏快照中的简单 viewport row，只验证共享几何而不重复终端文本映射。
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

/// 用尺寸快照计算完整 cell 数，并保留传给 PTY 的真实可用像素面积。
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

/// 不完整 cell 向下取整，避免分屏和字体度量的小数余量导致列行溢出。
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

/// 非整数 DPI 只缩放 PTY 像素面积；列行仍由逻辑像素和字体度量决定。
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

/// 隐藏或最小化后不足一个 cell 的画布不应把仍在运行的 PTY resize 到 1×1。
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

/// 不可信浮点布局结果不向 PTY 或领域尺寸构造器传播 NaN 和无穷值。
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

/// 极大窗口受 PTY u16 尺寸限制，领域边界仍返回最大合法列行和像素尺寸。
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

/// 鼠标 cell 命中与 IME 使用同一 cell_origin/point_to_cell inset 变换，不因坐标入口分叉。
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

/// 指针水平半区在左外边距夹为第 0 列 Left，末列右外夹为末列 Right，格内按中点切分。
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
    // 内容左边界 = 100 + 12 = 112，5 列覆盖 [112, 152)；行 0 中心 y = 50 + 12 + 4 = 66。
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

/// 非二次幂 cell_width/line_height 与小数 origin 下，左/上外边距、末列与末行仍能精准命中，
/// 不会因 f32 像素回夹舍入误差丢失选区或跳过最后一行/列。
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

    // 1) 小数 origin 左侧/上方越界不会因 (origin+inset)-origin-inset < 0 返回 None。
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

    // 2) 末列 (col=99) 与末行 (row=23) 在 6.6px 列宽与默认 18.9px 行高下可准确命中。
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

    // 3) 右下越界外拖仍准确夹到末行末列 Right。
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

/// 滚动条按总历史与 viewport 比例缩放，底部/顶部锚点和拖动反向关系保持一致。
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

/// 构造具有稳定身份的 resize 请求，确保会话代次和资源 owner 都参与相等判断。
fn resize_request(binding: UiSessionBinding) -> CanvasResizeRequest {
    CanvasResizeRequest {
        binding,
        size: TerminalSize::new(100, 30, 800, 540).expect("测试尺寸有效"),
    }
}

/// UI pane resize 请求只能在其完整会话、pane 和连接代次仍然一致时通过。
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

/// Agent Canvas 用同一绑定校验，不会因切换右栏 Agent 而把旧尺寸发给新会话。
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

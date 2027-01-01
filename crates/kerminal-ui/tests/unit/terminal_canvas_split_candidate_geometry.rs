//! The pure geometric gate candidate for split pane, regression, does not activate GPUI windows or terminal resources.
//!
//! @author kongweiguang

use kerminal_core::model::workspace::SplitDirection;

use super::{
    SPLIT_PROBE_RETRY_FRAME_LIMIT, SplitProbeRect, SplitResizerGeometrySnapshot,
    clear_split_probe_failure, should_request_split_probe_retry,
    should_request_split_probe_retry_for_bounds, split_candidate_geometry_failure,
};

/// The boolean adapter used for testing is reused during the production phase of the gate. It is not marked as “test-only” in crate::src.
///
/// @author kongweiguang
fn split_candidate_geometry_is_stable(
    canvas_bounds: SplitProbeRect,
    clip_bounds: SplitProbeRect,
    path: &[SplitResizerGeometrySnapshot],
) -> bool {
    split_candidate_geometry_failure(canvas_bounds, clip_bounds, path).is_none()
}

/// The limited retry budget is isolated by generation and layout, preventing the Root notify from infinitely refreshing frames or inheriting the old layout budget.
///
/// @author kongweiguang
#[test]
fn split_probe_retry_budget_is_bounded_per_layout_generation() {
    let operation_id = "unit-test-split-probe-retry-budget";
    let layout_generation = u64::MAX - 1;

    clear_split_probe_failure(operation_id, layout_generation);
    clear_split_probe_failure(operation_id, layout_generation + 1);
    for _ in 0..SPLIT_PROBE_RETRY_FRAME_LIMIT {
        assert!(should_request_split_probe_retry(
            operation_id,
            layout_generation
        ));
    }
    assert!(!should_request_split_probe_retry(
        operation_id,
        layout_generation
    ));
    assert!(should_request_split_probe_retry(
        operation_id,
        layout_generation + 1
    ));

    clear_split_probe_failure(operation_id, layout_generation);
    clear_split_probe_failure(operation_id, layout_generation + 1);
}

/// The real window/sidebar size changes will limit the reset of the retry budget. Sub-pixel jitter and continuous oscillations are still strictly constrained by upper limits.
///
/// @author kongweiguang
#[test]
fn split_probe_retry_budget_resets_boundedly_on_geometry_change() {
    let operation_id = "unit-test-split-probe-geometry-reset";
    let layout_generation = u64::MAX - 2;
    let initial = rect(0.0, 0.0, 400.0, 300.0);
    let subpixel = rect(0.0, 0.0, 400.5, 300.0);
    let resized = rect(0.0, 0.0, 320.0, 300.0);

    clear_split_probe_failure(operation_id, layout_generation);
    for _ in 0..SPLIT_PROBE_RETRY_FRAME_LIMIT {
        assert!(should_request_split_probe_retry_for_bounds(
            operation_id,
            layout_generation,
            Some(initial),
        ));
    }
    assert!(
        !should_request_split_probe_retry_for_bounds(
            operation_id,
            layout_generation,
            Some(subpixel),
        ),
        "亚像素抖动不应重置重试预算"
    );
    assert!(
        should_request_split_probe_retry_for_bounds(operation_id, layout_generation, Some(resized),),
        "真实几何变化应获得新一轮收敛预算"
    );

    // Even if the sizes continue to alternate between different values, retrying will still be necessary once the number of retries reaches zero.
    for step in 0..10u32 {
        let width = if step % 2 == 0 { 400.0 } else { 300.0 };
        let candidate = rect(0.0, 0.0, width, 300.0);
        while should_request_split_probe_retry_for_bounds(
            operation_id,
            layout_generation,
            Some(candidate),
        ) {}
    }
    assert!(!should_request_split_probe_retry_for_bounds(
        operation_id,
        layout_generation,
        Some(rect(0.0, 0.0, 500.0, 300.0)),
    ));
    clear_split_probe_failure(operation_id, layout_generation);
}

/// Create pure numerical rectangles to avoid relying on window or device states for geometric gate tests.
///
/// @author kongweiguang
fn rect(x: f64, y: f64, width: f64, height: f64) -> SplitProbeRect {
    SplitProbeRect {
        x,
        y,
        width,
        height,
    }
}

/// A complete single-layer horizontal split sample is generated, allowing for the replacement of only the relevant geometric fields in case of failures.
///
/// @author kongweiguang
fn horizontal_sample() -> SplitResizerGeometrySnapshot {
    SplitResizerGeometrySnapshot {
        split_id: "split-root".to_owned(),
        direction: SplitDirection::Horizontal,
        child_index: 1,
        group_bounds: Some(rect(0.0, 0.0, 200.0, 120.0)),
        container_extent: Some(200.0),
        child_bounds: vec![
            Some(rect(0.0, 0.0, 100.0, 120.0)),
            Some(rect(100.0, 0.0, 100.0, 120.0)),
        ],
        state_sizes: vec![100.0, 100.0],
    }
}

/// Rejecting one-time admission when there is a lack of path or group acknowledgment, allowing for re-sampling of the next frame.
///
/// @author kongweiguang
#[test]
fn missing_path_or_group_sample_is_not_admitted() {
    let canvas = rect(100.0, 0.0, 100.0, 120.0);
    let clip = rect(0.0, 0.0, 300.0, 300.0);
    assert!(!split_candidate_geometry_is_stable(canvas, clip, &[]));

    let mut sample = horizontal_sample();
    sample.group_bounds = None;
    assert!(!split_candidate_geometry_is_stable(canvas, clip, &[sample]));

    let mut zero_container = horizontal_sample();
    zero_container.container_extent = Some(0.0);
    assert!(!split_candidate_geometry_is_stable(
        canvas,
        clip,
        &[zero_container]
    ));
}

/// Old slot sizes that do not meet the minimum requirements defined by ResizableState will continue to wait.
///
/// @author kongweiguang
#[test]
fn stale_panel_extent_is_rejected() {
    let mut sample = horizontal_sample();
    sample.child_bounds[1] = Some(rect(100.0, 0.0, 94.0, 120.0));
    assert!(!split_candidate_geometry_is_stable(
        rect(100.0, 0.0, 94.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[sample],
    ));
}

/// Recursive candidates are only considered valid when the slots at each level of the hierarchy are continuous with those in the next level.
///
/// @author kongweiguang
#[test]
fn nested_ancestor_path_is_admitted_when_each_level_matches() {
    let root = SplitResizerGeometrySnapshot {
        split_id: "split-root".to_owned(),
        direction: SplitDirection::Horizontal,
        child_index: 1,
        group_bounds: Some(rect(0.0, 0.0, 300.0, 240.0)),
        container_extent: Some(300.0),
        child_bounds: vec![
            Some(rect(0.0, 0.0, 150.0, 240.0)),
            Some(rect(150.0, 0.0, 150.0, 240.0)),
        ],
        state_sizes: vec![150.0, 150.0],
    };
    let nested = SplitResizerGeometrySnapshot {
        split_id: "split-nested".to_owned(),
        direction: SplitDirection::Vertical,
        child_index: 1,
        group_bounds: Some(rect(150.0, 0.0, 150.0, 240.0)),
        container_extent: Some(240.0),
        child_bounds: vec![
            Some(rect(150.0, 0.0, 150.0, 120.0)),
            Some(rect(150.0, 120.0, 150.0, 120.0)),
        ],
        state_sizes: vec![120.0, 120.0],
    };

    assert!(split_candidate_geometry_is_stable(
        rect(150.0, 120.0, 150.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[root, nested],
    ));
}

/// In Windows high DPI layout, the sub-pixel boundary errors of multi-layer panes should not cause candidates to wait permanently.
///
/// @author kongweiguang
#[test]
fn nested_fractional_bounds_within_tolerance_are_admitted() {
    let root = SplitResizerGeometrySnapshot {
        split_id: "split-root".to_owned(),
        direction: SplitDirection::Horizontal,
        child_index: 1,
        group_bounds: Some(rect(0.0, 0.0, 300.0, 240.0)),
        container_extent: Some(300.0),
        child_bounds: vec![
            Some(rect(0.0, 0.0, 150.0, 240.0)),
            Some(rect(150.0, 0.0, 150.0, 240.0)),
        ],
        state_sizes: vec![150.0, 150.0],
    };
    let nested = SplitResizerGeometrySnapshot {
        split_id: "split-nested".to_owned(),
        direction: SplitDirection::Vertical,
        child_index: 1,
        group_bounds: Some(rect(150.5, 0.5, 149.0, 240.0)),
        container_extent: Some(240.0),
        child_bounds: vec![
            Some(rect(150.5, 0.5, 149.0, 120.0)),
            Some(rect(150.5, 120.5, 149.0, 120.0)),
        ],
        state_sizes: vec![120.0, 120.0],
    };

    assert!(split_candidate_geometry_is_stable(
        rect(150.5, 120.5, 149.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[root, nested],
    ));
}

/// Canvas grids that extend beyond the overflow clip in narrow containers should be rejected. This helps prevent issues where the terminal is activated using dimensions that have been cut off.
///
/// @author kongweiguang
#[test]
fn narrow_container_rejects_canvas_clipped_on_either_axis() {
    let mut sample = horizontal_sample();
    sample.group_bounds = Some(rect(0.0, 0.0, 150.0, 120.0));
    sample.container_extent = Some(150.0);
    sample.child_bounds = vec![
        Some(rect(0.0, 0.0, 100.0, 120.0)),
        Some(rect(100.0, 0.0, 100.0, 120.0)),
    ];
    sample.state_sizes = vec![72.0, 78.0];

    let canvas = rect(100.0, 0.0, 100.0, 120.0);
    assert!(!split_candidate_geometry_is_stable(
        canvas,
        rect(0.0, 0.0, 150.0, 120.0),
        std::slice::from_ref(&sample),
    ));
    assert!(!split_candidate_geometry_is_stable(
        canvas,
        rect(100.0, 0.0, 100.0, 60.0),
        &[sample],
    ));
}

/// When ResizableState is below the minimum threshold of the Kit, the system still accepts the entire visible Canvas grid, regardless of the actual 100px slot size.
///
/// @author kongweiguang
#[test]
fn small_state_accepts_canvas_when_its_full_grid_is_visible() {
    let mut sample = horizontal_sample();
    sample.group_bounds = Some(rect(0.0, 0.0, 150.0, 120.0));
    sample.container_extent = Some(150.0);
    sample.child_bounds = vec![
        Some(rect(0.0, 0.0, 100.0, 120.0)),
        Some(rect(100.0, 0.0, 100.0, 120.0)),
    ];
    sample.state_sizes = vec![72.0, 78.0];
    sample.child_index = 0;

    assert!(split_candidate_geometry_is_stable(
        rect(0.0, 0.0, 100.0, 120.0),
        rect(0.0, 0.0, 150.0, 120.0),
        &[sample],
    ));
}

/// When any of the ancestor direct ancestors is missing, the incomplete path will not be considered as part of the actual Canvas grid.
///
/// @author kongweiguang
#[test]
fn missing_child_slot_is_rejected() {
    let mut sample = horizontal_sample();
    sample.child_bounds[0] = None;
    assert!(!split_candidate_geometry_is_stable(
        rect(100.0, 0.0, 100.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[sample],
    ));
}

/// It only accepts those real Canvas bounds that fall within the specified range. The grid size is calculated based on the font type and DPI values, using existing sizing functions.
///
/// @author kongweiguang
#[test]
fn leaf_slot_bounds_and_canvas_grid_are_used() {
    let sample = horizontal_sample();
    let canvas = rect(100.0, 0.0, 100.0, 120.0);
    assert!(split_candidate_geometry_is_stable(
        canvas,
        rect(0.0, 0.0, 300.0, 300.0),
        std::slice::from_ref(&sample)
    ));
    assert!(!split_candidate_geometry_is_stable(
        rect(199.0, 0.0, 100.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[sample],
    ));
    assert!(split_candidate_geometry_is_stable(
        rect(100.5, 0.0, 100.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[horizontal_sample()],
    ));
    assert!(!split_candidate_geometry_is_stable(
        rect(101.25, 0.0, 100.0, 120.0),
        rect(0.0, 0.0, 300.0, 300.0),
        &[horizontal_sample()],
    ));

    let size = super::geometry::terminal_size_for_canvas_dimensions(
        canvas.width as f32,
        canvas.height as f32,
        8.0,
        16.0,
        2.0,
        1.5,
    )
    .expect("有效 Canvas bounds 可计算终端网格");
    assert_eq!(size.columns(), 12);
    assert_eq!(size.rows(), 7);
    assert_eq!(size.pixel_width(), 144);
    assert_eq!(size.pixel_height(), 174);
}

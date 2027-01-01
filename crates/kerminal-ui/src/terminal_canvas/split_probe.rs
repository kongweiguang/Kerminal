//! 终端恢复与分屏候选窗格的几何测量探针。
//!
//! 探针只负责在 GPUI 同帧 `prepaint` 后验证网格有效性与祖先 split 路径稳定性，
//! 并以有界失败计数过滤首帧布局收敛抖动，不持有终端会话资源。
//!
//! @author kongweiguang

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use gpui_kit::{App, Bounds, IntoElement, Pixels, WeakEntity, canvas, prelude::*};
use kerminal_domain::identity::{PaneId, TabId};
use kerminal_domain::workspace::SplitDirection;

use super::geometry::terminal_size_for_canvas;
use crate::features::workspace_panes::{
    SplitCandidateMeasurement, SplitCandidateProbeContext, SplitResizerAncestorProbe,
};
use crate::root::RootView;
use crate::terminal_metrics::TerminalMetrics;

const SPLIT_GEOMETRY_TOLERANCE: f64 = 1.0;
const RESIZABLE_PANEL_MINIMUM: f64 = 100.0;
const SPLIT_PROBE_FAILURE_REPEAT_THRESHOLD: u8 = 12;
const SPLIT_PROBE_FAILURE_CACHE_LIMIT: usize = 24;
pub(crate) const SPLIT_PROBE_RETRY_FRAME_LIMIT: u8 = 24;
/// 分屏期间发生真实窗口/侧栏尺寸变化时允许重置重试预算的最大次数，防止振荡无限重试。
const SPLIT_PROBE_RETRY_GEOMETRY_RESETS: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SplitProbeRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SplitResizerGeometrySnapshot {
    pub split_id: String,
    pub direction: SplitDirection,
    pub child_index: usize,
    pub group_bounds: Option<SplitProbeRect>,
    pub container_extent: Option<f64>,
    pub child_bounds: Vec<Option<SplitProbeRect>>,
    pub state_sizes: Vec<f64>,
}

/// 几何校验失败按门禁类别区分，避免 UI 把所有失败都归因于窗口过窄。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SplitCandidateGeometryFailure {
    EmptyPath,
    InvalidCanvas,
    CanvasOutsideClip,
    EmptySplitId,
    DuplicateSplitId,
    MissingGroupBounds,
    InvalidGroupBounds,
    NestedGroupOutsideParentSlot,
    InvalidContainerExtent,
    GroupExtentMismatch,
    InvalidChildCount,
    MissingChildBounds(usize),
    InvalidChildBounds(usize),
    InvalidChildStateSize(usize),
    ChildExtentMismatch(usize),
    MissingCandidateSlot,
    CanvasOutsideLeafSlot,
}

/// 测量诊断区分网格无效、祖先 prepaint 未完成与真实路径几何不匹配。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SplitCandidateProbeFailure {
    TerminalGridUnavailable,
    AncestorGeometryUnavailable,
    Geometry(SplitCandidateGeometryFailure),
    RootAdmission(&'static str),
}

#[derive(Clone, Copy)]
struct SplitProbeFailureRecord {
    failure: SplitCandidateProbeFailure,
    consecutive_frames: u8,
    scheduled_frames: u8,
    last_canvas_bounds: Option<SplitProbeRect>,
    geometry_resets: u8,
    reported: bool,
}

#[derive(Default)]
struct SplitProbeFailureCache {
    entries: HashMap<(String, u64), SplitProbeFailureRecord>,
    order: VecDeque<(String, u64)>,
}

static SPLIT_PROBE_FAILURE_CACHE: OnceLock<Mutex<SplitProbeFailureCache>> = OnceLock::new();

/// 用无输入行为的 Canvas 测量真实首帧网格；弱 Root 与恢复代次阻止迟到 prepaint 复活旧 pane。
/// 不以 `is_window_active()` 硬丢弃，避免窗口短暂失焦或自动化场景下永久卡在待恢复；
/// 最小化/零尺寸仍由 `terminal_size_for_canvas` 拒绝。
///
/// @author kongweiguang
pub(crate) fn workspace_restore_size_probe(
    root: WeakEntity<RootView>,
    tab_id: TabId,
    pane_id: PaneId,
    restore_generation: Option<u64>,
    metrics: TerminalMetrics,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let Some(size) = terminal_size_for_canvas(
                bounds,
                &metrics,
                metrics.cell_width(window),
                window.scale_factor(),
            ) else {
                return;
            };
            let root = root.clone();
            let tab_id = tab_id.clone();
            let pane_id = pane_id.clone();
            cx.defer(move |cx| {
                let _ = root.update(cx, |root, cx| {
                    root.handle_workspace_restore_size_measurement(
                        tab_id,
                        pane_id,
                        restore_generation,
                        size,
                        cx,
                    );
                });
            });
        },
        |_, _, _, _| {},
    )
    .size_full()
}

/// 只为 view-only CreatePane candidate 发出同帧几何回执；延迟到本帧 effect 尾读取祖先几何。
/// 不以 `is_window_active()` 硬丢弃测量：窗口短暂失焦或自动化点击期间仍可能具备合法几何，
/// 若提前 return 会静默遗漏回执且不触发重试，导致分屏永久停留在“正在校验分屏布局”。
/// 零尺寸、最小化或裁切异常统一由 `terminal_size_for_canvas` 与 `split_candidate_geometry_failure` 拦截。
///
/// @author kongweiguang
pub(crate) fn workspace_split_candidate_size_probe(
    root: WeakEntity<RootView>,
    probe: SplitCandidateProbeContext,
    metrics: TerminalMetrics,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let window_active = window.is_window_active();
            if !window_active {
                tracing::debug!(
                    target: "kerminal::split_measurement",
                    operation_id = %probe.preview.operation_id,
                    layout_generation = probe.layout_generation,
                    window_active,
                    "split candidate probe continuing measurement while window is inactive"
                );
            }
            let canvas_bounds = split_probe_rect_from_bounds(bounds);
            let clip_bounds = split_probe_rect_from_bounds(window.content_mask().bounds);
            let scale_factor = window.scale_factor();
            let cell_width = metrics.cell_width(window);
            let size = terminal_size_for_canvas(bounds, &metrics, cell_width, scale_factor);

            cx.defer(move |cx| {
                let Some(size) = size else {
                    let failure = SplitCandidateProbeFailure::TerminalGridUnavailable;
                    if should_log_split_probe_failure(
                        &probe.preview.operation_id,
                        probe.layout_generation,
                        failure,
                    ) {
                        tracing::warn!(
                            target: "kerminal::split_measurement",
                            operation_id = %probe.preview.operation_id,
                            layout_generation = probe.layout_generation,
                            reason = ?failure,
                            canvas = ?canvas_bounds,
                            clip = ?clip_bounds,
                            cell_width = %cell_width,
                            line_height = metrics.line_height,
                            inset = metrics.inset,
                            scale_factor,
                            "split candidate measurement was rejected repeatedly"
                        );
                    }
                    defer_split_probe_retry(
                        root,
                        &probe.preview.operation_id,
                        probe.layout_generation,
                        Some(canvas_bounds),
                        cx,
                    );
                    return;
                };

                let mut path = Vec::with_capacity(probe.ancestors.len());
                let mut unavailable_ancestor = None;
                for ancestor in &probe.ancestors {
                    if let Some(snapshot) = split_resizer_geometry_snapshot(ancestor, cx) {
                        path.push(snapshot);
                    } else {
                        unavailable_ancestor = Some(ancestor.split_id.clone());
                        break;
                    }
                }
                if let Some(split_id) = unavailable_ancestor {
                    let failure = SplitCandidateProbeFailure::AncestorGeometryUnavailable;
                    if should_log_split_probe_failure(
                        &probe.preview.operation_id,
                        probe.layout_generation,
                        failure,
                    ) {
                        tracing::warn!(
                            target: "kerminal::split_measurement",
                            operation_id = %probe.preview.operation_id,
                            layout_generation = probe.layout_generation,
                            reason = ?failure,
                            split_id,
                            canvas = ?canvas_bounds,
                            clip = ?clip_bounds,
                            ancestor_count = probe.ancestors.len(),
                            "split candidate measurement was rejected repeatedly"
                        );
                    }
                    defer_split_probe_retry(
                        root,
                        &probe.preview.operation_id,
                        probe.layout_generation,
                        Some(canvas_bounds),
                        cx,
                    );
                    return;
                }

                if let Some(geometry_failure) =
                    split_candidate_geometry_failure(canvas_bounds, clip_bounds, &path)
                {
                    let failure = SplitCandidateProbeFailure::Geometry(geometry_failure);
                    if should_log_split_probe_failure(
                        &probe.preview.operation_id,
                        probe.layout_generation,
                        failure,
                    ) {
                        tracing::warn!(
                            target: "kerminal::split_measurement",
                            operation_id = %probe.preview.operation_id,
                            layout_generation = probe.layout_generation,
                            reason = ?failure,
                            canvas = ?canvas_bounds,
                            clip = ?clip_bounds,
                            path = ?path,
                            "split candidate measurement was rejected repeatedly"
                        );
                    }
                    defer_split_probe_retry(
                        root,
                        &probe.preview.operation_id,
                        probe.layout_generation,
                        Some(canvas_bounds),
                        cx,
                    );
                    return;
                }

                let measurement = SplitCandidateMeasurement {
                    preview: probe.preview,
                    layout_generation: probe.layout_generation,
                    size,
                };
                let _ = root.update(cx, |root, cx| {
                    root.handle_workspace_split_size_measurement(measurement, cx);
                });
            });
        },
        |_, _, _, _| {},
    )
    .size_full()
}

/// 仅同一操作和布局代次连续拒绝 12 帧才记录一次诊断，过滤正常首帧布局收敛。
///
/// @author kongweiguang
fn should_log_split_probe_failure(
    operation_id: &str,
    layout_generation: u64,
    failure: SplitCandidateProbeFailure,
) -> bool {
    let cache = SPLIT_PROBE_FAILURE_CACHE.get_or_init(Default::default);
    let Ok(mut cache) = cache.lock() else {
        return true;
    };
    let key = (operation_id.to_owned(), layout_generation);
    if !cache.entries.contains_key(&key) {
        while cache.entries.len() >= SPLIT_PROBE_FAILURE_CACHE_LIMIT {
            let Some(expired) = cache.order.pop_front() else {
                break;
            };
            cache.entries.remove(&expired);
        }
        cache.order.push_back(key.clone());
        cache.entries.insert(
            key.clone(),
            SplitProbeFailureRecord {
                failure,
                consecutive_frames: 0,
                scheduled_frames: 0,
                last_canvas_bounds: None,
                geometry_resets: 0,
                reported: false,
            },
        );
    }
    let Some(record) = cache.entries.get_mut(&key) else {
        return false;
    };
    if record.failure != failure {
        record.failure = failure;
        record.consecutive_frames = 0;
    }
    record.consecutive_frames = record.consecutive_frames.saturating_add(1);
    if record.consecutive_frames >= SPLIT_PROBE_FAILURE_REPEAT_THRESHOLD && !record.reported {
        record.reported = true;
        true
    } else {
        false
    }
}

/// 几何恢复稳定后释放该候选的临时失败计数，避免长期保存已完成目标。
///
/// @author kongweiguang
pub(crate) fn clear_split_probe_failure(operation_id: &str, layout_generation: u64) {
    let cache = SPLIT_PROBE_FAILURE_CACHE.get_or_init(Default::default);
    let Ok(mut cache) = cache.lock() else {
        return;
    };
    let key = (operation_id.to_owned(), layout_generation);
    cache.entries.remove(&key);
    cache.order.retain(|candidate| candidate != &key);
}

/// Root 端拒绝已稳定几何时也复用同一有界计数，避免测量回调每帧刷日志。
///
/// @author kongweiguang
pub(crate) fn should_log_split_root_rejection(
    operation_id: &str,
    layout_generation: u64,
    stage: &'static str,
) -> bool {
    should_log_split_probe_failure(
        operation_id,
        layout_generation,
        SplitCandidateProbeFailure::RootAdmission(stage),
    )
}

/// 判断两个画布矩形是否存在超出布局容差的真实几何变化，用于区分窗口缩放与亚像素抖动。
///
/// @author kongweiguang
fn split_probe_rect_changed(previous: SplitProbeRect, current: SplitProbeRect) -> bool {
    (previous.x - current.x).abs() > SPLIT_GEOMETRY_TOLERANCE
        || (previous.y - current.y).abs() > SPLIT_GEOMETRY_TOLERANCE
        || (previous.width - current.width).abs() > SPLIT_GEOMETRY_TOLERANCE
        || (previous.height - current.height).abs() > SPLIT_GEOMETRY_TOLERANCE
}

/// 为候选的自然 GPUI prepaint 收敛请求有限重绘；超过预算后交给用户取消，避免常驻轮询。
///
/// @author kongweiguang
pub(crate) fn should_request_split_probe_retry(operation_id: &str, layout_generation: u64) -> bool {
    should_request_split_probe_retry_for_bounds(operation_id, layout_generation, None)
}

/// 当分屏期间画布真实几何发生显著变化（如窗口缩放/侧栏开合）时有界重置重试预算。
///
/// @author kongweiguang
pub(crate) fn should_request_split_probe_retry_for_bounds(
    operation_id: &str,
    layout_generation: u64,
    canvas_bounds: Option<SplitProbeRect>,
) -> bool {
    let cache = SPLIT_PROBE_FAILURE_CACHE.get_or_init(Default::default);
    let Ok(mut cache) = cache.lock() else {
        return false;
    };
    let key = (operation_id.to_owned(), layout_generation);
    if !cache.entries.contains_key(&key) {
        while cache.entries.len() >= SPLIT_PROBE_FAILURE_CACHE_LIMIT {
            let Some(expired) = cache.order.pop_front() else {
                break;
            };
            cache.entries.remove(&expired);
        }
        cache.order.push_back(key.clone());
        cache.entries.insert(
            key.clone(),
            SplitProbeFailureRecord {
                failure: SplitCandidateProbeFailure::RootAdmission("measurement_pending"),
                consecutive_frames: 0,
                scheduled_frames: 0,
                last_canvas_bounds: canvas_bounds,
                geometry_resets: 0,
                reported: false,
            },
        );
    }
    let Some(record) = cache.entries.get_mut(&key) else {
        return false;
    };
    if let Some(current) = canvas_bounds {
        match record.last_canvas_bounds {
            Some(previous)
                if split_probe_rect_changed(previous, current)
                    && record.geometry_resets < SPLIT_PROBE_RETRY_GEOMETRY_RESETS =>
            {
                record.last_canvas_bounds = Some(current);
                record.scheduled_frames = 0;
                record.geometry_resets = record.geometry_resets.saturating_add(1);
            }
            None => {
                record.last_canvas_bounds = Some(current);
            }
            _ => {}
        }
    }
    if record.scheduled_frames >= SPLIT_PROBE_RETRY_FRAME_LIMIT {
        return false;
    }
    record.scheduled_frames = record.scheduled_frames.saturating_add(1);
    true
}

/// 在拒绝采样后请求一次有限 Root 重绘，让 ResizableState 的 defer 可在新帧收敛。
///
/// @author kongweiguang
fn defer_split_probe_retry(
    root: WeakEntity<RootView>,
    operation_id: &str,
    layout_generation: u64,
    canvas_bounds: Option<SplitProbeRect>,
    cx: &mut App,
) {
    if !should_request_split_probe_retry_for_bounds(operation_id, layout_generation, canvas_bounds)
    {
        return;
    }
    cx.defer(move |cx| {
        let _ = root.update(cx, |_, cx| cx.notify());
    });
}

/// 将 Canvas 的真实 GPUI bounds 保留为无窗口依赖的几何值，供延迟门禁使用。
///
/// @author kongweiguang
fn split_probe_rect_from_bounds(bounds: Bounds<Pixels>) -> SplitProbeRect {
    SplitProbeRect {
        x: bounds.origin.x.to_f64(),
        y: bounds.origin.y.to_f64(),
        width: bounds.size.width.to_f64(),
        height: bounds.size.height.to_f64(),
    }
}

/// 在整帧 prepaint 后读取一个祖先的 group、所有直系 slot 和 Kit 状态快照。
///
/// @author kongweiguang
fn split_resizer_geometry_snapshot(
    ancestor: &SplitResizerAncestorProbe,
    cx: &App,
) -> Option<SplitResizerGeometrySnapshot> {
    let group_bounds = ancestor
        .group_bounds
        .try_borrow()
        .ok()?
        .as_ref()
        .copied()
        .map(split_probe_rect_from_bounds)?;
    let child_bounds = ancestor
        .child_bounds
        .try_borrow()
        .ok()?
        .iter()
        .map(|bounds| bounds.as_ref().copied().map(split_probe_rect_from_bounds))
        .collect();
    let state = ancestor.state.read(cx);

    Some(SplitResizerGeometrySnapshot {
        split_id: ancestor.split_id.clone(),
        direction: ancestor.direction,
        child_index: ancestor.child_index,
        group_bounds: Some(group_bounds),
        container_extent: Some(state.container_size().to_f64()),
        child_bounds,
        state_sizes: state.sizes().iter().map(|size| size.to_f64()).collect(),
    })
}

/// 按具体失败阶段区分不完整 prepaint、Resizer 未收敛和坐标越界，供有界诊断复用。
///
/// @author kongweiguang
pub(crate) fn split_candidate_geometry_failure(
    canvas_bounds: SplitProbeRect,
    clip_bounds: SplitProbeRect,
    path: &[SplitResizerGeometrySnapshot],
) -> Option<SplitCandidateGeometryFailure> {
    if path.is_empty() {
        return Some(SplitCandidateGeometryFailure::EmptyPath);
    }
    if !split_probe_rect_is_nonzero(canvas_bounds) {
        return Some(SplitCandidateGeometryFailure::InvalidCanvas);
    }
    if !split_probe_rect_contains(clip_bounds, canvas_bounds) {
        return Some(SplitCandidateGeometryFailure::CanvasOutsideClip);
    }

    let mut previous_child_slot = None;
    let mut seen_split_ids: Vec<&str> = Vec::with_capacity(path.len());
    for ancestor in path {
        if ancestor.split_id.is_empty() {
            return Some(SplitCandidateGeometryFailure::EmptySplitId);
        }
        if seen_split_ids.contains(&ancestor.split_id.as_str()) {
            return Some(SplitCandidateGeometryFailure::DuplicateSplitId);
        }
        seen_split_ids.push(ancestor.split_id.as_str());

        let Some(group_bounds) = ancestor.group_bounds else {
            return Some(SplitCandidateGeometryFailure::MissingGroupBounds);
        };
        let Some(container_extent) = ancestor.container_extent else {
            return Some(SplitCandidateGeometryFailure::InvalidContainerExtent);
        };
        if !split_probe_rect_is_nonzero(group_bounds) {
            return Some(SplitCandidateGeometryFailure::InvalidGroupBounds);
        }
        if let Some(parent_slot) = previous_child_slot
            && !split_probe_rect_contains(parent_slot, group_bounds)
        {
            return Some(SplitCandidateGeometryFailure::NestedGroupOutsideParentSlot);
        }

        let group_extent = split_probe_extent(group_bounds, &ancestor.direction);
        if !container_extent.is_finite() || container_extent <= 0.0 {
            return Some(SplitCandidateGeometryFailure::InvalidContainerExtent);
        }
        if (group_extent - container_extent).abs() > SPLIT_GEOMETRY_TOLERANCE {
            return Some(SplitCandidateGeometryFailure::GroupExtentMismatch);
        }
        if ancestor.child_bounds.len() < 2
            || ancestor.child_bounds.len() != ancestor.state_sizes.len()
            || ancestor.child_index >= ancestor.child_bounds.len()
        {
            return Some(SplitCandidateGeometryFailure::InvalidChildCount);
        }

        for (index, (child_bounds, state_size)) in ancestor
            .child_bounds
            .iter()
            .zip(&ancestor.state_sizes)
            .enumerate()
        {
            let Some(child_bounds) = child_bounds else {
                return Some(SplitCandidateGeometryFailure::MissingChildBounds(index));
            };
            let actual_extent = split_probe_extent(*child_bounds, &ancestor.direction);
            let expected_extent = (*state_size).max(RESIZABLE_PANEL_MINIMUM);
            if !split_probe_rect_is_nonzero(*child_bounds) {
                return Some(SplitCandidateGeometryFailure::InvalidChildBounds(index));
            }
            if !state_size.is_finite() || *state_size < 0.0 {
                return Some(SplitCandidateGeometryFailure::InvalidChildStateSize(index));
            }
            if (actual_extent - expected_extent).abs() > SPLIT_GEOMETRY_TOLERANCE {
                return Some(SplitCandidateGeometryFailure::ChildExtentMismatch(index));
            }
        }

        let Some(child_slot) = ancestor.child_bounds[ancestor.child_index] else {
            return Some(SplitCandidateGeometryFailure::MissingCandidateSlot);
        };
        previous_child_slot = Some(child_slot);
    }

    match previous_child_slot {
        Some(leaf_slot) if split_probe_rect_contains(leaf_slot, canvas_bounds) => None,
        Some(_) => Some(SplitCandidateGeometryFailure::CanvasOutsideLeafSlot),
        None => Some(SplitCandidateGeometryFailure::MissingCandidateSlot),
    }
}

/// 验证 bounds 的坐标和两个 extent 有限且均为正值。
///
/// @author kongweiguang
fn split_probe_rect_is_nonzero(bounds: SplitProbeRect) -> bool {
    let right = bounds.x + bounds.width;
    let bottom = bounds.y + bounds.height;
    bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
        && right.is_finite()
        && bottom.is_finite()
        && bounds.width > 0.0
        && bounds.height > 0.0
}

/// 返回按该 Resizable 方向分配的实际轴向尺寸。
///
/// @author kongweiguang
fn split_probe_extent(bounds: SplitProbeRect, direction: &SplitDirection) -> f64 {
    match direction {
        SplitDirection::Horizontal => bounds.width,
        SplitDirection::Vertical => bounds.height,
    }
}

/// 允许最多 1px 的布局舍入误差，避免嵌套 split 的亚像素边界积累永久拒绝候选。
///
/// @author kongweiguang
fn split_probe_rect_contains(parent: SplitProbeRect, child: SplitProbeRect) -> bool {
    if !split_probe_rect_is_nonzero(parent) || !split_probe_rect_is_nonzero(child) {
        return false;
    }

    parent.x - SPLIT_GEOMETRY_TOLERANCE <= child.x
        && parent.y - SPLIT_GEOMETRY_TOLERANCE <= child.y
        && child.x + child.width <= parent.x + parent.width + SPLIT_GEOMETRY_TOLERANCE
        && child.y + child.height <= parent.y + parent.height + SPLIT_GEOMETRY_TOLERANCE
}

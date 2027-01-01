//! 基于引擎不可变渲染快照与持久 `RowLayoutCache` 绘制原生终端内容。
//!
//! 自定义 `TerminalCanvasElement` 直接实现 GPUI `Element` 并以稳定的 session/pane `ElementId`
//! 在 `window.with_element_state` 中持久化行布局缓存、选区轮廓缓存、块光标反色字形缓存与
//! 复用 scratch 缓冲区：
//! - 稳态帧零文本塑形、零 `SharedString` 堆分配、零 `Vec::new`；
//! - 光标闪烁与视觉响铃在独立轻量覆盖层绘制，完全跳过行迭代；
//! - 单行变更仅重塑脏行，滚动按 `Arc<[TerminalRun]>` 指针复用未变行。
//! - 窗格卸载时 GPUI 自动回收 `ElementState`，零全局泄露。
//!
//! @author kongweiguang

mod enhancements;
mod external_files;
mod geometry;
mod glyph_fit;
mod interaction;
mod links;
mod overlay;
mod paint;
mod paint_overlay;
mod pane_view;
mod pointer;
mod pointer_autoscroll;
mod row_cache;
mod selection_geometry;
mod split_probe;
mod style;

pub(crate) use self::external_files::ExternalFileDropHandler;
pub(crate) use self::geometry::{
    CanvasResizeRequest, binding_matches_current, scrollbar_drag_offset, terminal_size_for_canvas,
};
pub(crate) use self::links::{
    TerminalLinkCandidateId, TerminalLinkDiscoveryCache, TerminalLinkSnapshot,
    TerminalLinkSnapshotIdentity, TerminalLinkSource,
};
#[cfg(test)]
use self::overlay::spans_for_row;
pub(crate) use self::overlay::{
    TerminalCellOverlay, TerminalOverlayKind, TerminalOverlayStyle, search_result_revision_matches,
};
pub(crate) use self::pane_view::TerminalPaneView;
pub(crate) use self::split_probe::{
    clear_split_probe_failure, should_log_split_root_rejection, should_request_split_probe_retry,
    workspace_restore_size_probe, workspace_split_candidate_size_probe,
};

#[cfg(test)]
use self::glyph_fit::{
    cell_clip, fit_icon_scale, fitted_icon_target, glyph_clip_columns, is_private_use_icon,
    place_linux_scaled_ink, terminal_cell_is_blank,
};
#[cfg(all(test, feature = "acceptance-metrics"))]
use self::paint::TerminalPaintEchoCandidate;
use self::paint::{PrepareFrameInput, paint_terminal_frame, prepare_terminal_frame};
#[cfg(test)]
use self::paint::{
    TerminalPaintGrid, collect_overlay_backgrounds, collect_terminal_background, shape_cached_line,
};
#[cfg(all(test, feature = "acceptance-metrics"))]
use self::paint::{echo_target_for_painted_columns, snapshot_cell_is_probe_character};
use self::pointer::{
    TerminalPointerContext, context_menu_should_attach, handle_mouse_down, handle_mouse_up,
    pointer_binding, pointer_cell,
};
#[cfg(test)]
use self::pointer::{
    mouse_down_should_focus_target, right_click_action, selection_edge_direction,
    selection_kind_for_gesture,
};
use self::pointer_autoscroll::handle_mouse_move;
use self::row_cache::TerminalCanvasPersistentState;
#[cfg(test)]
use self::split_probe::{
    SPLIT_PROBE_RETRY_FRAME_LIMIT, SplitProbeRect, SplitResizerGeometrySnapshot,
    split_candidate_geometry_failure,
};

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    AnyElement, App, Bounds, BoxShadow, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, ExternalPaths, FocusHandle, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, ScrollEvent, SharedString, Style, Window,
    component::menu::ContextMenuExt, div, prelude::*, px,
};
use kerminal_application::preferences::TerminalRightClickBehavior;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_terminal::input::InputModifiers;
use kerminal_terminal::snapshot::{MouseTrackingMode, RenderSnapshot, TerminalPoint};

use crate::features::terminal_tools::TerminalToolsView;
use crate::root::{
    RootView, pane_input::PaneTerminalInputHandler,
    terminal_context_menu::build_terminal_context_menu,
};
use crate::terminal_input_handler::TerminalImePreferenceHandler;
use crate::terminal_metrics::TerminalMetrics;
use crate::theme::ThemeTokens;

/// 同一帧的终端内容与显示参数一起转移；不复制快照或为分组额外分配绘制数据。
///
/// @author kongweiguang
pub(crate) struct TerminalCanvasFrame {
    pub(crate) view_binding: Option<UiSessionBinding>,
    pub(crate) snapshot: Option<RenderSnapshot>,
    pub(crate) ime_preview: Option<(String, Range<usize>)>,
    pub(crate) mac_option_is_meta: bool,
    pub(crate) metrics: TerminalMetrics,
    pub(crate) overlays: Arc<[TerminalCellOverlay]>,
    pub(crate) cursor_blink_phase_visible: bool,
    pub(crate) visual_bell_active: bool,
    pub(crate) quick_select_matches: Arc<[kerminal_terminal::QuickSelectMatch]>,
    pub(crate) quick_select_prefix: SharedString,
    pub(crate) copy_mode_cursor: Option<TerminalPoint>,
    pub(crate) on_external_files_dropped: Option<ExternalFileDropHandler>,
    pub(crate) theme: ThemeTokens,
}

/// 与 `TerminalCanvasFrame` 等价的零拷贝 `Arc` 快照帧，供 `TerminalPaneView` 高频重绘复用。
///
/// @author kongweiguang
pub(crate) struct TerminalSharedCanvasFrame {
    pub(crate) view_binding: Option<UiSessionBinding>,
    pub(crate) snapshot: Option<Arc<RenderSnapshot>>,
    pub(crate) ime_preview: Option<(String, Range<usize>)>,
    pub(crate) mac_option_is_meta: bool,
    pub(crate) metrics: TerminalMetrics,
    pub(crate) overlays: Arc<[TerminalCellOverlay]>,
    pub(crate) cursor_blink_phase_visible: bool,
    pub(crate) visual_bell_active: bool,
    pub(crate) quick_select_matches: Arc<[kerminal_terminal::QuickSelectMatch]>,
    pub(crate) quick_select_prefix: SharedString,
    pub(crate) copy_mode_cursor: Option<TerminalPoint>,
    pub(crate) on_external_files_dropped: Option<ExternalFileDropHandler>,
    pub(crate) theme: ThemeTokens,
}

/// 自定义终端画布元素：绕过 `canvas()` 的 `Box<dyn FnOnce>` 分配并直连 `ElementState` 缓存。
struct TerminalCanvasElement {
    element_id: ElementId,
    pointer_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    view_binding: Option<UiSessionBinding>,
    snapshot: Option<Arc<RenderSnapshot>>,
    ime_preview: Option<(String, Range<usize>)>,
    mac_option_is_meta: bool,
    metrics: TerminalMetrics,
    overlays: Arc<[TerminalCellOverlay]>,
    cursor_blink_phase_visible: bool,
    visual_bell_active: bool,
    quick_select_matches: Arc<[kerminal_terminal::QuickSelectMatch]>,
    quick_select_prefix: SharedString,
    copy_mode_cursor: Option<TerminalPoint>,
    theme: ThemeTokens,
    view: Entity<RootView>,
    input_handler: Option<Entity<PaneTerminalInputHandler>>,
    tools: Entity<TerminalToolsView>,
    focus_handle: FocusHandle,
}

impl Element for TerminalCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    /// 返回按会话绑定的稳定 ID，保证 GPUI 将 `RowLayoutCache` 精确绑定到对应窗格并在关闭后回收。
    ///
    /// @author kongweiguang
    fn id(&self) -> Option<ElementId> {
        Some(self.element_id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    /// 终端画布始终填满父容器，避免 auto 尺寸导致可见行数计算为零。
    ///
    /// @author kongweiguang
    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui_kit::relative(1.0).into();
        style.size.height = gpui_kit::relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    /// 在 `prepaint` 中更新行缓存与轻量覆盖层，并在尺寸不一致时延后提交会话 resize 请求。
    ///
    /// @author kongweiguang
    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.pointer_bounds.set(Some(bounds));
        let cell_width = self.metrics.cell_width(window);
        if let Some(snapshot) = self.snapshot.as_ref() {
            let handler_binding = self
                .input_handler
                .as_ref()
                .map(|input_handler| input_handler.read(cx).binding().clone());
            let binding = handler_binding.or_else(|| self.view_binding.clone());
            if let Some(binding) = binding
                && self
                    .view_binding
                    .as_ref()
                    .is_none_or(|view_binding| view_binding == &binding)
                && snapshot.session_id == binding.session_id
                && let Some(size) = terminal_size_for_canvas(
                    bounds,
                    &self.metrics,
                    cell_width,
                    window.scale_factor(),
                )
                && snapshot.size != size
            {
                let request = CanvasResizeRequest { binding, size };
                let view = self.view.downgrade();
                // prepaint 已拿到精确 bounds；defer 到绘制事务结束后再让 Root 入现有会话 FIFO。
                // 使用 WeakEntity 防止窗口或 Root 提前关闭时复活已销毁实体。
                cx.defer(move |cx| {
                    let _ = view.update(cx, |root, cx| {
                        root.handle_terminal_canvas_resize(request, cx);
                    });
                });
            }
        }

        let input = PrepareFrameInput {
            bounds,
            snapshot: self.snapshot.as_deref(),
            ime_preview: self.ime_preview.as_ref(),
            metrics: &self.metrics,
            overlays: &self.overlays,
            cursor_blink_phase_visible: self.cursor_blink_phase_visible,
            visual_bell_active: self.visual_bell_active,
            quick_select_matches: &self.quick_select_matches,
            quick_select_prefix: self.quick_select_prefix.as_ref(),
            copy_mode_cursor: self.copy_mode_cursor,
            scroll_chrome_enabled: self.view_binding.is_some(),
            theme: self.theme,
            #[cfg(feature = "acceptance-metrics")]
            echo_binding: self.view_binding.as_ref(),
        };

        if let Some(global_id) = id {
            window.with_element_state::<TerminalCanvasPersistentState, _>(
                global_id,
                |existing, window| {
                    let mut state = existing.unwrap_or_default();
                    prepare_terminal_frame(&mut state, input, window);
                    ((), state)
                },
            );
        }
    }

    /// 注册 IME 输入处理器、直接借用持久状态绘制画面，并挂接拖选 Capture 监听以防手势卡死。
    ///
    /// @author kongweiguang
    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(input_handler) = self.input_handler.as_ref() {
            window.handle_input(
                &self.focus_handle,
                TerminalImePreferenceHandler::new(
                    ElementInputHandler::new(bounds, input_handler.clone()),
                    self.mac_option_is_meta,
                ),
                cx,
            );
        }
        if let Some(global_id) = id {
            #[cfg(feature = "acceptance-metrics")]
            let echo_binding = self.view_binding.as_ref();
            #[cfg(feature = "acceptance-metrics")]
            let echo_snapshot = self.snapshot.as_deref();
            window.with_element_state::<TerminalCanvasPersistentState, _>(
                global_id,
                |existing, window| {
                    let mut state = existing.unwrap_or_default();
                    paint_terminal_frame(
                        bounds,
                        &mut state,
                        self.theme,
                        #[cfg(feature = "acceptance-metrics")]
                        echo_binding,
                        #[cfg(feature = "acceptance-metrics")]
                        echo_snapshot,
                        window,
                        cx,
                    );
                    ((), state)
                },
            );
        }

        let drag_move_snapshot = self.snapshot.clone();
        let drag_move_view_binding = self.view_binding.clone();
        let drag_move_bounds = self.pointer_bounds.clone();
        let drag_move_metrics = self.metrics.clone();
        let drag_move_tools = self.tools.clone();
        let drag_move_input_handler = self.input_handler.clone();
        let drag_move_view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if !phase.capture() {
                return;
            }
            let pointer = TerminalPointerContext {
                view_binding: drag_move_view_binding.as_ref(),
                snapshot: drag_move_snapshot.as_deref(),
                bounds: &drag_move_bounds,
                metrics: &drag_move_metrics,
                input_handler: drag_move_input_handler.as_ref(),
            };
            let Some(binding) = pointer_binding(&pointer, cx) else {
                return;
            };
            let active_drag = {
                let tools_state = drag_move_tools.read(cx);
                tools_state
                    .active_canvas_selection_gesture(&binding)
                    .is_some()
                    || tools_state.has_active_scrollbar_drag(&binding)
            };
            if !active_drag {
                return;
            }
            handle_mouse_move(
                &pointer,
                &drag_move_tools,
                &drag_move_view,
                event,
                window,
                cx,
            );
        });
        let drag_up_snapshot = self.snapshot.take();
        let drag_up_view_binding = self.view_binding.take();
        let drag_up_bounds = self.pointer_bounds.clone();
        let drag_up_metrics = self.metrics.clone();
        let drag_up_tools = self.tools.clone();
        let drag_up_input_handler = self.input_handler.take();
        let drag_up_view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if !phase.capture() || event.button != MouseButton::Left {
                return;
            }
            let pointer = TerminalPointerContext {
                view_binding: drag_up_view_binding.as_ref(),
                snapshot: drag_up_snapshot.as_deref(),
                bounds: &drag_up_bounds,
                metrics: &drag_up_metrics,
                input_handler: drag_up_input_handler.as_ref(),
            };
            let Some(binding) = pointer_binding(&pointer, cx) else {
                return;
            };
            let active_drag = {
                let tools_state = drag_up_tools.read(cx);
                tools_state
                    .active_canvas_selection_gesture(&binding)
                    .is_some()
                    || tools_state.has_active_scrollbar_drag(&binding)
            };
            if !active_drag {
                return;
            }
            handle_mouse_up(&pointer, &drag_up_tools, &drag_up_view, event, window, cx);
        });
    }
}

/// 构造终端画布的稳定元素 ID；优先包含 owner 与会话代次以避免重连复用陈旧行缓存。
///
/// @author kongweiguang
fn canvas_element_id(
    view_binding: Option<&UiSessionBinding>,
    snapshot: Option<&RenderSnapshot>,
) -> ElementId {
    if let Some(binding) = view_binding {
        ElementId::Name(SharedString::from(format!(
            "terminal-canvas-{}-{}",
            binding.session_id.as_str(),
            binding.session_generation
        )))
    } else if let Some(snapshot) = snapshot {
        ElementId::Name(SharedString::from(format!(
            "terminal-canvas-ro-{}",
            snapshot.session_id.as_str()
        )))
    } else {
        ElementId::Name(SharedString::from("terminal-canvas-empty"))
    }
}

/// 按快照中的 cell 绘制终端，并用固定输入绑定处理鼠标策略以避免跨会话重定向。
///
/// 保持与 `RootView` 现有调用点 100% 签名兼容；内部通过自定义 `TerminalCanvasElement`
/// 持久化 `RowLayoutCache` 与 scratch 缓冲，实现稳态零塑形、零行级堆分配与闪烁帧跳过行循环。
///
/// @author kongweiguang
pub(crate) fn terminal_canvas(
    frame: TerminalCanvasFrame,
    view: Entity<RootView>,
    input_handler: Option<Entity<PaneTerminalInputHandler>>,
    tools: Entity<TerminalToolsView>,
    focus_handle: FocusHandle,
    right_click_behavior: TerminalRightClickBehavior,
) -> impl IntoElement {
    let TerminalCanvasFrame {
        view_binding,
        snapshot,
        ime_preview,
        mac_option_is_meta,
        metrics,
        overlays,
        cursor_blink_phase_visible,
        visual_bell_active,
        quick_select_matches,
        quick_select_prefix,
        copy_mode_cursor,
        on_external_files_dropped,
        theme,
    } = frame;
    terminal_canvas_shared(
        TerminalSharedCanvasFrame {
            view_binding,
            snapshot: snapshot.map(Arc::new),
            ime_preview,
            mac_option_is_meta,
            metrics,
            overlays,
            cursor_blink_phase_visible,
            visual_bell_active,
            quick_select_matches,
            quick_select_prefix,
            copy_mode_cursor,
            on_external_files_dropped,
            theme,
        },
        view,
        input_handler,
        tools,
        focus_handle,
        right_click_behavior,
    )
}

/// 零拷贝 `Arc<RenderSnapshot>` 入口，供 `TerminalPaneView` 在单窗格更新与闪烁周期零克隆重绘。
///
/// @author kongweiguang
pub(crate) fn terminal_canvas_shared(
    frame: TerminalSharedCanvasFrame,
    view: Entity<RootView>,
    input_handler: Option<Entity<PaneTerminalInputHandler>>,
    tools: Entity<TerminalToolsView>,
    focus_handle: FocusHandle,
    right_click_behavior: TerminalRightClickBehavior,
) -> impl IntoElement {
    let TerminalSharedCanvasFrame {
        view_binding,
        snapshot,
        ime_preview,
        mac_option_is_meta,
        metrics,
        overlays,
        cursor_blink_phase_visible,
        visual_bell_active,
        quick_select_matches,
        quick_select_prefix,
        copy_mode_cursor,
        on_external_files_dropped,
        theme,
    } = frame;
    let pointer_bounds = Rc::new(Cell::new(None::<Bounds<Pixels>>));
    let element_id = canvas_element_id(view_binding.as_ref(), snapshot.as_deref());
    let canvas = TerminalCanvasElement {
        element_id,
        pointer_bounds: pointer_bounds.clone(),
        view_binding: view_binding.clone(),
        snapshot: snapshot.clone(),
        ime_preview,
        mac_option_is_meta,
        metrics: metrics.clone(),
        overlays,
        cursor_blink_phase_visible,
        visual_bell_active,
        quick_select_matches,
        quick_select_prefix,
        copy_mode_cursor,
        theme,
        view: view.clone(),
        input_handler: input_handler.clone(),
        tools: tools.clone(),
        focus_handle,
    };

    let down_snapshot = snapshot.clone();
    let down_view_binding = view_binding.clone();
    let down_bounds = pointer_bounds.clone();
    let down_metrics = metrics.clone();
    let down_tools = tools.clone();
    let down_input_handler = input_handler.clone();
    let down_view = view.clone();
    let drop_view = view.clone();
    let drop_binding = view_binding.clone();
    let drop_session_id = snapshot
        .as_ref()
        .map(|snapshot| snapshot.session_id.clone());
    let drop_input_handler = input_handler.clone();
    let drop_tools = tools.clone();
    let text_selection_cursor = snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.modes.mouse_tracking == MouseTrackingMode::None);
    let mut element = div()
        .size_full()
        .when(text_selection_cursor, |element| {
            element.cursor(CursorStyle::IBeam)
        })
        .drag_over::<ExternalPaths>(move |style, paths, _, _| {
            if paths.paths().is_empty() {
                style
            } else {
                style.shadow(vec![
                    BoxShadow::new(px(0.0), px(0.0), theme.accent)
                        .spread_radius(px(1.0))
                        .inset(),
                ])
            }
        })
        .on_drop::<ExternalPaths>(move |paths, window, cx| {
            if paths.paths().is_empty() {
                return;
            }
            let result = match (on_external_files_dropped.as_ref(), drop_binding.as_ref()) {
                (Some(handler), Some(binding))
                    if drop_session_id.as_ref() == Some(&binding.session_id) =>
                {
                    match handler {
                        ExternalFileDropHandler::Local(dialect) => drop_input_handler
                            .as_ref()
                            .ok_or(external_files::ExternalFileDropError::Unavailable)
                            .and_then(|input| {
                                let focused = drop_view.update(cx, |root, cx| {
                                    root.focus_terminal_canvas_target(
                                        binding,
                                        input.clone(),
                                        drop_tools.clone(),
                                        window,
                                        cx,
                                    )
                                });
                                if !focused {
                                    return Err(external_files::ExternalFileDropError::Unavailable);
                                }
                                external_files::paste_external_files(
                                    paths, *dialect, binding, input, cx,
                                )
                            }),
                        ExternalFileDropHandler::Remote(callback) => {
                            callback(paths, binding, window, cx);
                            Ok(())
                        }
                    }
                }
                _ => Err(external_files::ExternalFileDropError::Unavailable),
            };
            if let Err(error) = result {
                drop_view.update(cx, |root, cx| root.report_host_status(error.message(), cx));
            }
            cx.stop_propagation();
        })
        .on_any_mouse_down(move |event, window, cx| {
            handle_mouse_down(
                &TerminalPointerContext {
                    view_binding: down_view_binding.as_ref(),
                    snapshot: down_snapshot.as_deref(),
                    bounds: &down_bounds,
                    metrics: &down_metrics,
                    input_handler: down_input_handler.as_ref(),
                },
                &down_tools,
                &down_view,
                right_click_behavior,
                event,
                window,
                cx,
            );
        });

    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
        let up_snapshot = snapshot.clone();
        let up_view_binding = view_binding.clone();
        let up_bounds = pointer_bounds.clone();
        let up_metrics = metrics.clone();
        let up_tools = tools.clone();
        let up_input_handler = input_handler.clone();
        let up_view = view.clone();
        element = element.on_mouse_up(button, move |event, window, cx| {
            handle_mouse_up(
                &TerminalPointerContext {
                    view_binding: up_view_binding.as_ref(),
                    snapshot: up_snapshot.as_deref(),
                    bounds: &up_bounds,
                    metrics: &up_metrics,
                    input_handler: up_input_handler.as_ref(),
                },
                &up_tools,
                &up_view,
                event,
                window,
                cx,
            );
        });

        let up_snapshot = snapshot.clone();
        let up_view_binding = view_binding.clone();
        let up_bounds = pointer_bounds.clone();
        let up_metrics = metrics.clone();
        let up_tools = tools.clone();
        let up_input_handler = input_handler.clone();
        let up_view = view.clone();
        element = element.on_mouse_up_out(button, move |event, window, cx| {
            handle_mouse_up(
                &TerminalPointerContext {
                    view_binding: up_view_binding.as_ref(),
                    snapshot: up_snapshot.as_deref(),
                    bounds: &up_bounds,
                    metrics: &up_metrics,
                    input_handler: up_input_handler.as_ref(),
                },
                &up_tools,
                &up_view,
                event,
                window,
                cx,
            );
        });
    }

    let wheel_snapshot = snapshot.clone();
    let wheel_bounds = pointer_bounds.clone();
    let wheel_metrics = metrics.clone();
    let wheel_input_handler = input_handler.clone();
    let wheel_view_binding = view_binding.clone();
    let wheel_view = view.clone();
    element = element.on_scroll(move |event: &ScrollEvent, window, cx| {
        #[cfg(feature = "acceptance-metrics")]
        crate::acceptance_metrics::terminal_echo_probe_registry()
            .record_canvas_wheel_callback(event.touch_phase, &event.delta);

        let (Some(snapshot), Some(bounds)) = (wheel_snapshot.as_ref(), wheel_bounds.get()) else {
            return;
        };
        let binding = wheel_view_binding.as_ref().or_else(|| {
            wheel_input_handler
                .as_ref()
                .map(|handler| handler.read(cx).binding())
        });
        let Some(binding) = binding.cloned() else {
            return;
        };
        let cell = pointer_cell(
            snapshot,
            bounds,
            &wheel_metrics,
            event.position,
            wheel_metrics.cell_width(window),
        )
        .map(|cell| (cell.column, cell.row));
        let request = crate::root::terminal_wheel::TerminalWheelRequest {
            binding,
            snapshot_session_id: snapshot.session_id.clone(),
            snapshot_size: snapshot.size,
            delta: event.delta,
            phase: event.touch_phase,
            line_height: px(wheel_metrics.line_height),
            shift: event.modifiers.shift,
            modifiers: InputModifiers {
                shift: event.modifiers.shift,
                alt: event.modifiers.alt,
                control: event.modifiers.control,
                super_key: event.modifiers.platform,
            },
            mouse_tracking: snapshot.modes.mouse_tracking,
            alternate_screen: snapshot.modes.alternate_screen,
            alternate_scroll: snapshot.modes.alternate_scroll,
            application_cursor: snapshot.modes.application_cursor,
            screen_epoch: snapshot.modes.screen_epoch,
            conpty_mouse_recovery: snapshot.modes.conpty_mouse_recovery,
            sgr_mouse: snapshot.modes.sgr_mouse,
            kitty_keyboard_flags: snapshot.modes.kitty_keyboard_flags,
            cell,
        };
        let handled = wheel_view.update(cx, |root, cx| {
            crate::root::terminal_wheel::handle(root, request, cx)
        });
        if handled {
            cx.stop_propagation();
        }
    });

    let move_snapshot = snapshot;
    let move_view_binding = view_binding;
    let move_bounds = pointer_bounds;
    let move_metrics = metrics;
    let move_tools = tools.clone();
    let move_input_handler = input_handler;
    let move_view = view.clone();
    let menu_snapshot = move_snapshot.clone();
    let menu_input_handler = move_input_handler.clone();
    let menu_view_binding = move_view_binding.clone();
    let menu_tools = move_tools.clone();
    let menu_root = view.clone();
    element = element.on_mouse_move(move |event, window, cx| {
        handle_mouse_move(
            &TerminalPointerContext {
                view_binding: move_view_binding.as_ref(),
                snapshot: move_snapshot.as_deref(),
                bounds: &move_bounds,
                metrics: &move_metrics,
                input_handler: move_input_handler.as_ref(),
            },
            &move_tools,
            &move_view,
            event,
            window,
            cx,
        );
    });

    let element: AnyElement = if context_menu_should_attach(
        right_click_behavior,
        menu_snapshot
            .as_ref()
            .map(|snapshot| snapshot.modes.mouse_tracking),
        menu_view_binding.is_some(),
    ) {
        if let (Some(snapshot), Some(binding)) = (menu_snapshot, menu_view_binding) {
            let session_id = snapshot.session_id.clone();
            let snapshot_has_selection = snapshot.selection.is_some();
            element
                .id(format!("terminal-context-menu-{}", session_id.as_str()))
                .context_menu(move |menu, _, cx| {
                    let has_selection = snapshot_has_selection
                        || menu_tools.read(cx).has_active_selection_gesture(&binding)
                        || menu_root.read(cx).terminal_selection_may_be_present(
                            &binding,
                            &menu_tools,
                            cx,
                        );
                    build_terminal_context_menu(
                        menu,
                        menu_root.clone(),
                        menu_input_handler.clone(),
                        menu_tools.clone(),
                        binding.clone(),
                        has_selection,
                        cx,
                    )
                })
                .child(canvas)
                .into_any_element()
        } else {
            element.child(canvas).into_any_element()
        }
    } else {
        element.child(canvas).into_any_element()
    };
    element
}

#[cfg(test)]
#[path = "../tests/unit/terminal_canvas_context_menu.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_canvas_selection_geometry.rs"]
mod selection_geometry_tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_canvas_selection_paint.rs"]
mod selection_paint_tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_selection_native.rs"]
mod terminal_selection_native_tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_canvas_split_candidate_geometry.rs"]
mod split_candidate_geometry_tests;

#[cfg(all(test, feature = "acceptance-metrics"))]
#[path = "../tests/unit/terminal_canvas_echo.rs"]
mod terminal_echo_tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_canvas_glyph_clip.rs"]
mod glyph_clip_tests;

#[cfg(test)]
#[path = "../tests/unit/terminal_canvas_row_cache.rs"]
mod row_cache_tests;

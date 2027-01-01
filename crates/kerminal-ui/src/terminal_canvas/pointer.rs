//! 终端画布指针事件、滚动条命中与拖选自动滚动状态机。
//!
//! 几何 bounds 通过单线程 `Rc<Cell<Option<Bounds<Pixels>>>>` 共享，彻底消除旧实现每帧分配
//! `Arc<Mutex<None>>` 与高频鼠标事件的原子锁开销。
//!
//! @author kongweiguang

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::{
    App, Bounds, Entity, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, Window, point,
    size,
};
use kerminal_application::preferences::TerminalRightClickBehavior;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_terminal::input::{
    InputModifiers, TerminalInputEvent, TerminalMouseAction, TerminalMouseButton,
    TerminalMouseEvent,
};
use kerminal_terminal::snapshot::{
    MouseTrackingMode, RenderSnapshot, TerminalSelectionKind, TerminalSelectionSide,
};

use super::geometry::{
    canvas_pointer_to_cell, canvas_pointer_to_cell_and_side, terminal_scrollbar_geometry,
};
use super::interaction::{allows_osc8_click, should_defer_selection_clear_on_mouse_down};
use super::links::link_at_point;
use crate::features::terminal_tools::{
    TerminalToolsView,
    selection::{ViewportCell, terminal_point_and_viewport_from_cell_with_side},
};
use crate::root::{RootView, pane_input::PaneTerminalInputHandler};
use crate::terminal_interaction::TerminalRightClickAction;
use crate::terminal_metrics::TerminalMetrics;

/// 指针事件借用构造时的同一快照、几何和输入 Entity，保持旧 Canvas 的固定目标校验。
pub(crate) struct TerminalPointerContext<'a> {
    pub view_binding: Option<&'a UiSessionBinding>,
    pub snapshot: Option<&'a RenderSnapshot>,
    pub bounds: &'a Rc<Cell<Option<Bounds<Pixels>>>>,
    pub metrics: &'a TerminalMetrics,
    pub input_handler: Option<&'a Entity<PaneTerminalInputHandler>>,
}

/// 指针交互使用同一渲染几何，滚动条比例、点击区和拖动位移不能在事件闭包里各自重算。
#[derive(Clone, Copy)]
pub(crate) struct TerminalScrollControlLayout {
    pub track: Bounds<Pixels>,
    pub thumb: Bounds<Pixels>,
    pub return_button: Option<Bounds<Pixels>>,
    pub max_offset: usize,
    pub thumb_travel: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalScrollControlHit {
    Thumb,
    Track,
    ReturnToBottom,
}

/// 从右键偏好生成 Canvas 本地动作；Agent 操作菜单当前没有可用项，不启用 Shift 覆盖。
///
/// @author kongweiguang
pub(crate) fn right_click_action(behavior: TerminalRightClickBehavior) -> TerminalRightClickAction {
    match behavior {
        TerminalRightClickBehavior::None => TerminalRightClickAction::FocusOnly,
        TerminalRightClickBehavior::Paste => TerminalRightClickAction::Paste,
        TerminalRightClickBehavior::Menu => TerminalRightClickAction::Menu,
    }
}

/// 终端左键和 TUI 鼠标事件必须在发送 press 前激活同一 pane；普通菜单右键不切换焦点。
///
/// @author kongweiguang
pub(crate) fn mouse_down_should_focus_target(
    button: MouseButton,
    mouse_tracking: bool,
    right_click_action: TerminalRightClickAction,
) -> bool {
    if mouse_tracking {
        return terminal_mouse_button(button).is_some();
    }
    match button {
        MouseButton::Left => true,
        MouseButton::Right => right_click_action != TerminalRightClickAction::Menu,
        MouseButton::Middle | MouseButton::Navigate(_) => false,
    }
}

/// 只接受与渲染 view 同 owner/generation 的绑定；已退出 pane 可只读命中，但 handler 不能替换它。
///
/// @author kongweiguang
pub(crate) fn pointer_binding(
    pointer: &TerminalPointerContext<'_>,
    cx: &App,
) -> Option<UiSessionBinding> {
    let handler_binding = pointer
        .input_handler
        .map(|handler| handler.read(cx).binding());
    match (pointer.view_binding, handler_binding) {
        (Some(view_binding), Some(handler_binding)) if view_binding == handler_binding => {
            Some(view_binding.clone())
        }
        (Some(_), Some(_)) => None,
        (Some(view_binding), None) => Some(view_binding.clone()),
        (None, Some(handler_binding)) => Some(handler_binding.clone()),
        (None, None) => None,
    }
}

/// 只在快照可用且 DEC mouse tracking 关闭时装载原生菜单；只读历史 pane 也可看选择菜单。
///
/// @author kongweiguang
pub(crate) fn context_menu_should_attach(
    behavior: TerminalRightClickBehavior,
    mouse_tracking: Option<MouseTrackingMode>,
    has_view_binding: bool,
) -> bool {
    behavior == TerminalRightClickBehavior::Menu
        && has_view_binding
        && mouse_tracking == Some(MouseTrackingMode::None)
}

/// 使用 TerminalMetrics 的 inset、行高和字体宽度，把指针夹到目标网格后再转成 cell。
///
/// @author kongweiguang
pub(crate) fn pointer_cell(
    snapshot: &RenderSnapshot,
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    position: Point<Pixels>,
    cell_width: Pixels,
) -> Option<ViewportCell> {
    canvas_pointer_to_cell(
        &snapshot.rows,
        snapshot.size.columns(),
        bounds,
        metrics,
        position,
        cell_width,
    )
}

/// 同步换算终端视口 cell 与水平半区，供文本框选把准确边界交给 Alacritty 选择模型。
///
/// @author kongweiguang
pub(crate) fn pointer_cell_and_side(
    snapshot: &RenderSnapshot,
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    position: Point<Pixels>,
    cell_width: Pixels,
) -> Option<(ViewportCell, TerminalSelectionSide)> {
    canvas_pointer_to_cell_and_side(
        &snapshot.rows,
        snapshot.size.columns(),
        bounds,
        metrics,
        position,
        cell_width,
    )
}

/// 根据同一历史比例构造绘制和事件共享的细轨、thumb 与回底按钮 hit bounds。
///
/// @author kongweiguang
pub(crate) fn terminal_scroll_control_layout(
    bounds: Bounds<Pixels>,
    snapshot: &RenderSnapshot,
    metrics: &TerminalMetrics,
) -> Option<TerminalScrollControlLayout> {
    let track_top = bounds.origin.y.as_f32() + metrics.inset;
    let track_height = bounds.size.height.as_f32() - metrics.inset * 2.0;
    let geometry = terminal_scrollbar_geometry(
        track_top,
        track_height,
        snapshot.size.rows(),
        snapshot.history_size,
        snapshot.scrollback_offset,
    )?;
    let track_width = gpui_kit::px(4.0);
    let track_x = bounds.origin.x + bounds.size.width - gpui_kit::px(6.0);
    let track = gpui_kit::bounds(
        point(track_x, gpui_kit::px(geometry.track_top)),
        size(track_width, gpui_kit::px(geometry.track_height)),
    );
    let thumb = gpui_kit::bounds(
        point(track_x, gpui_kit::px(geometry.thumb_top)),
        size(track_width, gpui_kit::px(geometry.thumb_height)),
    );
    let return_button =
        (snapshot.scrollback_offset > 0 && geometry.track_height >= 42.0).then(|| {
            gpui_kit::bounds(
                point(
                    track_x - gpui_kit::px(29.0),
                    gpui_kit::px(geometry.track_top + geometry.track_height - 32.0),
                ),
                size(gpui_kit::px(24.0), gpui_kit::px(24.0)),
            )
        });
    Some(TerminalScrollControlLayout {
        track,
        thumb,
        return_button,
        max_offset: geometry.max_offset,
        thumb_travel: geometry.track_height - geometry.thumb_height,
    })
}

/// 细 thumb 周围留出宽命中带，点击轨道和按钮不会落入终端文本选择。
///
/// @author kongweiguang
fn scroll_control_hit(
    layout: TerminalScrollControlLayout,
    position: Point<Pixels>,
) -> Option<TerminalScrollControlHit> {
    if layout
        .return_button
        .is_some_and(|button| point_in_bounds(button, position))
    {
        return Some(TerminalScrollControlHit::ReturnToBottom);
    }
    if point_in_bounds(
        gpui_kit::bounds(
            point(
                layout.track.origin.x - gpui_kit::px(5.0),
                layout.track.origin.y,
            ),
            size(
                layout.track.size.width + gpui_kit::px(10.0),
                layout.track.size.height,
            ),
        ),
        position,
    ) {
        return Some(if point_in_bounds(layout.thumb, position) {
            TerminalScrollControlHit::Thumb
        } else {
            TerminalScrollControlHit::Track
        });
    }
    None
}

/// GPUI Bounds containment in global logical coordinates shared by the painted controls and handlers.
///
/// @author kongweiguang
pub(crate) fn point_in_bounds(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
    position.x >= bounds.origin.x
        && position.y >= bounds.origin.y
        && position.x <= bounds.origin.x + bounds.size.width
        && position.y <= bounds.origin.y + bounds.size.height
}

/// 计算 pointer 是否越过终端文本内容区的顶部或底部边界以驱动拖选自动滚动。
///
/// @author kongweiguang
pub(crate) fn selection_edge_direction(
    bounds: Bounds<Pixels>,
    metrics: &TerminalMetrics,
    position: Point<Pixels>,
) -> i8 {
    let top = bounds.origin.y.as_f32() + metrics.inset;
    let bottom = bounds.origin.y.as_f32() + bounds.size.height.as_f32() - metrics.inset;
    if !top.is_finite() || !bottom.is_finite() || top >= bottom {
        return 0;
    }
    if position.y.as_f32() < top {
        -1
    } else if position.y.as_f32() >= bottom {
        1
    } else {
        0
    }
}

/// 单击字符、双击词、三击行循环切换，Alt 拖动使用矩形块选择；四连击自然回到字符模式避免失灵。
///
/// @author kongweiguang
pub(crate) fn selection_kind_for_gesture(
    click_count: usize,
    alt: bool,
) -> Option<TerminalSelectionKind> {
    if alt {
        Some(TerminalSelectionKind::Block)
    } else if click_count == 0 {
        None
    } else {
        Some(match (click_count - 1) % 3 {
            0 => TerminalSelectionKind::Character,
            1 => TerminalSelectionKind::Word,
            _ => TerminalSelectionKind::Line,
        })
    }
}

/// 点击轨道时以 thumb 中心对齐指针，保持与滚动条实际比例相同的 offset 映射。
///
/// @author kongweiguang
fn scrollbar_offset_for_track_click(
    layout: TerminalScrollControlLayout,
    pointer_y: f32,
) -> Option<usize> {
    if !pointer_y.is_finite() || layout.max_offset == 0 || layout.thumb_travel <= 0.0 {
        return None;
    }
    let thumb_top =
        (pointer_y - layout.track.origin.y.as_f32() - layout.thumb.size.height.as_f32() / 2.0)
            .clamp(0.0, layout.thumb_travel);
    let bottom_distance = (f64::from(thumb_top) * layout.max_offset as f64
        / f64::from(layout.thumb_travel))
    .round()
    .clamp(0.0, layout.max_offset as f64) as usize;
    Some(layout.max_offset.saturating_sub(bottom_distance))
}

/// 映射 GPUI 的普通按钮到终端协议按钮；导航键不伪装成终端主/次键。
///
/// @author kongweiguang
pub(crate) fn terminal_mouse_button(button: MouseButton) -> Option<TerminalMouseButton> {
    match button {
        MouseButton::Left => Some(TerminalMouseButton::Left),
        MouseButton::Middle => Some(TerminalMouseButton::Middle),
        MouseButton::Right => Some(TerminalMouseButton::Right),
        MouseButton::Navigate(_) => None,
    }
}

/// 从同一指针上下文校验快照与固定输入 Entity，再提交 DEC 鼠标报告，避免旧 Canvas 按新会话路由。
///
/// @author kongweiguang
pub(crate) fn emit_bound_mouse_event(
    pointer: &TerminalPointerContext<'_>,
    button: TerminalMouseButton,
    action: TerminalMouseAction,
    button_down: bool,
    cell: ViewportCell,
    modifiers: gpui_kit::Modifiers,
    cx: &mut App,
) {
    let (Some(input_handler), Some(snapshot)) = (pointer.input_handler, pointer.snapshot) else {
        return;
    };
    if input_handler.read(cx).binding().session_id != snapshot.session_id {
        return;
    }

    let event = TerminalInputEvent::Mouse(TerminalMouseEvent {
        button,
        action,
        button_down,
        column: cell.column,
        row: cell.row,
        modifiers: InputModifiers {
            shift: modifiers.shift,
            alt: modifiers.alt,
            control: modifiers.control,
            super_key: modifiers.platform,
        },
    });
    let _ = input_handler.update(cx, |handler, cx| handler.emit_input_event(event, cx));
}

/// 对启用 DEC mouse tracking 的终端优先经固定 pane handler 转发，保留 TUI 原生右键协议。
///
/// @author kongweiguang
pub(crate) fn handle_mouse_down(
    pointer: &TerminalPointerContext<'_>,
    tools: &Entity<TerminalToolsView>,
    view: &Entity<RootView>,
    right_click_behavior: TerminalRightClickBehavior,
    event: &MouseDownEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let TerminalPointerContext {
        snapshot,
        bounds,
        metrics,
        input_handler,
        ..
    } = *pointer;
    let Some(snapshot) = snapshot else {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        return;
    };
    let binding =
        pointer_binding(pointer, cx).filter(|binding| binding.session_id == snapshot.session_id);
    tools.update(cx, |tools, tools_cx| {
        tools.cancel_canvas_interaction_for_other_binding(binding.as_ref(), tools_cx)
    });

    if event.button == MouseButton::Left
        && let (Some(binding), Some(bounds)) = (binding.as_ref(), bounds.get())
        && let Some(layout) = terminal_scroll_control_layout(bounds, snapshot, metrics)
        && let Some(hit) = scroll_control_hit(layout, event.position)
    {
        match hit {
            TerminalScrollControlHit::ReturnToBottom => {
                let _ = view.update(cx, |root, cx| {
                    root.handle_terminal_viewport_scroll(binding.clone(), 0, cx)
                });
            }
            TerminalScrollControlHit::Thumb => {
                let _ = tools.update(cx, |tools, _| {
                    tools.begin_terminal_scrollbar_drag(
                        binding.clone(),
                        event.position.y.as_f32(),
                        snapshot.scrollback_offset,
                        layout.max_offset,
                        layout.thumb_travel,
                    )
                });
            }
            TerminalScrollControlHit::Track => {
                if let Some(offset) =
                    scrollbar_offset_for_track_click(layout, event.position.y.as_f32())
                {
                    let _ = view.update(cx, |root, cx| {
                        root.handle_terminal_viewport_scroll(binding.clone(), offset, cx)
                    });
                }
            }
        }
        cx.stop_propagation();
        return;
    }

    let click_action = right_click_action(right_click_behavior);
    let shift_forces_local_selection = event.button == MouseButton::Left && event.modifiers.shift;
    if input_handler.is_none()
        && (event.button == MouseButton::Left
            || (event.button == MouseButton::Right
                && click_action == TerminalRightClickAction::Menu))
    {
        let Some(binding) = binding.as_ref() else {
            cx.stop_propagation();
            return;
        };
        let focused = view.update(cx, |root, cx| {
            root.focus_terminal_history_target(binding, window, cx)
        });
        if !focused {
            cx.stop_propagation();
            return;
        }
    }
    if mouse_down_should_focus_target(
        event.button,
        snapshot.modes.mouse_tracking != MouseTrackingMode::None,
        click_action,
    ) && let Some(input_handler) = input_handler
    {
        let handler_binding = input_handler.read(cx).binding().clone();
        if binding.as_ref() != Some(&handler_binding) {
            cx.stop_propagation();
            return;
        }
        let focused = view.update(cx, |root, cx| {
            root.focus_terminal_canvas_target(
                &handler_binding,
                input_handler.clone(),
                tools.clone(),
                window,
                cx,
            )
        });
        if !focused {
            cx.stop_propagation();
            return;
        }
    }
    if snapshot.modes.mouse_tracking != MouseTrackingMode::None && !shift_forces_local_selection {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        let Some(button) = terminal_mouse_button(event.button) else {
            return;
        };
        let (Some(bounds), cell_width) = (bounds.get(), metrics.cell_width(window)) else {
            return;
        };
        let Some(cell) = pointer_cell(snapshot, bounds, metrics, event.position, cell_width) else {
            return;
        };
        emit_bound_mouse_event(
            pointer,
            button,
            TerminalMouseAction::Press,
            true,
            cell,
            event.modifiers,
            cx,
        );
        cx.stop_propagation();
        return;
    }

    if event.button == MouseButton::Right {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        let action = click_action;
        let handled = binding.as_ref().is_some_and(|binding| {
            let handler_binding_matches = input_handler
                .is_none_or(|input_handler| input_handler.read(cx).binding() == binding);
            handler_binding_matches
                && view.update(cx, |root, cx| {
                    root.handle_terminal_canvas_right_click(
                        binding.clone(),
                        input_handler.cloned(),
                        tools.clone(),
                        action,
                        window,
                        cx,
                    )
                })
        });
        // 只有目标仍有效且设置为 Menu 时保留冒泡，让 GPUI Kit 打开该 pane 的 popup。
        if action != TerminalRightClickAction::Menu || !handled {
            cx.stop_propagation();
        }
        return;
    }

    if event.button != MouseButton::Left {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        return;
    }
    let Some(binding) = binding else {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        cx.stop_propagation();
        return;
    };
    let Some(selection_kind) = selection_kind_for_gesture(event.click_count, event.modifiers.alt)
    else {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        cx.stop_propagation();
        return;
    };
    let (Some(bounds), cell_width) = (bounds.get(), metrics.cell_width(window)) else {
        return;
    };
    let Some((cell, side)) =
        pointer_cell_and_side(snapshot, bounds, metrics, event.position, cell_width)
    else {
        return;
    };
    let Some((start, viewport)) =
        terminal_point_and_viewport_from_cell_with_side(snapshot, cell, Some(side))
    else {
        return;
    };
    let plain_single_left_click = event.button == MouseButton::Left
        && selection_kind == TerminalSelectionKind::Character
        && !event.modifiers.alt
        && !event.modifiers.shift
        && !event.modifiers.control
        && !event.modifiers.platform;
    let clear_selection_on_click = should_defer_selection_clear_on_mouse_down(
        plain_single_left_click,
        snapshot.selection.is_some(),
    );
    let _ = tools.update(cx, |tools, tools_cx| {
        tools.begin_canvas_selection_gesture(
            binding,
            start,
            cell,
            selection_kind,
            snapshot.revision,
            viewport,
            event.modifiers.secondary(tools_cx),
            clear_selection_on_click,
            tools_cx,
        )
    });
    cx.stop_propagation();
}

/// release 命中在途滚动时延后到真实 ACK 对应的快照 revision 再映射端点。
///
/// @author kongweiguang
pub(crate) fn handle_mouse_up(
    pointer: &TerminalPointerContext<'_>,
    tools: &Entity<TerminalToolsView>,
    view: &Entity<RootView>,
    event: &MouseUpEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let TerminalPointerContext {
        snapshot,
        bounds,
        metrics,
        ..
    } = *pointer;
    let Some(snapshot) = snapshot else {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        return;
    };
    let Some(binding) =
        pointer_binding(pointer, cx).filter(|binding| binding.session_id == snapshot.session_id)
    else {
        tools.update(cx, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture(tools_cx)
        });
        return;
    };
    tools.update(cx, |tools, tools_cx| {
        tools.cancel_canvas_interaction_for_other_binding(Some(&binding), tools_cx)
    });

    if event.button == MouseButton::Left
        && let Some(offset) = tools
            .read(cx)
            .update_terminal_scrollbar_drag(&binding, event.position.y.as_f32())
    {
        let _ = view.update(cx, |root, cx| {
            root.handle_terminal_viewport_scroll(binding.clone(), offset, cx)
        });
        tools.update(cx, |tools, _| {
            tools.finish_terminal_scrollbar_drag(&binding)
        });
        cx.stop_propagation();
        return;
    }

    if event.button == MouseButton::Left
        && let Some(token) = tools.read(cx).active_canvas_selection_gesture(&binding)
    {
        let Some(bounds) = bounds.get() else {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
            return;
        };
        let cell_width = metrics.cell_width(window);
        let plain_unmodified_release = event.click_count % 3 == 1
            && !event.modifiers.shift
            && !event.modifiers.control
            && !event.modifiers.alt
            && !event.modifiers.platform;
        let completed = view.update(cx, |root, cx| {
            let Some(snapshot) = root.terminal_snapshot_for_binding(&binding).cloned() else {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return None;
            };
            let Some((cell, side)) =
                pointer_cell_and_side(&snapshot, bounds, metrics, event.position, cell_width)
            else {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return None;
            };
            let pending_scroll = tools
                .read(cx)
                .canvas_selection_gesture_frame(&token)
                .and_then(|frame| frame.pending_scroll);
            if pending_scroll.is_some_and(|pending| !pending.is_acknowledged_by(snapshot.revision))
            {
                tools.update(cx, |tools, tools_cx| {
                    tools.defer_canvas_selection_release(
                        &token,
                        cell,
                        Some(side),
                        plain_unmodified_release,
                        event.modifiers.secondary(tools_cx),
                        event.click_count,
                    )
                });
                return None;
            }
            let Some((end, viewport)) =
                terminal_point_and_viewport_from_cell_with_side(&snapshot, cell, Some(side))
            else {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return None;
            };
            let completed = tools.update(cx, |tools, cx| {
                tools.finish_canvas_selection_gesture(
                    &token,
                    end,
                    viewport,
                    plain_unmodified_release,
                    cx,
                )
            });
            completed.map(|completed| (completed, snapshot))
        });
        if let Some((completed, snapshot)) = completed
            && completed.selection.is_none()
            && allows_osc8_click(
                completed.open_link_on_click,
                event.modifiers.secondary(cx),
                event.click_count,
            )
            && let Some(link) = link_at_point(&snapshot.rows, completed.start)
        {
            let _ = tools.update(cx, |tools, cx| tools.emit_open_link(link.as_str(), cx));
        }
        cx.stop_propagation();
        return;
    }

    if snapshot.modes.mouse_tracking != MouseTrackingMode::None {
        let Some(button) = terminal_mouse_button(event.button) else {
            return;
        };
        let (Some(bounds), cell_width) = (bounds.get(), metrics.cell_width(window)) else {
            return;
        };
        let Some(cell) = pointer_cell(snapshot, bounds, metrics, event.position, cell_width) else {
            return;
        };
        emit_bound_mouse_event(
            pointer,
            button,
            TerminalMouseAction::Release,
            false,
            cell,
            event.modifiers,
            cx,
        );
    }
}

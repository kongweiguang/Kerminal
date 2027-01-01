//! Terminal canvas pointer events, scroll bar hits, and automatic scrolling based on drag-and-drop operations.
//!
//! The geometric bounds are shared across multiple threads using
//! `Rc<Cell<Option<Bounds<Pixels>>>>`. This completely eliminates the overhead associated with
//! atomic locks, which were present in older implementations, especially when dealing with
//! high-frequency mouse events.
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

/// The same snapshot, geometry, and input entities used in the pointer event borrowing construction are retained, ensuring that the old Canvas’s fixed target verification remains intact.
pub(crate) struct TerminalPointerContext<'a> {
    pub view_binding: Option<&'a UiSessionBinding>,
    pub snapshot: Option<&'a RenderSnapshot>,
    pub bounds: &'a Rc<Cell<Option<Bounds<Pixels>>>>,
    pub metrics: &'a TerminalMetrics,
    pub input_handler: Option<&'a Entity<PaneTerminalInputHandler>>,
}

/// The pointer interaction uses the same rendering geometry. The scroll bar ratio, click area, and drag displacement cannot be recalculated separately within the event closure.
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

/// Generate local actions for Canvas based on right-click preferences. Currently, there are no available items in the Agent operation menu; therefore, Shift-overlay functionality is not enabled.
///
/// @author kongweiguang
pub(crate) fn right_click_action(behavior: TerminalRightClickBehavior) -> TerminalRightClickAction {
    match behavior {
        TerminalRightClickBehavior::None => TerminalRightClickAction::FocusOnly,
        TerminalRightClickBehavior::Paste => TerminalRightClickAction::Paste,
        TerminalRightClickBehavior::Menu => TerminalRightClickAction::Menu,
    }
}

/// The left-click event on the terminal and TUI mouse events must activate the same panel before sending the “press” command. Right-clicking on regular menus does not change the focus of the panel.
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

/// Only bindings with the same owner/generation as the render view are accepted. Exited panes can only be read-only, and their handlers cannot be replaced.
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

/// The native menu is only loaded when the snapshot is available and DEC mouse tracking is turned off. The read-only history pane also allows for the selection of menus.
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

/// Use the inset, line height, and font width settings provided by TerminalMetrics. After positioning the pointer over the target grid, convert it into a cell.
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

/// Synchronize the viewport cells of the synchronization terminal with the horizontal half-area. This allows text boxes to define precise boundaries, enabling Alacritty to select the appropriate model for use.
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

/// Based on the same historical proportions, the detailed tracks, thumb buttons, and back button interactions are calculated and displayed accordingly.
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

/// Leave a wide margin around the thumb cursor. This ensures that clicking on tracks or buttons will not result in selection of terminal text.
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

/// Determine whether the pointer has crossed the top or bottom boundary of the text area, thereby triggering automatic scrolling during the dragging process.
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

/// Click on characters, double-click on words, or use three clicks to switch between lines. You can also use the Alt key to drag and select objects using rectangular selection tools. After four clicks, you will naturally return to the character mode, preventing any malfunctions.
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

/// When clicking on a track, align the pointer centered at the thumb’s position, maintaining an offset that corresponds to the actual ratio of the scroll bar.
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

/// Map the regular buttons of GPUI to corresponding terminal protocol buttons; the navigation key will not be disguised as a main/secondary terminal key.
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

/// Verify the snapshot and fixed input entity from the same pointer context, then submit the DEC mouse report to avoid the old Canvas being routed through a new session.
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

/// For terminals that enable DEC mouse tracking, notifications are prioritized and sent through a fixed pane handler. The native right-click mechanism of the TUI interface is still retained.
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
        // Only those targets that are still valid and have been set to the “Menu” option will retain their visibility. This allows the GPUI Kit to display the corresponding pop-up window.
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

/// After the release hits the in-transit rolling latency, it is mapped back to the snapshot revision corresponding to the actual ACK before mapping to the endpoint.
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

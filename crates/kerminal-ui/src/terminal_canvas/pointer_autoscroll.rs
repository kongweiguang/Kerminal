//! Terminal canvas pointer dragging and selection mechanisms, along with automatic scrolling functionality.
//!
//! Only record the pointer coordinates until the rolling ACK arrives, to avoid the old viewport
//! mapping the selection endpoints to incorrect absolute rows. Late frame callbacks only allow for
//! the settlement or cancellation of one's own gesture tokens.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{App, Entity, MouseButton, MouseMoveEvent, Window};
use kerminal_terminal::input::TerminalMouseAction;
use kerminal_terminal::input::TerminalMouseButton;
use kerminal_terminal::snapshot::MouseTrackingMode;

use super::interaction::allows_osc8_click;
use super::links::link_at_point;
use super::pointer::{
    TerminalPointerContext, emit_bound_mouse_event, point_in_bounds, pointer_binding, pointer_cell,
    pointer_cell_and_side, selection_edge_direction, terminal_mouse_button,
};
use crate::features::terminal_tools::{
    TerminalToolsView,
    selection::{TerminalSelectionGestureToken, terminal_point_and_viewport_from_cell_with_side},
};
use crate::root::RootView;

const SELECTION_SCROLL_ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// When the rolling ACK has not been received, only the pointer position is saved. This prevents the old viewport from mapping the selected endpoints to the wrong absolute row numbers.
///
/// @author kongweiguang
pub(crate) fn handle_mouse_move(
    pointer: &TerminalPointerContext<'_>,
    tools: &Entity<TerminalToolsView>,
    view: &Entity<RootView>,
    event: &MouseMoveEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let TerminalPointerContext {
        snapshot,
        bounds,
        metrics,
        ..
    } = *pointer;
    let Some(snapshot) = snapshot else { return };
    let binding =
        pointer_binding(pointer, cx).filter(|binding| binding.session_id == snapshot.session_id);
    tools.update(cx, |tools, tools_cx| {
        tools.cancel_canvas_interaction_for_other_binding(binding.as_ref(), tools_cx)
    });
    let Some(binding) = binding else { return };

    if event.pressed_button != Some(MouseButton::Left) {
        let active_gesture = tools.read(cx).active_canvas_selection_gesture(&binding);
        let had_scrollbar_drag = tools.read(cx).has_active_scrollbar_drag(&binding);
        let release_is_waiting_for_scroll = active_gesture.as_ref().is_some_and(|token| {
            tools
                .read(cx)
                .canvas_selection_gesture_frame(token)
                .is_some_and(|frame| frame.pending_release.is_some())
        });
        let cancelled_selection = active_gesture.is_some() && !release_is_waiting_for_scroll;
        if cancelled_selection {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
        }
        tools.update(cx, |tools, _| {
            tools.finish_terminal_scrollbar_drag(&binding)
        });
        if (cancelled_selection || had_scrollbar_drag)
            && bounds
                .get()
                .is_none_or(|canvas_bounds| !point_in_bounds(canvas_bounds, event.position))
        {
            return;
        }
    }

    if let Some(offset) = tools
        .read(cx)
        .update_terminal_scrollbar_drag(&binding, event.position.y.as_f32())
    {
        let _ = view.update(cx, |root, cx| {
            root.handle_terminal_viewport_scroll(binding.clone(), offset, cx)
        });
        cx.stop_propagation();
        return;
    }

    if let Some(token) = tools.read(cx).active_canvas_selection_gesture(&binding) {
        if tools
            .read(cx)
            .canvas_selection_gesture_frame(&token)
            .is_some_and(|frame| frame.pending_release.is_some())
        {
            cx.stop_propagation();
            return;
        }
        let Some(bounds) = bounds.get() else {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
            return;
        };
        let cell_width = metrics.cell_width(window);
        let now = Instant::now();
        let should_schedule = view.update(cx, |root, cx| {
            let Some(snapshot) = root.terminal_snapshot_for_binding(&binding).cloned() else {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return false;
            };
            let Some((cell, side)) =
                pointer_cell_and_side(&snapshot, bounds, metrics, event.position, cell_width)
            else {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return false;
            };
            let edge_direction = selection_edge_direction(bounds, metrics, event.position);
            let pending_scroll = tools
                .read(cx)
                .canvas_selection_gesture_frame(&token)
                .and_then(|frame| frame.pending_scroll);
            let scroll_unresolved = pending_scroll
                .is_some_and(|pending| !pending.is_acknowledged_by(snapshot.revision));
            if scroll_unresolved
                && pending_scroll.is_some_and(|pending| {
                    now.saturating_duration_since(pending.requested_at)
                        >= SELECTION_SCROLL_ACK_TIMEOUT
                })
            {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return false;
            }
            tools.update(cx, |tools, cx| {
                let pointer_updated = if scroll_unresolved {
                    tools.update_canvas_selection_pointer(&token, cell, Some(side), edge_direction)
                } else {
                    if pending_scroll.is_some() {
                        tools.clear_canvas_pending_scroll(&token);
                    }
                    if let Some((end, viewport)) =
                        terminal_point_and_viewport_from_cell_with_side(&snapshot, cell, Some(side))
                    {
                        tools.update_canvas_selection_gesture(
                            &token,
                            end,
                            cell,
                            edge_direction,
                            viewport,
                            cx,
                        )
                    } else {
                        tools.cancel_canvas_selection_gesture(cx);
                        false
                    }
                };
                pointer_updated && tools.begin_canvas_autoscroll_schedule(&token)
            })
        });
        if should_schedule {
            schedule_selection_autoscroll(view.clone(), tools.clone(), token, window);
        }
        cx.stop_propagation();
        return;
    }

    if snapshot.modes.mouse_tracking == MouseTrackingMode::None {
        return;
    }
    let Some(bounds) = bounds.get() else {
        return;
    };
    let cell_width = metrics.cell_width(window);
    let Some(cell) = pointer_cell(snapshot, bounds, metrics, event.position, cell_width) else {
        return;
    };
    let (button, button_down) = match event.pressed_button {
        Some(button) => {
            let Some(button) = terminal_mouse_button(button) else {
                return;
            };
            (button, true)
        }
        None => (TerminalMouseButton::Left, false),
    };
    emit_bound_mouse_event(
        pointer,
        button,
        TerminalMouseAction::Move,
        button_down,
        cell,
        event.modifiers,
        cx,
    );
}

/// The next-frame callback will wake up the frame source; the repaint is triggered by actual changes in the snapshot or selection, avoiding the need to refresh the entire window while waiting for an ACK.
///
/// @author kongweiguang
fn schedule_selection_autoscroll(
    view: Entity<RootView>,
    tools: Entity<TerminalToolsView>,
    token: TerminalSelectionGestureToken,
    window: &mut Window,
) {
    window.on_next_frame(move |window, app| {
        run_selection_autoscroll_frame(view, tools, token, window, app);
    });
}

/// Wait for the matching scroll receipts and snapshots before mapping to endpoints, to avoid using old viewports.
///
/// @author kongweiguang
fn run_selection_autoscroll_frame(
    view: Entity<RootView>,
    tools: Entity<TerminalToolsView>,
    token: TerminalSelectionGestureToken,
    window: &mut Window,
    app: &mut App,
) {
    if !window.is_window_active() {
        tools.update(app, |tools, tools_cx| {
            tools.cancel_canvas_selection_gesture_if(token.gesture_id(), tools_cx);
        });
        return;
    }
    let continue_scheduling = view.update(app, |root, cx| {
        let Some(frame) = tools.read(cx).canvas_selection_gesture_frame(&token) else {
            tools.update(cx, |tools, _| {
                tools.finish_canvas_autoscroll_schedule(&token)
            });
            return false;
        };
        if frame.edge_direction == 0 && frame.pending_scroll.is_none() {
            tools.update(cx, |tools, _| {
                tools.finish_canvas_autoscroll_schedule(&token)
            });
            return false;
        }
        let Some(snapshot) = root.terminal_snapshot_for_binding(token.binding()).cloned() else {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
            return false;
        };
        let now = Instant::now();
        if let Some(pending) = frame.pending_scroll {
            if !pending.is_acknowledged_by(snapshot.revision) {
                if now.saturating_duration_since(pending.requested_at)
                    >= SELECTION_SCROLL_ACK_TIMEOUT
                {
                    tools.update(cx, |tools, tools_cx| {
                        tools.cancel_canvas_selection_gesture(tools_cx)
                    });
                    return false;
                }
                return true;
            }
            tools.update(cx, |tools, _| tools.clear_canvas_pending_scroll(&token));
        }
        if let Some(release) = frame.pending_release {
            let Some((end, viewport)) = terminal_point_and_viewport_from_cell_with_side(
                &snapshot,
                release.cell,
                release.side,
            ) else {
                tools.update(cx, |tools, tools_cx| {
                    tools.cancel_canvas_selection_gesture(tools_cx)
                });
                return false;
            };
            let completed = tools.update(cx, |tools, cx| {
                tools.finish_canvas_selection_gesture(
                    &token,
                    end,
                    viewport,
                    release.plain_unmodified_release,
                    cx,
                )
            });
            if let Some(completed) = completed
                && completed.selection.is_none()
                && allows_osc8_click(
                    completed.open_link_on_click,
                    release.modifier_is_held,
                    release.click_count,
                )
                && let Some(link) = link_at_point(&snapshot.rows, completed.start)
            {
                let _ = tools.update(cx, |tools, cx| tools.emit_open_link(link.as_str(), cx));
            }
            return false;
        }
        let Some((end, viewport)) =
            terminal_point_and_viewport_from_cell_with_side(&snapshot, frame.cell, frame.side)
        else {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
            return false;
        };
        let active = tools.update(cx, |tools, cx| {
            tools.update_canvas_selection_gesture(
                &token,
                end,
                frame.cell,
                frame.edge_direction,
                viewport,
                cx,
            )
        });
        if !active {
            tools.update(cx, |tools, _| {
                tools.finish_canvas_autoscroll_schedule(&token)
            });
            return false;
        }
        if frame.edge_direction == 0 {
            tools.update(cx, |tools, _| {
                tools.finish_canvas_autoscroll_schedule(&token)
            });
            return false;
        }
        if !tools.update(cx, |tools, _| {
            tools.should_autoscroll_canvas_gesture(&token, now)
        }) {
            return true;
        }
        let offset = if frame.edge_direction < 0 {
            snapshot
                .scrollback_offset
                .saturating_add(1)
                .min(snapshot.history_size)
        } else {
            snapshot.scrollback_offset.saturating_sub(1)
        };
        if offset == snapshot.scrollback_offset {
            tools.update(cx, |tools, _| {
                tools.finish_canvas_autoscroll_schedule(&token)
            });
            return false;
        }
        let request_id = tools.update(cx, |tools, _| {
            tools.register_canvas_selection_scroll(token.binding(), token.gesture_id(), offset, now)
        });
        let Some(request_id) = request_id else {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
            return false;
        };
        if !root.handle_terminal_selection_scroll(
            token.binding().clone(),
            offset,
            token.gesture_id(),
            request_id,
            cx,
        ) {
            tools.update(cx, |tools, tools_cx| {
                tools.cancel_canvas_selection_gesture(tools_cx)
            });
            return false;
        }
        true
    });
    if continue_scheduling {
        schedule_selection_autoscroll(view, tools, token, window);
    }
}

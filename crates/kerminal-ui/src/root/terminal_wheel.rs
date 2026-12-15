//! 将终端滚轮按 pane binding 路由到本地 scrollback 或终端鼠标协议。
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::{Pixels, ScrollDelta, TouchPhase};
use kerminal_application::sessions::{UiInputProjection, UiSessionBinding, UiTerminalInputRequest};
use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    input::{
        InputModifiers, TerminalInputEvent, TerminalMouseAction, TerminalMouseButton,
        TerminalMouseEvent, WheelDispatch, WheelInput, route_wheel,
    },
    snapshot::{MouseTrackingMode, TerminalModes},
};

use super::{RootView, SessionCommand};

#[path = "../terminal_wheel.rs"]
mod accumulator;

use accumulator::{TerminalWheelAccumulator, TerminalWheelSteps};

/// Canvas 在事件发生时捕获的几何与模式；Root 仍会对照当前 pane 快照和 binding。
#[derive(Clone, Debug)]
pub(crate) struct TerminalWheelRequest {
    pub binding: UiSessionBinding,
    pub snapshot_session_id: SessionId,
    pub snapshot_size: TerminalSize,
    pub delta: ScrollDelta,
    pub phase: TouchPhase,
    pub line_height: Pixels,
    pub shift: bool,
    pub modifiers: InputModifiers,
    pub mouse_tracking: MouseTrackingMode,
    pub alternate_screen: bool,
    pub alternate_scroll: bool,
    pub application_cursor: bool,
    pub screen_epoch: u64,
    pub conpty_mouse_recovery: bool,
    pub sgr_mouse: bool,
    pub kitty_keyboard_flags: u8,
    pub cell: Option<(u16, u16)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WheelBehaviorKey {
    screen_epoch: u64,
    mouse_tracking: MouseTrackingMode,
    alternate_screen: bool,
    alternate_scroll: bool,
    application_cursor: bool,
    conpty_mouse_recovery: bool,
    shift: bool,
    control: bool,
    line_height_bits: u32,
}

struct PaneWheelState {
    binding: UiSessionBinding,
    behavior: WheelBehaviorKey,
    accumulator: TerminalWheelAccumulator,
}

/// 每个 session 的高精度余量绑定到同一 owner/generation 和滚动策略。
#[derive(Default)]
pub(super) struct TerminalWheelState {
    panes: HashMap<SessionId, PaneWheelState>,
}

/// 对新的 owner、模式、窄能力恢复状态、Control 缩放状态或字体行高清零余量，
/// 避免半步跨越重连或滚动策略变化。
///
/// @author kongweiguang
pub(super) fn accumulate(
    state: &mut TerminalWheelState,
    request: &TerminalWheelRequest,
    conpty_mouse_recovery: bool,
) -> TerminalWheelSteps {
    let behavior = WheelBehaviorKey {
        screen_epoch: request.screen_epoch,
        mouse_tracking: request.mouse_tracking,
        alternate_screen: request.alternate_screen,
        alternate_scroll: request.alternate_scroll,
        application_cursor: request.application_cursor,
        conpty_mouse_recovery,
        shift: request.shift,
        control: request.modifiers.control,
        line_height_bits: request.line_height.as_f32().to_bits(),
    };
    let pane = state
        .panes
        .entry(request.binding.session_id.clone())
        .or_insert_with(|| PaneWheelState {
            binding: request.binding.clone(),
            behavior,
            accumulator: TerminalWheelAccumulator::default(),
        });
    if pane.binding != request.binding || pane.behavior != behavior {
        pane.binding = request.binding.clone();
        pane.behavior = behavior;
        pane.accumulator.reset();
    }
    pane.accumulator
        .push(&request.delta, request.phase, request.line_height)
}

/// 活跃 TUI 复用终端层唯一路由；已退出或失败 pane 没有 TUI 输入目标，
/// 其竖向滚轮始终读本地历史，不信任退出前残留的 VT 模式。
///
/// @author kongweiguang
fn dispatch_for_input_target(
    steps: TerminalWheelSteps,
    modes: TerminalModes,
    shift: bool,
    has_live_input_handler: bool,
) -> WheelDispatch {
    if has_live_input_handler {
        return route_wheel(steps.vertical, steps.horizontal, modes, shift);
    }

    let lines = if shift {
        if steps.vertical != 0 {
            steps.vertical
        } else {
            steps.horizontal
        }
    } else {
        steps.vertical
    };
    if lines == 0 {
        WheelDispatch::Ignore
    } else {
        WheelDispatch::Scrollback { lines }
    }
}

/// Control 滚轮只改变运行态字号，不透传给 TUI；滚动条和历史翻页只依赖只读 view binding，退出后的历史仍可浏览；
/// TUI 鼠标与替代滚动仍要求实时输入 handler，避免向已退出的 shell 投递事件。
/// 替代滚动按有界 count 逐键进入 FIFO，遇背压即停；不自行编码协议字节。过期滚轮仍被消费以避免误滚动到父容器。
/// owner-bound work 预先盒装，
/// 让 SessionCommand 与后续 FIFO 共享同一分配，不在滚轮高频路径重复复制大请求。
///
/// @author kongweiguang
pub(crate) fn handle(
    root: &mut RootView,
    request: TerminalWheelRequest,
    cx: &mut gpui_kit::Context<RootView>,
) -> bool {
    if request.snapshot_session_id != request.binding.session_id
        || !root
            .terminal_view_bindings
            .get(&request.binding.session_id)
            .is_some_and(|binding| binding == &request.binding)
    {
        return true;
    }

    let Some(current_snapshot) = root.terminal_snapshot_for_binding(&request.binding) else {
        return true;
    };
    if current_snapshot.session_id != request.snapshot_session_id
        || current_snapshot.modes.screen_epoch != request.screen_epoch
        || current_snapshot.size != request.snapshot_size
        || current_snapshot.modes.mouse_tracking != request.mouse_tracking
        || current_snapshot.modes.alternate_screen != request.alternate_screen
        || current_snapshot.modes.alternate_scroll != request.alternate_scroll
        || current_snapshot.modes.application_cursor != request.application_cursor
        || current_snapshot.modes.conpty_mouse_recovery != request.conpty_mouse_recovery
        || current_snapshot.modes.sgr_mouse != request.sgr_mouse
        || current_snapshot.modes.kitty_keyboard_flags != request.kitty_keyboard_flags
    {
        return true;
    }
    let current_modes = current_snapshot.modes;
    let conpty_mouse_recovery = current_modes.conpty_mouse_recovery;
    let steps = accumulate(&mut root.terminal_wheels, &request, conpty_mouse_recovery);
    if request.modifiers.control
        && !request.modifiers.shift
        && !request.modifiers.alt
        && !request.modifiers.super_key
    {
        // 缩放属于本地视图，不能同时发送鼠标报告或滚动历史；步数受限以避免异常设备放大过量。
        let delta = steps.vertical.clamp(-8, 8) as i8;
        if delta != 0 {
            root.adjust_terminal_zoom(delta, cx);
        }
        return true;
    }
    let has_live_input_handler = root
        .pane_input_handlers
        .get(&request.binding.session_id)
        .is_some_and(|registration| registration.binding == request.binding);
    match dispatch_for_input_target(steps, current_modes, request.shift, has_live_input_handler) {
        WheelDispatch::Scrollback { lines } => {
            if lines != 0 {
                root.enqueue_session_command(
                    SessionCommand::Scroll {
                        binding: request.binding,
                        lines,
                    },
                    cx,
                );
            }
        }
        WheelDispatch::Mouse {
            vertical,
            horizontal,
        } => {
            if !root
                .pane_input_handlers
                .get(&request.binding.session_id)
                .is_some_and(|registration| registration.binding == request.binding)
            {
                return true;
            }
            let Some((column, row)) = request.cell else {
                return true;
            };
            for (button, count) in [
                (
                    if vertical > 0 {
                        TerminalMouseButton::WheelUp
                    } else {
                        TerminalMouseButton::WheelDown
                    },
                    vertical.unsigned_abs(),
                ),
                (
                    if horizontal > 0 {
                        TerminalMouseButton::WheelRight
                    } else {
                        TerminalMouseButton::WheelLeft
                    },
                    horizontal.unsigned_abs(),
                ),
            ] {
                for _ in 0..count {
                    let accepted = root.enqueue_session_command(
                        SessionCommand::UiInput(Box::new(
                            super::session_queue::UiInputWork::new_wheel(UiTerminalInputRequest {
                                binding: request.binding.clone(),
                                expected_context: None,
                                projection: UiInputProjection::Invalidates,
                                event: TerminalInputEvent::Wheel {
                                    modes: current_modes,
                                    event: WheelInput::Mouse(TerminalMouseEvent {
                                        button,
                                        action: TerminalMouseAction::Scroll,
                                        button_down: false,
                                        column,
                                        row,
                                        modifiers: request.modifiers,
                                    }),
                                },
                            }),
                        )),
                        cx,
                    );
                    if !accepted {
                        return true;
                    }
                }
            }
        }
        WheelDispatch::AlternateScroll { key, count } => {
            if !root
                .pane_input_handlers
                .get(&request.binding.session_id)
                .is_some_and(|registration| registration.binding == request.binding)
            {
                return true;
            }
            for _ in 0..count {
                let accepted = root.enqueue_session_command(
                    SessionCommand::UiInput(Box::new(
                        super::session_queue::UiInputWork::new_wheel(UiTerminalInputRequest {
                            binding: request.binding.clone(),
                            expected_context: None,
                            projection: UiInputProjection::Invalidates,
                            event: TerminalInputEvent::Wheel {
                                modes: current_modes,
                                event: WheelInput::Alternate(key),
                            },
                        }),
                    )),
                    cx,
                );
                if !accepted {
                    return true;
                }
            }
        }
        WheelDispatch::Ignore => {}
    }
    true
}

/// 绑定失效时清掉小数余量，避免复用的 SessionId 跨 owner 接续旧手势。
///
/// @author kongweiguang
pub(super) fn remove(state: &mut TerminalWheelState, session_id: &SessionId) {
    state.panes.remove(session_id);
}

#[cfg(test)]
#[path = "../../tests/unit/root_terminal_wheel.rs"]
mod tests;

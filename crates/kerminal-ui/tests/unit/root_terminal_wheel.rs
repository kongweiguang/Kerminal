//! Fixed the scroll bar margin, mouse mode, and routing boundaries for the alternative screen.
//!
//! @author kongweiguang

use gpui_kit::{ScrollDelta, TouchPhase, point, px};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::{
    input::{
        KeyPhase, TerminalInputEvent, TerminalKeyEvent, WheelDispatch, encode_input, route_wheel,
    },
    snapshot::{MouseTrackingMode, TerminalModes},
};

use crate::root::terminal_wheel::{
    TerminalWheelRequest, TerminalWheelState, accumulate, dispatch_for_input_target,
};

/// Create a fixed pane owner so that the scrolling state test only changes at specific session generations.
///
/// @author kongweiguang
fn binding(session_id: SessionId, generation: u64) -> UiSessionBinding {
    UiSessionBinding {
        session_id,
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: generation,
    }
}

/// Create meaningful metrics and default policies for the main screen, to avoid displaying redundant information related to unrelated events.
///
/// @author kongweiguang
fn request(binding: UiSessionBinding, delta: ScrollDelta) -> TerminalWheelRequest {
    TerminalWheelRequest {
        snapshot_session_id: binding.session_id.clone(),
        binding,
        snapshot_size: Default::default(),
        delta,
        phase: TouchPhase::Moved,
        line_height: px(20.0),
        shift: false,
        modifiers: Default::default(),
        mouse_tracking: MouseTrackingMode::None,
        alternate_screen: false,
        alternate_scroll: false,
        application_cursor: false,
        screen_epoch: 0,
        conpty_mouse_recovery: false,
        sgr_mouse: false,
        kitty_keyboard_flags: 0,
        cell: Some((0, 0)),
    }
}

/// Only the mode fields related to route testing are enabled; all other protocol capabilities are disabled by default.
///
/// @author kongweiguang
fn modes(
    mouse_tracking: MouseTrackingMode,
    alternate_screen: bool,
    alternate_scroll: bool,
) -> TerminalModes {
    TerminalModes {
        mouse_tracking,
        alternate_screen,
        alternate_scroll,
        ..TerminalModes::default()
    }
}

/// Call from the production routing entry point, to avoid testing and maintaining a second dispatch decision.
///
/// @author kongweiguang
fn route(vertical: i32, horizontal: i32, modes: TerminalModes, shift: bool) -> WheelDispatch {
    route_wheel(vertical, horizontal, modes, shift)
}

/// In ConPTY narrow-capacity routing switching, it is necessary to clear the old remaining capacity to prevent errors during the combination of the old primary screen with the new secondary screen.
///
/// @author kongweiguang
#[test]
fn fractional_delta_does_not_cross_conpty_recovery_behavior() {
    let session_id = SessionId::new();
    let mut state = TerminalWheelState::default();
    let first = binding(session_id, 1);
    assert_eq!(
        accumulate(
            &mut state,
            &request(first.clone(), ScrollDelta::Lines(point(0.0, 0.75))),
            false,
        )
        .vertical,
        0
    );
    assert_eq!(
        accumulate(
            &mut state,
            &request(first, ScrollDelta::Lines(point(0.0, 0.5))),
            true,
        )
        .vertical,
        0
    );
}

/// The increment of the decimal touchpad must be cumulative across panes. If the SessionId is reused but the generation number changes, it is necessary to start the process anew.
///
/// @author kongweiguang
#[test]
fn fractional_delta_does_not_cross_binding_generations() {
    let session_id = SessionId::new();
    let mut state = TerminalWheelState::default();
    let first = binding(session_id.clone(), 7);
    let next = UiSessionBinding {
        session_id,
        owner: first.owner.clone(),
        session_generation: 8,
    };

    assert_eq!(
        accumulate(
            &mut state,
            &request(first, ScrollDelta::Lines(point(0.0, 0.75))),
            false,
        )
        .vertical,
        0
    );
    assert_eq!(
        accumulate(
            &mut state,
            &request(next, ScrollDelta::Lines(point(0.0, 0.5))),
            false,
        )
        .vertical,
        0
    );
}

/// When re-entering the standby screen during the same session, the touchpad settings from the previous session cannot be inherited.
///
/// @author kongweiguang
#[test]
fn fractional_delta_does_not_cross_screen_epochs() {
    let mut state = TerminalWheelState::default();
    let binding = binding(SessionId::new(), 7);
    let first = request(binding.clone(), ScrollDelta::Lines(point(0.0, 0.75)));
    let mut second = request(binding, ScrollDelta::Lines(point(0.0, 0.5)));
    second.screen_epoch = first.screen_epoch.wrapping_add(1);
    assert_eq!(accumulate(&mut state, &first, false).vertical, 0);
    assert_eq!(accumulate(&mut state, &second, false).vertical, 0);
}

/// The protocol mode supports mouse scroll events. The Shift key can still be used to force the screen back to the previous state when scrolling.
///
/// @author kongweiguang
#[test]
fn tracking_and_shift_choose_distinct_routes() {
    assert_eq!(
        route(
            2,
            1,
            modes(MouseTrackingMode::ButtonMotion, false, false),
            false
        ),
        WheelDispatch::Mouse {
            vertical: 2,
            horizontal: 1,
        }
    );
    assert_eq!(
        route(
            2,
            1,
            modes(MouseTrackingMode::ButtonMotion, false, false),
            true
        ),
        WheelDispatch::Scrollback { lines: 2 }
    );
}

/// In Windows and Linux, the Shift+vertical scroll wheel key combination is used to control the x-axis movement of the window. The root user should restore this behavior to its default state, i.e., using local scrollback mechanisms for window movement.
///
/// @author kongweiguang
#[test]
fn shifted_platform_axis_remapping_still_scrolls_terminal_history() {
    assert_eq!(
        route(
            0,
            3,
            modes(MouseTrackingMode::ButtonMotion, false, false),
            true
        ),
        WheelDispatch::Scrollback { lines: 3 }
    );
    assert_eq!(
        route(
            0,
            3,
            modes(MouseTrackingMode::ButtonMotion, true, false),
            true
        ),
        WheelDispatch::Scrollback { lines: 3 }
    );
}

/// After exiting, the read-only history panel ignores any remaining VT mouse/mouse alternative/slim-capability settings. The vertical wheel only requests local scrollbacks.
///
/// @author kongweiguang
#[test]
fn exited_history_uses_local_scrollback_despite_stale_tui_modes() {
    let steps = crate::root::terminal_wheel::accumulator::TerminalWheelSteps {
        vertical: 2,
        horizontal: 1,
    };
    let tracked = modes(MouseTrackingMode::AnyMotion, true, true);
    assert_eq!(
        dispatch_for_input_target(steps, tracked, false, false),
        WheelDispatch::Scrollback { lines: 2 }
    );
    assert_eq!(
        dispatch_for_input_target(steps, tracked, true, false),
        WheelDispatch::Scrollback { lines: 2 }
    );
    assert_eq!(
        dispatch_for_input_target(steps, tracked, false, true),
        WheelDispatch::Mouse {
            vertical: 2,
            horizontal: 1,
        }
    );
    let recovered = TerminalModes {
        alternate_screen: true,
        alternate_scroll: true,
        conpty_mouse_recovery: true,
        ..TerminalModes::default()
    };
    assert_eq!(
        dispatch_for_input_target(steps, recovered, false, false),
        WheelDispatch::Scrollback { lines: 2 }
    );
}

/// The regular scroll wheel on the alt screen follows the TUI mode. The Shift key is always used to select the local scrolling route.
///
/// @author kongweiguang
#[test]
fn alternate_screen_never_fakes_scrollback() {
    assert_eq!(
        route(1, 0, modes(MouseTrackingMode::None, true, false), false),
        WheelDispatch::Ignore
    );
    assert_eq!(
        route(
            1,
            0,
            modes(MouseTrackingMode::AnyMotion, true, false),
            false
        ),
        WheelDispatch::Mouse {
            vertical: 1,
            horizontal: 0,
        }
    );
    assert_eq!(
        route(1, 0, modes(MouseTrackingMode::AnyMotion, true, false), true),
        WheelDispatch::Scrollback { lines: 1 }
    );
}

/// The number of mouse reports for a single high-resolution event is limited, preventing the input FIFO from being fully occupied by the scroll wheel at one time per session.
///
/// @author kongweiguang
#[test]
fn mouse_reports_are_capped_per_axis() {
    assert_eq!(
        route(
            i32::MAX,
            i32::MIN,
            modes(MouseTrackingMode::AnyMotion, false, false),
            false
        ),
        WheelDispatch::Mouse {
            vertical: 32,
            horizontal: -32,
        }
    );
}

/// It does not support the case where the horizontal scroll wheel is used during mouse reporting, and thus the scroll wheel should not be misinterpreted as a vertical scroll operation.
///
/// @author kongweiguang
#[test]
fn horizontal_only_input_is_not_rewritten_as_vertical_scrollback() {
    assert_eq!(
        route(0, 3, modes(MouseTrackingMode::None, false, false), false),
        WheelDispatch::Ignore
    );
}

/// For regular scenarios without a mouse, continue pressing 1007 to toggle the direction keys on/off. Ignore any defaults or explicit settings provided by ConPTY. The path will not be rewritten.
///
/// @author kongweiguang
#[test]
fn non_mouse_alternate_screen_keeps_1007_arrow_fallback() {
    assert_eq!(
        route(1, 0, modes(MouseTrackingMode::None, true, true), false),
        WheelDispatch::AlternateScroll {
            key: kerminal_terminal::input::TerminalKey::Up,
            count: 1,
        }
    );
    assert_eq!(
        route(1, 0, modes(MouseTrackingMode::None, true, false), false),
        WheelDispatch::Ignore
    );
    assert_eq!(
        route(
            2,
            0,
            modes(MouseTrackingMode::ButtonMotion, true, true),
            false
        ),
        WheelDispatch::Mouse {
            vertical: 2,
            horizontal: 0,
        }
    );
}

/// The backup screen will retain the direction and number of steps taken during each event. The handling of direction keys will still be handled by the terminal’s encoder.
///
/// @author kongweiguang
#[test]
fn alternate_scroll_preserves_signed_multi_step_counts() {
    use kerminal_terminal::input::TerminalKey;

    for (vertical, key, count) in [(4, TerminalKey::Up, 4), (-3, TerminalKey::Down, 3)] {
        assert_eq!(
            route(
                vertical,
                2,
                modes(MouseTrackingMode::None, true, true),
                false
            ),
            WheelDispatch::AlternateScroll { key, count },
        );
    }
}

/// The i32 maximum value does not exceed the overflow limit when taking absolute values. The number of items that can be stored in one operation does not exceed the FIFO’s maximum capacity. The queue remains empty at all times.
///
/// @author kongweiguang
#[test]
fn alternate_scroll_caps_extreme_counts_and_ignores_zero() {
    use kerminal_terminal::input::TerminalKey;

    for (vertical, key) in [(i32::MAX, TerminalKey::Up), (i32::MIN, TerminalKey::Down)] {
        assert_eq!(
            route(
                vertical,
                0,
                modes(MouseTrackingMode::None, true, true),
                false
            ),
            WheelDispatch::AlternateScroll { key, count: 32 },
        );
    }
    assert_eq!(
        route(0, 0, modes(MouseTrackingMode::None, true, true), false),
        WheelDispatch::Ignore,
    );
}

/// The scrolling controls for the standby screen are handled by the unified terminal encoder. Therefore, the application_cursor function determines whether to use CSI or SS3 for scrolling.
///
/// @author kongweiguang
#[test]
fn alternate_scroll_key_obeys_application_cursor_mode() {
    let WheelDispatch::AlternateScroll { key, count } =
        route(1, 0, modes(MouseTrackingMode::None, true, true), false)
    else {
        panic!("alternate scroll should be a terminal cursor key");
    };
    assert_eq!(count, 1);
    for (application_cursor, expected) in [(false, b"\x1b[A".as_slice()), (true, b"\x1bOA")] {
        let modes = TerminalModes {
            alternate_screen: true,
            alternate_scroll: true,
            application_cursor,
            ..TerminalModes::default()
        };
        let event = TerminalInputEvent::Key(TerminalKeyEvent {
            key,
            phase: KeyPhase::Press,
            modifiers: Default::default(),
        });
        assert_eq!(encode_input(&event, modes).as_deref(), Some(expected));
    }
}

/// 1007: Do not handle lateral events. Shift prioritizes local scrolling, even if the terminal has enabled alternative displays and mouse reporting capabilities.
///
/// @author kongweiguang
#[test]
fn alternate_scroll_ignores_horizontal_while_shift_forces_local_scrollback() {
    assert_eq!(
        route(0, 2, modes(MouseTrackingMode::None, true, true), false),
        WheelDispatch::Ignore
    );
    assert_eq!(
        route(
            1,
            0,
            modes(MouseTrackingMode::ButtonMotion, true, true),
            true
        ),
        WheelDispatch::Scrollback { lines: 1 }
    );
}

/// The narrow capability recovery only occurs when the standby screen preempts key input on the
/// 1007 direction, causing a fallback and limited vertical mouse reporting. Explicit tracking and
/// explicit disabling capabilities remain unchanged on the main screen.
///
/// @author kongweiguang
#[test]
fn conpty_narrow_capability_recovers_only_alt_screen_vertical_wheel() {
    let recovered = TerminalModes {
        alternate_screen: true,
        alternate_scroll: true,
        conpty_mouse_recovery: true,
        ..TerminalModes::default()
    };
    assert_eq!(
        route(3, 2, recovered, false),
        WheelDispatch::Mouse {
            vertical: 3,
            horizontal: 0,
        }
    );
    assert_eq!(
        route(-40, 0, recovered, false),
        WheelDispatch::Mouse {
            vertical: -32,
            horizontal: 0,
        }
    );
    assert_eq!(route(0, 2, recovered, false), WheelDispatch::Ignore);
    assert_eq!(
        route(1, 0, recovered, true),
        WheelDispatch::Scrollback { lines: 1 }
    );
    assert_eq!(
        route(
            3,
            2,
            TerminalModes {
                mouse_tracking: MouseTrackingMode::ButtonMotion,
                ..recovered
            },
            false
        ),
        WheelDispatch::Mouse {
            vertical: 3,
            horizontal: 2,
        }
    );
    let explicit_1007_disabled = TerminalModes {
        conpty_mouse_recovery: false,
        ..recovered
    };
    assert_eq!(
        route(3, 0, explicit_1007_disabled, false),
        WheelDispatch::AlternateScroll {
            key: kerminal_terminal::input::TerminalKey::Up,
            count: 3,
        }
    );
    assert_eq!(
        route(
            3,
            0,
            TerminalModes {
                alternate_screen: true,
                alternate_scroll: false,
                conpty_mouse_recovery: false,
                ..TerminalModes::default()
            },
            false
        ),
        WheelDispatch::Ignore
    );
    assert_eq!(
        route(
            3,
            0,
            TerminalModes {
                alternate_scroll: false,
                ..recovered
            },
            false
        ),
        WheelDispatch::Ignore
    );
    assert_eq!(
        route(
            3,
            0,
            TerminalModes {
                alternate_screen: false,
                conpty_mouse_recovery: true,
                ..TerminalModes::default()
            },
            false
        ),
        WheelDispatch::Scrollback { lines: 3 }
    );
}

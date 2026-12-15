//! 固定 pane 滚轮余量、鼠标模式与替代屏幕的路由边界。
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

/// 构造一份固定 pane owner，使滚动状态测试只改变明确的会话代次。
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

/// 为状态测试构造有效度量和主屏默认策略，避免重复铺开无关事件字段。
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

/// 只组合路由测试关心的模式字段，默认关闭其余协议能力。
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

/// 从生产路由入口调用，避免测试维护第二份 dispatch 决策。
///
/// @author kongweiguang
fn route(vertical: i32, horizontal: i32, modes: TerminalModes, shift: bool) -> WheelDispatch {
    route_wheel(vertical, horizontal, modes, shift)
}

/// ConPTY 窄能力路由切换必须清掉旧余量，避免旧主屏半步与新备用屏半步合成一次错误输入。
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

/// 小数触控板增量必须同 pane 累计，SessionId 复用但 generation 改变时必须重新开始。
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

/// 同一会话重新进入备用屏后不能继承上一次屏幕的触控板余量。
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

/// 协议模式接收鼠标滚动，Shift 仍可在主屏强制回到本地 scrollback。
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

/// Windows 与 Linux 会把 Shift+竖向滚轮编码到 x 轴，Root 应恢复为本地 scrollback。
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

/// 退出后的只读历史 pane 忽略 VT 残留鼠标/备用屏/窄能力，竖向滚轮只请求本地 scrollback。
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

/// alt screen 的普通滚轮遵守 TUI 模式，Shift 则始终选择本地滚动路由。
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

/// 单个高分辨率事件的鼠标报告数有界，避免一次滚轮占满每会话输入 FIFO。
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

/// 不支持鼠标报告时横向滚轮不会被错误转换成纵向 scrollback。
///
/// @author kongweiguang
#[test]
fn horizontal_only_input_is_not_rewritten_as_vertical_scrollback() {
    assert_eq!(
        route(0, 3, modes(MouseTrackingMode::None, false, false), false),
        WheelDispatch::Ignore
    );
}

/// 普通无鼠标备用屏继续按 1007 默认/显式开关发送方向键或忽略，不被 ConPTY 恢复路径改写。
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

/// 备用屏替代滚动保留单事件的方向和步数，方向键仍由终端统一编码器处理。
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

/// i32 极值不会在取绝对值时溢出，单次方向键投递不超过 FIFO 保护上限，零步不入队。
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

/// 备用屏的滚动按键交给统一终端编码器，故 application_cursor 决定 CSI 或 SS3。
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

/// 1007 不接管横向事件；Shift 优先选择本地滚动，即使终端启用了备用屏与鼠标报告。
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

/// 窄能力恢复只在备用屏抢占 1007 方向键回退并输出有限纵向鼠标报告；
/// 显式追踪、显式关闭能力与主屏仍保持原路由。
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

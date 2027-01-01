//! Window-interaction regression for the built-in RDP canvas, authentication, and status cards.
//!
//! @author kongweiguang

use super::*;

/// A remote-closed event must drop the old handle immediately so retrying does not wait for close again.
#[gpui_kit::test]
fn rdp_closed_event_releases_session_before_retry(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicUsize::new(0));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands,
                closed: closed.clone(),
            }));
            view.pending_open = Some(PendingOpen::new());
            view.apply_event(
                RdpSessionEvent::Closed {
                    reason: RdpCloseReason::AuthFailed,
                    message: Some("authentication failed".into()),
                },
                cx,
            );
            assert!(view.session.is_none());
            assert!(view.pending_open.is_none());
            assert!(view.auth_failed);
            assert_eq!(closed.load(Ordering::SeqCst), 0);
        });
    });
}

/// A connected canvas receives final Chinese-IME commits without depending on shortcut capture.
#[gpui_kit::test]
fn rdp_ime_commit_works_without_shortcut_capture(app: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;

    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|window, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            assert!(!view.capturing);
            view.replace_text_in_range(None, "中文", window, cx);
        });
    });
    assert_eq!(
        *commands.lock().expect("commands"),
        vec![
            RdpInputCommand::UnicodeChar {
                ch: '中',
                pressed: true
            },
            RdpInputCommand::UnicodeChar {
                ch: '中',
                pressed: false
            },
            RdpInputCommand::UnicodeChar {
                ch: '文',
                pressed: true
            },
            RdpInputCommand::UnicodeChar {
                ch: '文',
                pressed: false
            },
        ]
    );
}

/// Fixed size ignores canvas DPI; adaptive size uses physical pixels while preserving protocol limits.
#[test]
fn rdp_display_options_choose_fixed_or_scaled_canvas_dimensions() {
    use gpui_kit::{point, px, size};
    let mut display = RdpDisplayOptions::default();
    let bounds = Some(Bounds::new(
        point(px(0.0), px(0.0)),
        size(px(801.0), px(600.0)),
    ));
    assert_eq!(display_dimensions(&display, bounds, 1.5), (1202, 900, 150));
    assert_eq!(display_dimensions(&display, None, 2.0), (1280, 720, 200));
    display.fullscreen = false;
    display.width = Some(1920);
    display.height = Some(1080);
    assert_eq!(display_dimensions(&display, bounds, 1.5), (1920, 1080, 150));
    display.height = None;
    assert_eq!(display_dimensions(&display, bounds, 1.5), (1202, 900, 150));
    assert_eq!(
        display_dimensions(&display, bounds, f32::NAN),
        (800, 600, 100)
    );
}

/// Window resizing debounces by size mode; adaptive and local 1:1 scaling do not affect each other.
#[gpui_kit::test]
fn rdp_resize_debounces_and_respects_fixed_mode(app: &mut TestAppContext) {
    use gpui_kit::{px, size};
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.display = Some(RdpDisplayOptions::default());
            cx.notify();
        })
    });
    visual.simulate_scale_factor_change(1.5);
    for (width, height) in [(800.0, 600.0), (900.0, 700.0)] {
        visual.simulate_resize(size(px(width), px(height)));
        visual.update(|window, app| window.draw(app).clear(app));
        visual.run_until_parked();
    }
    let (bounds, scale_factor) = visual.update(|window, app| {
        (
            view.read(app).canvas_bounds.expect("canvas bounds"),
            window.scale_factor(),
        )
    });
    assert_eq!(scale_factor, 1.5);
    let (width, height, scale_percent) =
        display_dimensions(&RdpDisplayOptions::default(), Some(bounds), scale_factor);
    assert!(commands.lock().expect("commands").is_empty());
    visual.executor().advance_clock(Duration::from_millis(350));
    visual.run_until_parked();
    assert_eq!(
        *commands.lock().expect("commands"),
        vec![RdpInputCommand::RequestResize {
            width,
            height,
            scale_percent
        }]
    );
    commands.lock().expect("commands").clear();
    visual.update(|_, app| {
        view.update(app, |view, _| {
            let display = view.display.as_mut().expect("display");
            display.fullscreen = false;
            display.width = Some(1920);
            display.height = Some(1080);
        })
    });
    visual.simulate_resize(size(px(1000.0), px(800.0)));
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_millis(350));
    visual.run_until_parked();
    assert!(commands.lock().expect("commands").is_empty());
    visual.update(|_, app| {
        view.update(app, |view, _| {
            view.display.as_mut().expect("display").fullscreen = true;
            view.saved.scale_mode = RdpScaleMode::Native;
        })
    });
    visual.simulate_resize(size(px(1100.0), px(800.0)));
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_millis(350));
    visual.run_until_parked();
    let bounds = visual.update(|_, app| view.read(app).canvas_bounds.expect("canvas bounds"));
    let (width, height, scale_percent) =
        display_dimensions(&RdpDisplayOptions::default(), Some(bounds), 1.5);
    assert_eq!(
        *commands.lock().expect("commands"),
        vec![RdpInputCommand::RequestResize {
            width,
            height,
            scale_percent,
        }]
    );
}

/// Real focus paths send keystrokes without shortcut capture, and input continues with clipboard sync after capture exits.
#[gpui_kit::test]
fn rdp_canvas_keyboard_focus_capture_and_clipboard(app: &mut TestAppContext) {
    use gpui_kit::{ClipboardItem, KeyUpEvent, Keystroke, Modifiers, MouseButton};
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|window, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.metadata.resolution = (1600, 900);
            view.visibility_changed(true, true, cx).expect("show");
            window.focus(&view.focus, cx);
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    commands.lock().expect("commands").clear();
    visual.simulate_keystrokes("a");
    visual.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("a").unwrap(),
    });
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::KeyScancode {
                scancode: 0x1e,
                kind: kerminal_application::connections::rdp_session::RdpScancodeKind::Normal,
                pressed: true
            })
    );
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::KeyScancode {
                scancode: 0x1e,
                kind: kerminal_application::connections::rdp_session::RdpScancodeKind::Normal,
                pressed: false
            })
    );
    visual.simulate_keystrokes("中");
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::UnicodeChar {
                ch: '中',
                pressed: true,
            })
    );
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.capturing = true;
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.simulate_modifiers_change(Modifiers {
        control: true,
        alt: true,
        shift: true,
        ..Default::default()
    });
    visual.update(|_, app| assert!(!view.read(app).capturing));
    visual.update(|window, app| window.draw(app).clear(app));
    visual.simulate_modifiers_change(Modifiers::none());
    visual.simulate_keystrokes("b");
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::KeyScancode {
                scancode: 0x30,
                kind: kerminal_application::connections::rdp_session::RdpScancodeKind::Normal,
                pressed: true
            })
    );
    visual.write_to_clipboard(ClipboardItem::new_string("latest clipboard".into()));
    let bounds = visual.update(|_, app| view.read(app).canvas_bounds.expect("canvas bounds"));
    visual.simulate_mouse_down(bounds.center(), MouseButton::Left, Modifiers::none());
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::SetClipboardText(
                "latest clipboard".into()
            ))
    );
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.visibility_changed(false, false, cx).expect("hide");
            assert!(!view.capturing);
            assert!(view.pressed_keys.is_empty());
            assert!(view.pressed_mouse.is_empty());
        })
    });
    let commands = commands.lock().unwrap();
    assert!(commands.contains(&RdpInputCommand::KeyScancode {
        scancode: 0x30,
        kind: kerminal_application::connections::rdp_session::RdpScancodeKind::Normal,
        pressed: false,
    }));
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, RdpInputCommand::MouseButton { pressed: false, .. }))
    );
}

/// Enter in the authentication-failure input must trigger the same immediate-retry flow as the button.
#[gpui_kit::test]
fn rdp_password_enter_retries_connection(app: &mut TestAppContext) {
    use gpui_kit::ElementId;
    let (_runtime, view, visual, _) = mount(app, false);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Failed);
            view.auth_failed = true;
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    let bounds = visual.update(|window, _| {
        let id: ElementId = "rdp-password-input".into();
        gpui_kit::base::test_support::find(window, &[], &id)
            .expect("password input")
            .bounds()
    });
    visual.simulate_click(bounds.center(), Default::default());
    visual.update(|window, app| window.draw(app).clear(app));
    visual.simulate_keystrokes("enter");
    visual.update(|_, app| {
        let view = view.read(app);
        assert_eq!(
            view.phase,
            RdpViewPhase::Session(RdpSessionPhase::ConnectingTcp)
        );
        assert!(view.pending_open.is_some());
    });
}

/// Local Alt-wheel panning never enters the remote; subsequent mouse hits must use the same scroll offset.
#[gpui_kit::test]
fn rdp_native_wheel_pans_and_keeps_pointer_aligned(app: &mut TestAppContext) {
    use gpui_kit::{Modifiers, MouseMoveEvent, ScrollDelta, ScrollEvent, point};
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.metadata.resolution = (3000, 2000);
            view.saved.scale_mode = RdpScaleMode::Native;
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    let bounds = visual.update(|_, app| view.read(app).canvas_bounds.expect("canvas bounds"));
    let position = bounds.center();
    visual.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Lines(point(0.0, -5.0)),
        modifiers: Modifiers {
            alt: true,
            ..Default::default()
        },
        ..Default::default()
    });
    visual.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Lines(point(0.0, -3.0)),
        modifiers: Modifiers {
            alt: true,
            shift: true,
            ..Default::default()
        },
        ..Default::default()
    });
    visual.update(|_, app| assert_eq!(view.read(app).native_scroll, (120.0, 200.0)));
    assert!(
        !commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| matches!(command, RdpInputCommand::MouseWheel { .. }))
    );
    visual.update(|window, app| window.draw(app).clear(app));
    visual.simulate_event(MouseMoveEvent {
        position,
        ..Default::default()
    });
    visual.run_until_parked();
    visual.executor().advance_clock(Duration::from_millis(8));
    visual.run_until_parked();
    let expected_x = (f32::from(position.x - bounds.origin.x) + 120.0) as u16;
    let expected_y = (f32::from(position.y - bounds.origin.y) + 200.0) as u16;
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::MouseMove {
                x: expected_x,
                y: expected_y
            })
    );
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.saved.scale_mode = RdpScaleMode::Fit;
            view.native_scroll = (0.0, 0.0);
            cx.notify();
            view.saved.scale_mode = RdpScaleMode::Native;
            view.native_scroll = (120.0, 200.0);
            view.apply_event(
                RdpSessionEvent::FrameResized {
                    width: 1600,
                    height: 900,
                    tile_size: 256,
                },
                cx,
            );
            assert_eq!(view.native_scroll, (0.0, 0.0));
        })
    });
}

/// In all three themes the error card stays inside the canvas, long errors wrap, and the password input remains fully visible.
#[gpui_kit::test]
fn rdp_status_card_wraps_errors_across_themes(app: &mut TestAppContext) {
    use gpui_kit::{ElementId, WindowAppearance, px, size};
    use kerminal_application::preferences::ThemeMode;
    let (_runtime, view, visual, _) = mount(app, false);
    visual.simulate_resize(size(px(420.0), px(500.0)));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Failed);
            view.auth_failed = true;
            view.detail = Some("连接失败，服务器返回了无法完成身份验证的错误。".repeat(5));
            cx.notify();
        })
    });
    for (mode, appearance) in [
        (ThemeMode::Light, WindowAppearance::Light),
        (ThemeMode::Dark, WindowAppearance::Dark),
        (ThemeMode::System, WindowAppearance::Dark),
    ] {
        visual.update(|_, app| {
            view.update(app, |_, cx| {
                crate::theme::apply_theme_mode(mode, appearance, cx)
            })
        });
        visual.update(|window, app| window.draw(app).clear(app));
        let card = visual.debug_bounds("rdp-status-card").expect("status card");
        let error = visual.debug_bounds("rdp-status-error").expect("error box");
        let input = visual.update(|window, _| {
            let id: ElementId = "rdp-password-input".into();
            gpui_kit::base::test_support::find(window, &[], &id)
                .expect("password")
                .bounds()
        });
        assert!(card.left() >= px(0.0) && card.right() <= px(420.0));
        assert!(error.left() >= card.left() && error.right() <= card.right());
        assert!(
            f32::from(error.size.height) > 30.0,
            "error must wrap into multiple lines"
        );
        assert!(input.left() >= card.left() && input.right() <= card.right());
    }
}

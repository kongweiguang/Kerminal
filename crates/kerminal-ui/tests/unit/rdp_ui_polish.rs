//! 内置 RDP 画布、认证与状态卡的窗口交互回归。
//!
//! @author kongweiguang

use super::*;

/// 远端已关闭的事件必须立即移除旧句柄，使重试无需再次等待关闭。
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

/// 已连接画布不依赖快捷键捕获即可接收中文输入法的最终提交。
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

/// 固定尺寸不受画布 DPI 影响，自适应尺寸使用物理像素且保留协议限制。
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

/// 自适应只发送最后一次真实窗口尺寸与 DPI；固定分辨率不请求远端 resize。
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
    assert!(commands.lock().expect("commands").is_empty());
}

/// 真实焦点路径无需快捷键捕获即可发按键，退出捕获后仍能继续输入并同步剪贴板。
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

/// 点击证书按钮应复制指纹，窄窗口中的主机长名称不能挤走连接操作。
#[gpui_kit::test]
fn rdp_certificate_button_copies_fingerprint_in_narrow_window(app: &mut TestAppContext) {
    use gpui_kit::{ElementId, px, size};
    let (_runtime, view, visual, _) = mount(app, false);
    visual.simulate_resize(size(px(500.0), px(500.0)));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.host_name = "a-very-long-remote-desktop-host-name".repeat(8);
            view.endpoint = "a-very-long-remote-endpoint.example:3389".repeat(8);
            view.metadata.cert_sha256 = Some("AA:BB:CC".into());
            cx.notify();
        })
    });
    let mut certificate = None;
    for width in [500.0, 320.0] {
        visual.simulate_resize(size(px(width), px(500.0)));
        visual.update(|window, app| window.draw(app).clear(app));
        visual.run_until_parked();
        visual.update(|window, app| window.draw(app).clear(app));
        for name in [
            "rdp-certificate",
            "rdp-capture",
            "rdp-special-keys",
            "rdp-scale",
            "rdp-connect",
        ] {
            let bounds = visual.update(|window, _| {
                let id: ElementId = name.into();
                gpui_kit::base::test_support::find(window, &[], &id)
                    .expect("toolbar action")
                    .bounds()
            });
            assert!(
                bounds.left() >= px(0.0) && bounds.right() <= px(width),
                "{name} at {width}: {bounds:?}"
            );
            if name == "rdp-certificate" {
                certificate = Some(bounds);
            }
        }
    }
    visual.simulate_click(
        certificate.expect("certificate").center(),
        Default::default(),
    );
    assert_eq!(
        visual
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some("AA:BB:CC")
    );
}

/// 认证失败输入框的 Enter 必须触发与按钮相同的立即重试流程。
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

/// 本地 Alt 滚轮平移不会进入远端；后续鼠标命中必须使用相同的滚动偏移。
#[gpui_kit::test]
fn rdp_native_wheel_pans_and_keeps_pointer_aligned(app: &mut TestAppContext) {
    use gpui_kit::{Modifiers, MouseMoveEvent, ScrollDelta, ScrollWheelEvent, point};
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
    visual.simulate_event(ScrollWheelEvent {
        position,
        delta: ScrollDelta::Lines(point(0.0, -5.0)),
        modifiers: Modifiers {
            alt: true,
            ..Default::default()
        },
        ..Default::default()
    });
    visual.simulate_event(ScrollWheelEvent {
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
    let scale_button = visual.update(|window, _| {
        let id: gpui_kit::ElementId = "rdp-scale".into();
        gpui_kit::base::test_support::find(window, &[], &id)
            .expect("scale button")
            .bounds()
    });
    visual.simulate_click(scale_button.center(), Default::default());
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            assert_eq!(view.saved.scale_mode, RdpScaleMode::Fit);
            assert_eq!(view.native_scroll, (0.0, 0.0));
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

/// 三种主题下错误卡片保持在画布内，长错误换行且密码输入完整可见。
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

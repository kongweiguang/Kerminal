//! Window-interaction regression for RDP toolbar menus and pointer events.
//!
//! @author kongweiguang

use super::*;

/// Each stage keeps only necessary actions; the certificate digest follows host state, and narrow windows must not squeeze out the three session controls.
#[gpui_kit::test]
fn rdp_toolbar_phases_and_certificate_summary(app: &mut TestAppContext) {
    use gpui_kit::{ElementId, px, size};
    let (_runtime, view, visual, _) = mount(app, false);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.host_name = "a-very-long-remote-desktop-host-name".repeat(8);
            view.endpoint = "remote.example:3389".into();
            view.metadata.cert_sha256 = Some("AA:BB:CC".into());
            view.metadata.cert_subject = Some("CN=remote".into());
            let summary = crate::features::rdp::toolbar::status_summary(view);
            assert!(summary.contains("AA:BB:CC"));
            assert!(summary.contains("CN=remote"));
            assert!(summary.contains("remote.example:3389"));
            cx.notify();
        });
    });
    for (phase, actions, overlay) in [
        (RdpViewPhase::Idle, vec![], true),
        (
            RdpViewPhase::Session(RdpSessionPhase::ConnectingTcp),
            vec!["rdp-connect"],
            false,
        ),
        (
            RdpViewPhase::Session(RdpSessionPhase::Connected),
            vec![
                "rdp-scale",
                "rdp-special-keys",
                "rdp-capture",
                "rdp-fullscreen",
            ],
            false,
        ),
        (
            RdpViewPhase::Session(RdpSessionPhase::Reconnecting),
            vec![
                "rdp-scale",
                "rdp-special-keys",
                "rdp-capture",
                "rdp-fullscreen",
            ],
            false,
        ),
        (
            RdpViewPhase::Session(RdpSessionPhase::Disconnected),
            vec![],
            true,
        ),
        (RdpViewPhase::Session(RdpSessionPhase::Failed), vec![], true),
    ] {
        visual.update(|_, app| {
            view.update(app, |view, cx| {
                view.phase = phase;
                cx.notify();
            })
        });
        for width in [500.0, 320.0] {
            visual.simulate_resize(size(px(width), px(500.0)));
            visual.update(|window, app| window.draw(app).clear(app));
            visual.run_until_parked();
            visual.update(|window, app| window.draw(app).clear(app));
            visual.update(|window, _| {
                for name in [
                    "rdp-certificate",
                    "rdp-connect",
                    "rdp-scale",
                    "rdp-special-keys",
                    "rdp-capture",
                    "rdp-fullscreen",
                    "rdp-overlay-connect",
                ] {
                    let id: ElementId = name.into();
                    let element = gpui_kit::base::test_support::find(window, &[], &id);
                    let expected =
                        actions.contains(&name) || (name == "rdp-overlay-connect" && overlay);
                    assert_eq!(element.is_some(), expected, "{phase:?}: {name}");
                    if actions.contains(&name) {
                        let element = element.expect("toolbar action");
                        if name == "rdp-capture" {
                            assert_eq!(
                                element.label(),
                                Some(crate::locale::text("锁定快捷键", "Lock shortcuts").as_ref())
                            );
                        }
                        if name == "rdp-special-keys" {
                            assert_eq!(
                                element.label(),
                                Some(crate::locale::text("快捷键", "Shortcuts").as_ref())
                            );
                        }
                        let bounds = element.bounds();
                        assert!(
                            bounds.left() >= px(0.0) && bounds.right() <= px(width),
                            "{name} at {width}: {bounds:?}"
                        );
                    }
                }
            });
        }
    }
}

/// Executes actions through real menu items and window hit-testing, avoiding verifying only the constructed menu strings.
fn click_rdp_menu_item(visual: &mut gpui_kit::VisualTestContext, label: &str) {
    visual.update(|window, app| window.draw(app).clear(app));
    let bounds = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|item| {
                item.role() == Some(gpui_kit::Role::MenuItem) && item.label() == Some(label)
            })
            .unwrap_or_else(|| panic!("missing menu item: {label}"))
            .bounds()
    });
    visual.simulate_click(bounds.center(), Default::default());
    visual.run_until_parked();
}

/// Controls repaint before clicking, ensuring the test reads the current layout rather than prior-frame coordinates.
fn click_rdp_toolbar(visual: &mut gpui_kit::VisualTestContext, id: &str) {
    visual.update(|window, app| window.draw(app).clear(app));
    let bounds = visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
            .expect("toolbar control")
            .bounds()
    });
    visual.simulate_click(bounds.center(), Default::default());
    visual.run_until_parked();
}

/// The lock button must be able to unlock again after real focus switches, and must not be re-opened in reverse by blur callbacks.
#[gpui_kit::test]
fn rdp_lock_shortcuts_button_toggles_capture(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands,
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            cx.notify();
        });
    });
    click_rdp_toolbar(visual, "rdp-capture");
    visual.update(|_, app| assert!(view.read(app).capturing));
    click_rdp_toolbar(visual, "rdp-capture");
    visual.update(|_, app| assert!(!view.read(app).capturing));
}

/// Resolution sends immediately and cancels the old debounce; menu-driven local scaling must not additionally change remote size.
#[gpui_kit::test]
fn rdp_display_menu_selects_fixed_adaptive_and_local_scale(app: &mut TestAppContext) {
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
            view.metadata.resolution = (1600, 900);
            cx.notify();
        })
    });
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
    click_rdp_toolbar(visual, "rdp-scale");
    visual.update(|window, app| window.draw(app).clear(app));
    visual.update(|window, _| {
        let labels: Vec<_> = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|item| item.role() == Some(gpui_kit::Role::MenuItem))
            .filter_map(|item| item.label().map(str::to_owned))
            .collect();
        for label in ["1920 × 1080", "1600 × 900", "1440 × 900", "1280 × 720"] {
            assert!(
                labels.iter().any(|entry| entry == label),
                "{label}: {labels:?}"
            );
        }
        assert!(labels.contains(&crate::locale::text("自适应窗口", "Fit window").to_string()));
        assert!(
            labels.contains(
                &crate::locale::text("原始尺寸 (1:1)", "Original size (1:1)").to_string()
            )
        );
    });
    click_rdp_menu_item(visual, "1920 × 1080");
    let scale_percent = visual.update(|_, app| {
        (view.read(app).scale_factor * 100.0)
            .round()
            .clamp(100.0, 500.0) as u16
    });
    assert_eq!(
        *commands.lock().unwrap(),
        vec![RdpInputCommand::RequestResize {
            width: 1920,
            height: 1080,
            scale_percent,
        }]
    );
    click_rdp_toolbar(visual, "rdp-scale");
    click_rdp_menu_item(
        visual,
        crate::locale::text("原始尺寸 (1:1)", "Original size (1:1)").as_ref(),
    );
    visual.update(|_, app| assert_eq!(view.read(app).saved.scale_mode, RdpScaleMode::Native));
    assert_eq!(commands.lock().unwrap().len(), 1);
    click_rdp_toolbar(visual, "rdp-scale");
    click_rdp_menu_item(
        visual,
        crate::locale::text("自适应窗口", "Fit window").as_ref(),
    );
    let (bounds, scale) = visual.update(|_, app| {
        let view = view.read(app);
        assert_eq!(view.saved.scale_mode, RdpScaleMode::Fit);
        assert!(view.display.as_ref().unwrap().fullscreen);
        (view.canvas_bounds, view.scale_factor)
    });
    let (width, height, scale_percent) =
        display_dimensions(&RdpDisplayOptions::default(), bounds, scale);
    assert_eq!(
        commands.lock().unwrap().last(),
        Some(&RdpInputCommand::RequestResize {
            width,
            height,
            scale_percent
        })
    );
    visual.executor().advance_clock(Duration::from_millis(350));
    visual.run_until_parked();
    assert_eq!(
        commands.lock().unwrap().len(),
        2,
        "过期窗口尺寸不能覆盖用户选择"
    );
}

/// Two Windows combos produce extended-Win and plain-letter scancodes through the actual menu and release in reverse order.
#[gpui_kit::test]
fn rdp_shortcuts_menu_sends_windows_combinations(app: &mut TestAppContext) {
    use kerminal_application::connections::rdp_session::RdpScancodeKind;
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            cx.notify();
        })
    });
    for (label, key) in [("Win+D", 0x20), ("Win+L", 0x26)] {
        click_rdp_toolbar(visual, "rdp-special-keys");
        visual.update(|window, app| window.draw(app).clear(app));
        visual.update(|window, _| {
            let labels: Vec<_> = gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .filter(|item| item.role() == Some(gpui_kit::Role::MenuItem))
                .filter_map(|item| item.label().map(str::to_owned))
                .collect();
            for name in [
                "Ctrl+Alt+Del",
                "Win",
                "Alt+Tab",
                "Win+D",
                "Win+L",
                "PrintScreen",
            ] {
                assert!(
                    labels.iter().any(|entry| entry == name),
                    "{name}: {labels:?}"
                );
            }
        });
        commands.lock().unwrap().clear();
        click_rdp_menu_item(visual, label);
        assert_eq!(
            *commands.lock().unwrap(),
            vec![
                RdpInputCommand::KeyScancode {
                    scancode: 0x5b,
                    kind: RdpScancodeKind::Extended,
                    pressed: true
                },
                RdpInputCommand::KeyScancode {
                    scancode: key,
                    kind: RdpScancodeKind::Normal,
                    pressed: true
                },
                RdpInputCommand::KeyScancode {
                    scancode: key,
                    kind: RdpScancodeKind::Normal,
                    pressed: false
                },
                RdpInputCommand::KeyScancode {
                    scancode: 0x5b,
                    kind: RdpScancodeKind::Extended,
                    pressed: false
                },
            ]
        );
    }
}

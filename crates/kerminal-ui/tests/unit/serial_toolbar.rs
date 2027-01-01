//! Serial port sends input and regresses to the boundary at the end of the field.
//!
//! @author kongweiguang

use super::{SerialDebugToolbar, line_control_request, line_ending_label, valid_hex_payload};
use crate::theme::ThemeTokens;
use gpui_kit::{TestAppContext, Window, base::test_support::find};
use kerminal_core::model::sessions::{SerialLineControl, SerialLineEnding};

/// The legal format must be consistent with that of the backend parser. Errors in certain bytes or characters that are not part of the ASCII range should not trigger any transmissions.
/// @author kongweiguang
#[test]
fn hex_input_accepts_whole_bytes_and_rejects_invalid_tokens() {
    for valid in ["00", "00 FF,0x01\t0Xab", "01234567"] {
        assert!(valid_hex_payload(valid), "{valid}");
    }
    for invalid in ["", " , \t", "0x", "A", "F 0", "00GG", "é0"] {
        assert!(!valid_hex_payload(invalid), "{invalid}");
    }
}

/// The end-of-line display method does not depend on localization settings. This ensures that the domain options received by the sender are consistent with those displayed to the user.
/// @author kongweiguang
#[test]
fn line_endings_keep_distinct_labels() {
    assert_eq!(line_ending_label(SerialLineEnding::Lf), "LF");
    assert_eq!(line_ending_label(SerialLineEnding::Cr), "CR");
    assert_eq!(line_ending_label(SerialLineEnding::CrLf), "CRLF");
}

/// The unknown route was explicitly set to be enabled for the first time. When switching one route, it is necessary to maintain the status of the devices on the other route as well.
/// @author kongweiguang
#[test]
fn line_control_handles_unknown_state_and_only_changes_the_selected_line() {
    assert_eq!(
        line_control_request(true, None),
        SerialLineControl {
            dtr: Some(true),
            rts: None
        }
    );
    assert_eq!(
        line_control_request(false, None),
        SerialLineControl {
            dtr: None,
            rts: Some(true)
        }
    );
    assert_eq!(
        line_control_request(true, Some(false)),
        SerialLineControl {
            dtr: Some(true),
            rts: None
        }
    );
    assert_eq!(
        line_control_request(false, Some(true)),
        SerialLineControl {
            dtr: None,
            rts: Some(false)
        }
    );
}

/// When comparing with the actual button boundaries, any verification failures occur only after the RTS phase has started. Only one space between each element and the end of the line is allowed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn hex_error_uses_only_trailing_space(app: &mut TestAppContext) {
    app.update(crate::init);
    let (toolbar, visual) = app.add_window_view(SerialDebugToolbar::new);
    toolbar.update(visual, |toolbar, cx| {
        toolbar.set_snapshot(Default::default(), None, None, false, cx);
    });
    let controls = |window: &Window| {
        [
            "serial-send-hex",
            "serial-line-ending",
            "serial-dtr",
            "serial-rts",
        ]
        .map(|id| find(window, &[], &id.into()).expect(id).bounds())
    };
    let error_id = "serial-hex-error".into();
    let before = visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(find(window, &[], &error_id).is_none());
        let bounds = controls(window);
        let gap = ThemeTokens::current(window, app).metrics.gap;
        assert_eq!(bounds[1].left() - bounds[0].right(), gap);
        bounds
    });
    visual.simulate_click(before[0].center(), Default::default());
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert_eq!(controls(window), before);
        let error = find(window, &[], &error_id).expect("Hex 错误提示");
        assert!(error.bounds().left() >= before[3].right());
        toolbar
            .read(app)
            .hex_input
            .clone()
            .update(app, |input, cx| {
                input.replace_all("00 FF", window, cx);
            });
    });
    visual.run_until_parked();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(find(window, &[], &error_id).is_none());
        assert_eq!(controls(window), before);
    });
}

mod events {
    use super::super::{SerialDebugToolbar, SerialToolbarEvent};
    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, Render, Subscription, TestAppContext, Window,
    };
    use kerminal_core::model::sessions::SerialDisplayOptions;
    use std::{cell::RefCell, rc::Rc};

    struct Harness {
        toolbar: Entity<SerialDebugToolbar>,
        events: Rc<RefCell<Vec<SerialToolbarEvent>>>,
        _subscription: Subscription,
    }

    impl Harness {
        /// Subscribe to events related to real tools. Device services are kept in a test environment, away from the main system.
        /// @author kongweiguang
        fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
            let toolbar = cx.new(|cx| SerialDebugToolbar::new(window, cx));
            let events = Rc::new(RefCell::new(Vec::new()));
            let captured = events.clone();
            let subscription =
                cx.subscribe(&toolbar, move |_, _, event: &SerialToolbarEvent, _| {
                    captured.borrow_mut().push(event.clone())
                });
            Self {
                toolbar,
                events,
                _subscription: subscription,
            }
        }
    }

    impl Render for Harness {
        /// Mount the real toolbar to execute input subscriptions and GPUI event distribution.
        /// @author kongweiguang
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.toolbar.clone()
        }
    }

    /// Both invalid and disabled statuses prevent messages from being sent. After correction, only the original Hex data will be published once.
    /// @author kongweiguang
    #[gpui_kit::test]
    fn invalid_disabled_and_valid_sends_have_distinct_outcomes(app: &mut TestAppContext) {
        app.update(crate::init);
        let slot = Rc::new(RefCell::new(None));
        let mount = slot.clone();
        let (_, visual) = app.add_window_view(move |window, cx| {
            let harness = cx.new(|cx| Harness::new(window, cx));
            *mount.borrow_mut() = Some(harness.clone());
            gpui_kit::base::Root::new(harness, window, cx)
        });
        let harness = slot.borrow_mut().take().expect("toolbar harness");
        visual.update(|window, app| {
            harness.update(app, |harness, cx| {
                harness.toolbar.update(cx, |toolbar, cx| {
                    toolbar
                        .hex_input
                        .update(cx, |input, cx| input.set_value("A", window, cx));
                    toolbar.send_hex(cx);
                    assert!(!toolbar.hex_error);
                    toolbar.set_snapshot(
                        SerialDisplayOptions::default(),
                        Some(false),
                        Some(false),
                        false,
                        cx,
                    );
                    toolbar.send_hex(cx);
                    assert!(toolbar.hex_error);
                    toolbar
                        .hex_input
                        .update(cx, |input, cx| input.set_value("00 FF", window, cx));
                    toolbar.send_hex(cx);
                    assert!(!toolbar.hex_error);
                });
            });
        });
        visual.run_until_parked();
        visual.update(|_, app| {
            let events = harness.read(app).events.borrow();
            assert_eq!(
                events.as_slice(),
                &[SerialToolbarEvent::SendHex("00 FF".into())]
            );
        });
    }
}

//! 串口发送输入与领域行尾的边界回归。
//!
//! @author kongweiguang

use super::{SerialDebugToolbar, line_control_request, line_ending_label, valid_hex_payload};
use crate::theme::ThemeTokens;
use gpui_kit::{TestAppContext, Window, base::test_support::find};
use kerminal_domain::sessions::{SerialLineControl, SerialLineEnding};

/// 合法格式与后端解析器保持一致，错误半字节和非 ASCII 不得触发发送。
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

/// 行尾展示不依赖本地化，确保发送方收到的领域选项与用户看到的一致。
/// @author kongweiguang
#[test]
fn line_endings_keep_distinct_labels() {
    assert_eq!(line_ending_label(SerialLineEnding::Lf), "LF");
    assert_eq!(line_ending_label(SerialLineEnding::Cr), "CR");
    assert_eq!(line_ending_label(SerialLineEnding::CrLf), "CRLF");
}

/// 未知线路首次明确设为开启，切换一路时必须保留另一路的设备状态。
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

/// 对照实际按钮边界，校验失败只在 RTS 后出现，发送与行尾之间始终只留一个组内间距。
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
    use kerminal_domain::sessions::SerialDisplayOptions;
    use std::{cell::RefCell, rc::Rc};

    struct Harness {
        toolbar: Entity<SerialDebugToolbar>,
        events: Rc<RefCell<Vec<SerialToolbarEvent>>>,
        _subscription: Subscription,
    }

    impl Harness {
        /// 订阅真实工具条事件，设备服务由测试保留在边界外。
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
        /// 挂载真实工具条以执行输入订阅和 GPUI 事件分发。
        /// @author kongweiguang
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.toolbar.clone()
        }
    }

    /// 无效和禁用状态都不能发送；修正后只发布一次原始 Hex 数据。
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

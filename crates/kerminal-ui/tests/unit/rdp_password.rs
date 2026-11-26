//! 一次性密码的键盘交互、粘贴边界和事件回归。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{ClipboardItem, Entity, TestAppContext, VisualTestContext};

use super::*;

/// 使用真实窗口焦点与键盘事件，避免仅测试内部密码缓冲而遗漏交互接线。
fn mount(app: &mut TestAppContext) -> (Entity<RdpPasswordInput>, &mut VisualTestContext) {
    app.update(gpui_kit::init);
    let slot = Rc::new(RefCell::new(None));
    let capture = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let input = cx.new(RdpPasswordInput::new);
        *capture.borrow_mut() = Some(input.clone());
        gpui_kit::base::Root::new(input, window, cx)
    });
    let input = slot.borrow_mut().take().expect("password input");
    visual.update(|window, app| {
        let focus = input.read(app).focus.clone();
        window.focus(&focus, app);
        window.draw(app).clear(app);
    });
    (input, visual)
}

/// 粘贴过滤控制字符并按完整 UTF-8 字符限长；Escape 清空，Enter 只发一次提交事件。
#[gpui_kit::test]
fn rdp_password_keyboard_paste_clear_and_submit(app: &mut TestAppContext) {
    let (input, visual) = mount(app);
    let mut events = visual.events(&input);
    visual.write_to_clipboard(ClipboardItem::new_string("甲\r\n乙\0c".into()));
    visual.simulate_keystrokes("ctrl-v");
    visual.update(|_, app| {
        input.update(app, |input, _| {
            assert_eq!(input.take().as_deref().map(String::as_str), Some("甲乙c"));
        })
    });
    visual.write_to_clipboard(ClipboardItem::new_string("platform paste".into()));
    visual.simulate_keystrokes("cmd-v");
    visual.update(|_, app| {
        input.update(app, |input, _| {
            assert_eq!(
                input.take().as_deref().map(String::as_str),
                Some("platform paste")
            );
        })
    });
    visual.write_to_clipboard(ClipboardItem::new_string("secret".into()));
    visual.simulate_keystrokes("ctrl-v escape");
    visual.update(|_, app| input.update(app, |input, _| assert!(input.take().is_none())));
    visual.simulate_keystrokes("enter");
    assert!(events.try_recv().is_ok());
    assert!(events.try_recv().is_err());
}

/// 超长粘贴不扩容或截断 UTF-8；丢弃的内容不会被追加到下一次密码。
#[gpui_kit::test]
fn rdp_password_paste_is_bounded_on_character_boundary(app: &mut TestAppContext) {
    let (input, visual) = mount(app);
    let initial_capacity = visual.update(|_, app| input.read(app).bytes.capacity());
    visual.write_to_clipboard(ClipboardItem::new_string("中".repeat(2000)));
    visual.simulate_keystrokes("ctrl-v");
    visual.update(|_, app| {
        input.update(app, |input, _| {
            assert_eq!(input.bytes.len(), 4095);
            assert_eq!(input.bytes.capacity(), initial_capacity);
            let password = input.take().expect("bounded password");
            assert_eq!(password.chars().count(), 1365);
            assert!(input.take().is_none());
        })
    });
}

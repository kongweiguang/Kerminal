//! One-time password keyboard interaction, paste boundaries, and event regression.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{ClipboardItem, Entity, TestAppContext, VisualTestContext};

use super::*;

/// Uses real window focus and keyboard events, avoiding tests of only the internal password buffer that miss interaction wiring.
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

/// Paste filters control characters and caps length at full UTF-8 characters; Escape clears, Enter emits the submit event exactly once.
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

/// Overlong paste neither grows the buffer nor truncates UTF-8; dropped content is never appended to the next password.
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

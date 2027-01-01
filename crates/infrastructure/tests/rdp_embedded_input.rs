//! A separate contract for RDP mouse and keyboard mapping, to avoid dependencies between real windows or servers.
//!
//! @author kongweiguang

use ironrdp_core::{decode, encode_vec};
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use kerminal_application::connections::rdp_session::{
    RdpInputCommand, RdpMouseButton, RdpScancodeKind, RdpSpecialKeyCombo,
};
use kerminal_infrastructure::connections::rdp_embedded::input::{
    RdpInputTranslator, coalesce_mouse_moves, slow_path_input,
};

/// Combine the button prefix and released state into a single input. This format allows for shared usage between input and state data.
fn key(scancode: u8, kind: RdpScancodeKind, pressed: bool) -> RdpInputCommand {
    RdpInputCommand::KeyScancode {
        scancode,
        kind,
        pressed,
    }
}

/// When moving continuously, only the last coordinate is retained. The movements before and after the button, as well as channel commands and key presses, are still sent in the original order.
#[test]
fn rdp_input_coalesces_moves_without_crossing_order_boundaries() {
    let click = RdpInputCommand::MouseButton {
        button: RdpMouseButton::Left,
        pressed: true,
        x: 2,
        y: 2,
    };
    let clipboard = RdpInputCommand::SetClipboardText("copy".to_owned());
    let resize = RdpInputCommand::RequestResize {
        width: 800,
        height: 600,
        scale_percent: 100,
    };
    let commands = vec![
        RdpInputCommand::MouseMove { x: 1, y: 1 },
        RdpInputCommand::MouseMove { x: 2, y: 2 },
        click.clone(),
        RdpInputCommand::MouseMove { x: 3, y: 3 },
        RdpInputCommand::MouseMove { x: 4, y: 4 },
        clipboard.clone(),
        RdpInputCommand::MouseMove { x: 5, y: 5 },
        resize.clone(),
        RdpInputCommand::MouseMove { x: 6, y: 6 },
        key(0x1e, RdpScancodeKind::Normal, true),
    ];
    let coalesced = coalesce_mouse_moves(commands);
    assert_eq!(
        coalesced,
        vec![
            RdpInputCommand::MouseMove { x: 2, y: 2 },
            click,
            RdpInputCommand::MouseMove { x: 4, y: 4 },
            clipboard,
            RdpInputCommand::MouseMove { x: 5, y: 5 },
            resize,
            RdpInputCommand::MouseMove { x: 6, y: 6 },
            key(0x1e, RdpScancodeKind::Normal, true),
        ]
    );
    let mut translator = RdpInputTranslator::default();
    let events: Vec<_> = coalesced[..2]
        .iter()
        .flat_map(|command| translator.translate(command).expect("mouse input"))
        .collect();
    assert_eq!(events.len(), 2);
    assert!(
        matches!(&events[0], FastPathInputEvent::MouseEvent(mouse) if (mouse.x_position, mouse.y_position) == (2, 2) && mouse.flags.contains(ironrdp_pdu::input::mouse::PointerFlags::MOVE))
    );
    assert!(
        matches!(&events[1], FastPathInputEvent::MouseEvent(mouse) if (mouse.x_position, mouse.y_position) == (2, 2) && mouse.flags.contains(ironrdp_pdu::input::mouse::PointerFlags::DOWN | ironrdp_pdu::input::mouse::PointerFlags::LEFT_BUTTON))
    );
}

/// In normal, E0, and E1 modes, differences between these formats can still be distinguished after real-time Fast-Path encoding. Any redundant data is not sent again.
#[test]
fn rdp_input_scancodes_roundtrip_all_prefixes() {
    let mut input = RdpInputTranslator::default();
    for (kind, flag) in [
        (RdpScancodeKind::Normal, KeyboardFlags::empty()),
        (RdpScancodeKind::Extended, KeyboardFlags::EXTENDED),
        (RdpScancodeKind::Extended1, KeyboardFlags::EXTENDED1),
    ] {
        for (pressed, expected_flags) in [(true, flag), (false, flag | KeyboardFlags::RELEASE)] {
            let events = input
                .translate(&key(0x1d, kind, pressed))
                .expect("key event");
            assert_eq!(
                events,
                vec![FastPathInputEvent::KeyboardEvent(expected_flags, 0x1d)]
            );
            let encoded = encode_vec(&events[0]).expect("encode");
            assert_eq!(
                decode::<FastPathInputEvent>(&encoded).expect("decode"),
                events[0]
            );
        }
        assert!(
            input
                .translate(&key(0x1d, kind, false))
                .expect("duplicate release")
                .is_empty()
        );
    }
}

/// Multilingual characters are transmitted in pairs according to the UTF-16 encoding scheme, with distinction made between the moment of pressing and releasing the button.
#[test]
fn rdp_input_unicode_uses_utf16_and_release_flags() {
    let mut input = RdpInputTranslator::default();
    let pressed = input
        .translate(&RdpInputCommand::UnicodeChar {
            ch: '😀',
            pressed: true,
        })
        .expect("press");
    assert_eq!(
        pressed,
        vec![
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xd83d),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xde00)
        ]
    );
    let released = input
        .translate(&RdpInputCommand::UnicodeChar {
            ch: '😀',
            pressed: false,
        })
        .expect("release");
    assert_eq!(
        released,
        vec![
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xd83d),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xde00)
        ]
    );
}

/// The combination key involves pressing the modifier key first, then releasing it. This does not affect the right Ctrl key that the user has already pressed.
#[test]
fn rdp_input_special_combo_and_modifier_release_preserve_state() {
    let mut input = RdpInputTranslator::default();
    input
        .translate(&key(0x1d, RdpScancodeKind::Extended, true))
        .expect("right ctrl");
    let events = input
        .translate(&RdpInputCommand::SendSpecialCombo(
            RdpSpecialKeyCombo::CtrlAltDel,
        ))
        .expect("combo");
    assert_eq!(
        events,
        vec![
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x38),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, 0x53),
            FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE,
                0x53
            ),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x38),
        ]
    );
    input
        .translate(&key(0x2a, RdpScancodeKind::Normal, true))
        .expect("shift");
    input
        .translate(&key(0x1e, RdpScancodeKind::Normal, true))
        .expect("ordinary key");
    let released = input
        .translate(&RdpInputCommand::ReleaseAllModifiers)
        .expect("release modifiers");
    assert_eq!(
        released,
        vec![
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x2a),
            FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE,
                0x1d
            )
        ]
    );
    assert_eq!(
        input
            .translate(&key(0x1e, RdpScancodeKind::Normal, false))
            .expect("ordinary release"),
        vec![FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::RELEASE,
            0x1e
        )]
    );
    for combo in [
        RdpSpecialKeyCombo::WinKey,
        RdpSpecialKeyCombo::AltTab,
        RdpSpecialKeyCombo::PrintScreen,
    ] {
        let events = input
            .translate(&RdpInputCommand::SendSpecialCombo(combo))
            .expect("special combo");
        assert!(events.len() >= 2);
        assert!(
            matches!(events.last(), Some(FastPathInputEvent::KeyboardEvent(flags, _)) if flags.contains(KeyboardFlags::RELEASE))
        );
    }
}

/// When the Fast-Path option is not selected, slow-speed inputs will still retain E1, Unicode, and lock bit synchronization features.
#[test]
fn rdp_input_slow_path_preserves_keyboard_and_sync_flags() {
    use ironrdp_pdu::input::{InputEvent, InputEventPdu, scan_code, sync};
    let events = vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, 0x1d),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE, 0x1d),
        FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0x4e2d),
        FastPathInputEvent::SyncEvent(SynchronizeFlags::CAPS_LOCK),
    ];
    let slow = slow_path_input(&events).expect("slow input");
    assert!(
        matches!(&slow.0[0], InputEvent::ScanCode(code) if code.flags.contains(scan_code::KeyboardFlags::EXTENDED_1 | scan_code::KeyboardFlags::DOWN))
    );
    assert!(
        matches!(&slow.0[1], InputEvent::ScanCode(code) if code.flags.contains(scan_code::KeyboardFlags::EXTENDED_1 | scan_code::KeyboardFlags::RELEASE))
    );
    assert!(matches!(&slow.0[2], InputEvent::Unicode(code) if code.unicode_code == 0x4e2d));
    assert!(
        matches!(&slow.0[3], InputEvent::Sync(event) if event.flags == sync::SyncToggleFlags::CAPS_LOCK)
    );
    let bytes = encode_vec(&slow).expect("encode slow input");
    assert_eq!(
        decode::<InputEventPdu>(&bytes).expect("decode slow input"),
        slow
    );
}

/// Mouse events use these coordinates. The maximum wheel value is processed in batches, without any truncation. Key locking is achieved through bit synchronization via the protocol.
#[test]
fn rdp_input_mouse_wheel_and_lock_state() {
    let mut input = RdpInputTranslator::default();
    let events = input
        .translate(&RdpInputCommand::MouseButton {
            button: RdpMouseButton::Back,
            pressed: true,
            x: 42,
            y: 31,
        })
        .expect("button");
    assert!(
        matches!(events.last(), Some(FastPathInputEvent::MouseEventEx(mouse)) if (mouse.x_position, mouse.y_position) == (42, 31))
    );
    let events = input
        .translate(&RdpInputCommand::MouseWheel {
            horizontal: true,
            delta_units: -600,
            x: 42,
            y: 31,
        })
        .expect("wheel");
    let steps: Vec<i16> = events
        .iter()
        .filter_map(|event| match event {
            FastPathInputEvent::MouseEvent(mouse) => Some(mouse.number_of_wheel_rotation_units),
            _ => None,
        })
        .collect();
    assert_eq!(steps, vec![-256, -256, -88]);
    let events = input
        .translate(&RdpInputCommand::SyncLockKeys {
            caps_lock: true,
            num_lock: false,
            scroll_lock: true,
        })
        .expect("sync");
    assert_eq!(
        events,
        vec![FastPathInputEvent::SyncEvent(
            SynchronizeFlags::CAPS_LOCK | SynchronizeFlags::SCROLL_LOCK
        )]
    );
}

//! File editor includes additional shortcut keys for pasting objects. Testing the boundaries of these shortcuts is necessary.
//!
//! @author kongweiguang

use super::is_shift_insert_paste;
use gpui_kit::{KeyDownEvent, Keystroke};

/// Construct key events that carry the semantic information related to AltGr/IME preferences, and verify whether these events are actually handled by the editor’s shortcut functions.
///
/// @author kongweiguang
fn key_event(binding: &'static str, prefer_character_input: bool) -> KeyDownEvent {
    KeyDownEvent {
        keystroke: Keystroke::parse(binding).expect("test keystroke must be valid"),
        is_held: false,
        prefer_character_input,
    }
}

/// Only those actions performed by pure Shift+Insert keys are mapped to the “Paste” function. IME characters, additional modifier keys, and other keys remain under their original routing schemes.
///
/// @author kongweiguang
#[test]
fn shift_insert_paste_respects_ime_and_modifier_boundaries() {
    assert!(is_shift_insert_paste(&key_event("shift-insert", false)));
    assert!(!is_shift_insert_paste(&key_event("shift-insert", true)));
    assert!(!is_shift_insert_paste(&key_event(
        "ctrl-shift-insert",
        false
    )));
    assert!(!is_shift_insert_paste(&key_event(
        "alt-shift-insert",
        false
    )));
    assert!(!is_shift_insert_paste(&key_event("shift-delete", false)));
}

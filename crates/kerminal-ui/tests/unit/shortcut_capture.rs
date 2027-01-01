//! The shortcut key recording restores the standardized modifier keys and terminal reserved keys of GPUI.
//!
//! @author kongweiguang

use super::shortcut_sequence_issue;
use crate::keybindings::KeybindingPlatform::{Linux, Mac, Windows};

/// GPUI distinguishes between individual system keys and Fn keys, assigning them to appropriate categories like “platform” or “function”. It is important to avoid confusing these keys with actual functional keys that can be used to execute commands.
///
/// @author kongweiguang
#[test]
fn standalone_gpui_modifiers_are_rejected() {
    for input in ["Ctrl", "Shift", "Alt", "Cmd", "Win", "Fn"] {
        assert!(
            shortcut_sequence_issue(input, Windows).is_some(),
            "modifier-only input must be rejected: {input}"
        );
    }
    assert!(shortcut_sequence_issue("Ctrl+Shift+F12", Windows).is_none());
}

/// Ctrl+Insert: In Windows/Linux, this key combination can be used for recording. It will only
/// perform copy operations when no matching configuration exists; otherwise, default copy operation
/// will be used instead. If a matching configuration is found, this key combination will take
/// precedence over other options. Ctrl+C and Ctrl+Shift+C functions in macOS are still controlled
/// by the terminal’s copy/interrupt mechanisms, so they are processed first.
///
/// @author kongweiguang
#[test]
fn ctrl_insert_is_recordable_on_windows_and_linux() {
    for platform in [Windows, Linux, Mac] {
        assert!(
            shortcut_sequence_issue("Ctrl+Insert", platform).is_none(),
            "Ctrl+Insert must stay configurable beside the default copy gesture"
        );
        assert!(shortcut_sequence_issue("Shift+Insert", platform).is_none());
    }
    for platform in [Windows, Linux, Mac] {
        assert!(shortcut_sequence_issue("Ctrl+C", platform).is_some());
        assert!(shortcut_sequence_issue("Ctrl+Shift+C", platform).is_some());
    }
    assert!(shortcut_sequence_issue("Cmd+C", Mac).is_some());
}

/// The edit button can still be used for existing configurations. The Tab navigation options in the recording interface are not used to prevent users from saving their changes.
///
/// @author kongweiguang
#[test]
fn existing_editing_keys_are_not_rejected() {
    for input in [
        "Tab",
        "Shift+Tab",
        "Enter",
        "Space",
        "Backspace",
        "Ctrl+Tab",
    ] {
        assert!(
            shortcut_sequence_issue(input, Windows).is_none(),
            "existing binding must stay valid: {input}"
        );
    }
}

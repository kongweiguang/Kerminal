//! The flow of events when the terminal receives a keydown signal is redirected to the platform's text channel. No attempt is made to impersonate a real window or PTY for acceptance.
//!
//! @author kongweiguang

use gpui_kit::{KeyDownEvent, Keystroke, Modifiers};
use kerminal_terminal::input::InputModifiers;

// The override priority of Ctrl+Insert is only applicable to non-MacOS testing environments. The import rules follow the same platform conditions.
#[cfg(not(target_os = "macos"))]
use super::ctrl_insert_override_wins;
use super::{
    KeyPhase, TerminalClipboardAction, TerminalInputEvent, TerminalKey, TerminalKeyEvent,
    TerminalModes, TerminalViewportScroll, consumed_terminal_shortcut_repeat, encode_input,
    platform_preferred_terminal_text, resolve_ctrl_insert_override, resolve_terminal_shortcut,
    terminal_clipboard_action_for_platform, terminal_clipboard_shortcut, terminal_key,
    terminal_key_down_event, terminal_key_input, terminal_key_release_input,
    viewport_scroll_action, viewport_scroll_action_for_keys,
};

/// The copy, search, and paste functions on the right rail still belong to the original session. The actions in the central layout can only be performed through the central pane.
#[test]
fn agent_terminal_cannot_close_or_split_the_central_workspace() {
    use super::{KeybindingAction, SessionOwner, terminal_action_can_target_workspace};
    use kerminal_domain::identity::{AgentSessionId, PaneId, TabId};

    let agent = SessionOwner::Agent {
        agent_session_id: AgentSessionId::parse("agent-test").unwrap(),
    };
    let workspace = SessionOwner::Ui {
        tab_id: TabId::parse("tab-test").unwrap(),
        pane_id: PaneId::parse("pane-test").unwrap(),
    };
    for action in [
        KeybindingAction::TerminalCloseTab,
        KeybindingAction::TerminalClosePane,
        KeybindingAction::TerminalSplitHorizontal,
        KeybindingAction::TerminalSplitVertical,
    ] {
        assert!(!terminal_action_can_target_workspace(action, &agent));
        assert!(terminal_action_can_target_workspace(action, &workspace));
    }
    for action in [
        KeybindingAction::TerminalSearch,
        KeybindingAction::TerminalPaste,
    ] {
        assert!(terminal_action_can_target_workspace(action, &agent));
    }
}

/// After the modification, only the newly pasted key will be effective in the terminal parser. The old keys will no longer be preempted by local clipboard gestures.
///
/// @author kongweiguang
#[test]
fn configured_paste_replaces_the_previous_terminal_shortcut() {
    let mut settings = kerminal_application::preferences::SettingsSnapshot::default();
    let paste = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.paste")
        .unwrap();
    let old = if cfg!(target_os = "macos") {
        paste.mac_binding = "Cmd+Shift+F12".to_owned();
        "cmd-v"
    } else if cfg!(target_os = "windows") {
        paste.windows_binding = "Ctrl+Shift+F12".to_owned();
        "ctrl-v"
    } else {
        paste.linux_binding = Some("Ctrl+Shift+F12".to_owned());
        "ctrl-shift-v"
    };
    let new = if cfg!(target_os = "macos") {
        "cmd-shift-f12"
    } else {
        "ctrl-shift-f12"
    };
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    let event = |text| KeyDownEvent {
        keystroke: Keystroke::parse(text).unwrap(),
        is_held: false,
        prefer_character_input: false,
    };
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event(old), false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event(new), false),
        super::keybindings::KeybindingDispatch::Action(
            crate::keybindings::KeybindingAction::TerminalPaste
        )
    );
}

/// According to the official platform guidelines, when character input is prioritized, the AltGr key will not trigger the corresponding application shortcut.
///
/// @author kongweiguang
#[test]
fn character_preference_keeps_altgr_in_the_terminal_input_path() {
    let mut settings = kerminal_application::preferences::SettingsSnapshot::default();
    let binding = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.search")
        .unwrap();
    binding.windows_binding = "Ctrl+Alt+E".to_owned();
    binding.mac_binding = "Ctrl+Alt+E".to_owned();
    binding.linux_binding = Some("Ctrl+Alt+E".to_owned());
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    let mut event = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-alt-e").unwrap(),
        is_held: false,
        prefer_character_input: true,
    };
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
    event.keystroke.key_char = Some("@".into());
    assert_eq!(platform_preferred_terminal_text(&event), Some("@"));
    event.keystroke.key_char = Some("\u{11}".into());
    assert_eq!(platform_preferred_terminal_text(&event), None);
    event.keystroke.key_char = Some("@".into());
    event.prefer_character_input = false;
    assert_eq!(platform_preferred_terminal_text(&event), None);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, false),
        super::keybindings::KeybindingDispatch::Action(
            crate::keybindings::KeybindingAction::TerminalSearch
        )
    );
}

/// The consumed chords are executed only once per segment. Neither holding down the keys nor releasing them during execution is allowed.
///
/// @author kongweiguang
#[test]
fn consumed_terminal_shortcut_repeats_are_swallowed_until_key_release() {
    let mut settings = kerminal_application::preferences::SettingsSnapshot::default();
    let paste = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.paste")
        .unwrap();
    paste.windows_binding = "Ctrl+K Ctrl+V".to_owned();
    paste.mac_binding = "Ctrl+K Ctrl+V".to_owned();
    paste.linux_binding = Some("Ctrl+K Ctrl+V".to_owned());
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    let event = |key: &'static str, is_held| KeyDownEvent {
        keystroke: Keystroke::parse(key).unwrap(),
        is_held,
        prefer_character_input: false,
    };
    let first = event("ctrl-k", false);
    let last = event("ctrl-v", false);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &first, false),
        super::keybindings::KeybindingDispatch::Pending
    );
    runtime.remember_terminal_shortcut_key(&first.keystroke);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event("ctrl-k", true), false),
        super::keybindings::KeybindingDispatch::Pending
    );
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &last, false),
        super::keybindings::KeybindingDispatch::Action(
            crate::keybindings::KeybindingAction::TerminalPaste
        )
    );
    runtime.remember_terminal_shortcut_key(&last.keystroke);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event("v", true), false),
        super::keybindings::KeybindingDispatch::Pending
    );
    assert!(runtime.release_terminal_shortcut_key(&Keystroke::parse("v").unwrap()));
    assert!(!runtime.release_terminal_shortcut_key(&Keystroke::parse("v").unwrap()));
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event("v", true), false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event("ctrl-x", true), false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
}

/// The changes to focus and configuration will also clear any consumed key presses from old terminals, preventing the situation where new targets are accidentally entered multiple times.
///
/// @author kongweiguang
#[test]
fn terminal_shortcut_repeat_tracking_is_reset_by_focus_and_configuration() {
    let settings = kerminal_application::preferences::SettingsSnapshot::default();
    let key = Keystroke::parse("ctrl-shift-v").unwrap();
    let event = KeyDownEvent {
        keystroke: key.clone(),
        is_held: true,
        prefer_character_input: false,
    };
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.remember_terminal_shortcut_key(&key);
    runtime.clear_terminal_shortcut_keys();
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
    runtime.remember_terminal_shortcut_key(&key);
    runtime.update(&settings.keybindings);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
    runtime.remember_terminal_shortcut_key(&key);
    let mut altgr = event.clone();
    altgr.prefer_character_input = true;
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &altgr, false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
    assert!(!runtime.release_terminal_shortcut_key(&key));
}

/// Test the direct construction of protocol events to avoid relying on the system keyboard layout to prevent ordinary characters from being misinterpreted.
///
/// @author kongweiguang
fn key(key: TerminalKey, modifiers: InputModifiers) -> TerminalKeyEvent {
    TerminalKeyEvent {
        key,
        phase: KeyPhase::Press,
        modifiers,
    }
}

/// Normal letters, numbers, spaces, and punctuation symbols must be reserved for use as WM_CHAR/platform commands. Invalid keys should not be sent to the FIFO.
///
/// @author kongweiguang
#[test]
fn legacy_printable_keys_remain_available_to_platform_text() {
    for character in ['e', 'f', '0', ' ', '.', '/', '_'] {
        assert!(
            terminal_key_input(
                key(TerminalKey::Character(character), InputModifiers::default()),
                TerminalModes::default(),
                Some(&character.to_string()),
            )
            .is_none(),
            "ordinary character must not suppress the platform text callback"
        );
    }
    assert!(
        terminal_key_input(
            key(
                TerminalKey::Character('a'),
                InputModifiers {
                    shift: true,
                    ..InputModifiers::default()
                },
            ),
            TerminalModes::default(),
            Some("A"),
        )
        .is_none()
    );
}

/// Control keys, Tab for autocompletion, and terminal navigation keys still need to be used carefully to avoid double-clicking on focus-related elements or platform text.
///
/// @author kongweiguang
#[test]
fn encoded_control_and_navigation_keys_remain_terminal_owned() {
    let modes = TerminalModes::default();
    for (event, expected) in [
        (
            key(TerminalKey::Tab, InputModifiers::default()),
            b"\t".as_slice(),
        ),
        (
            key(
                TerminalKey::Tab,
                InputModifiers {
                    shift: true,
                    ..InputModifiers::default()
                },
            ),
            b"\x1b[Z".as_slice(),
        ),
        (
            key(TerminalKey::Enter, InputModifiers::default()),
            b"\r".as_slice(),
        ),
        (
            key(TerminalKey::Up, InputModifiers::default()),
            b"\x1b[A".as_slice(),
        ),
        (
            key(
                TerminalKey::Character('c'),
                InputModifiers {
                    control: true,
                    ..InputModifiers::default()
                },
            ),
            b"\x03".as_slice(),
        ),
    ] {
        let input =
            terminal_key_input(event, modes, None).expect("encoded key stays terminal-owned");
        assert_eq!(encode_input(&input, modes).as_deref(), Some(expected));
    }
}

/// The Kitty full-key mode is handled by the same encoder. Only events that are accompanied by actual associated text are considered for tracking purposes, and thus no duplicate commits will be recorded.
///
/// @author kongweiguang
#[test]
fn kitty_report_all_retains_one_bound_key_with_associated_text() {
    let modes = TerminalModes {
        kitty_keyboard_flags: 0b1_1000,
        ..TerminalModes::default()
    };
    let input = terminal_key_input(
        key(TerminalKey::Character('a'), InputModifiers::default()),
        modes,
        Some("A"),
    )
    .expect("Kitty report-all must not fall through to raw text");
    assert!(matches!(&input, TerminalInputEvent::KeyWithText { text, .. } if text == "A"));
    assert!(encode_input(&input, modes).is_some());
}

/// Regular text is only generated once along the commit channel; it simulates splitting rather than sending any windowed input.
///
/// @author kongweiguang
#[test]
fn legacy_key_then_plain_commit_produces_text_once() {
    let modes = TerminalModes::default();
    let mut bytes = Vec::new();
    if let Some(input) = terminal_key_input(
        key(TerminalKey::Character('e'), InputModifiers::default()),
        modes,
        Some("e"),
    ) {
        bytes.extend(encode_input(&input, modes).expect("returned input encodes"));
    } else {
        bytes.extend(encode_input(&TerminalInputEvent::Text("e".to_owned()), modes).unwrap());
    }
    assert_eq!(bytes, b"e");
}

/// All Kitty flags share the same protocol encoding results. No key events will be lost due to the UI’s determination of whether a key is “printable” or not.
///
/// @author kongweiguang
#[test]
fn key_consumption_follows_encoder_across_all_kitty_flags() {
    for flags in 0..32 {
        let modes = TerminalModes {
            kitty_keyboard_flags: flags,
            ..TerminalModes::default()
        };
        for mut event in [
            key(TerminalKey::Character('a'), InputModifiers::default()),
            key(TerminalKey::Enter, InputModifiers::default()),
            key(
                TerminalKey::Character('a'),
                InputModifiers {
                    control: true,
                    alt: true,
                    ..InputModifiers::default()
                },
            ),
        ] {
            for phase in [KeyPhase::Press, KeyPhase::Repeat, KeyPhase::Release] {
                event.phase = phase;
                let expected = encode_input(&TerminalInputEvent::Key(event), modes);
                let routed = terminal_key_input(event, modes, None);
                assert_eq!(routed.is_some(), expected.is_some());
                assert_eq!(
                    routed.and_then(|input| encode_input(&input, modes)),
                    expected
                );
            }
        }
    }
}

/// The key-up mechanism only enters the FIFO when the encoder generates actual protocol bytes. Additionally, the Kitty event type still allows for the sending of release commands.
///
/// @author kongweiguang
#[test]
fn key_release_is_routed_only_when_the_terminal_protocol_encodes_it() {
    let modifiers = InputModifiers::default();
    assert!(
        terminal_key_release_input(TerminalKey::Up, modifiers, TerminalModes::default(),).is_none()
    );

    let kitty_modes = TerminalModes {
        kitty_keyboard_flags: 0b00010,
        ..TerminalModes::default()
    };
    let release = terminal_key_release_input(TerminalKey::Up, modifiers, kitty_modes)
        .expect("REPORT_EVENT_TYPES encodes a functional key release");
    assert!(encode_input(&release, kitty_modes).is_some());
}

/// Ctrl+C: Copies items when there is selection, otherwise it terminates the current operation. The paste key must be interpreted by the user-defined keymap.
///
/// @author kongweiguang
#[test]
fn clipboard_shortcuts_route_selection_and_interrupt_without_selection() {
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Character('c'), control, false, false),
        Some(TerminalClipboardAction::Interrupt)
    );
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Character('c'), control, true, false),
        Some(TerminalClipboardAction::CopySelection)
    );
    let control_shift = Modifiers {
        control: true,
        shift: true,
        ..Modifiers::default()
    };
    assert_eq!(
        terminal_clipboard_action_for_platform(
            TerminalKey::Character('C'),
            control_shift,
            false,
            false,
        ),
        Some(TerminalClipboardAction::CopySelection)
    );
    assert_eq!(
        terminal_clipboard_action_for_platform(
            TerminalKey::Character('v'),
            control_shift,
            false,
            false,
        ),
        None
    );
    assert_eq!(
        terminal_clipboard_action_for_platform(
            TerminalKey::Character('c'),
            Modifiers {
                control: true,
                alt: true,
                ..Modifiers::default()
            },
            true,
            false,
        ),
        None
    );
}

/// Construct a single regular keydown event. The special test only concerns the KeyStroke and platform priority flags.
///
/// @author kongweiguang
fn key_down(text: &str) -> KeyDownEvent {
    let os = crate::keybindings::KeybindingPlatform::current().operating_system();
    KeyDownEvent {
        keystroke: Keystroke::parse_with_os(text, os).unwrap(),
        is_held: false,
        prefer_character_input: false,
    }
}

/// The pressing, repetition, and release of the letter “f” must occur using the same key. This ensures that the Kitty application receives complete events without any gaps.
///
/// @author kongweiguang
#[test]
fn letter_f_keeps_its_keyboard_identity_in_all_phases() {
    let modes = TerminalModes {
        kitty_keyboard_flags: 0b01010,
        ..TerminalModes::default()
    };
    let modifiers = InputModifiers::default();
    let mut event = key_down("f");
    for (held, expected) in [(false, b"\x1b[102;1:1u"), (true, b"\x1b[102;1:2u")] {
        event.is_held = held;
        let key = terminal_key_down_event(&event, modifiers).unwrap();
        let input = terminal_key_input(key, modes, None).unwrap();
        assert_eq!(
            encode_input(&input, modes).as_deref(),
            Some(expected.as_slice())
        );
    }
    let key = terminal_key(&event.keystroke.key).unwrap();
    let release = terminal_key_release_input(key, modifiers, modes).unwrap();
    assert_eq!(
        encode_input(&release, modes).as_deref(),
        Some(b"\x1b[102;1:3u".as_slice())
    );
    assert_eq!(terminal_key("f1"), Some(TerminalKey::Function(1)));
    assert_eq!(terminal_key("F35"), Some(TerminalKey::Function(35)));
    for unsupported in ["f0", "f36", "f256", "fn"] {
        assert_eq!(terminal_key(unsupported), None, "{unsupported}");
    }
}

/// The system keys must have clear mappings, to prevent conflicts with combinations like Ctrl+Menu, which might accidentally send back carriage returns or other control characters.
///
/// @author kongweiguang
#[test]
fn modified_named_keys_do_not_fall_back_to_their_first_character() {
    for key in ["ctrl-menu", "alt-back", "ctrl-alt-forward"] {
        let event = key_down(key);
        let modifiers = super::super::input_modifiers(event.keystroke.modifiers);
        assert_eq!(terminal_key_down_event(&event, modifiers), None, "{key}");
    }
    let event = key_down("ctrl-f");
    let modifiers = super::super::input_modifiers(event.keystroke.modifiers);
    let input = TerminalInputEvent::Key(terminal_key_down_event(&event, modifiers).unwrap());
    assert_eq!(
        encode_input(&input, TerminalModes::default()),
        Some(vec![0x06])
    );
}

/// The compatible gestures supported by Windows can still be used in empty configurations. At the same time, they follow the priority rules established by precise modifier keys and combination keys.
///
/// @author kongweiguang
#[cfg(target_os = "windows")]
#[test]
fn windows_ctrl_shift_v_is_an_exact_paste_fallback() {
    use super::keybindings::{KeybindingDispatch, RootKeybindingRuntime};
    use crate::keybindings::KeybindingAction;

    let mut runtime = RootKeybindingRuntime::default();
    let event = key_down("ctrl-shift-v");
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, false),
        KeybindingDispatch::Action(KeybindingAction::TerminalPaste)
    );
    let mut held = event.clone();
    held.is_held = true;
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &held, false),
        KeybindingDispatch::Unhandled
    );
    for key in ["ctrl-v", "shift-v", "ctrl-alt-shift-v", "cmd-ctrl-shift-v"] {
        assert_eq!(
            resolve_terminal_shortcut(&mut runtime, &key_down(key), false),
            KeybindingDispatch::Unhandled,
            "{key}"
        );
    }

    let mut settings = kerminal_application::preferences::SettingsSnapshot::default();
    let search = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.search")
        .unwrap();
    search.windows_binding = "Ctrl+Shift+V Ctrl+K".to_owned();
    runtime.update(&settings.keybindings);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, false),
        KeybindingDispatch::Pending
    );
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &key_down("ctrl-k"), false),
        KeybindingDispatch::Action(KeybindingAction::TerminalSearch)
    );
}

/// The default paste key and the standard gesture should remain available simultaneously. This means that both the new settings and the old configurations where paste actions were not saved will be honored.
///
/// @author kongweiguang
#[test]
fn shift_insert_pastes_alongside_the_configured_default() {
    use super::keybindings::{KeybindingDispatch, RootKeybindingRuntime};
    use crate::keybindings::KeybindingAction;

    let settings = kerminal_application::preferences::SettingsSnapshot::default();
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    let default_paste = if cfg!(target_os = "macos") {
        "cmd-v"
    } else if cfg!(target_os = "windows") {
        "ctrl-v"
    } else {
        "ctrl-shift-v"
    };
    let paste = KeybindingDispatch::Action(KeybindingAction::TerminalPaste);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &key_down(default_paste), false),
        paste
    );
    let shift_insert = key_down("shift-insert");
    let expected = if cfg!(any(target_os = "windows", target_os = "linux")) {
        paste
    } else {
        KeybindingDispatch::Unhandled
    };
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &shift_insert, false),
        expected
    );
    runtime.update(&[]);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &shift_insert, false),
        expected
    );
}

/// Additional modifier keys, platform-specific characters, and shortcuts that do not belong to any specific category will continue to follow the original input path.
///
/// @author kongweiguang
#[test]
fn shift_insert_paste_requires_an_exact_initial_stroke() {
    use super::keybindings::{KeybindingDispatch, RootKeybindingRuntime};

    let mut runtime = RootKeybindingRuntime::default();
    for key in ["insert", "ctrl-shift-insert", "alt-shift-insert"] {
        assert_eq!(
            resolve_terminal_shortcut(&mut runtime, &key_down(key), false),
            KeybindingDispatch::Unhandled,
            "{key} must retain its terminal routing"
        );
    }
    let event = key_down("shift-insert");
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &event, true),
        KeybindingDispatch::Unhandled
    );
    for modifiers in [
        Modifiers {
            platform: true,
            ..event.keystroke.modifiers
        },
        Modifiers {
            function: true,
            ..event.keystroke.modifiers
        },
    ] {
        let mut changed = event.clone();
        changed.keystroke.modifiers = modifiers;
        assert_eq!(
            resolve_terminal_shortcut(&mut runtime, &changed, false),
            KeybindingDispatch::Unhandled
        );
    }
    let mut preferred = event.clone();
    preferred.prefer_character_input = true;
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &preferred, false),
        KeybindingDispatch::Unhandled
    );
    let mut held = event;
    held.is_held = true;
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &held, false),
        KeybindingDispatch::Unhandled
    );
}

/// It’s recommended to use custom actions and combination sequences instead, to avoid accidentally using the Shift+Insert key combination after the upgrade. This will prevent unexpected pasting of text.
///
/// @author kongweiguang
#[test]
fn configured_shortcuts_take_priority_over_shift_insert_paste() {
    use super::keybindings::{KeybindingDispatch, RootKeybindingRuntime};
    use crate::keybindings::KeybindingAction;

    let mut settings = kerminal_application::preferences::SettingsSnapshot::default();
    let shift_insert = key_down("shift-insert");
    let ctrl_k = key_down("ctrl-k");
    let mut runtime = RootKeybindingRuntime::default();
    for sequence in ["Shift+Insert", "Shift+Insert Ctrl+K", "Ctrl+K Shift+Insert"] {
        let search = settings
            .keybindings
            .iter_mut()
            .find(|binding| binding.action == "terminal.search")
            .unwrap();
        search.windows_binding = sequence.to_owned();
        search.mac_binding = sequence.to_owned();
        search.linux_binding = Some(sequence.to_owned());
        runtime.update(&settings.keybindings);
        let last = match sequence {
            "Shift+Insert Ctrl+K" => {
                assert_eq!(
                    resolve_terminal_shortcut(&mut runtime, &shift_insert, false),
                    KeybindingDispatch::Pending
                );
                &ctrl_k
            }
            "Ctrl+K Shift+Insert" => {
                assert_eq!(
                    resolve_terminal_shortcut(&mut runtime, &ctrl_k, false),
                    KeybindingDispatch::Pending
                );
                &shift_insert
            }
            _ => &shift_insert,
        };
        assert_eq!(
            resolve_terminal_shortcut(&mut runtime, last, false),
            KeybindingDispatch::Action(KeybindingAction::TerminalSearch)
        );
    }
}

/// Set the paste action to the same sequence across all three platform fields, to avoid testing variations due to different host platforms.
///
/// @author kongweiguang
#[cfg(not(target_os = "macos"))]
fn settings_with_terminal_paste(
    sequence: &str,
) -> kerminal_application::preferences::SettingsSnapshot {
    let mut settings = kerminal_application::preferences::SettingsSnapshot::default();
    let paste = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.paste")
        .unwrap();
    paste.windows_binding = sequence.to_owned();
    paste.mac_binding = sequence.to_owned();
    paste.linux_binding = Some(sequence.to_owned());
    settings
}

/// The Ctrl+Insert key combination configured by the user is first parsed using the existing keymap. If the combination matches any key in the map, the default copy operation is skipped. Only when no keys match the combination does a copy operation occur.
///
/// @author kongweiguang
#[cfg(not(target_os = "macos"))]
#[test]
fn configured_ctrl_insert_precedes_the_default_copy_gesture() {
    let event = key_down("ctrl-insert");
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&kerminal_application::preferences::SettingsSnapshot::default().keybindings);
    let unconfigured =
        resolve_ctrl_insert_override(&mut runtime, TerminalKey::Insert, &event, false);
    assert_eq!(
        unconfigured,
        Some(super::keybindings::KeybindingDispatch::Unhandled)
    );
    assert!(!ctrl_insert_override_wins(unconfigured.as_ref()));
    assert_eq!(
        terminal_clipboard_shortcut(TerminalKey::Insert, &event, true, false),
        Some(TerminalClipboardAction::CopySelection)
    );

    let settings = settings_with_terminal_paste("Ctrl+Insert");
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    let configured = resolve_ctrl_insert_override(&mut runtime, TerminalKey::Insert, &event, false);
    assert_eq!(
        configured,
        Some(super::keybindings::KeybindingDispatch::Action(
            crate::keybindings::KeybindingAction::TerminalPaste
        ))
    );
    assert!(ctrl_insert_override_wins(configured.as_ref()));
}

/// When Ctrl+Insert is used as the last segment of a configured multi-segment sequence, or as a prefix for such a sequence, it must override the default copy behavior.
///
/// @author kongweiguang
#[cfg(not(target_os = "macos"))]
#[test]
fn ctrl_insert_keeps_configured_sequence_priority_over_local_copy() {
    let settings = settings_with_terminal_paste("Ctrl+K Ctrl+Insert");
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &key_down("ctrl-k"), false),
        super::keybindings::KeybindingDispatch::Pending
    );
    let second = resolve_ctrl_insert_override(
        &mut runtime,
        TerminalKey::Insert,
        &key_down("ctrl-insert"),
        false,
    );
    assert_eq!(
        second,
        Some(super::keybindings::KeybindingDispatch::Action(
            crate::keybindings::KeybindingAction::TerminalPaste
        ))
    );
    assert!(ctrl_insert_override_wins(second.as_ref()));

    // Ctrl+Insert can also be used as a prefix. In this case, it’s necessary to keep waiting for the next segment to be processed; you cannot select and copy them immediately.
    let settings = settings_with_terminal_paste("Ctrl+Insert Ctrl+V");
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    runtime.update(&settings.keybindings);
    let prefix = resolve_ctrl_insert_override(
        &mut runtime,
        TerminalKey::Insert,
        &key_down("ctrl-insert"),
        false,
    );
    assert_eq!(
        prefix,
        Some(super::keybindings::KeybindingDispatch::Pending)
    );
    assert!(ctrl_insert_override_wins(prefix.as_ref()));
}

/// Only those precise physical key combinations that are independent of case/spell input methods, such as Ctrl+Insert, will be considered for priority processing in the keymap.
///
/// @author kongweiguang
#[test]
fn ctrl_insert_override_only_accepts_exact_physical_shortcut() {
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    let event = key_down("ctrl-insert");
    for modifiers in [
        Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            alt: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            platform: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            function: true,
            ..Modifiers::default()
        },
        Modifiers {
            platform: true,
            ..Modifiers::default()
        },
    ] {
        let mut mixed = event.clone();
        mixed.keystroke.modifiers = modifiers;
        assert_eq!(
            resolve_ctrl_insert_override(&mut runtime, TerminalKey::Insert, &mixed, false),
            None,
            "mixed modifiers must keep their original routing"
        );
    }

    let mut altgr = event.clone();
    altgr.prefer_character_input = true;
    assert_eq!(
        resolve_ctrl_insert_override(&mut runtime, TerminalKey::Insert, &altgr, false),
        None
    );
    assert_eq!(
        resolve_ctrl_insert_override(&mut runtime, TerminalKey::Insert, &event, true),
        None
    );
    // Ctrl+C will still be processed by the original clipboard/interrupt handling mechanism. It will not trigger any special handling due to Ctrl+Insert.
    assert_eq!(
        resolve_ctrl_insert_override(&mut runtime, TerminalKey::Character('c'), &event, false),
        None
    );
    if cfg!(target_os = "macos") {
        assert_eq!(
            resolve_ctrl_insert_override(&mut runtime, TerminalKey::Insert, &event, false),
            None
        );
    }
}

/// In Windows/Linux, you can use Ctrl+Insert to copy items in Zed/Windows Terminal. However, this operation should not be used on macOS or in mixed environments.
///
/// Even when there is no choice, the copy operation still occurs. The selection tool ends with “None”, resulting in the button being pressed, but without any changes to the clipboard or terminal contents.
///
/// @author kongweiguang
#[test]
fn ctrl_insert_is_a_windows_linux_copy_shortcut_only() {
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Insert, control, false, false),
        Some(TerminalClipboardAction::CopySelection)
    );
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Insert, control, true, false),
        Some(TerminalClipboardAction::CopySelection)
    );
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Insert, control, true, true),
        None
    );
    for modifiers in [
        Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            platform: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            function: true,
            ..Modifiers::default()
        },
        Modifiers {
            control: true,
            alt: true,
            ..Modifiers::default()
        },
        Modifiers::default(),
    ] {
        assert_eq!(
            terminal_clipboard_action_for_platform(TerminalKey::Insert, modifiers, true, false),
            None,
            "mixed modifiers must not trigger the local copy shortcut"
        );
    }
}

/// When the clipboard only shows physical editing buttons: After disabling Mac’s “Option-as-Meta”
/// function, Cmd+Option+C still needs to be excluded from the list of possible actions. In Windows,
/// the combination of Win+C, as well as Win/Ctrl/Shift/Fn, should not be used to trigger local
/// copying operations accidentally.
///
/// @author kongweiguang
#[test]
fn clipboard_uses_raw_physical_modifiers_without_mixed_shortcuts() {
    let command = Modifiers {
        platform: true,
        ..Modifiers::default()
    };
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Character('c'), command, false, true,),
        Some(TerminalClipboardAction::CopySelection)
    );
    assert_eq!(
        terminal_clipboard_action_for_platform(TerminalKey::Character('c'), command, false, false,),
        None,
        "Win+C is a system shortcut, not a terminal copy"
    );
    for modifiers in [
        Modifiers {
            platform: true,
            alt: true,
            ..Modifiers::default()
        },
        Modifiers {
            platform: true,
            control: true,
            ..Modifiers::default()
        },
        Modifiers {
            platform: true,
            shift: true,
            ..Modifiers::default()
        },
        Modifiers {
            platform: true,
            function: true,
            ..Modifiers::default()
        },
    ] {
        assert_eq!(
            terminal_clipboard_action_for_platform(
                TerminalKey::Character('c'),
                modifiers,
                true,
                true,
            ),
            None,
            "macOS copy must use exact raw Cmd+C modifiers"
        );
    }
}

/// When the IME combination or AltGr declaration character takes precedence, even if the physical combination is like copying, the text channel must be returned.
///
/// @author kongweiguang
#[test]
fn clipboard_shortcut_honors_character_input_and_ime_gate() {
    let ctrl_insert = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-insert").unwrap(),
        is_held: false,
        prefer_character_input: false,
    };
    assert_eq!(
        terminal_clipboard_shortcut(TerminalKey::Insert, &ctrl_insert, true, false),
        terminal_clipboard_action_for_platform(
            TerminalKey::Insert,
            ctrl_insert.keystroke.modifiers,
            true,
            cfg!(target_os = "macos"),
        )
    );
    let mut gated = ctrl_insert.clone();
    gated.prefer_character_input = true;
    assert_eq!(
        terminal_clipboard_shortcut(TerminalKey::Insert, &gated, true, false),
        None
    );
    assert_eq!(
        terminal_clipboard_shortcut(TerminalKey::Insert, &ctrl_insert, true, true),
        None
    );

    let ctrl_c = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-c").unwrap(),
        is_held: false,
        prefer_character_input: false,
    };
    assert_eq!(
        terminal_clipboard_shortcut(TerminalKey::Character('c'), &ctrl_c, false, false),
        Some(TerminalClipboardAction::Interrupt)
    );
}

/// After registering the physical primary key through local replication, any modifier keys that are released before the final keyup operation will be processed as consumed.
///
/// @author kongweiguang
#[test]
fn local_copy_repeat_tracking_survives_modifier_release() {
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    let press = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-insert").unwrap(),
        is_held: false,
        prefer_character_input: false,
    };
    runtime.remember_terminal_shortcut_key(&press.keystroke);
    let repeat_without_control = KeyDownEvent {
        keystroke: Keystroke::parse("insert").unwrap(),
        is_held: true,
        prefer_character_input: false,
    };
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &repeat_without_control, false),
        super::keybindings::KeybindingDispatch::Pending
    );
    assert!(runtime.release_terminal_shortcut_key(&repeat_without_control.keystroke));
    assert_eq!(
        resolve_terminal_shortcut(&mut runtime, &repeat_without_control, false),
        super::keybindings::KeybindingDispatch::Unhandled
    );
}

/// For the “copy/paste” action where the long press occurs after the copy has been performed, the
/// action must be recalculated before it can be recognized. For example, Ctrl+C after the selection
/// has disappeared cannot be interpreted as an Interrupt. Similarly, the custom shortcut
/// “Shift+Insert” cannot cause items from earlier clipboard states to be pasted into the terminal,
/// even when the Shift key is released first.
///
/// @author kongweiguang
#[test]
fn consumed_copy_and_paste_repeats_cannot_recompute_into_other_actions() {
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    let copy_press = Keystroke::parse("ctrl-c").unwrap();
    runtime.remember_terminal_shortcut_key(&copy_press);
    let copy_repeat = KeyDownEvent {
        keystroke: copy_press,
        is_held: true,
        prefer_character_input: false,
    };
    // After the selection is removed, the original combination will be recalculated as an “Interrupt”. However, tracking must still take precedence over all other considerations.
    assert_eq!(
        terminal_clipboard_action_for_platform(
            TerminalKey::Character('c'),
            copy_repeat.keystroke.modifiers,
            false,
            false,
        ),
        Some(TerminalClipboardAction::Interrupt)
    );
    assert!(consumed_terminal_shortcut_repeat(&runtime, &copy_repeat));

    let mut paste_runtime = super::keybindings::RootKeybindingRuntime::default();
    paste_runtime.remember_terminal_shortcut_key(&Keystroke::parse("shift-insert").unwrap());
    let paste_repeat = KeyDownEvent {
        keystroke: Keystroke::parse("insert").unwrap(),
        is_held: true,
        prefer_character_input: false,
    };
    assert!(consumed_terminal_shortcut_repeat(
        &paste_runtime,
        &paste_repeat
    ));
    assert_eq!(
        terminal_clipboard_action_for_platform(
            TerminalKey::Insert,
            paste_repeat.keystroke.modifiers,
            true,
            false,
        ),
        None
    );

    let untracked_repeat = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-c").unwrap(),
        is_held: true,
        prefer_character_input: false,
    };
    assert!(!consumed_terminal_shortcut_repeat(
        &super::keybindings::RootKeybindingRuntime::default(),
        &untracked_repeat,
    ));
    let mut prefer_character_input = copy_repeat.clone();
    prefer_character_input.prefer_character_input = true;
    assert!(!consumed_terminal_shortcut_repeat(
        &runtime,
        &prefer_character_input
    ));
}

/// Local scrolling continues with continuous repetition: Scrolling continues when the mode and
/// modifier keys remain matching. After switching between Kitty/alternate modes, the same tracked
/// primary key will be overwritten by a previous repeated entry in the gate. The record is then
/// cleared upon keyup.
///
/// @author kongweiguang
#[test]
fn tracked_scroll_repeats_keep_scrolling_and_swallow_orphans() {
    let mut runtime = super::keybindings::RootKeybindingRuntime::default();
    let press = Keystroke::parse("shift-pageup").unwrap();
    runtime.remember_terminal_shortcut_key(&press);
    let repeat = KeyDownEvent {
        keystroke: press.clone(),
        is_held: true,
        prefer_character_input: false,
    };
    let shift = InputModifiers {
        shift: true,
        ..InputModifiers::default()
    };
    assert!(consumed_terminal_shortcut_repeat(&runtime, &repeat));
    assert!(!runtime.is_terminal_scroll_key(&press));
    runtime.remember_terminal_scroll_key(&press);
    assert!(runtime.is_terminal_scroll_key(&press));
    assert_eq!(
        viewport_scroll_action(TerminalKey::PageUp, shift, TerminalModes::default(), 24),
        Some(TerminalViewportScroll::Relative(24))
    );
    assert_eq!(
        viewport_scroll_action(
            TerminalKey::PageUp,
            shift,
            TerminalModes {
                kitty_keyboard_flags: 1,
                ..TerminalModes::default()
            },
            24,
        ),
        None
    );
    assert!(runtime.release_terminal_shortcut_key(&press));
    assert!(!consumed_terminal_shortcut_repeat(&runtime, &repeat));
}

/// Repeating page turns require the use of relative step sizes. For top/bottom shortcuts, it’s necessary to use Root’s explicit absolute boundary markers.
///
/// @author kongweiguang
#[test]
fn viewport_shortcuts_page_and_jump_only_on_primary_screen() {
    let shift = InputModifiers {
        shift: true,
        ..InputModifiers::default()
    };
    assert_eq!(
        viewport_scroll_action(TerminalKey::PageUp, shift, TerminalModes::default(), 24),
        Some(TerminalViewportScroll::Relative(24))
    );
    assert_eq!(
        viewport_scroll_action(TerminalKey::PageDown, shift, TerminalModes::default(), 24),
        Some(TerminalViewportScroll::Relative(-24))
    );
    // The original key positions remain unchanged. Actions like Shift+arrow keys, and Shift+Home/End will be handled by the terminal program.
    for key in [
        TerminalKey::Up,
        TerminalKey::Down,
        TerminalKey::Home,
        TerminalKey::End,
    ] {
        assert_eq!(
            viewport_scroll_action(key, shift, TerminalModes::default(), 24),
            None
        );
    }
    let control_shift = InputModifiers {
        control: true,
        shift: true,
        ..InputModifiers::default()
    };
    assert_eq!(
        viewport_scroll_action(
            TerminalKey::Home,
            control_shift,
            TerminalModes::default(),
            24,
        ),
        Some(TerminalViewportScroll::Absolute(usize::MAX))
    );
    assert_eq!(
        viewport_scroll_action(
            TerminalKey::End,
            control_shift,
            TerminalModes::default(),
            24,
        ),
        Some(TerminalViewportScroll::Absolute(0))
    );
    assert_eq!(
        viewport_scroll_action(
            TerminalKey::PageUp,
            shift,
            TerminalModes {
                alternate_screen: true,
                ..TerminalModes::default()
            },
            24,
        ),
        None
    );
    assert_eq!(
        viewport_scroll_action(
            TerminalKey::PageUp,
            shift,
            TerminalModes {
                kitty_keyboard_flags: 1,
                ..TerminalModes::default()
            },
            24,
        ),
        None
    );
}

/// The History panel does not have a live TUI for targeting objects. Additionally, in the alternate/Kitty mode before exiting, local page navigation and jumps cannot be blocked.
///
/// @author kongweiguang
#[test]
fn history_viewport_shortcuts_ignore_retired_tui_modes() {
    let shift = InputModifiers {
        shift: true,
        ..InputModifiers::default()
    };
    let control_shift = InputModifiers {
        control: true,
        shift: true,
        ..InputModifiers::default()
    };

    assert_eq!(
        viewport_scroll_action_for_keys(TerminalKey::PageUp, shift, 24),
        Some(TerminalViewportScroll::Relative(24))
    );
    assert_eq!(
        viewport_scroll_action_for_keys(TerminalKey::PageDown, shift, 24),
        Some(TerminalViewportScroll::Relative(-24))
    );
    assert_eq!(
        viewport_scroll_action_for_keys(TerminalKey::Home, control_shift, 24),
        Some(TerminalViewportScroll::Absolute(usize::MAX))
    );
    assert_eq!(
        viewport_scroll_action_for_keys(TerminalKey::End, control_shift, 24),
        Some(TerminalViewportScroll::Absolute(0))
    );
    assert_eq!(
        viewport_scroll_action_for_keys(TerminalKey::PageUp, InputModifiers::default(), 24),
        None
    );
}

/// After the reconnection is successful, only the temporary prompts caused by line disconnection or timeout will be automatically removed. Other real-time feedback will not be overwritten.
///
/// @author kongweiguang
#[test]
fn transient_disconnect_status_matcher_only_clears_disconnect_notices() {
    assert!(super::is_silent_write_disconnect_race(
        "终端会话当前不可写入"
    ));
    assert!(super::is_silent_write_disconnect_race(
        "可见终端输入目标或 generation 已失效"
    ));
    assert!(!super::is_silent_write_disconnect_race("终端输入写入超时"));
    assert!(super::is_transient_disconnect_status(
        "终端会话当前不可写入"
    ));
    assert!(super::is_transient_disconnect_status(
        "可见终端输入目标或 generation 已失效"
    ));
    assert!(super::is_transient_disconnect_status("终端输入写入超时"));
    assert!(super::is_transient_disconnect_status("终端输入 flush 超时"));
    assert!(!super::is_transient_disconnect_status(
        "SSH authentication failed"
    ));
    assert!(!super::is_transient_disconnect_status(
        "当前没有可复制的终端选择。"
    ));
}

/// The `backtab` key name sent by the platform should be correctly mapped to `TerminalKey::BackTab`. This helps prevent issues caused by Shift+Tab combinations.
///
/// @author kongweiguang
#[test]
fn backtab_key_name_maps_to_terminal_backtab() {
    assert_eq!(super::terminal_key("backtab"), Some(TerminalKey::BackTab));
    assert_eq!(super::terminal_key("BackTab"), Some(TerminalKey::BackTab));
}

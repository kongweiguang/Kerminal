//! Regression testing for the classification of focus contexts and the boundaries of chord foci.
//!
//! @author kongweiguang

use super::{
    KeybindingFocusTracker, classify_focus_scope, is_text_input_context,
    modal_key_uses_platform_text, pane_key_is_owned_by_ime, suggestion_overlays_visible,
};
use crate::root::keybindings::KeybindingFocusScope;
use gpui_kit::{KeyContext, KeyDownEvent, Keystroke, Modifiers};

/// When submitting regular characters through the platform, WM_CHAR is still required. The modal text focus will not open up any terminal or application shortcuts.
#[test]
fn modal_text_fields_allow_native_characters_but_not_application_chords() {
    let text_path = contexts(&["KerminalApp", "Modal", "Input"]);
    let button_path = contexts(&["KerminalApp", "Modal"]);
    for text in ["a", "A", "1", " ", "!", "你"] {
        let event = KeyDownEvent {
            keystroke: Keystroke {
                key: text.to_owned(),
                key_char: Some(text.to_owned()),
                ..Default::default()
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert!(modal_key_uses_platform_text(&text_path, &event));
        assert!(!modal_key_uses_platform_text(&button_path, &event));
    }
    for modifiers in [
        Modifiers {
            control: true,
            ..Default::default()
        },
        Modifiers {
            platform: true,
            ..Default::default()
        },
        Modifiers {
            alt: true,
            ..Default::default()
        },
    ] {
        let event = KeyDownEvent {
            keystroke: Keystroke {
                key: "q".to_owned(),
                key_char: Some("q".to_owned()),
                modifiers,
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert!(!modal_key_uses_platform_text(&text_path, &event));
    }
    for key in ["escape", "tab", "enter"] {
        let event = KeyDownEvent {
            keystroke: Keystroke::parse(key).expect("valid key"),
            is_held: false,
            prefer_character_input: false,
        };
        assert!(!modal_key_uses_platform_text(&text_path, &event));
    }
}

/// Character priority is determined by the operating system. AltGr and special keys are not misidentified as shortcut keys due to the use of Ctrl/Alt modifiers.
#[test]
fn modal_text_fields_preserve_platform_character_preference() {
    let event = KeyDownEvent {
        keystroke: Keystroke {
            key: "e".to_owned(),
            key_char: Some("€".to_owned()),
            modifiers: Modifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
        },
        prefer_character_input: true,
        is_held: false,
    };
    assert!(modal_key_uses_platform_text(&contexts(&["Input"]), &event));
    assert!(!modal_key_uses_platform_text(
        &contexts(&["KerminalTerminal"]),
        &event
    ));
}

/// Construct test inputs that match the actual focus path, using the simple GPUI context expression structure.
fn contexts(source: &[&str]) -> Vec<KeyContext> {
    source
        .iter()
        .map(|context| KeyContext::parse(context).expect("valid key context"))
        .collect()
}

/// The Kit Input must be set higher than the Terminal/Workspace ancestor; otherwise, the search and Agent text boxes will use shortcut keys for operation.
#[test]
fn generic_input_context_precedes_terminal_and_workspace() {
    let path = contexts(&[
        "KerminalApp",
        "KerminalWorkspace",
        "KerminalTerminal",
        "Input",
    ]);

    assert_eq!(
        classify_focus_scope(&path, false),
        KeybindingFocusScope::Editor
    );
    assert!(is_text_input_context(&path));
}

/// The text tags and modal controls used by the application are still protected. The Terminal context only takes effect when there are no input fields present.
#[test]
fn app_text_marker_modal_and_terminal_paths_are_distinct() {
    let app_text = contexts(&["KerminalApp", "KerminalTextInput"]);
    let terminal = contexts(&["KerminalApp", "KerminalWorkspace", "KerminalTerminal"]);
    let modal = contexts(&["KerminalApp", "KerminalWorkspace", "Menu"]);

    assert_eq!(
        classify_focus_scope(&app_text, false),
        KeybindingFocusScope::Editor
    );
    assert_eq!(
        classify_focus_scope(&terminal, false),
        KeybindingFocusScope::Terminal
    );
    assert_eq!(
        classify_focus_scope(&modal, false),
        KeybindingFocusScope::Modal
    );
    assert_eq!(
        classify_focus_scope(&terminal, true),
        KeybindingFocusScope::Modal
    );
}

/// Keeping the same focus means that chord, control migration, blur, and clear resets all create new input boundaries.
#[test]
fn focus_tracker_clears_chord_only_at_identity_boundaries() {
    let mut tracker = KeybindingFocusTracker::default();

    assert!(tracker.observe(Some(10_u8)));
    assert!(!tracker.observe(Some(10_u8)));
    assert!(tracker.observe(Some(11_u8)));
    assert!(tracker.observe(None));
    assert!(!tracker.observe(None));
    tracker.reset();
    assert!(tracker.observe(None));
}

/// IME’s pre-edited suggestions override the menu options and terminal buttons. The bound suggestions will only be displayed again after the submission is completed.
#[test]
fn ime_composition_owns_pane_keys_and_hides_suggestion_overlays() {
    assert!(pane_key_is_owned_by_ime(true));
    assert!(!suggestion_overlays_visible(true, true, true));
    assert!(!pane_key_is_owned_by_ime(false));
    assert!(suggestion_overlays_visible(false, true, false));
    assert!(suggestion_overlays_visible(false, false, true));
    assert!(!suggestion_overlays_visible(false, false, false));
}

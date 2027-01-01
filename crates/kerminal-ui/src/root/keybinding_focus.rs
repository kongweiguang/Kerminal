//! Focused context classification and chord-based focus tracking.
//!
//! @author kongweiguang

use gpui_kit::{KeyContext, KeyDownEvent};

use super::keybindings::KeybindingFocusScope;

const TEXT_INPUT_CONTEXTS: [&str; 3] = ["Input", "TextInput", "KerminalTextInput"];

/// Category shortcuts for the workspace based on the current focus path of GPUI; any text control takes precedence over its workspace/terminal ancestors.
///
/// The Kit input box uses a universal `Input` context, and cannot rely solely on Kerminal custom
/// markers. Input validation should be performed before the Terminal section, to prevent accidental
/// triggering of workspace shortcuts inherited from the parent workspace during left-side search or
/// right-side agent input operations.
pub(super) fn classify_focus_scope(
    contexts: &[KeyContext],
    modal_active: bool,
) -> KeybindingFocusScope {
    if modal_active || context_present(contexts, &["Modal", "Menu", "Popover", "PopupMenu"]) {
        return KeybindingFocusScope::Modal;
    }
    if is_text_input_context(contexts) {
        return KeybindingFocusScope::Editor;
    }
    if context_present(contexts, &["KerminalRdpCaptured"]) {
        return KeybindingFocusScope::RdpCaptured;
    }
    if context_present(contexts, &["KerminalTerminal"]) {
        return KeybindingFocusScope::Terminal;
    }
    if context_present(contexts, &["KerminalWorkspace"]) {
        return KeybindingFocusScope::Workspace;
    }
    KeybindingFocusScope::App
}

/// Determine whether the current focus path lies within the text editing controls of the system or application.
pub(super) fn is_text_input_context(contexts: &[KeyContext]) -> bool {
    context_present(contexts, &TEXT_INPUT_CONTEXTS)
}

/// The modal only blocks underlying actions, without affecting the native characters that depend on
/// the focus text box. The modification of shortcut keys is still handled by the modal.
/// AltGr/deadkeys continue to follow the platform's character priority principle, and do not use
/// the ASCII allowlist to guess keyboard layouts.
pub(super) fn modal_key_uses_platform_text(contexts: &[KeyContext], event: &KeyDownEvent) -> bool {
    if !is_text_input_context(contexts) {
        return false;
    }
    if event.prefer_character_input {
        return true;
    }
    let modifiers = event.keystroke.modifiers;
    !modifiers.control
        && !modifiers.platform
        && !modifiers.alt
        && !modifiers.function
        && event
            .keystroke
            .key_char
            .as_ref()
            .is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

/// During the pre-editing phase of the activity, it’s important to reserve the keys for the platform’s IME. This prevents the menu options, shortcut keys, or other functions from taking over these keys.
pub(super) fn pane_key_is_owned_by_ime(ime_composing: bool) -> bool {
    ime_composing
}

/// The candidate UI is hidden until the combined text is submitted, to prevent old candidates from appearing to be still acceptable.
pub(super) fn suggestion_overlays_visible(
    ime_composing: bool,
    menu_matches_binding: bool,
    has_inline_ghost: bool,
) -> bool {
    !ime_composing && (menu_matches_binding || has_inline_ghost)
}

/// Search for one or more context names along the entire path. Keep the ancestor scope for subsequent priority determination purposes.
fn context_present(contexts: &[KeyContext], names: &[&str]) -> bool {
    contexts
        .iter()
        .any(|context| names.iter().any(|name| context.contains(name)))
}

/// Tracks the current GPUI focus. The “chord” mechanism only remains effective when the same control is pressed twice within a certain period of time.
pub(super) struct KeybindingFocusTracker<T> {
    focused: Option<T>,
    initialized: bool,
}

impl<T> Default for KeybindingFocusTracker<T> {
    /// The initial focus has not yet been observed. The first event will establish clear boundaries and remove any possible remaining “chords”.
    fn default() -> Self {
        Self {
            focused: None,
            initialized: false,
        }
    }
}

impl<T: PartialEq> KeybindingFocusTracker<T> {
    /// Save the current focus and determine whether it differs from the last observed value. The first observation is also considered as a boundary.
    pub(super) fn observe(&mut self, focused: Option<T>) -> bool {
        let changed = !self.initialized || self.focused != focused;
        self.focused = focused;
        self.initialized = true;
        changed
    }

    /// A clear switch between the tab-based interface and the central panel will cause the previous focus to become ineffective, even if the GPUI has not yet reported the new focus.
    pub(super) fn reset(&mut self) {
        self.focused = None;
        self.initialized = false;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/rdp_focus.rs"]
mod rdp_tests;

#[cfg(test)]
#[path = "../../tests/unit/root_keybinding_focus.rs"]
mod tests;

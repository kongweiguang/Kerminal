//! Quick-save gate for host forms; reads IME state before input components consume the key.
//!
//! @author kongweiguang

use gpui_kit::{
    Context, KeyDownEvent, Window,
    component::{WindowExt as _, input::AnyInputState},
};

use super::panel::{ConnectionsEditorKind, ConnectionsPanel};

impl ConnectionsPanel {
    /// Escape closes the topmost delete confirmation first and only calls the existing cancel entry; write gates and unknown receipts are still adjudicated by the original logic.
    /// Keys must be intercepted at this layer even when a panel button holds focus, otherwise they fall through to the terminal or global shortcuts.
    ///
    /// @author kongweiguang
    pub(super) fn handle_confirmation_escape(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !event.keystroke.key.eq_ignore_ascii_case("escape")
            || event.keystroke.modifiers.modified()
            || event.is_held
        {
            return;
        }
        if !self.has_pending_deletion_confirmation() {
            return;
        }
        window.prevent_default();
        cx.stop_propagation();
        self.cancel_pending_deletion_confirmation(cx);
    }

    /// Ctrl/Cmd+S only submits the current single-line editing task; multiline, IME, and the top-level group popup own their input semantics.
    /// Composition state is read in the capture phase, so the same key is not misjudged as save after an input component commits a candidate first.
    /// @author kongweiguang
    pub(super) fn handle_editor_save_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editor_open()
            || !event.keystroke.key.eq_ignore_ascii_case("s")
            || !event.keystroke.modifiers.secondary(cx)
            || event.keystroke.modifiers.alt
            || event.keystroke.modifiers.shift
        {
            return;
        }
        let (multiline, composing) = match window.focused_input(cx) {
            Some(AnyInputState::Input(input)) => (false, input.read(cx).is_composing()),
            Some(AnyInputState::Textarea(_)) | Some(AnyInputState::Editor(_)) => (true, false),
            Some(AnyInputState::Otp(_)) => (false, true),
            None => (false, false),
        };
        window.prevent_default();
        cx.stop_propagation();
        if !shortcut_may_save(
            event.is_held,
            multiline,
            composing,
            self.presentation.shows_group_editor() || self.pending_editor_discard,
        ) {
            return;
        }
        if self.plugin_forms.has_active() {
            self.save_plugin_form(window, cx);
            return;
        }
        match self.active_editor_kind {
            Some(ConnectionsEditorKind::Local) => self.save_local_host(window, cx),
            Some(ConnectionsEditorKind::Remote) => self.save_editor(window, cx),
            None => {}
        }
    }
}

/// Key repeat, composition input, and nested tasks must never re-submit or prematurely submit the underlying draft.
/// @author kongweiguang
fn shortcut_may_save(held: bool, multiline: bool, composing: bool, nested: bool) -> bool {
    !held && !multiline && !composing && !nested
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_keyboard.rs"]
mod tests;

//! Adapting shortcut keys for the Root workspace ancestors; unifying global shortcut keys and reusing existing parsing runtime functions.
//!
//! @author kongweiguang

use gpui_kit::{Context, KeyDownEvent, Window};

use super::{
    RootView,
    keybindings::{KeybindingDispatch, KeybindingFocusScope, RootKeybindingRuntime},
};

/// In the workspace, handle the App/Workspace shortcuts, and only send the exit and settings actions from the Editor to the existing entries.
///
/// GPUI will skip events that have been stopped from being propagated by child controls. Therefore,
/// the shortcut keys of the terminal Canvas are not processed again here. The Editor only allows
/// actions listed in the independently compiled allowlist. Other editing keys, IME, and modal
/// inputs are still handled by the focus control.
///
/// @author kongweiguang
pub(super) fn handle_app_key_down(
    root: &mut RootView,
    event: &KeyDownEvent,
    focus_scope: KeybindingFocusScope,
    ime_composing: bool,
    text_input_focused: bool,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    match resolve_app_key(
        &mut root.keybinding_runtime,
        event,
        focus_scope,
        ime_composing,
        text_input_focused,
    ) {
        KeybindingDispatch::Unhandled => false,
        KeybindingDispatch::Pending => {
            cx.stop_propagation();
            true
        }
        KeybindingDispatch::Plugin(id) => {
            root.run_external_plugin_command(id, cx);
            cx.stop_propagation();
            true
        }
        KeybindingDispatch::Action(action) => {
            if root.dispatch_keybinding_action(action, window, cx) {
                cx.stop_propagation();
                true
            } else {
                false
            }
        }
    }
}

/// The App/Workspace uses the full keymap; the Editor only borrows the independent, restricted keymaps for exiting and opening settings actions.
///
/// @author kongweiguang
fn resolve_app_key(
    runtime: &mut RootKeybindingRuntime,
    event: &KeyDownEvent,
    focus_scope: KeybindingFocusScope,
    ime_composing: bool,
    text_input_focused: bool,
) -> KeybindingDispatch {
    if focus_scope == KeybindingFocusScope::Editor {
        return runtime.dispatch_editor_shortcut(
            &event.keystroke,
            ime_composing,
            event.prefer_character_input,
            event.is_held,
        );
    }

    if !matches!(
        focus_scope,
        KeybindingFocusScope::App | KeybindingFocusScope::Workspace
    ) || event.prefer_character_input
    {
        runtime.clear_pending();
        return KeybindingDispatch::Unhandled;
    }

    runtime.dispatch(
        &event.keystroke,
        focus_scope,
        ime_composing,
        text_input_focused,
        event.is_held,
    )
}

#[cfg(test)]
#[path = "../../tests/unit/root_app_keybindings.rs"]
mod tests;

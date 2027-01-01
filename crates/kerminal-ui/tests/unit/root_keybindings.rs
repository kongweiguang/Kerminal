//! Independent testing of the scope of application of the Root shortcut keys.
//!
//! @author kongweiguang

use super::{KeybindingDispatch, KeybindingFocusScope, RootKeybindingRuntime, context_stack};
use crate::keybindings::KeybindingContext;
use gpui_kit::Keystroke;
use kerminal_application::preferences::{KeybindingPreference, KeybindingScope};

/// Use fixed-configured settings to generate compiler inputs, ensuring that tests do not need to access user directories or rely on platform-specific settings.
///
/// @author kongweiguang
fn preference(action: &str, binding: &str, scope: KeybindingScope) -> KeybindingPreference {
    KeybindingPreference {
        action: action.to_owned(),
        label: action.to_owned(),
        description: String::new(),
        binding: binding.to_owned(),
        windows_binding: binding.to_owned(),
        mac_binding: binding.to_owned(),
        linux_binding: None,
        scope,
        editable: true,
    }
}

/// Verify that the application focus only exposes the global context, without unexpectedly enabling workspace or terminal shortcuts.
#[test]
fn app_scope_contains_only_app_context() {
    let stack = context_stack(KeybindingFocusScope::App).expect("app focus has a context");

    assert_eq!(stack.len(), 1);
    assert!(stack[0].contains(KeybindingContext::App.as_gpui_identifier()));
    assert!(!stack[0].contains(KeybindingContext::Workspace.as_gpui_identifier()));
    assert!(!stack[0].contains(KeybindingContext::Terminal.as_gpui_identifier()));
    assert!(!stack[0].contains(KeybindingContext::TextInput.as_gpui_identifier()));
}

/// Verify that the workspace and terminal context are organized in a parent-child order, and that they match the compiled binding hierarchy predicate.
#[test]
fn workspace_and_terminal_scopes_preserve_context_hierarchy() {
    let workspace =
        context_stack(KeybindingFocusScope::Workspace).expect("workspace focus has a context");
    assert_eq!(workspace.len(), 2);
    assert!(workspace[0].contains(KeybindingContext::App.as_gpui_identifier()));
    assert!(workspace[1].contains(KeybindingContext::Workspace.as_gpui_identifier()));

    let terminal =
        context_stack(KeybindingFocusScope::Terminal).expect("terminal focus has a context");
    assert_eq!(terminal.len(), 3);
    assert!(terminal[0].contains(KeybindingContext::App.as_gpui_identifier()));
    assert!(terminal[1].contains(KeybindingContext::Workspace.as_gpui_identifier()));
    assert!(terminal[2].contains(KeybindingContext::Terminal.as_gpui_identifier()));
}

/// It has been verified that the editor context contains input control markers. Applying the shortcut key resolver will prioritize text and IME input over other operations.
#[test]
fn editor_scope_is_marked_as_text_input() {
    let stack = context_stack(KeybindingFocusScope::Editor).expect("editor focus has a context");

    assert_eq!(stack.len(), 3);
    assert!(stack[2].contains(KeybindingContext::TextInput.as_gpui_identifier()));
    assert!(!stack[2].contains(KeybindingContext::Terminal.as_gpui_identifier()));
}

/// Verify that the popover does not enter the application keymap distribution chain, to avoid global shortcuts interfering with confirmation and cancel operations.
#[test]
fn modal_scope_disables_application_keymap_dispatch() {
    assert!(context_stack(KeybindingFocusScope::Modal).is_none());
}

/// When running based on the Root, the matching actions are returned to the caller. Keys that do not match remain unchanged and pass through directly.
#[test]
fn runtime_dispatches_only_registered_actions() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[preference(
        "settings.open",
        "Ctrl+Alt+S",
        KeybindingScope::Global,
    )]);

    let action = runtime.dispatch(
        &Keystroke::parse("ctrl-alt-s").expect("valid shortcut"),
        KeybindingFocusScope::Terminal,
        false,
        false,
        false,
    );
    assert_eq!(
        action,
        KeybindingDispatch::Action(crate::keybindings::KeybindingAction::SettingsOpen)
    );

    let plain = runtime.dispatch(
        &Keystroke::parse("x").expect("valid text key"),
        KeybindingFocusScope::Terminal,
        false,
        false,
        false,
    );
    assert_eq!(plain, KeybindingDispatch::Unhandled);
}

/// Confirm that Shift + character still pass through as text, and that the navigation key without modifier keys can still be bound.
#[test]
fn runtime_does_not_consume_shifted_text_strokes() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[
        preference("terminal.newTab", "Shift+X", KeybindingScope::Workspace),
        preference("terminal.nextTab", "Tab", KeybindingScope::Workspace),
    ]);

    assert_eq!(
        runtime.dispatch(
            &Keystroke::parse("shift-x").expect("valid shifted text key"),
            KeybindingFocusScope::Workspace,
            false,
            false,
            false,
        ),
        KeybindingDispatch::Unhandled
    );
    assert_eq!(
        runtime.dispatch(
            &Keystroke::parse("tab").expect("valid navigation key"),
            KeybindingFocusScope::Workspace,
            false,
            false,
            false,
        ),
        KeybindingDispatch::Action(crate::keybindings::KeybindingAction::TerminalNextTab)
    );
}

/// The native navigation keys can be accessed through characterless keystrokes; only in the actual IME preview mode can their shortcut functions be prevented from being activated.
#[test]
fn runtime_dispatches_native_tab_and_enter_but_yields_during_composition() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[
        preference("terminal.nextTab", "Tab", KeybindingScope::Workspace),
        preference("workspace.quickOpen", "Enter", KeybindingScope::Workspace),
    ]);
    let tab = Keystroke::parse("tab").expect("valid native navigation key");
    let enter = Keystroke::parse("enter").expect("valid native confirmation key");

    assert!(tab.key_char.is_none());
    assert!(enter.key_char.is_none());
    assert!(!tab.is_ime_in_progress());
    assert!(!enter.is_ime_in_progress());
    assert_eq!(
        runtime.dispatch(&tab, KeybindingFocusScope::Workspace, false, false, false),
        KeybindingDispatch::Action(crate::keybindings::KeybindingAction::TerminalNextTab)
    );
    assert_eq!(
        runtime.dispatch(&enter, KeybindingFocusScope::Workspace, false, false, false),
        KeybindingDispatch::Action(crate::keybindings::KeybindingAction::WorkspaceQuickOpen)
    );

    for keystroke in [&tab, &enter] {
        assert_eq!(
            runtime.dispatch(
                keystroke,
                KeybindingFocusScope::Workspace,
                true,
                false,
                false
            ),
            KeybindingDispatch::Unhandled
        );
    }
}

/// The multi-stroke binding only temporarily stores valid prefixes. After the chord is completed, the corresponding action is executed; if the focus changes, the prefixes are cleared.
#[test]
fn runtime_tracks_and_clears_chord_prefixes() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[preference(
        "terminal.newTab",
        "Ctrl+K Ctrl+T",
        KeybindingScope::Workspace,
    )]);

    let first = runtime.dispatch(
        &Keystroke::parse("ctrl-k").expect("valid first stroke"),
        KeybindingFocusScope::Workspace,
        false,
        false,
        false,
    );
    assert_eq!(first, KeybindingDispatch::Pending);

    let second = runtime.dispatch(
        &Keystroke::parse("ctrl-t").expect("valid second stroke"),
        KeybindingFocusScope::Workspace,
        false,
        false,
        false,
    );
    assert_eq!(
        second,
        KeybindingDispatch::Action(crate::keybindings::KeybindingAction::TerminalNewTab)
    );

    let pending = runtime.dispatch(
        &Keystroke::parse("ctrl-k").expect("valid first stroke"),
        KeybindingFocusScope::Workspace,
        false,
        false,
        false,
    );
    assert_eq!(pending, KeybindingDispatch::Pending);
    let text_focus = runtime.dispatch(
        &Keystroke::parse("ctrl-t").expect("valid second stroke"),
        KeybindingFocusScope::Editor,
        false,
        true,
        false,
    );
    assert_eq!(text_focus, KeybindingDispatch::Unhandled);
}

/// When the prefix of “chord” does not match, the current key still can be used to trigger other actions independently, thereby avoiding the situation where valid shortcut keys are ignored.
#[test]
fn runtime_retries_mismatched_chord_stroke_as_a_new_shortcut() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[
        preference(
            "terminal.newTab",
            "Ctrl+K Ctrl+T",
            KeybindingScope::Workspace,
        ),
        preference("settings.open", "Ctrl+Alt+S", KeybindingScope::Global),
    ]);

    assert_eq!(
        runtime.dispatch(
            &Keystroke::parse("ctrl-k").expect("valid chord prefix"),
            KeybindingFocusScope::Workspace,
            false,
            false,
            false,
        ),
        KeybindingDispatch::Pending
    );
    assert_eq!(
        runtime.dispatch(
            &Keystroke::parse("ctrl-alt-s").expect("valid independent shortcut"),
            KeybindingFocusScope::Workspace,
            false,
            false,
            false,
        ),
        KeybindingDispatch::Action(crate::keybindings::KeybindingAction::SettingsOpen)
    );
}

/// Shortcuts for combining keys, repeating presses, and text editing operations do not take effect. This ensures that system-based input and editing mechanisms are given priority over shortcuts.
#[test]
fn runtime_yields_to_ime_text_fields_and_repeats() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[preference(
        "settings.open",
        "Ctrl+Alt+S",
        KeybindingScope::Global,
    )]);
    let key = Keystroke::parse("ctrl-alt-s").expect("valid shortcut");

    for (scope, composing, text_focused, repeated) in [
        (KeybindingFocusScope::Terminal, true, false, false),
        (KeybindingFocusScope::Editor, false, true, false),
        (KeybindingFocusScope::Terminal, false, false, true),
    ] {
        assert_eq!(
            runtime.dispatch(&key, scope, composing, text_focused, repeated),
            KeybindingDispatch::Unhandled
        );
    }
}

/// The plugin actions enter the same parsing table and share the input gate; the user binding and their combination key prefixes take precedence over the plugin declarations.
#[test]
fn plugin_shortcuts_share_focus_ime_repeat_and_conflict_gates() {
    use super::super::plugin_commands::{PluginCommand, PluginCommandId};
    let id = PluginCommandId {
        plugin: "fixture.commands".into(),
        command: "open".into(),
    };
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[preference(
        "settings.open",
        "ctrl-k ctrl-s",
        KeybindingScope::Global,
    )]);
    let command = PluginCommand {
        id: id.clone(),
        title: "Open".into(),
        keybinding: Some("ctrl-alt-o".into()),
    };
    assert!(
        runtime
            .install_plugin_commands(std::slice::from_ref(&command))
            .is_empty()
    );
    let key = Keystroke::parse("ctrl-alt-o").unwrap();
    for scope in [
        KeybindingFocusScope::App,
        KeybindingFocusScope::Workspace,
        KeybindingFocusScope::Terminal,
    ] {
        assert_eq!(
            runtime.dispatch(&key, scope, false, false, false),
            KeybindingDispatch::Plugin(id.clone())
        );
    }
    for (scope, ime, text, repeat) in [
        (KeybindingFocusScope::Editor, false, true, false),
        (KeybindingFocusScope::Modal, false, false, false),
        (KeybindingFocusScope::Terminal, true, false, false),
        (KeybindingFocusScope::Terminal, false, false, true),
    ] {
        assert_eq!(
            runtime.dispatch(&key, scope, ime, text, repeat),
            KeybindingDispatch::Unhandled
        );
    }
    runtime.update(&[preference(
        "settings.open",
        "ctrl-k ctrl-s",
        KeybindingScope::Global,
    )]);
    let conflicting = PluginCommand {
        keybinding: Some("ctrl-k".into()),
        ..command
    };
    assert_eq!(runtime.install_plugin_commands(&[conflicting]).len(), 1);
    assert_eq!(
        runtime.dispatch(
            &Keystroke::parse("ctrl-k").unwrap(),
            KeybindingFocusScope::App,
            false,
            false,
            false
        ),
        KeybindingDispatch::Pending
    );
}

/// Registered applications, workpaces, plugins, and chord shortcuts do not enter the Root distribution when captured remotely.
#[test]
fn root_keybindings_rdp_captured_passes_workspace_app_plugin_and_chord_shortcuts_through() {
    use super::super::plugin_commands::{PluginCommand, PluginCommandId};
    use crate::keybindings::KeybindingAction;

    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[
        preference("terminal.closeTab", "Ctrl+W", KeybindingScope::Workspace),
        preference("terminal.newTab", "Ctrl+T", KeybindingScope::Workspace),
        preference("terminal.nextTab", "Ctrl+Tab", KeybindingScope::Workspace),
        preference("settings.open", "Ctrl+Alt+S", KeybindingScope::Global),
        preference(
            "workspace.quickOpen",
            "Ctrl+K Ctrl+Z",
            KeybindingScope::Workspace,
        ),
    ]);
    let id = PluginCommandId {
        plugin: "fixture.commands".into(),
        command: "open".into(),
    };
    assert!(
        runtime
            .install_plugin_commands(&[PluginCommand {
                id: id.clone(),
                title: "Open".into(),
                keybinding: Some("ctrl-alt-o".into()),
            }])
            .is_empty()
    );

    let cases = [
        (
            "ctrl-w",
            KeybindingDispatch::Action(KeybindingAction::TerminalCloseTab),
        ),
        (
            "ctrl-t",
            KeybindingDispatch::Action(KeybindingAction::TerminalNewTab),
        ),
        (
            "ctrl-tab",
            KeybindingDispatch::Action(KeybindingAction::TerminalNextTab),
        ),
        (
            "ctrl-alt-s",
            KeybindingDispatch::Action(KeybindingAction::SettingsOpen),
        ),
        ("ctrl-alt-o", KeybindingDispatch::Plugin(id)),
        ("ctrl-k", KeybindingDispatch::Pending),
    ];
    assert!(context_stack(KeybindingFocusScope::RdpCaptured).is_none());
    for (key, expected) in cases {
        let keystroke = Keystroke::parse(key).expect("valid shortcut");
        assert_eq!(
            runtime.dispatch(
                &keystroke,
                KeybindingFocusScope::Workspace,
                false,
                false,
                false
            ),
            expected,
            "baseline {key}"
        );
        runtime.clear_pending();
        assert_eq!(
            runtime.dispatch(
                &keystroke,
                KeybindingFocusScope::RdpCaptured,
                false,
                false,
                false
            ),
            KeybindingDispatch::Unhandled,
            "captured {key}"
        );
    }
}

/// When making cuts at the remote end, it is necessary to remove both the “normal” and “editor” versions of the chord. After returning to the local directory, the old prefixes cannot be reused.
#[test]
fn root_keybindings_rdp_captured_clears_pending_chords_before_passthrough() {
    let mut runtime = RootKeybindingRuntime::default();
    runtime.update(&[preference(
        "settings.open",
        "Ctrl+K Ctrl+S",
        KeybindingScope::Global,
    )]);
    let prefix = Keystroke::parse("ctrl-k").expect("valid prefix");
    let suffix = Keystroke::parse("ctrl-s").expect("valid suffix");
    assert_eq!(
        runtime.dispatch(
            &prefix,
            KeybindingFocusScope::Workspace,
            false,
            false,
            false
        ),
        KeybindingDispatch::Pending
    );
    assert_eq!(
        runtime.dispatch_editor_shortcut(&prefix, false, false, false),
        KeybindingDispatch::Pending
    );
    assert_eq!(
        runtime.dispatch(
            &suffix,
            KeybindingFocusScope::RdpCaptured,
            false,
            false,
            false
        ),
        KeybindingDispatch::Unhandled
    );
    assert!(runtime.pending_strokes.is_empty());
    assert!(runtime.pending_scope.is_none());
    assert!(
        runtime
            .editor_global_runtime
            .as_ref()
            .expect("editor runtime")
            .pending_strokes
            .is_empty()
    );
    assert_eq!(
        runtime.dispatch(
            &suffix,
            KeybindingFocusScope::Workspace,
            false,
            false,
            false
        ),
        KeybindingDispatch::Unhandled
    );
    assert_eq!(
        runtime.dispatch_editor_shortcut(&suffix, false, false, false),
        KeybindingDispatch::Unhandled
    );
}

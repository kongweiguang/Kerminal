//! Root shortcut keys are associated with context-based behavior; focus boundaries are reused to ensure consistent use of the GPUI keymap resolver.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use gpui_kit::{KeyContext, Keystroke};
use kerminal_application::preferences::KeybindingPreference;

use super::plugin_commands::{
    PluginCommand, PluginCommandAction, PluginCommandId, PluginShortcutIssue,
};
use crate::keybindings::{
    CompiledKeybindings, KeybindingAction, KeybindingContext, KeybindingPlatform,
};

const KEY_SEQUENCE_TIMEOUT: Duration = Duration::from_millis(1_000);

/// The range of action for the shortcut key that focuses on the Root element; the editor and popover are handled by their own controls when pressing the button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeybindingFocusScope {
    /// Application-level panels or navigation targets.
    App,
    /// Workspace focus, allows for execution of workspace-specific shortcuts.
    Workspace,
    /// Focus on the terminal canvas, allowing access to terminal commands and higher-level shortcuts.
    Terminal,
    /// When RDP has captured the input, all keystrokes are sent to the remote side for processing.
    #[allow(dead_code)]
    // In Stage 3B, the focus of the remote canvas is captured, and then the structure is created.
    RdpCaptured,
    /// Focus the native editor, to avoid interference from application shortcuts during editing and input methods.
    Editor,
    /// The editor only processes actions related to exiting and opening files. Other global actions do not affect this scope.
    EditorGlobal,
    /// The popover focus is entirely handled by the key semantics of the popover itself.
    Modal,
}

/// Results of the root shortcut key analysis once; only “Action” and “Pending” categories will intercept the current key press.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum KeybindingDispatch {
    /// The current key is not a shortcut key. It must be passed on to the terminal or the control with the focus.
    Unhandled,
    /// The current key pressed has a valid chord prefix, or it represents a duplicate event of a previously consumed key.
    Pending,
    /// Find the known business actions, and the Root will call the corresponding native use case entries.
    Action(KeybindingAction),
    /// The plugin actions are still captured by the Root when triggered, and the variable workspace state is not saved in the keymap.
    Plugin(PluginCommandId),
}

/// Save the immutable keymap and temporary chord prefixes generated from the current settings.
pub(super) struct RootKeybindingRuntime {
    compiled: CompiledKeybindings,
    editor_global_runtime: Option<Box<RootKeybindingRuntime>>,
    pending_strokes: Vec<Keystroke>,
    pending_scope: Option<KeybindingFocusScope>,
    pending_since: Option<Instant>,
    terminal_shortcut_keys: HashMap<String, TerminalShortcutKind>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalShortcutKind {
    SingleAction,
    ViewportScroll,
}

impl Default for RootKeybindingRuntime {
    /// When starting up, first install an empty keymap. Wait for the first snapshot of PreferencesService before enabling user binding.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            compiled: CompiledKeybindings::compile(&[], KeybindingPlatform::current()),
            editor_global_runtime: None,
            pending_strokes: Vec::new(),
            pending_scope: None,
            pending_since: None,
            terminal_shortcut_keys: HashMap::new(),
        }
    }
}

impl RootKeybindingRuntime {
    /// Check for conflicts with existing built-in bindings before installing plugins into the same tables. Tables specifically designed for text editing never receive any plugin actions.
    pub(super) fn install_plugin_commands(
        &mut self,
        commands: &[PluginCommand],
    ) -> Vec<PluginShortcutIssue> {
        let reserved = self
            .compiled
            .keymap()
            .bindings()
            .cloned()
            .collect::<Vec<_>>();
        let (bindings, issues) =
            super::plugin_commands::plugin_shortcut_bindings(commands, &reserved);
        self.compiled.extend_bindings(bindings);
        self.clear_pending();
        issues
    }

    /// The same GPUI keymap has applied the context predicate; only the plugin identity is extracted here. The caller shares the existing input gate.
    fn plugin_command_for_sequence(
        &self,
        sequence: &[Keystroke],
        contexts: &[KeyContext],
    ) -> Option<PluginCommandId> {
        let (matched, _) = self
            .compiled
            .keymap()
            .bindings_for_input(sequence, contexts);
        matched
            .first()?
            .action()
            .as_any()
            .downcast_ref::<PluginCommandAction>()
            .map(|action| action.id.clone())
    }

    /// When the settings change, the entire parsing snapshot is replaced, and a minimal global action allowlist is compiled specifically for the text editing focus.
    ///
    /// @author kongweiguang
    pub(super) fn update(&mut self, preferences: &[KeybindingPreference]) {
        self.clear_terminal_shortcut_keys();
        self.compiled = CompiledKeybindings::compile(preferences, KeybindingPlatform::current());
        let editor_preferences = preferences
            .iter()
            .filter(|preference| {
                [
                    KeybindingAction::ApplicationQuit,
                    KeybindingAction::SettingsOpen,
                ]
                .iter()
                .any(|action| preference.action == action.id())
            })
            .cloned()
            .collect::<Vec<_>>();
        let editor_global_runtime = Self {
            compiled: CompiledKeybindings::compile(
                &editor_preferences,
                KeybindingPlatform::current(),
            ),
            ..Self::default()
        };
        self.editor_global_runtime = Some(Box::new(editor_global_runtime));
        self.clear_pending();
    }

    /// The keys with a clear focus are processed using the GPUI keymap. The IME combination state
    /// is always handled by the gate system based on the actual pre-edited state. The native events
    /// of Tab/Enter do not contain printable characters, so they are processed by the non-printable
    /// key categories in GPUI, without creating any text markers.
    /// @author kongweiguang
    pub(super) fn dispatch(
        &mut self,
        keystroke: &Keystroke,
        scope: KeybindingFocusScope,
        ime_composing: bool,
        text_input_focused: bool,
        repeated: bool,
    ) -> KeybindingDispatch {
        let Some(contexts) = context_stack(scope) else {
            self.clear_pending();
            return KeybindingDispatch::Unhandled;
        };
        if ime_composing
            || text_input_focused
            || repeated
            || keystroke.is_ime_in_progress()
            || is_plain_text_stroke(keystroke)
        {
            self.clear_pending();
            return KeybindingDispatch::Unhandled;
        }

        let now = Instant::now();
        let sequence_expired = self
            .pending_since
            .is_some_and(|started| now.duration_since(started) > KEY_SEQUENCE_TIMEOUT);
        if sequence_expired || self.pending_scope.is_some_and(|pending| pending != scope) {
            self.clear_pending();
        }

        let mut sequence = self.pending_strokes.clone();
        sequence.push(keystroke.clone());
        let resolution = self.compiled.resolve(
            &sequence,
            &contexts,
            ime_composing,
            text_input_focused,
            repeated,
        );
        if let Some(action) = resolution.action {
            self.clear_pending();
            return KeybindingDispatch::Action(action);
        }
        if let Some(id) = self.plugin_command_for_sequence(&sequence, &contexts) {
            self.clear_pending();
            return KeybindingDispatch::Plugin(id);
        }
        if resolution.pending {
            self.pending_strokes = sequence;
            self.pending_scope = Some(scope);
            self.pending_since = Some(now);
            return KeybindingDispatch::Pending;
        }

        // The previous stroke has already been consumed as a prefix for chords. The currently failed stroke can still be matched independently or terminated.
        if !self.pending_strokes.is_empty() {
            self.clear_pending();
            let resolution = self.compiled.resolve(
                std::slice::from_ref(keystroke),
                &contexts,
                ime_composing,
                text_input_focused,
                repeated,
            );
            if let Some(action) = resolution.action {
                return KeybindingDispatch::Action(action);
            }
            if let Some(id) =
                self.plugin_command_for_sequence(std::slice::from_ref(keystroke), &contexts)
            {
                return KeybindingDispatch::Plugin(id);
            }
            if resolution.pending {
                self.pending_strokes.push(keystroke.clone());
                self.pending_scope = Some(scope);
                self.pending_since = Some(now);
                return KeybindingDispatch::Pending;
            }
        } else {
            self.clear_pending();
        }
        KeybindingDispatch::Unhandled
    }

    /// In the text editing focus, only two global actions are allowed to be parsed. The unified chord, IME, character input, and repeated key gate functions are also used.
    ///
    /// @author kongweiguang
    pub(super) fn dispatch_editor_shortcut(
        &mut self,
        keystroke: &Keystroke,
        ime_composing: bool,
        prefer_character_input: bool,
        repeated: bool,
    ) -> KeybindingDispatch {
        let Some(runtime) = self.editor_global_runtime.as_mut() else {
            return KeybindingDispatch::Unhandled;
        };
        if prefer_character_input {
            runtime.clear_pending();
            return KeybindingDispatch::Unhandled;
        }
        runtime.dispatch(
            keystroke,
            KeybindingFocusScope::EditorGlobal,
            ime_composing,
            false,
            repeated,
        )
    }

    /// When the focus changes, both versions of the parser’s “chord” data should be cleared to prevent any issues during cross-focus navigation.
    ///
    /// @author kongweiguang
    pub(super) fn clear_pending(&mut self) {
        self.pending_strokes.clear();
        self.pending_scope = None;
        self.pending_since = None;
        if let Some(editor_global_runtime) = self.editor_global_runtime.as_mut() {
            editor_global_runtime.clear_pending();
        }
    }

    /// Only those physical primary keys that have actually been consumed by terminal shortcut keys will be recorded. Duplicate events will not be processed again, and will not be logged in the PTY database.
    ///
    /// @author kongweiguang
    pub(super) fn remember_terminal_shortcut_key(&mut self, keystroke: &Keystroke) {
        if !keystroke.key.is_empty() {
            self.terminal_shortcut_keys.insert(
                keystroke.key.to_ascii_lowercase(),
                TerminalShortcutKind::SingleAction,
            );
        }
    }

    /// Keep the scroll behavior separate, to avoid triggering the default scrolling action after pressing Shift+PageUp multiple times, even if the binding has been changed.
    ///
    /// @author kongweiguang
    pub(super) fn remember_terminal_scroll_key(&mut self, keystroke: &Keystroke) {
        self.terminal_shortcut_keys.insert(
            keystroke.key.to_ascii_lowercase(),
            TerminalShortcutKind::ViewportScroll,
        );
    }

    /// Only when the key corresponding to the viewport is pressed, does scrolling continue during repetitions.
    ///
    /// @author kongweiguang
    pub(super) fn is_terminal_scroll_key(&self, keystroke: &Keystroke) -> bool {
        self.terminal_shortcut_keys
            .get(&keystroke.key.to_ascii_lowercase())
            == Some(&TerminalShortcutKind::ViewportScroll)
    }

    /// Compare snapshots of physical primary keys rather than modifier keys. Handle cases where the user releases the Ctrl/Shift key first, but the primary key still remains active.
    ///
    /// @author kongweiguang
    pub(super) fn is_terminal_shortcut_repeat(&self, keystroke: &Keystroke) -> bool {
        self.terminal_shortcut_keys
            .contains_key(&keystroke.key.to_ascii_lowercase())
    }

    /// When keyup is triggered, the corresponding identity will be cleared, and the caller will be informed to ignore that release event. This prevents Kitty from receiving a release event for which no press was performed.
    ///
    /// @author kongweiguang
    pub(super) fn release_terminal_shortcut_key(&mut self, keystroke: &Keystroke) -> bool {
        self.terminal_shortcut_keys
            .remove(&keystroke.key.to_ascii_lowercase())
            .is_some()
    }

    /// After changes to focus, input methods, or configuration settings, the button identities from the old panel cannot be used in the new target.
    ///
    /// @author kongweiguang
    pub(super) fn clear_terminal_shortcut_keys(&mut self) {
        self.terminal_shortcut_keys.clear();
    }

    /// Reads the single-key GPUI shortcut corresponding to the specified action on this platform, ready for synchronization and binding with the macOS native menu bar.
    ///
    /// @author kongweiguang
    pub(super) fn single_stroke_binding(&self, action: KeybindingAction) -> Option<String> {
        self.compiled
            .single_stroke_binding(action, KeybindingPlatform::current())
    }
}

/// Pure Shift still generates text, so it’s not possible to use single-character shortcuts to handle case-sensitive input or activate invisible chords.
fn is_plain_text_stroke(keystroke: &Keystroke) -> bool {
    let modifiers = &keystroke.modifiers;
    !modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && !modifiers.function
        && keystroke.key.chars().count() == 1
}

/// Map the focus identified by Root to a GPUI context stack that matches the compiled shortcut predicate.
///
/// `None` indicates that the current key must be reserved for modal controls or for remote desktops
/// where input has been captured. The editor retains the context for further processing, while
/// `KerminalTextInput` explicitly disables the Kerminal global shortcuts. Actual IME operations,
/// repeated key presses, and keystroke parsing are still handled by `CompiledKeybindings::resolve`,
/// to avoid the need for multiple parsing rules.
///
/// @author kongweiguang
pub(super) fn context_stack(scope: KeybindingFocusScope) -> Option<Vec<KeyContext>> {
    let os = KeybindingPlatform::current().operating_system();
    let mut app = KeyContext::new_with_defaults(os);
    app.add(KeybindingContext::App.as_gpui_identifier());

    match scope {
        KeybindingFocusScope::App => Some(vec![app]),
        KeybindingFocusScope::Workspace => {
            let mut workspace = KeyContext::new_with_defaults(os);
            workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
            Some(vec![app, workspace])
        }
        KeybindingFocusScope::Terminal => {
            let mut workspace = KeyContext::new_with_defaults(os);
            workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
            let mut terminal = KeyContext::new_with_defaults(os);
            terminal.add(KeybindingContext::Terminal.as_gpui_identifier());
            Some(vec![app, workspace, terminal])
        }
        KeybindingFocusScope::Editor => {
            let mut workspace = KeyContext::new_with_defaults(os);
            workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
            let mut editor = KeyContext::new_with_defaults(os);
            editor.add(KeybindingContext::TextInput.as_gpui_identifier());
            Some(vec![app, workspace, editor])
        }
        KeybindingFocusScope::EditorGlobal => Some(vec![app]),
        KeybindingFocusScope::Modal | KeybindingFocusScope::RdpCaptured => None,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_keybindings.rs"]
mod tests;

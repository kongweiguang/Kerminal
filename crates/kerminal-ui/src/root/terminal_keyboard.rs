//! Terminal canvas, keyboard input, and shortcut key routing are all managed together. Paste and button operations share the same fixed pane binding.
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity, KeyDownEvent, Modifiers, Window};
use kerminal_core::model::{commands::SuggestionQueryMode, sessions::SessionOwner};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyAlternates,
    TerminalKeyEvent, encode_input,
};
use kerminal_terminal::snapshot::TerminalModes;

use crate::{features::terminal_tools::TerminalToolsEvent, keybindings::KeybindingAction};

use super::{
    RootView, SessionCommand, UiSessionBinding, command_suggestions, keybinding_focus, keybindings,
    pane_input::PaneTerminalInputHandler, terminal_input_modal_blocked, terminal_key,
};

/// It identifies the race condition that occurs when the button is pressed during a disconnection,
/// which may lead to session write-off or generation errors. The connection status is displayed in
/// the title bar immediately, eliminating the need for a pop-up window in the lower right corner to
/// notify users.
///
/// @author kongweiguang
pub(super) fn is_silent_write_disconnect_race(status: &str) -> bool {
    matches!(
        status,
        "终端会话当前不可写入" | "可见终端输入目标或 generation 已失效"
    )
}

/// Recognize the brief prompts left by the moment of disconnection switching or when the read-only button is pressed. The reconnect will automatically remove these prompts once writing becomes possible, preventing conflicts between the prompts and the actual state.
///
/// @author kongweiguang
pub(super) fn is_transient_disconnect_status(status: &str) -> bool {
    is_silent_write_disconnect_race(status)
        || matches!(
            status,
            "终端输入写入超时"
                | "终端输入 flush 超时"
                | "终端已退出，历史内容只读，无法发送 Ctrl+C。"
                | "The terminal has exited; its history is read-only and cannot receive Ctrl+C."
                | "终端已退出，历史内容只读，无法粘贴。"
                | "The terminal has exited; its history is read-only and cannot receive paste input."
        )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalClipboardAction {
    CopySelection,
    Interrupt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalViewportScroll {
    Relative(i32),
    Absolute(usize),
}

/// By combining the scroll shortcut keys with the clipboard gestures, we can avoid issues related
/// to multiple button presses and different interpretations of modifier keys based on each
/// terminal’s protocol. Kitty has been designed to retain the original event handling when buttons
/// are activated; additionally, button operations on the secondary screen will continue to be
/// handled by the TUI.
///
/// @author kongweiguang
fn viewport_scroll_action(
    key: TerminalKey,
    modifiers: InputModifiers,
    modes: TerminalModes,
    page_rows: usize,
) -> Option<TerminalViewportScroll> {
    if modes.alternate_screen || modes.kitty_keyboard_flags != 0 {
        return None;
    }

    viewport_scroll_action_for_keys(key, modifiers, page_rows)
}

/// Parsed local viewport shortcuts. The caller has confirmed the proper assignment of these shortcuts, ensuring that the historical pane is not affected by the remaining TUI mode after exit.
///
/// @author kongweiguang
fn viewport_scroll_action_for_keys(
    key: TerminalKey,
    modifiers: InputModifiers,
    page_rows: usize,
) -> Option<TerminalViewportScroll> {
    let plain_shift =
        modifiers.shift && !modifiers.control && !modifiers.alt && !modifiers.super_key;
    let control_shift =
        modifiers.control && modifiers.shift && !modifiers.alt && !modifiers.super_key;
    match (key, plain_shift, control_shift) {
        (TerminalKey::PageUp, true, _) => Some(TerminalViewportScroll::Relative(
            i32::try_from(page_rows.max(1)).unwrap_or(i32::MAX),
        )),
        (TerminalKey::PageDown, true, _) => Some(TerminalViewportScroll::Relative(
            -i32::try_from(page_rows.max(1)).unwrap_or(i32::MAX),
        )),
        (TerminalKey::Home, _, true) => Some(TerminalViewportScroll::Absolute(usize::MAX)),
        (TerminalKey::End, _, true) => Some(TerminalViewportScroll::Absolute(0)),
        _ => None,
    }
}

/// The replication gesture is determined only based on physical modification keys. Platform parameters are explicitly passed in, allowing for cross-platform testing without being tied to the host system.
///
/// The copied items must be exact copies of the original. In macOS, only Cmd+C is available for
/// copying. On Windows and Linux, Ctrl+Insert can also be used for copying. Ctrl+C/Ctrl+Shift+C
/// remains unchanged, maintaining its functionality of copying items without interrupting the
/// current process. Keys like Alt (or AltGr, physical Option key) and Fn are completely excluded
/// from this process. Mixing Win/Ctrl/Shift keys also does not trigger the copying mechanism,
/// thereby avoiding conflicts with system or TUI shortcut keys.
///
/// @author kongweiguang
fn terminal_clipboard_action_for_platform(
    key: TerminalKey,
    modifiers: Modifiers,
    has_selection: bool,
    macos: bool,
) -> Option<TerminalClipboardAction> {
    if modifiers.alt || modifiers.function {
        return None;
    }
    match key {
        TerminalKey::Character(character) => {
            if !character.eq_ignore_ascii_case(&'c') {
                return None;
            }
            if macos && modifiers.platform && !modifiers.control && !modifiers.shift {
                return Some(TerminalClipboardAction::CopySelection);
            }
            if modifiers.control && !modifiers.platform {
                return Some(if modifiers.shift || has_selection {
                    TerminalClipboardAction::CopySelection
                } else {
                    TerminalClipboardAction::Interrupt
                });
            }
            None
        }
        // In Windows/Linux, you can use Ctrl+Insert to copy text between Zed and Windows Terminal.
        // On macOS, the “Insert” key isn’t used for copying purposes; it remains a
        // command-line-based operation.
        TerminalKey::Insert
            if !macos && modifiers.control && !modifiers.shift && !modifiers.platform =>
        {
            Some(TerminalClipboardAction::CopySelection)
        }
        _ => None,
    }
}

/// For local replication gestures, the priority of platform character input is respected first. After that, the original GPUI modifier keys are used for determination.
///
/// The terminal input modifier keys cannot be reused: In macOS, disabling Option-as-Meta will erase
/// the physical Option key from the mapping. If the mapping result is used again, Cmd+Option+C will
/// be misinterpreted as Cmd+C. When IME combinations or AltGr are declared as characters that take
/// precedence, the platform text channel must be returned to its original state.
///
/// @author kongweiguang
fn terminal_clipboard_shortcut(
    key: TerminalKey,
    event: &KeyDownEvent,
    has_selection: bool,
    ime_composing: bool,
) -> Option<TerminalClipboardAction> {
    if ime_composing || event.prefer_character_input {
        return None;
    }
    terminal_clipboard_action_for_platform(
        key,
        event.keystroke.modifiers,
        has_selection,
        cfg!(target_os = "macos"),
    )
}

/// Ctrl+Insert is both the default copying gesture in Windows/Linux, when no other settings are
/// configured, and can also be explicitly assigned by users as a custom action. Before reaching the
/// clipboard branch, the same keymap resolver is invoked only once for precise physical Ctrl+Insert
/// inputs. If the input matches any of the supported actions, plugins, or combinations of keys, the
/// current setting takes precedence over any other options. If the input does not match any of
/// these options, then local copying is used instead. This approach ensures that the same parsing
/// result is reused across different branches, preventing unnecessary changes to the prefix state
/// of the sequence during subsequent operations.
///
/// @author kongweiguang
fn resolve_ctrl_insert_override(
    runtime: &mut keybindings::RootKeybindingRuntime,
    key: TerminalKey,
    event: &KeyDownEvent,
    ime_composing: bool,
) -> Option<keybindings::KeybindingDispatch> {
    // In macOS, the “Insert” key combination is not used for copying data. It also doesn’t participate in any priority-based processes; instead, it is handled by the terminal’s protocol protocols.
    if cfg!(target_os = "macos")
        || key != TerminalKey::Insert
        || ime_composing
        || event.prefer_character_input
    {
        return None;
    }
    let modifiers = event.keystroke.modifiers;
    // Maintain the same precise combination as local replication: Shift/Alt/Win/Fn keys cannot be used interchangeably with configurable Ctrl+Insert keys.
    if !modifiers.control
        || modifiers.shift
        || modifiers.alt
        || modifiers.platform
        || modifiers.function
    {
        return None;
    }
    Some(resolve_terminal_shortcut(runtime, event, ime_composing))
}

/// Only those Ctrl+Insert key combinations that are actually recognized by the keymap will override the default copy behavior. Unhandled indicates that no such key combinations have been bound by the user.
///
/// @author kongweiguang
fn ctrl_insert_override_wins(dispatch: Option<&keybindings::KeybindingDispatch>) -> bool {
    dispatch.is_some_and(|dispatch| *dispatch != keybindings::KeybindingDispatch::Unhandled)
}

/// Determine whether a certain keydown event is simply a repeated occurrence of a shortcut key pressed long.
///
/// Only physical primary keys are considered, so the modifier key can be released before
/// recognition. When `prefer_character_input` is used, the text channel is retained, and
/// `resolve_terminal_shortcut` is responsible for cleaning up old records.
///
/// @author kongweiguang
fn consumed_terminal_shortcut_repeat(
    runtime: &keybindings::RootKeybindingRuntime,
    event: &KeyDownEvent,
) -> bool {
    !event.prefer_character_input
        && event.is_held
        && runtime.is_terminal_shortcut_repeat(&event.keystroke)
}

/// The layout of AltGr characters is submitted via platform text callbacks, to avoid using the same
/// key combination as Ctrl+Alt to generate control bytes. Regular Ctrl+Alt shortcut keys may also
/// have priority markings, and only printable layout characters will be switched to the text path.
///
/// @author kongweiguang
fn platform_preferred_terminal_text(event: &KeyDownEvent) -> Option<&str> {
    event
        .prefer_character_input
        .then_some(event.keystroke.key_char.as_deref())
        .flatten()
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

/// Ensure that the activity terminal and the read-only history storage use the same key, thereby preventing the accidental use of the first letter of the system key name as a control byte.
///
/// @author kongweiguang
fn terminal_key_down_event(
    event: &KeyDownEvent,
    modifiers: InputModifiers,
) -> Option<TerminalKeyEvent> {
    terminal_key(&event.keystroke.key).map(|key| TerminalKeyEvent {
        key,
        phase: if event.is_held {
            KeyPhase::Repeat
        } else {
            KeyPhase::Press
        },
        modifiers,
    })
}

/// First, prioritize the input from platform characters and user keys. Then, apply Windows/Linux
/// standard paste gestures for additional functionality. The results of these operations are shared
/// between active terminals and read-only history entries. Whether a piece of data can be written
/// to the system depends on the processing method used by each terminal.
///
/// @author kongweiguang
fn resolve_terminal_shortcut(
    runtime: &mut keybindings::RootKeybindingRuntime,
    event: &KeyDownEvent,
    ime_composing: bool,
) -> keybindings::KeybindingDispatch {
    if ime_composing || event.prefer_character_input {
        runtime.clear_pending();
        runtime.clear_terminal_shortcut_keys();
        return keybindings::KeybindingDispatch::Unhandled;
    }
    if event.is_held && runtime.is_terminal_shortcut_repeat(&event.keystroke) {
        return keybindings::KeybindingDispatch::Pending;
    }
    let dispatch = runtime.dispatch(
        &event.keystroke,
        keybindings::KeybindingFocusScope::Terminal,
        ime_composing,
        false,
        event.is_held,
    );
    if dispatch == keybindings::KeybindingDispatch::Unhandled && is_standard_terminal_paste(event) {
        return keybindings::KeybindingDispatch::Action(KeybindingAction::TerminalPaste);
    }
    dispatch
}

/// Compatible with common terminal paste gestures. Precise physical modifier keys are used to prevent accidental presses of TUI combination keys. Only the first press of each key is considered valid.
///
/// @author kongweiguang
fn is_standard_terminal_paste(event: &KeyDownEvent) -> bool {
    if event.is_held {
        return false;
    }
    let key = &event.keystroke.key;
    let modifiers = event.keystroke.modifiers;
    let shift_insert = cfg!(any(target_os = "windows", target_os = "linux"))
        && key.eq_ignore_ascii_case("insert")
        && modifiers
            == (Modifiers {
                shift: true,
                ..Modifiers::default()
            });
    let windows_ctrl_shift_v = cfg!(target_os = "windows")
        && key.eq_ignore_ascii_case("v")
        && modifiers
            == (Modifiers {
                control: true,
                shift: true,
                ..Modifiers::default()
            });
    shift_insert || windows_ctrl_shift_v
}

/// Reuse the fixed binding of the already focused pane and the clipboard content of the input queue, without creating additional asynchronous input channels.
///
/// @author kongweiguang
pub(super) fn paste_bound_terminal(
    root: &mut RootView,
    binding: &UiSessionBinding,
    input_handler: Entity<PaneTerminalInputHandler>,
    cx: &mut Context<RootView>,
) -> bool {
    let handler_matches = input_handler.read(cx).binding() == binding
        && root
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|registration| {
                registration.binding == *binding
                    && registration.entity.entity_id() == input_handler.entity_id()
            });
    if !handler_matches || root.logical_focused_pane_binding(cx).as_ref() != Some(binding) {
        return false;
    }

    let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
        return true;
    };
    if text.is_empty() {
        return true;
    }

    let accepted = input_handler.update(cx, |handler, cx| {
        if handler.binding() != binding {
            return false;
        }
        handler.emit_input_event(TerminalInputEvent::Paste(text), cx)
    });
    if !accepted {
        root.status = Some(crate::locale::text(
            "当前终端已不可用，剪贴板内容未能粘贴。",
            "The focused terminal is unavailable; clipboard text was not pasted.",
        ));
        cx.notify();
    }
    accepted
}

/// The Agent terminal does not have a central label or split pane identity. Neither the command panel nor the shortcut keys can borrow the currently displayed workspace as their target.
///
/// @author kongweiguang
pub(super) fn terminal_action_can_target_workspace(
    action: KeybindingAction,
    owner: &SessionOwner,
) -> bool {
    !matches!(owner, SessionOwner::Agent { .. })
        || !matches!(
            action,
            KeybindingAction::TerminalCloseTab
                | KeybindingAction::TerminalDetachTabToNewWindow
                | KeybindingAction::TerminalDuplicateTab
                | KeybindingAction::TerminalClosePane
                | KeybindingAction::TerminalSplitHorizontal
                | KeybindingAction::TerminalSplitVertical
                | KeybindingAction::TerminalToggleBroadcast
                | KeybindingAction::TerminalFocusPaneUp
                | KeybindingAction::TerminalFocusPaneDown
                | KeybindingAction::TerminalFocusPaneLeft
                | KeybindingAction::TerminalFocusPaneRight
                | KeybindingAction::TerminalTogglePaneZoom
                | KeybindingAction::TerminalResizePaneUp
                | KeybindingAction::TerminalResizePaneDown
                | KeybindingAction::TerminalResizePaneLeft
                | KeybindingAction::TerminalResizePaneRight
        )
}

impl RootView {
    /// Local operations may immediately change the interface state. It is still necessary to keep track of which button was pressed, to avoid long presses or situations where Kitty releases the button prematurely.
    ///
    /// @author kongweiguang
    fn consume_local_terminal_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keybinding_runtime.clear_pending();
        self.keybinding_runtime
            .remember_terminal_shortcut_key(&event.keystroke);
        window.prevent_default();
        cx.stop_propagation();
    }

    /// First, cancel the dragging of the hosts in the left column. Then, handle the WorkspaceTabs. Only after confirming the ownership of the components should you stop the GPUI dragging.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_workbench_drag(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.host_navigation.as_ref().is_some_and(|navigation| {
            navigation.update(cx, |navigation, navigation_cx| {
                navigation.cancel_host_drag(window, navigation_cx)
            })
        }) {
            return true;
        }
        self.workspace_tabs_view.update(cx, |tabs, tabs_cx| {
            tabs.cancel_workspace_tab_drag(window, tabs_cx)
        })
    }

    /// First, handle the issues related to dragging and modal states. Then, enable
    /// copy/speed-select functionality, allowing users to use their own keyboards during the
    /// process. Finally, implement terminal shortcuts and protocol input mechanisms. Ordinary
    /// characters will be returned to the platform’s text/IME system. In Windows environments, the
    /// TranslateMessage function will be determined based on the results of this process.
    ///
    /// @author kongweiguang
    pub(super) fn handle_pane_key_down(
        &mut self,
        input_handler: Entity<PaneTerminalInputHandler>,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ime_composing = input_handler.read(cx).is_composing();
        if terminal_input_modal_blocked(false, self.quick_open_modal_open) {
            // When Quick Open is enabled, even if the system still sends input signals to the old terminal entity, it will not fall into the PTY state.
            cx.stop_propagation();
            return;
        }
        let binding = input_handler.read(cx).binding().clone();
        if self
            .pending_pane_focus_intent
            .as_ref()
            .is_some_and(|intent| {
                !matches!(
                    &binding.owner,
                    SessionOwner::Ui { pane_id, .. } if pane_id == &intent.pane_id
                )
            })
        {
            self.clear_pending_pane_focus();
        }
        self.observe_keybinding_focus(window, cx);
        if !self
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|registered| registered.binding == binding)
        {
            cx.stop_propagation();
            return;
        }
        if !self.pane_input_binding_is_focused(&binding, window, cx) {
            cx.stop_propagation();
            return;
        }
        input_handler.update(cx, |handler, _| {
            handler.note_plain_keydown_after_focus_loss(None);
        });
        let enter_key = event.keystroke.key.eq_ignore_ascii_case("enter");
        if enter_key && !event.is_held && self.zmodem_ui.take_enter().is_some() {
            self.keybinding_runtime
                .release_terminal_shortcut_key(&event.keystroke);
        }
        if keybinding_focus::pane_key_is_owned_by_ime(ime_composing) {
            self.suspend_suggestions_for_ime(&binding, cx);
            return;
        }
        if enter_key && event.is_held && self.zmodem_ui.enter_is_pending() {
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        let plain_escape_press = !event.is_held
            && !event.prefer_character_input
            && !event.keystroke.modifiers.modified()
            && event.keystroke.key.eq_ignore_ascii_case("escape");
        if plain_escape_press
            && self.ssh_drop_belongs_to(&binding)
            && self.cancel_ssh_drop(window, cx)
        {
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        if self.keyboard_copy_blocks_input(&binding)
            && event.keystroke.modifiers.modified()
            && matches!(
                resolve_terminal_shortcut(&mut self.keybinding_runtime, event, ime_composing),
                keybindings::KeybindingDispatch::Action(KeybindingAction::TerminalToggleCopyMode)
            )
        {
            self.toggle_keyboard_copy_mode(cx);
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        if self.handle_keyboard_copy_key(&binding, event, cx) {
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        if self.handle_quick_select_key(&binding, event, cx) {
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        if let Some(text) = platform_preferred_terminal_text(event) {
            self.keybinding_runtime.clear_pending();
            self.keybinding_runtime
                .remember_terminal_shortcut_key(&event.keystroke);
            input_handler.update(cx, |handler, _| {
                handler.note_plain_keydown_after_focus_loss(Some(text));
            });
            return;
        }
        if plain_escape_press && self.cancel_workbench_drag(window, cx) {
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        let modifiers = self.terminal_input_modifiers(event.keystroke.modifiers);
        let terminal_event = terminal_key_down_event(event, modifiers);

        let (modes, page_rows, snapshot_has_selection) = self
            .snapshot_for_session(&binding.session_id)
            .map(|snapshot| {
                (
                    snapshot.modes,
                    snapshot.rows.len().max(1),
                    snapshot.selection.is_some(),
                )
            })
            .unwrap_or((TerminalModes::default(), 1, false));
        if consumed_terminal_shortcut_repeat(&self.keybinding_runtime, event) {
            // The physically consumed primary keys will remain in the same state until the end of
            // keyup: if it’s still allowed, the process will continue locally to maintain
            // continuous scrolling; otherwise, the entire segment will be discarded. This prevents
            // situations where Ctrl+C is used to reset the state, or where changes in
            // Kitty/alternate mode or the release of modifier keys cause duplicate keys to be
            // accidentally added to the PTY list.
            if self
                .keybinding_runtime
                .is_terminal_scroll_key(&event.keystroke)
                && let Some(scroll) = terminal_event.and_then(|terminal_event| {
                    viewport_scroll_action(terminal_event.key, modifiers, modes, page_rows)
                })
            {
                let _ = dispatch_viewport_scroll(self, &binding, scroll, cx);
            }
            // Repeated key presses are not considered new strokes. The prefixes of combination keys that have not timed out will be retained.
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        let selection_tools = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.as_ref(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let selection_gesture_active = selection_tools
            .is_some_and(|tools| tools.read(cx).has_active_selection_gesture(&binding));
        let selection_update_pending = selection_tools
            .and_then(|tools| {
                super::terminal_tools_runtime::resolve_owner(self, tools, &binding.session_id, cx)
            })
            .is_some_and(|owner| self.terminal_tools_runtime.selection_may_be_present(&owner));
        let has_selection =
            snapshot_has_selection || selection_gesture_active || selection_update_pending;
        if plain_escape_press && self.cancel_zmodem_for_binding(&binding, cx) {
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        if !event.prefer_character_input
            && !event.keystroke.modifiers.modified()
            && enter_key
            && self.zmodem_ui.selection(&binding).is_some()
        {
            if !event.is_held {
                self.zmodem_ui.claim_enter(&binding);
            }
            self.consume_local_terminal_key(event, window, cx);
            return;
        }
        let suggestion_anchor_available = self
            .snapshot_for_session(&binding.session_id)
            .is_some_and(|snapshot| {
                super::suggestion_overlay::anchor_available(snapshot, has_selection)
            });
        let native_prediction_visible = self
            .snapshot_for_session(&binding.session_id)
            .is_some_and(super::suggestion_overlay::has_native_prediction);

        if !suggestion_anchor_available
            && self.suggestion_menu_binding.as_ref() == Some(&binding)
            && self.terminal_command_suggestions.menu_is_open()
        {
            self.terminal_command_suggestions.dismiss_menu();
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
            // If the menu is still visible, pressing Enter will accept the suggested action. However, even after the anchor point becomes invalid, this key press will still not execute any commands.
            if !event.prefer_character_input
                && !event.keystroke.modifiers.modified()
                && event.keystroke.key.eq_ignore_ascii_case("enter")
            {
                self.consume_local_terminal_key(event, window, cx);
                return;
            }
        }

        if suggestion_anchor_available
            && !event.prefer_character_input
            && self.suggestion_menu_binding.as_ref() == Some(&binding)
            && self.terminal_command_suggestions.menu_is_open()
            && let Some(menu) = self.suggestion_menu.as_ref()
        {
            if terminal_event.is_some_and(|key| {
                matches!(key.key, TerminalKey::Enter | TerminalKey::Escape)
                    && key.phase == KeyPhase::Repeat
                    && key.modifiers == InputModifiers::default()
            }) {
                cx.stop_propagation();
                return;
            }
            let menu_key = terminal_event.as_ref().and_then(|event| match event.key {
                _ if event.modifiers != InputModifiers::default() => None,
                TerminalKey::Up => Some(command_suggestions::TerminalCommandSuggestionMenuKey::Up),
                TerminalKey::Down => {
                    Some(command_suggestions::TerminalCommandSuggestionMenuKey::Down)
                }
                TerminalKey::Enter if event.phase == KeyPhase::Press => {
                    Some(command_suggestions::TerminalCommandSuggestionMenuKey::Enter)
                }
                TerminalKey::Escape if event.phase == KeyPhase::Press => {
                    Some(command_suggestions::TerminalCommandSuggestionMenuKey::Escape)
                }
                _ => None,
            });
            if let Some(menu_key) = menu_key {
                self.keybinding_runtime.clear_pending();
                if menu.update(cx, |menu, cx| menu.handle_key(menu_key, cx)) {
                    if matches!(
                        menu_key,
                        command_suggestions::TerminalCommandSuggestionMenuKey::Enter
                            | command_suggestions::TerminalCommandSuggestionMenuKey::Escape
                    ) {
                        self.consume_local_terminal_key(event, window, cx);
                    } else {
                        cx.stop_propagation();
                    }
                    return;
                }
                self.terminal_command_suggestions.dismiss_menu();
                self.suggestion_menu_binding = None;
                self.sync_suggestion_menu(cx);
                cx.notify();
            }
        }

        if suggestion_anchor_available
            && !event.prefer_character_input
            && let Some(terminal_event) = terminal_event.as_ref()
        {
            if !native_prediction_visible
                && terminal_event.key == TerminalKey::Escape
                && terminal_event.phase == KeyPhase::Press
                && terminal_event.modifiers == InputModifiers::default()
                && self
                    .terminal_command_suggestions
                    .inline_ghost()
                    .is_some_and(|ghost| ghost.binding == binding)
                && self.terminal_command_suggestions.dismiss_inline()
            {
                self.consume_local_terminal_key(event, window, cx);
                cx.notify();
                return;
            }
            if self
                .terminal_command_suggestions
                .is_menu_shortcut(*terminal_event)
                && self.request_suggestion_snapshot(
                    binding.clone(),
                    SuggestionQueryMode::Menu,
                    true,
                    cx,
                )
            {
                self.consume_local_terminal_key(event, window, cx);
                return;
            }
            let suggestion_context = self.suggestion_context_for_binding(&binding);
            if !native_prediction_visible
                && let Some(context) = suggestion_context.as_ref()
                && let Some(acceptance) = self
                    .terminal_command_suggestions
                    .accept_on_key(*terminal_event, context)
            {
                let mode = if self.terminal_command_suggestions.menu_is_open() {
                    SuggestionQueryMode::Menu
                } else {
                    SuggestionQueryMode::Inline
                };
                if self.enqueue_suggestion_acceptance(
                    binding.clone(),
                    context,
                    acceptance,
                    mode,
                    cx,
                ) {
                    self.consume_local_terminal_key(event, window, cx);
                    return;
                }
            }
        }

        if plain_escape_press
            && (self.close_terminal_search_for_binding(&binding, window, cx)
                || dispatch_selection_action(
                    self,
                    &binding,
                    TerminalToolsEvent::ClearSelection {
                        session_id: binding.session_id.clone(),
                    },
                    has_selection,
                    window,
                    cx,
                ))
        {
            self.consume_local_terminal_key(event, window, cx);
            return;
        }

        // In Windows/Linux, the default behavior of Ctrl+Insert when copying data might be modified
        // by users to act as a terminal command. This means that the existing keymap is used to
        // parse and cache the results. If the desired key is already present in the cache, local
        // copying is skipped, and the action is handled by the underlying workflow mechanism.
        let ctrl_insert_dispatch = terminal_event.and_then(|terminal_event| {
            resolve_ctrl_insert_override(
                &mut self.keybinding_runtime,
                terminal_event.key,
                event,
                ime_composing,
            )
        });
        let ctrl_insert_override = ctrl_insert_override_wins(ctrl_insert_dispatch.as_ref());

        if !ctrl_insert_override
            && let Some(action) = terminal_event.and_then(|terminal_event| {
                terminal_clipboard_shortcut(terminal_event.key, event, has_selection, ime_composing)
            })
        {
            if event.is_held && action != TerminalClipboardAction::Interrupt {
                // The first press registered a physical primary key below. For repeated events after releasing the modifier key, continue pressing the copy gesture to carry over the data.
                self.keybinding_runtime.clear_pending();
                cx.stop_propagation();
                return;
            }
            match action {
                TerminalClipboardAction::CopySelection => {
                    // The explicit copy gesture is always handled by the corresponding selection
                    // tool. When no selection is made, selected_text returns None. It neither
                    // modifies the clipboard nor writes anything to the PTY. This function simply
                    // processes the button press and provides feedback accordingly.
                    if !dispatch_selection_action(
                        self,
                        &binding,
                        TerminalToolsEvent::CopySelection {
                            session_id: binding.session_id.clone(),
                        },
                        true,
                        window,
                        cx,
                    ) {
                        self.status = Some(crate::locale::text(
                            "当前没有可复制的终端选择。",
                            "There is no terminal selection to copy.",
                        ));
                        cx.notify();
                    }
                    // Only those physical primary keys that have been consumed will be recorded. Duplicate keys that are released by the keyup or modifier keys will not be included in the PTY/Kitty list.
                    self.keybinding_runtime
                        .remember_terminal_shortcut_key(&event.keystroke);
                }
                TerminalClipboardAction::Interrupt => {
                    if self.cancel_zmodem_for_binding(&binding, cx) {
                        self.consume_local_terminal_key(event, window, cx);
                        return;
                    }
                    if let Some(key_event) = terminal_event
                        && let Some(input) = terminal_key_input(key_event, modes, None)
                    {
                        self.set_reported_focus_session(Some(binding.session_id.clone()), cx);
                        let _ = input_handler
                            .update(cx, |handler, cx| handler.emit_input_event(input, cx));
                    }
                }
            }
            self.keybinding_runtime.clear_pending();
            cx.stop_propagation();
            return;
        }

        let dispatch = ctrl_insert_dispatch.unwrap_or_else(|| {
            resolve_terminal_shortcut(&mut self.keybinding_runtime, event, ime_composing)
        });
        match dispatch {
            keybindings::KeybindingDispatch::Unhandled => {}
            keybindings::KeybindingDispatch::Plugin(id) => {
                self.keybinding_runtime
                    .remember_terminal_shortcut_key(&event.keystroke);
                self.run_external_plugin_command(id, cx);
                cx.stop_propagation();
                return;
            }
            keybindings::KeybindingDispatch::Pending => {
                self.keybinding_runtime
                    .remember_terminal_shortcut_key(&event.keystroke);
                cx.stop_propagation();
                return;
            }
            keybindings::KeybindingDispatch::Action(action) => {
                self.keybinding_runtime
                    .remember_terminal_shortcut_key(&event.keystroke);
                if !terminal_action_can_target_workspace(action, &binding.owner) {
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
                if action == KeybindingAction::TerminalPaste {
                    if !paste_bound_terminal(self, &binding, input_handler.clone(), cx) {
                        self.status = Some(crate::locale::text(
                            "当前终端不可用，剪贴板内容未能粘贴。",
                            "The focused terminal is unavailable; clipboard text was not pasted.",
                        ));
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if action == crate::keybindings::KeybindingAction::TerminalSearch {
                    self.keybinding_runtime.clear_pending();
                    if !self.open_terminal_search_for_binding(&binding, window, cx) {
                        self.status = Some(crate::locale::text(
                            "当前终端搜索面板不可用。",
                            "Terminal search is unavailable for this target.",
                        ));
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if action == KeybindingAction::TerminalClearScrollback {
                    self.keybinding_runtime.clear_pending();
                    self.clear_scrollback_for_binding(binding.clone(), cx);
                    cx.stop_propagation();
                    return;
                }
                if self.dispatch_keybinding_action(action, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                self.keybinding_runtime
                    .release_terminal_shortcut_key(&event.keystroke);
                if ctrl_insert_override {
                    // The Ctrl+Insert combination that has already been activated cannot be reverted to the “Insert” mode when the action is not yet available. As a result, the text entered may get lost.
                    window.prevent_default();
                    cx.stop_propagation();
                    return;
                }
            }
        }

        if let Some(scroll) = terminal_event.and_then(|terminal_event| {
            viewport_scroll_action(terminal_event.key, modifiers, modes, page_rows)
        }) {
            // The identified local scroll operations will not be abandoned even if the queueing fails. Instead, actions like Shift+PageUp will still result in ANSI sequences being displayed.
            self.keybinding_runtime.clear_pending();
            let _ = dispatch_viewport_scroll(self, &binding, scroll, cx);
            // Registering the "rolling ownership" feature ensures that both duplicate events and keyup events follow the same routing rules as when they are pressed for the first time.
            self.keybinding_runtime
                .remember_terminal_scroll_key(&event.keystroke);
            cx.stop_propagation();
            return;
        }

        let session_id = binding.session_id.clone();
        let plain_text = (!modifiers.control && !modifiers.alt && !modifiers.super_key)
            .then_some(event.keystroke.key_char.as_ref())
            .flatten()
            .filter(|text| !text.is_empty())
            .map(|text| text.as_ref());
        input_handler.update(cx, |handler, _| {
            handler.note_plain_keydown_after_focus_loss(plain_text);
        });
        let Some(key_event) = terminal_event else {
            return;
        };
        let associated_text = input_handler
            .read(cx)
            .can_send_kitty_associated_text()
            .then_some(event.keystroke.key_char.as_ref())
            .flatten()
            .filter(|text| !text.is_empty())
            .cloned();
        let Some(input) = terminal_key_input(key_event, modes, associated_text.as_deref()) else {
            // Regular characters still need to be committed to the platform. Neither empty inputs nor subsequent text will be suppressed.
            return;
        };
        if let TerminalInputEvent::KeyWithText { text, .. } = &input {
            self.remember_key_commit(session_id.clone(), text.clone(), cx);
        }
        self.set_reported_focus_session(Some(session_id), cx);
        let _ = input_handler.update(cx, |handler, cx| handler.emit_input_event(input, cx));
        cx.stop_propagation();
    }

    /// The exit panel only retains read operations; local scrolling does not read the old TUI mode,
    /// and no events are written to the PTY that has been exited. Reconnecting will provide
    /// feedback on the existing title bar. When a stable disconnection occurs, only the first
    /// button press will be indicated, avoiding repeated pop-ups with the same prompt due to
    /// prolonged pressing.
    ///
    /// @author kongweiguang
    pub(super) fn handle_terminal_history_key_down(
        &mut self,
        binding: UiSessionBinding,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.terminal_view_bindings.get(&binding.session_id) != Some(&binding) {
            return false;
        }
        // The read-only historical terminal also supports Quick Select and Keyboard Copy Mode functions, allowing for quick copying of error outputs.
        if self.handle_quick_select_key(&binding, event, cx) {
            return true;
        }
        if self.handle_keyboard_copy_key(&binding, event, cx) {
            return true;
        }
        // When the modifier key is released first, it will still be handled by the first consumer. This prevents prolonged pressing from causing character prompts or default scrolling.
        if consumed_terminal_shortcut_repeat(&self.keybinding_runtime, event) {
            return true;
        }
        let Some(snapshot) = self.terminal_snapshot_for_binding(&binding).cloned() else {
            return false;
        };
        let tools = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let active_gesture = tools
            .as_ref()
            .is_some_and(|tools| tools.read(cx).has_active_selection_gesture(&binding));
        let selection_update_pending = tools
            .as_ref()
            .and_then(|tools| {
                super::terminal_tools_runtime::resolve_owner(self, tools, &binding.session_id, cx)
            })
            .is_some_and(|owner| self.terminal_tools_runtime.selection_may_be_present(&owner));
        let has_selection =
            snapshot.selection.is_some() || active_gesture || selection_update_pending;
        let modifiers = self.terminal_input_modifiers(event.keystroke.modifiers);
        let terminal_event = terminal_key_down_event(event, modifiers);

        if terminal_event
            .is_some_and(|key| key.key == TerminalKey::Escape && key.phase == KeyPhase::Press)
        {
            if self.close_terminal_search_for_binding(&binding, window, cx) {
                self.keybinding_runtime.clear_pending();
                return true;
            }
            if has_selection && let Some(tools) = tools {
                tools.update(cx, |tools, _| tools.cancel_viewport_selection_drag());
                return dispatch_selection_action(
                    self,
                    &binding,
                    TerminalToolsEvent::ClearSelection {
                        session_id: binding.session_id.clone(),
                    },
                    true,
                    window,
                    cx,
                );
            }
            return false;
        }

        // The History panel behaves similarly to the active terminal: Ctrl+Insert keys are prioritized for operations, while read-only items are copied only when no other options are available.
        let ctrl_insert_dispatch = terminal_event.and_then(|terminal_event| {
            resolve_ctrl_insert_override(
                &mut self.keybinding_runtime,
                terminal_event.key,
                event,
                false,
            )
        });
        let ctrl_insert_override = ctrl_insert_override_wins(ctrl_insert_dispatch.as_ref());

        if !ctrl_insert_override
            && let Some(action) = terminal_event.and_then(|key| {
                // The History panel does not display any input method combinations. However, it is still necessary to follow the character input priorities specified by the platform.
                terminal_clipboard_shortcut(key.key, event, has_selection, false)
            })
        {
            // There are no historical events that require sending notifications. Therefore, keeping the copy button pressed or triggering an interrupt should not result in repeated operations or refreshing of notifications.
            if event.is_held {
                self.keybinding_runtime.clear_pending();
                return true;
            }
            self.keybinding_runtime
                .remember_terminal_shortcut_key(&event.keystroke);
            match action {
                TerminalClipboardAction::CopySelection => {
                    // Same as the live pane: Explicitly copied gestures are always consumed; when
                    // no tool is selected, the value returns to None. It neither writes to the
                    // clipboard nor falls back to any input channels due to being read-only.
                    if !dispatch_selection_action(
                        self,
                        &binding,
                        TerminalToolsEvent::CopySelection {
                            session_id: binding.session_id.clone(),
                        },
                        has_selection,
                        window,
                        cx,
                    ) {
                        self.status = Some(crate::locale::text(
                            "当前没有可复制的终端选择。",
                            "There is no terminal selection to copy.",
                        ));
                        cx.notify();
                    }
                }
                TerminalClipboardAction::Interrupt => {
                    self.status = Some(crate::locale::text(
                        "终端已退出，历史内容只读，无法发送 Ctrl+C。",
                        "The terminal has exited; its history is read-only and cannot receive Ctrl+C.",
                    ));
                    cx.notify();
                }
            }
            self.keybinding_runtime.clear_pending();
            return true;
        }

        let reconnecting = matches!(&binding.owner, SessionOwner::Ui { pane_id, .. }
            if self.session_action_projection(pane_id).is_some_and(|action| action.busy));

        // When pressing Tab continuously, the cursor must remain at the current read-only anchor
        // point during reconnection to prevent the focus from jumping around and canceling the
        // automatic refocus. During a stable disconnection, single Tab/Shift+Tab keystrokes will
        // still move the focus forward, ensuring that the reconnection button in the title bar
        // remains accessible via keyboard input.
        if matches!(
            terminal_event.map(|key| key.key),
            Some(TerminalKey::Tab | TerminalKey::BackTab)
        ) && !modifiers.control
            && !modifiers.alt
            && !modifiers.super_key
        {
            self.keybinding_runtime.clear_pending();
            if !event.is_held && !reconnecting {
                self.clear_pending_pane_focus();
                if modifiers.shift
                    || terminal_event.map(|key| key.key) == Some(TerminalKey::BackTab)
                {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                cx.notify();
            }
            return true;
        }

        // When disconnecting stably, simply pressing Enter will trigger a reconnection to the original state (consistent with Zed/mainstream terminals). During reconnection or by continuously pressing the key, the system will silently ignore the input.
        if terminal_event.map(|key| key.key) == Some(TerminalKey::Enter)
            && !modifiers.control
            && !modifiers.alt
            && !modifiers.super_key
            && !modifiers.shift
        {
            self.keybinding_runtime.clear_pending();
            if !event.is_held
                && !reconnecting
                && let SessionOwner::Ui { tab_id, pane_id } = &binding.owner
                && let Some(action) = self.session_action_projection(pane_id)
                && !action.busy
                && action.binding == binding
            {
                self.reconnect_workspace_pane(
                    tab_id.clone(),
                    pane_id.clone(),
                    action.binding,
                    window,
                    cx,
                );
            }
            return true;
        }

        // After disconnection, the title bar clearly displays the status “Not
        // Connected/Reconnecting”, along with a reconnect button. Regular character keys are
        // silently ignored, and the floating window in the lower right corner no longer obstructs
        // the terminal text.
        if matches!(
            terminal_event.map(|key| key.key),
            Some(TerminalKey::Character(_))
        ) && !modifiers.control
            && !modifiers.alt
            && !modifiers.super_key
        {
            self.keybinding_runtime.clear_pending();
            return true;
        }

        // Just like with active terminals, it’s important to ensure that the explicit binding occurs before proceeding to the next page. Holding down the button will continue to be handled by the first party involved in the transaction, thereby preventing any backtracking after the binding is established.
        let dispatch = ctrl_insert_dispatch.unwrap_or_else(|| {
            resolve_terminal_shortcut(&mut self.keybinding_runtime, event, false)
        });
        match dispatch {
            keybindings::KeybindingDispatch::Unhandled => {}
            keybindings::KeybindingDispatch::Pending => {
                self.keybinding_runtime
                    .remember_terminal_shortcut_key(&event.keystroke);
                return true;
            }
            keybindings::KeybindingDispatch::Plugin(id) => {
                self.keybinding_runtime
                    .remember_terminal_shortcut_key(&event.keystroke);
                self.run_external_plugin_command(id, cx);
                return true;
            }
            keybindings::KeybindingDispatch::Action(action) => {
                let consumed = match action {
                    action if !terminal_action_can_target_workspace(action, &binding.owner) => true,
                    KeybindingAction::TerminalSearch => {
                        self.open_terminal_search_for_binding(&binding, window, cx);
                        true
                    }
                    KeybindingAction::TerminalClearScrollback => {
                        self.clear_scrollback_for_binding(binding.clone(), cx);
                        true
                    }
                    crate::keybindings::KeybindingAction::TerminalPaste => {
                        self.status = Some(crate::locale::text(
                            "终端已退出，历史内容只读，无法粘贴。",
                            "The terminal has exited; its history is read-only and cannot receive paste input.",
                        ));
                        cx.notify();
                        true
                    }
                    _ => self.dispatch_keybinding_action(action, window, cx),
                };
                if consumed {
                    self.keybinding_runtime
                        .remember_terminal_shortcut_key(&event.keystroke);
                    return true;
                }
                if ctrl_insert_override {
                    // For the Ctrl+Insert key combination used to configure actions, even if the action is temporarily inaccessible within the read-only history, the operation can still continue to be executed.
                    return true;
                }
            }
        }

        if let Some(key) = terminal_event
            && let Some(scroll) =
                viewport_scroll_action_for_keys(key.key, modifiers, snapshot.rows.len().max(1))
        {
            self.keybinding_runtime.clear_pending();
            let _ = dispatch_viewport_scroll(self, &binding, scroll, cx);
            return true;
        }
        false
    }
}

/// Use PgUp/PgDn as relative commands for queuing purposes, to avoid multiple unconfirmed presses of these keys sharing the same absolute offset.
fn dispatch_viewport_scroll(
    root: &mut RootView,
    binding: &UiSessionBinding,
    scroll: TerminalViewportScroll,
    cx: &mut Context<RootView>,
) -> bool {
    match scroll {
        TerminalViewportScroll::Relative(lines) => root.enqueue_session_command(
            SessionCommand::Scroll {
                binding: binding.clone(),
                lines,
            },
            cx,
        ),
        TerminalViewportScroll::Absolute(offset) => {
            root.handle_terminal_viewport_scroll(binding.clone(), offset, cx)
        }
    }
}

/// The selected action is always executed on the tool entity to which the “binding” refers. If no selection is made, or the tool is not yet assembled, the action will not be executed.
///
/// @author kongweiguang
fn dispatch_selection_action(
    root: &mut RootView,
    binding: &UiSessionBinding,
    event: TerminalToolsEvent,
    has_selection: bool,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    if !has_selection
        || root.terminal_view_bindings.get(&binding.session_id) != Some(binding)
        || root.terminal_snapshot_for_binding(binding).is_none()
    {
        return false;
    }
    let tools = match &binding.owner {
        SessionOwner::Ui { .. } => root.workspace_tools.get(&binding.session_id).cloned(),
        SessionOwner::Agent { .. } => root.agent_terminal_tools.clone(),
        SessionOwner::Mcp | SessionOwner::Service { .. } => None,
    };
    let Some(tools) = tools else {
        root.status = Some(crate::locale::text(
            "当前终端选择工具尚未就绪。",
            "Selection tools for the focused terminal are not ready.",
        ));
        cx.notify();
        return true;
    };
    root.handle_terminal_tools_event_from(tools, &event, window, cx);
    true
}

/// The unique protocol encoder is used to determine whether the current keydown operation is controlled by someone else. No additional character/mode allowlists are maintained in the UI.
///
/// Regular letters return `None` in legacy mode so GPUI's text callback commits them; encoded keys such as Kitty continue along the original FIFO.
/// Encoded results are used only for routing; actual writes still run on the runtime after owner/generation validation and never bypass to the PTY.
///
/// @author kongweiguang
fn terminal_key_input(
    key: TerminalKeyEvent,
    modes: TerminalModes,
    associated_text: Option<&str>,
) -> Option<TerminalInputEvent> {
    let input = match (
        modes.kitty_keyboard_flags & 0b1_1000 == 0b1_1000,
        associated_text,
    ) {
        (true, Some(text)) => TerminalInputEvent::KeyWithText {
            event: key,
            text: text.to_owned(),
            alternates: TerminalKeyAlternates::default(),
        },
        _ => TerminalInputEvent::Key(key),
    };
    encode_input(&input, modes).map(|_| input)
}

/// Only those key-up events that are actually encoded according to the terminal protocol will be
/// sent to the input FIFO. This prevents false detections of empty input events as actual inputs.
/// In Kitty `REPORT_EVENT_TYPES`, encoded release notifications are still retained; the legacy mode
/// does not cause any side effects related to empty inputs.
///
/// @author kongweiguang
pub(super) fn terminal_key_release_input(
    key: TerminalKey,
    modifiers: InputModifiers,
    modes: TerminalModes,
) -> Option<TerminalInputEvent> {
    terminal_key_input(
        TerminalKeyEvent {
            key,
            phase: KeyPhase::Release,
            modifiers,
        },
        modes,
        None,
    )
}

#[cfg(test)]
#[path = "../../tests/unit/root_terminal_keyboard.rs"]
mod tests;

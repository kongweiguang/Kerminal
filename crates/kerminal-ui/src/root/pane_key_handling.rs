//! Workbench shortcut interception, focus context calculation, terminal key release, and duplicate detection module for IME submissions.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// The modal and host popover block the underlying shortcut keys, but allow the original characters in the focused search box to be displayed. The tool’s custom dialog handles the process of closing and restoring the focus.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workbench_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root_modal_open = terminal_input_modal_blocked(
            self.connections_modal_is_active()
                || self.connection_prompt_modal_open
                || self.root_confirmation_owner.is_some()
                || self.snippet_editor_modal_open
                || self.custom_agent_manager.is_some()
                || self.split_target_picker.read(cx).is_open()
                || self
                    .workspace_tabs_view
                    .read(cx)
                    .is_create_target_picker_open(),
            self.quick_open_modal_open,
        );
        if root_modal_open
            && keybinding_focus::modal_key_uses_platform_text(&window.context_stack(), event)
        {
            return;
        }
        if self.split_target_picker.read(cx).is_open()
            || self
                .workspace_tabs_view
                .read(cx)
                .is_create_target_picker_open()
        {
            cx.stop_propagation();
            return;
        }
        if self.quick_open_modal_open {
            // When the focus accidentally returns to the workspace, only the lower-level buttons are truncated. The Quick Open text input that was focused has been returned to the top of the platform.
            cx.stop_propagation();
            return;
        }
        if self.connection_prompt_modal_open {
            if event.keystroke.key.eq_ignore_ascii_case("escape")
                && let Some(panel) = self.connections_panel.clone()
            {
                panel.update(cx, |panel, cx| panel.cancel_root_confirmation(window, cx));
            }
            cx.stop_propagation();
            return;
        }
        if self.root_confirmation_owner.is_some() {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.cancel_root_confirmation(cx);
            }
            // Buttons and their focus trap own Tab/Enter; Root blocks application chords and pane input.
            cx.stop_propagation();
            return;
        }
        if self.snippet_editor_modal_open {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                snippet_editor::handle_escape(self, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.custom_agent_manager.is_some()
            && !self.preferences_tab_is_selected()
            && !self.connections_modal_is_active()
        {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.request_close_custom_agent_manager(cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.connections_modal_is_active() {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.request_close_connection_editor(window, cx);
            }
            // The child input box processes the edit buttons first. When the Root level is reached, all shortcut keys, tab navigation, and terminal input operations are blocked.
            cx.stop_propagation();
            return;
        }
        if self.preferences_tab_is_selected() {
            let key = event.keystroke.key.to_ascii_lowercase();
            if key == "escape" {
                let panel = self.preferences_panel.clone();
                panel.update(cx, |panel, cx| panel.handle_escape(window, cx));
                cx.stop_propagation();
                return;
            }
            if key == "f" && event.keystroke.modifiers.secondary(cx) {
                let panel = self.preferences_panel.clone();
                panel.update(cx, |panel, cx| panel.focus_navigation_search(window, cx));
                cx.stop_propagation();
                return;
            }
        }
        // The confirmation button is not a modal popover, so the focus may still be on the sidebar. The Escape button must be returned to the top-level confirmation button before being passed to the lower level.
        if event.keystroke.key.eq_ignore_ascii_case("escape")
            && let Some(panel) = self.connections_panel.clone()
            && panel.read(cx).has_pending_deletion_confirmation()
        {
            panel.update(cx, |panel, cx| {
                panel.cancel_pending_deletion_confirmation(cx)
            });
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key.eq_ignore_ascii_case("escape")
            && let Some((preview, _, _)) = self.pending_workspace_split_preview(cx)
            && self
                .workspace_resource_operations
                .get(&preview.pane_id)
                .is_some_and(|entry| {
                    entry.operation_id() == preview.operation_id && !entry.cancel_requested()
                })
            && self.cancel_unadmitted_workspace_split(&preview, cx)
        {
            cx.stop_propagation();
            return;
        }
        self.observe_keybinding_focus(window, cx);
        let contexts = window.context_stack();
        let is_modal = self.workspace_modal_active(window, cx);
        // The focus should remain on the read-only historical borrowing interface; upper-level modes should still be prioritized, and processed keys cannot be re-entered into the ancestor distribution process.
        if !is_modal
            && self.focus_handle.is_focused(window)
            && let Some(binding) = self.logical_focused_terminal_view_binding(cx)
            && !self.pane_input_handlers.contains_key(&binding.session_id)
            && self.handle_terminal_history_key_down(binding, event, window, cx)
        {
            cx.stop_propagation();
            return;
        }
        let focus_scope = keybinding_focus::classify_focus_scope(&contexts, is_modal);
        let ime_composing = focus_scope == keybindings::KeybindingFocusScope::Terminal
            && self.pane_input_handlers.values().any(|registration| {
                let input = registration.entity.read(cx);
                input.focus_handle().is_focused(window) && input.is_composing()
            });
        let text_input_focused = keybinding_focus::is_text_input_context(&contexts);
        app_keybindings::handle_app_key_down(
            self,
            event,
            focus_scope,
            ime_composing,
            text_input_focused,
            window,
            cx,
        );
    }

    /// The modal blocking mechanism has been standardized, ensuring that keyboard input is integrated with the historical focus of the Tab key, while adhering to the same rules and boundaries.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_modal_active(&self, window: &Window, cx: &Context<Self>) -> bool {
        terminal_input_modal_blocked(
            window.has_active_prompt()
                || self.pending_quit_intent.is_some()
                || self.connections_modal_is_active()
                || self.connection_prompt_modal_open
                || self.root_confirmation_owner.is_some()
                || self.snippet_editor_modal_open
                || self.custom_agent_manager.is_some()
                || self.split_target_picker.read(cx).is_open()
                || self
                    .workspace_tabs_view
                    .read(cx)
                    .is_create_target_picker_open(),
            self.quick_open_modal_open,
        )
    }

    /// The Tab key will only be handled when the root focus of the workspace serves as a read-only
    /// anchor point for reconnection/disconnection purposes. This prevents the Tab key from causing
    /// the focus to break across disconnected lines and damaging the focus recovery process. For
    /// single-tab presses that are not held down, the focus will still be explicitly moved by the
    /// read-only route, ensuring keyboard accessibility.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_key_context(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui_kit::KeyContext {
        let mut context = gpui_kit::KeyContext::default();
        context.add(crate::keybindings::KeybindingContext::Workspace.as_gpui_identifier());
        if self.focus_handle.is_focused(window)
            && !self.workspace_modal_active(window, cx)
            && self
                .logical_focused_terminal_view_binding(cx)
                .is_some_and(|binding| !self.pane_input_handlers.contains_key(&binding.session_id))
        {
            context.add(crate::terminal_input_handler::TERMINAL_INPUT_CONTEXT);
        }
        context
    }

    /// The handle of the same focus remains unchanged; when the focus handle changes, the old
    /// prefix is immediately discarded to avoid combining buttons across controls. When the actual
    /// focus changes, the unsubmitted IME is also canceled, but the inputs queued in the original
    /// SessionId FIFO are not affected.
    ///
    /// @author kongweiguang
    pub(super) fn observe_keybinding_focus(&mut self, window: &Window, cx: &mut Context<Self>) {
        let focused = window.focused(cx);
        if self.keybinding_focus.observe(focused.clone()) {
            self.keybinding_runtime.clear_pending();
            self.keybinding_runtime.clear_terminal_shortcut_keys();
        }
        if self
            .pending_pane_focus_intent
            .as_ref()
            .is_some_and(|intent| focused.as_ref() != intent.expected_focus.as_ref())
        {
            self.clear_pending_pane_focus();
        }
        self.cancel_unfocused_pane_compositions(window, cx);
    }

    /// Explicit switching between Tab/central panel will cause the chord identity to become invalid, even if the asynchronous focus migration has not yet completed.
    pub(super) fn clear_keybinding_chord(&mut self) {
        self.keybinding_focus.reset();
        self.keybinding_runtime.clear_pending();
        self.keybinding_runtime.clear_terminal_shortcut_keys();
    }

    /// When the input method takes over, it will cancel the combined prefixes and old shortcut keys that are still held down. This helps prevent accidental use of regular terminal buttons after submission.
    pub(super) fn suspend_suggestions_for_ime(
        &mut self,
        binding: &UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        self.keybinding_runtime.clear_pending();
        self.keybinding_runtime.clear_terminal_shortcut_keys();
        if self.suggestion_menu_binding.as_ref() == Some(binding)
            || self.is_active_suggestion_binding(binding)
        {
            self.terminal_command_suggestions.clear();
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
        }
    }

    /// The key-up encoded by the current terminal protocol will indeed be delivered to the original
    /// input entity. An empty release event cannot trigger the FIFO back-to-bottom semantics. The
    /// mode of accepting snapshots is used to determine whether to retain the real release
    /// notification of Kitty `REPORT_EVENT_TYPES`.
    ///
    /// @author kongweiguang
    pub(super) fn handle_pane_key_up(
        &mut self,
        input_handler: Entity<PaneTerminalInputHandler>,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let binding = input_handler.read(cx).binding().clone();
        if event.keystroke.key.eq_ignore_ascii_case("enter")
            && let Some((original, id, direction)) = self.zmodem_ui.take_enter()
        {
            self.keybinding_runtime
                .release_terminal_shortcut_key(&event.keystroke);
            if binding == original
                && !input_handler.read(cx).is_composing()
                && !self.quick_open_modal_open
                && window.is_window_active()
                && self.pane_input_binding_is_focused(&binding, window, cx)
                && self
                    .pane_input_handlers
                    .get(&binding.session_id)
                    .is_some_and(|registered| registered.binding == binding)
            {
                self.select_zmodem_paths(original, id, direction, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if !self
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|registered| registered.binding == binding)
        {
            return;
        }
        // The keydown events that have been consumed by shortcut keys do not reach the terminal. Similarly, Kitty should not receive any isolated keyup events either.
        if self
            .keybinding_runtime
            .release_terminal_shortcut_key(&event.keystroke)
        {
            cx.stop_propagation();
            return;
        }
        if input_handler.read(cx).is_composing() {
            self.suspend_suggestions_for_ime(&binding, cx);
            cx.stop_propagation();
            return;
        }
        let Some(key) = terminal_key(&event.keystroke.key) else {
            return;
        };
        let modes = self
            .terminal_snapshot_for_binding(&binding)
            .map(|snapshot| snapshot.modes)
            .unwrap_or_default();
        let Some(input) = terminal_keyboard::terminal_key_release_input(
            key,
            self.terminal_input_modifiers(event.keystroke.modifiers),
            modes,
        ) else {
            cx.stop_propagation();
            return;
        };
        let _ = input_handler.update(cx, |handler, cx| handler.emit_input_event(input, cx));
        cx.stop_propagation();
    }

    /// On macOS, it’s still important to determine whether Option/Alt is used as a terminal meta-key or just as a regular text modifier key.
    pub(super) fn terminal_input_modifiers(
        &self,
        modifiers: gpui_kit::Modifiers,
    ) -> InputModifiers {
        #[cfg(target_os = "macos")]
        let mut modifiers = input_modifiers(modifiers);
        #[cfg(not(target_os = "macos"))]
        let modifiers = input_modifiers(modifiers);
        #[cfg(target_os = "macos")]
        {
            let option_is_meta = preferences::interaction_policy(self)
                .map(|policy| policy.mac_option_is_meta())
                .unwrap_or_else(|| TerminalSettings::default().mac_option_is_meta);
            if !option_is_meta {
                modifiers.alt = false;
            }
        }
        modifiers
    }

    /// The Agent PTY obtains independent focus in the right rail; does not change the current tab or pane in the central workspace.
    ///
    /// @author kongweiguang
    pub(super) fn focus_agent_terminal(
        &mut self,
        input_handler: Entity<PaneTerminalInputHandler>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_pending_pane_focus();
        let binding = input_handler.read(cx).binding().clone();
        let SessionOwner::Agent { agent_session_id } = &binding.owner else {
            return;
        };
        let session_id = binding.session_id.clone();
        if self.agent_terminal_session_id.as_ref() != Some(&session_id)
            || self.selected_agent_session_id.as_ref() != Some(agent_session_id)
            || !self
                .pane_input_handlers
                .get(&session_id)
                .is_some_and(|registered| registered.binding == binding)
        {
            return;
        }
        self.focused_agent_terminal = true;
        let focus_handle = input_handler.read(cx).focus_handle();
        window.focus(&focus_handle, cx);
        self.set_reported_focus_session(Some(session_id.clone()), cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        self.refresh_commands_session(cx);
        self.request_agent_snapshot(cx);
    }

    /// Only those sessions whose focus has actually been changed will be registered as
    /// DECFocusReporting events. This prevents tools from reporting the same information multiple
    /// times, thereby avoiding redundancy. Routing is based on the actual owner of the session, not
    /// the active tab. Old IDs that are currently being disabled or no longer in use will only have
    /// their local records cleared, with no further notifications sent. Focus notifications use a
    /// fixed-binding UI FIFO; it should not be confused with raw input from external command lines.
    ///
    /// @author kongweiguang
    pub(super) fn set_reported_focus_session(
        &mut self,
        session_id: Option<SessionId>,
        cx: &mut Context<Self>,
    ) {
        let session_id = session_id.filter(|session_id| {
            self.pane_input_handlers
                .get(session_id)
                .is_some_and(|handler| {
                    self.session_command_owner(session_id).as_ref() == Some(&handler.binding.owner)
                })
        });
        if self.reported_focus_session == session_id {
            return;
        }
        if let Some(previous) = self.reported_focus_session.take()
            && self.session_command_owner(&previous).is_some()
        {
            self.enqueue_bound_focus_report(&previous, false, cx);
        }
        if let Some(session_id) = session_id
            && self.enqueue_bound_focus_report(&session_id, true, cx)
        {
            self.reported_focus_session = Some(session_id);
        }
    }

    /// Reuse the input queue and perform verification on the owner/generation information. Notify that the document does not contain any text, and also avoid pretending to be edited by the user.
    ///
    /// @author kongweiguang
    pub(super) fn enqueue_bound_focus_report(
        &mut self,
        session_id: &SessionId,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(registration) = self.pane_input_handlers.get(session_id) else {
            return false;
        };
        let binding = registration.binding.clone();
        if self.session_command_owner(session_id).as_ref() != Some(&binding.owner) {
            return false;
        }
        self.enqueue_session_command(
            SessionCommand::UiInput(Box::new(session_queue::UiInputWork::new(
                UiTerminalInputRequest {
                    binding,
                    expected_context: None,
                    projection: UiInputProjection::Tracked,
                    event: TerminalInputEvent::Focus(focused),
                },
                None,
            ))),
            cx,
        )
    }

    /// Saves the text associated with this Kitty keydown for temporary storage. This is done just in case the GPUI needs to issue another commit later on.
    ///
    /// @author kongweiguang
    pub(super) fn remember_key_commit(
        &mut self,
        session_id: SessionId,
        text: String,
        cx: &mut Context<Self>,
    ) {
        self.key_commit_generation = self.key_commit_generation.wrapping_add(1).max(1);
        let generation = self.key_commit_generation;
        if self.pending_key_commits.len() >= 32 {
            self.pending_key_commits.pop_front();
        }
        self.pending_key_commits.push_back(PendingKeyCommit {
            session_id,
            text,
            generation,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(KEY_TEXT_COMMIT_WINDOW).await;
            let _ = this.update(cx, |view, _| {
                view.pending_key_commits
                    .retain(|pending| pending.generation > generation);
            });
        })
        .detach();
    }

    /// Only those keyboard text callbacks that match the same session and have exactly the same content will be accepted. Combined inputs and other commits can still be sent to the terminal properly.
    ///
    /// @author kongweiguang
    pub(super) fn consume_duplicate_key_commit(
        &mut self,
        session_id: &SessionId,
        text: &str,
    ) -> bool {
        let Some(index) = self
            .pending_key_commits
            .iter()
            .position(|pending| &pending.session_id == session_id && pending.text == text)
        else {
            return false;
        };
        self.pending_key_commits.remove(index);
        true
    }
}

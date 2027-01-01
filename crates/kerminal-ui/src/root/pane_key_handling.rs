//! 工作台快捷键拦截、焦点上下文计算、终端按键释放与 IME 提交去重模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 模态及主机弹层阻断底层快捷键，但放行已聚焦搜索框的原生字符；工具自定义 Dialog 自己处理关闭与焦点恢复。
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
            // 焦点意外落回工作区时也只截断下层按键；已聚焦 Quick Open 文本输入已在上方交还平台。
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
            // 子输入框先处理编辑按键；Root 到达时统一阻止快捷键、Tab 切换和终端输入穿透。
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
        // 删除确认不是模态弹层，焦点可能仍在侧栏；Escape 必须先归还给最上层确认，再交给下层。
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
        // 只读历史借用工作台焦点；上层模态仍应优先，已处理的按键也不能再进入祖先派发。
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

    /// 统一工作台模态阻断判定，让键盘分流与历史焦点 Tab 覆盖遵循同一边界。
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

    /// 仅当工作台根焦点作为断开/重连终端的只读锚点时接管 Tab，避免长按 Tab 跨断线逃逸并破坏回焦；
    /// 非长按单次 Tab 仍由只读路由显式推进焦点，保持键盘可达性。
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

    /// 同一焦点身份承接 chord；焦点句柄变化时立即丢弃旧前缀，避免跨控件拼接按键。
    /// 观测真实焦点变化时同时撤销未提交 IME，但不触碰已排入原 SessionId FIFO 的输入。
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

    /// Tab/中心面板显式切换会使 chord 身份失效，即使异步焦点迁移尚未完成。
    pub(super) fn clear_keybinding_chord(&mut self) {
        self.keybinding_focus.reset();
        self.keybinding_runtime.clear_pending();
        self.keybinding_runtime.clear_terminal_shortcut_keys();
    }

    /// 输入法接管时撤销组合前缀和旧快捷键按住态，避免提交后误吞普通终端按键。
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

    /// 将确实会被当前终端协议编码的 key-up 投递给原输入 Entity；空释放事件不能触发 FIFO 的回底语义。
    /// 用已接受快照的模式判定，保留 Kitty `REPORT_EVENT_TYPES` 的真实释放通知。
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
        // 已被快捷键消费的 keydown 没有进入终端，Kitty 也不应收到孤立的 keyup。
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

    /// 在 macOS 上依旧设置决定 Option/Alt 是终端 Meta 还是普通文本修饰键。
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

    /// Agent PTY 在右栏内取得独立焦点；不改变中央 workspace 当前 tab 或 pane。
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

    /// 仅对焦点实际迁移的 session 排入 DECFocusReporting 事件，避免工具切换重复报告旧 Tab。
    /// 路由依据真实 owner 而非活动 Tab；关闭中或已退役的旧 ID 只清本地记录，不再补发 blur。
    /// 焦点通知使用固定 binding 的 UI FIFO，不得被 raw 输入路径误记成外部命令行编辑。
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

    /// 复用输入队列与 owner/generation 校验；通知不签正文票据，也不假装一次用户编辑。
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

    /// 暂存同一次 Kitty keydown 的关联文本，仅短暂等待 GPUI 后续可能发出的重复 commit。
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

    /// 仅吞掉同 session 且字节完全相同的键盘文本回调，组合输入与其他 commit 仍正常送入终端。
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

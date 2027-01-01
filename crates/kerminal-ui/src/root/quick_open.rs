//! Root ensures precise navigation between Quick Open and the command panel, as well as proper submission of commands.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::{Context, FocusHandle, Window, component::WindowExt as _};
use kerminal_core::model::{
    identity::{PaneId, TabId},
    sessions::SessionOwner,
};
use kerminal_core::{
    preferences::ToolRailToolId,
    sessions::{
        TerminalCommandAvailability, UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
    },
    workspace::WorkspaceSessionTab,
};
use kerminal_terminal::input::TerminalInputEvent;

use crate::features::quick_open::{
    QuickOpenEvent, QuickOpenMode, QuickOpenOpenContext, QuickOpenPluginCommand,
    QuickOpenSelection, QuickOpenTerminalTarget,
};

use super::{CenterPanel, RootView, SessionCommand, terminal_keyboard};

impl RootView {
    /// Check for the presence of any active modal windows, system pop-ups, or selectors other than
    /// those of the Quick Open type. This helps prevent issues caused by double masking of focus.
    /// Only when the Quick Open modal is already open, allowing the focus to remain on it and
    /// switching between modes, should it be allowed to open. Otherwise, all other modal windows
    /// must be blocked from opening.
    ///
    /// @author kongweiguang
    fn quick_open_blocked_by_other_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        window.has_active_dialog(cx)
            || window.has_active_prompt()
            || self.pending_quit_intent.is_some()
            || self.quit_ready_intent.is_some()
            || self.connections_modal_is_active()
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
            || self.snippet_editor_modal_open
            || self.custom_agent_manager.is_some()
            || self.split_target_picker.read(cx).is_open()
            || self
                .workspace_tabs_view
                .read(cx)
                .is_create_target_picker_open()
    }

    /// When opened, it fixes the workspace snapshot and the current trusted prompt binding, and
    /// mirrors the modal state to isolate the underlying input. It is possible to borrow the image
    /// of the read-only Root in the gate; however, it is not allowed to borrow the panel when the
    /// Command callback holds sub-entities. Non-terminal devices initiate independent capture;
    /// terminals continue to use the binding to restore, avoiding unnecessary reconnect
    /// verification.
    ///
    /// @author kongweiguang
    pub(super) fn open_quick_open(
        &mut self,
        mode: QuickOpenMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quick_open_blocked_by_other_modal(window, cx) {
            return;
        }
        let Some(view) = self.quick_open_view.clone() else {
            self.set_quick_open_status("快速打开面板尚未装配。", "Quick Open is unavailable.", cx);
            return;
        };
        if !self.quick_open_modal_open {
            self.quick_open_return_focus = window.focused(cx).filter(|focus| {
                !self
                    .pane_input_handlers
                    .values()
                    .any(|registration| registration.entity.read(cx).focus_handle() == *focus)
            });
        }
        let context = self.quick_open_open_context();
        view.update(cx, |view, cx| view.open(mode, context, window, cx));
        self.quick_open_modal_open = true;
    }

    /// Verifying that the terminal bindings captured during the panel opening process correspond to the currently active terminal. This includes both terminals that are still running and those that have already exited their read-only mode.
    ///
    /// @author kongweiguang
    fn quick_open_terminal_binding_is_active(&self, binding: &UiSessionBinding) -> bool {
        if self
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|registration| registration.binding == *binding)
        {
            return match &binding.owner {
                SessionOwner::Ui { .. } => self.is_active_suggestion_binding(binding),
                SessionOwner::Agent { agent_session_id } => {
                    self.focused_agent_terminal
                        && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
                        && self.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
                }
                SessionOwner::Mcp | SessionOwner::Service { .. } => false,
            };
        }
        if self.terminal_snapshot_for_binding(binding).is_none() {
            return false;
        }
        match &binding.owner {
            SessionOwner::Ui { tab_id, pane_id } => {
                !self.focused_agent_terminal
                    && self
                        .workspace_controller
                        .as_ref()
                        .is_some_and(|controller| {
                            let snapshot = controller.snapshot();
                            snapshot.active_tab_id.as_ref() == Some(tab_id)
                                && snapshot.focused_pane_id.as_ref() == Some(pane_id)
                        })
            }
            SessionOwner::Agent { agent_session_id } => {
                self.focused_agent_terminal
                    && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
                    && self.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
            }
            SessionOwner::Mcp | SessionOwner::Service { .. } => false,
        }
    }

    /// Fallback independently captures the action binding and clean-prompt context from the current
    /// reducer/runtime. The plugin commands also adhere to the current security objectives.
    /// Read-only historical terminals that have been exited/disconnected will still read
    /// `terminal_view_bindings`, allowing the command panel to perform searches and clear history.
    ///
    /// @author kongweiguang
    fn quick_open_open_context(&self) -> QuickOpenOpenContext {
        let workspace = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().clone());
        let terminal_binding = self.focused_terminal_session_id().and_then(|session_id| {
            let binding = self
                .pane_input_handlers
                .get(&session_id)
                .map(|registration| registration.binding.clone())
                .or_else(|| self.terminal_view_bindings.get(&session_id).cloned())?;
            (binding.session_id == session_id
                && self.quick_open_terminal_binding_is_active(&binding))
            .then_some(binding)
        });
        let terminal = terminal_binding.as_ref().and_then(|binding| {
            let context = self.suggestion_context_for_binding(binding)?;
            (context.prompt_line_empty
                && context.session_id == binding.session_id
                && context.owner == binding.owner
                && context.session_generation == binding.session_generation)
                .then_some(QuickOpenTerminalTarget {
                    binding: binding.clone(),
                    context,
                })
        });
        let disabled_tools = self.quick_open_disabled_tools();
        let action_shortcuts = crate::keybindings::effective_runtime_shortcuts(
            self.settings_snapshot
                .as_ref()
                .map(|settings| settings.keybindings.as_slice())
                .unwrap_or(&[]),
            crate::keybindings::KeybindingPlatform::current(),
        );
        QuickOpenOpenContext {
            workspace,
            terminal,
            terminal_binding,
            disabled_tools,
            action_shortcuts,
            plugin_commands: {
                let context = self.capture_plugin_command_context();
                super::plugin_commands::plugin_commands(
                    &self.services.external_plugins,
                    super::plugin_commands::plugin_command_locale(),
                )
                .into_iter()
                .map(|command| QuickOpenPluginCommand {
                    plugin: command.id.plugin,
                    command: command.id.command,
                    title: command.title,
                    tab: context.tab.clone(),
                    host: context.host.clone(),
                })
                .collect()
            },
        }
    }

    /// When the command panel is opened, the disabled tool identities are exported from the frozen
    /// plugin directory, allowing for the hiding of entry points in action mapping. The right
    /// rail’s centralized gate system is reused, with the hidden states caused by SSH dependencies
    /// (tmux, containers, ports, server information) being consistent with icons and shortcut keys.
    /// Searches only receive pure identity collections, without holding any directories or runtime
    /// data. Fragment/workflow content is managed by the commands unit, while historical data is
    /// handled by the logs unit. Both are explicitly integrated into the same collection, ensuring
    /// that queries and subsequent selections are based on this frozen enabled view. Empty
    /// directories indicate offline testing without any plugin services installed; both conditions
    /// are treated as enabled.
    ///
    /// @author kongweiguang
    fn quick_open_disabled_tools(&self) -> BTreeSet<ToolRailToolId> {
        let mut disabled = super::tool_panels::disabled_tool_rail_tools(&self.services.plugins);
        if !super::tool_panels::commands_content_enabled(&self.services.plugins) {
            disabled.insert(ToolRailToolId::Snippets);
        }
        if !super::tool_panels::tool_rail_tool_enabled(&self.services.plugins, ToolRailToolId::Logs)
        {
            disabled.insert(ToolRailToolId::Logs);
        }
        disabled
    }

    /// Restore the selected option to its original state; follow the binding settings captured when
    /// the panel was opened. Prohibit switching back after the binding is invalidated. Handle
    /// events after the entity update is completed. If the panel has been reopened, the old closed
    /// event cannot be cleared, preventing a new modal state from being triggered. Restore the
    /// effective focus before making any selections. Even if the target becomes invalid or only the
    /// list selection is updated, there will be no remaining hidden input focus.
    ///
    /// @author kongweiguang
    pub(super) fn handle_quick_open_event(
        &mut self,
        event: &QuickOpenEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .quick_open_view
            .as_ref()
            .is_some_and(|view| view.read(cx).is_open())
        {
            return;
        }
        self.quick_open_modal_open = false;
        // The modal panel receives the release signal from the button press. It also clears any old records associated with the current focus, preventing the misuse of previous gestures in future operations.
        self.clear_keybinding_chord();
        let return_focus = self.quick_open_return_focus.take();
        let binding = match event {
            QuickOpenEvent::Dismissed { origin_binding } => origin_binding.as_ref(),
            QuickOpenEvent::Selected {
                terminal_binding, ..
            } => terminal_binding.as_ref(),
        };
        self.restore_quick_open_focus_or_root(return_focus.as_ref(), binding, window, cx);
        match event {
            QuickOpenEvent::Dismissed { .. } => {}
            QuickOpenEvent::Selected {
                selection,
                origin,
                terminal_binding,
            } => match selection {
                QuickOpenSelection::PluginCommand(command) => {
                    self.run_plugin_command(
                        super::plugin_commands::PluginCommandInvocation {
                            id: super::plugin_commands::PluginCommandId {
                                plugin: command.plugin.clone(),
                                command: command.command.clone(),
                            },
                            context: super::plugin_commands::PluginCommandContext {
                                tab: command.tab.clone(),
                                host: command.host.clone(),
                            },
                        },
                        cx,
                    );
                }
                QuickOpenSelection::Extensions => {
                    // The extended pages are displayed as categories within the settings tab. To access this, open the “Settings” panel and locate the “Extended Categories” section.
                    self.open_preferences_tab(window, cx);
                    if !self.preferences_tab_is_selected() {
                        self.status = Some(crate::locale::text(
                            "请先关闭当前对话框，再打开扩展设置。",
                            "Close the current dialog before opening extension settings.",
                        ));
                        cx.notify();
                        return;
                    }
                    self.preferences_panel
                        .update(cx, |panel, cx| panel.open_extensions_section(window, cx));
                }
                QuickOpenSelection::Action(action) => {
                    if *action == crate::keybindings::KeybindingAction::TerminalSearch {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        if !self.open_terminal_search_for_binding(binding, window, cx) {
                            self.set_quick_open_status(
                                "原终端目标已关闭或重连，未切换到其它终端。",
                                "The captured terminal closed or reconnected; no other terminal was selected.",
                                cx,
                            );
                        }
                    } else if *action == crate::keybindings::KeybindingAction::TerminalPaste {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        if !self.restore_quick_open_focus(binding, window, cx) {
                            self.set_quick_open_status(
                                "原终端目标已关闭或重连，未切换到其它终端。",
                                "The captured terminal closed or reconnected; no other terminal was selected.",
                                cx,
                            );
                            return;
                        }
                        let Some(input_handler) = self
                            .pane_input_handlers
                            .get(&binding.session_id)
                            .filter(|registration| registration.binding == *binding)
                            .map(|registration| registration.entity.clone())
                        else {
                            self.set_quick_open_status(
                                "原终端输入目标已不可用，未切换到其它终端。",
                                "The captured terminal input target is unavailable; no other terminal was selected.",
                                cx,
                            );
                            return;
                        };
                        if !terminal_keyboard::paste_bound_terminal(
                            self,
                            binding,
                            input_handler,
                            cx,
                        ) {
                            self.set_quick_open_status(
                                "原终端输入目标已不可用，剪贴板内容未能粘贴。",
                                "The captured terminal input target is unavailable; clipboard text was not pasted.",
                                cx,
                            );
                        }
                    } else if *action
                        == crate::keybindings::KeybindingAction::TerminalClearScrollback
                    {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        let restored = self.restore_quick_open_focus(binding, window, cx)
                            || self.focus_terminal_history_target(binding, window, cx);
                        if !restored {
                            self.set_quick_open_status(
                                "原终端目标已关闭或重连，未切换到其它终端。",
                                "The captured terminal closed or reconnected; no other terminal was selected.",
                                cx,
                            );
                            return;
                        }
                        self.clear_scrollback_for_binding(binding.clone(), cx);
                    } else if action.requires_terminal_binding() {
                        let Some(binding) = terminal_binding.as_ref() else {
                            self.set_quick_open_status(
                                "打开命令面板时没有捕获到终端目标。",
                                "No terminal target was captured when the palette opened.",
                                cx,
                            );
                            return;
                        };
                        let restored = self.restore_quick_open_focus(binding, window, cx)
                            || (!matches!(
                                action,
                                crate::keybindings::KeybindingAction::TerminalDetachTabToNewWindow
                                    | crate::keybindings::KeybindingAction::TerminalDuplicateTab
                            ) && self.focus_terminal_history_target(binding, window, cx));
                        if !terminal_keyboard::terminal_action_can_target_workspace(
                            *action,
                            &binding.owner,
                        ) || !restored
                        {
                            self.set_quick_open_status("原终端目标不可用或不支持此工作区操作。", "The captured terminal is unavailable or does not support this workspace action.", cx);
                            return;
                        }
                        self.dispatch_keybinding_action(*action, window, cx);
                    } else {
                        self.dispatch_keybinding_action(*action, window, cx);
                    }
                }
                QuickOpenSelection::Host(host_id) => {
                    self.select_quick_open_host(host_id, cx);
                }
                QuickOpenSelection::Tab(tab_id) => {
                    self.activate_quick_open_tab(tab_id, window, cx);
                }
                QuickOpenSelection::Pane { tab_id, pane_id } => {
                    self.focus_quick_open_pane(tab_id, pane_id, window, cx);
                }
                QuickOpenSelection::CurrentDirectory {
                    tab_id,
                    pane_id,
                    path,
                } => self.focus_quick_open_directory(tab_id, pane_id, path, window, cx),
                QuickOpenSelection::WorkspaceFile(tab_id) => {
                    self.activate_quick_open_file(tab_id, window, cx);
                }
                QuickOpenSelection::HistoryCommand(command) => {
                    self.insert_quick_open_history(command, origin.as_deref(), window, cx);
                }
                QuickOpenSelection::Snippet(id) => {
                    self.open_quick_open_snippet(id, window, cx);
                }
                QuickOpenSelection::Workflow(id) => {
                    self.open_quick_open_workflow(id, window, cx);
                }
                QuickOpenSelection::Agent(id) => {
                    self.select_quick_open_agent(id.clone(), window, cx);
                }
            },
        }
    }

    /// When canceling, it is preferred to return to the non-terminal controls that are still
    /// mounted. The terminal still needs to verify the original session incarnation. When the
    /// controls are unmounted, they are returned to the permanent position at the Root level. The
    /// focus is not given to the destroyed search box.
    ///
    /// @author kongweiguang
    fn restore_quick_open_focus_or_root(
        &mut self,
        return_focus: Option<&FocusHandle>,
        binding: Option<&UiSessionBinding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(focus) = return_focus.filter(|focus| self.focus_handle.contains(focus, window))
        {
            window.focus(focus, cx);
            return;
        }
        if !binding.is_some_and(|binding| self.restore_quick_open_focus(binding, window, cx)) {
            // The search box will be unmounted when the panel/settings modal is closed. If the target is invalid, a persistent Root handle will be used to prevent the control from being restored to an already destroyed state.
            window.focus(&self.focus_handle, cx);
        }
    }

    /// The terminal focus is only restored when the original owner and the session generation are still valid, to avoid focusing on a session with the same ID after reconnection.
    ///
    /// @author kongweiguang
    fn restore_quick_open_focus(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let target_is_current = match &binding.owner {
            SessionOwner::Ui { .. } => self.is_active_suggestion_binding(binding),
            SessionOwner::Agent { agent_session_id } => {
                self.focused_agent_terminal
                    && self.selected_agent_session_id.as_ref() == Some(agent_session_id)
                    && self.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
                    && self
                        .pane_input_handlers
                        .get(&binding.session_id)
                        .is_some_and(|registration| registration.binding == *binding)
            }
            SessionOwner::Mcp | SessionOwner::Service { .. } => false,
        };
        if !target_is_current {
            return false;
        }
        let Some(registration) = self.pane_input_handlers.get(&binding.session_id) else {
            return false;
        };
        if registration.binding != *binding {
            return false;
        }
        window.focus(&registration.entity.read(cx).focus_handle(), cx);
        self.set_reported_focus_session(Some(binding.session_id.clone()), cx);
        true
    }

    /// The host chooses to update only the left-side panel and operational details. It does not attempt to connect to the removed central dashboard pages, nor does it open those pages.
    fn select_quick_open_host(
        &mut self,
        host_id: &kerminal_core::model::identity::HostId,
        cx: &mut Context<Self>,
    ) {
        if !self.reveal_host_in_navigation(host_id, cx) {
            self.set_quick_open_status(
                "该主机已不存在，请刷新后重试。",
                "This host no longer exists. Refresh and try again.",
                cx,
            );
        }
    }

    /// Activate tags based on the exact TabId in the current workspace. Expired search results will not be mapped to adjacent tags. The root page will only be synchronized after it is accepted by the reducer.
    ///
    /// @author kongweiguang
    fn activate_quick_open_tab(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let exists = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .any(|tab| tab.id() == tab_id)
            });
        if !exists {
            self.set_quick_open_status(
                "该工作区标签已关闭，请重新搜索。",
                "That workspace tab has closed; search again.",
                cx,
            );
            return;
        }
        let event = crate::features::workspace_tabs::WorkspaceTabEvent::Activate(tab_id.clone());
        if self.handle_workspace_tab_event(&event, window, cx) {
            self.activate_workspace_tab(tab_id, window, cx);
        }
    }

    /// Only focus on the current terminal layout and confirm the existing panes; do not switch to other sessions when the target state changes.
    fn focus_quick_open_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let exists = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .find(|tab| tab.id() == tab_id)
                    .and_then(WorkspaceSessionTab::terminal_layout)
            })
            .is_some_and(|layout| layout.contains_pane(pane_id));
        if !exists {
            self.set_quick_open_status(
                "该终端分屏已不存在，请重新搜索。",
                "That terminal pane no longer exists; search again.",
                cx,
            );
            return;
        }
        self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
    }

    /// The results of the current directory operation only navigate to the corresponding panel. No commands are executed in the shell, nor any actions taken.
    fn focus_quick_open_directory(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches_current = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| {
                controller
                    .snapshot()
                    .terminal_panes
                    .iter()
                    .find(|pane| &pane.id == pane_id)
            })
            .is_some_and(|pane| {
                pane.current_cwd.as_deref().or(pane.cwd.as_deref()) == Some(path)
                    && self
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| {
                            controller
                                .snapshot()
                                .terminal_tabs
                                .iter()
                                .find(|tab| tab.id() == tab_id)
                                .and_then(WorkspaceSessionTab::terminal_layout)
                        })
                        .is_some_and(|layout| layout.contains_pane(pane_id))
            });
        if !matches_current {
            self.set_quick_open_status(
                "终端目录已变化，请重新搜索。",
                "The terminal directory changed; search again.",
                cx,
            );
            return;
        }
        self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
    }

    /// Only the host of the still-existing files or internal document descriptions is identified, without relying on internal paths to forge top-level tags; the dirty state is still protected by the original owner.
    /// @author kongweiguang
    fn activate_quick_open_file(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_file = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller.snapshot().terminal_tabs.iter().any(|tab| {
                    tab.id() == tab_id
                        && matches!(
                            tab,
                            WorkspaceSessionTab::FileWorkspace { .. }
                                | WorkspaceSessionTab::WorkspaceFile { .. }
                        )
                })
            });
        if !is_file {
            self.set_quick_open_status(
                "该工作区文件已关闭，请重新搜索。",
                "That workspace file is no longer open; search again.",
                cx,
            );
            return;
        }
        self.activate_quick_open_tab(tab_id, window, cx);
    }

    /// Historical commands are only inserted as text that needs to be edited. When the context
    /// version is opened, old candidates are rejected atomically; FIFO takes over the same work
    /// box. The logs unit may be disabled after the panel is opened. When confirming, it is
    /// necessary to reject using the currently enabled view. Historical text cannot be written into
    /// hosts that have lost their command capabilities; disabling only updates the existing status
    /// bar.
    ///
    /// @author kongweiguang
    fn insert_quick_open_history(
        &mut self,
        command: &str,
        origin: Option<&QuickOpenTerminalTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.tool_rail_tool_enabled(ToolRailToolId::Logs) {
            self.set_quick_open_status(
                "命令历史已禁用，未插入文本。",
                "Command history is disabled; no text was inserted.",
                cx,
            );
            return;
        }
        let Some(origin) = origin.filter(|origin| {
            origin.context.prompt_line_empty
                && origin.context.availability == TerminalCommandAvailability::Available
                && origin.binding.session_id == origin.context.session_id
                && origin.binding.owner == origin.context.owner
                && origin.binding.session_generation == origin.context.session_generation
        }) else {
            self.set_quick_open_status(
                "需要原始终端仍处于空白且可信的提示符。",
                "The original terminal must still have the same clean, trusted prompt.",
                cx,
            );
            return;
        };
        let is_current = self
            .suggestion_context_for_binding(&origin.binding)
            .is_some_and(|context| {
                context.version() == origin.context.version() && context.prompt_line_empty
            })
            && self
                .pane_input_handlers
                .get(&origin.binding.session_id)
                .is_some_and(|registration| registration.binding == origin.binding);
        if !is_current || !history_command_is_safe(command) {
            self.set_quick_open_status(
                "命令或终端目标已变化，文本未插入。",
                "The command or terminal target changed; no text was inserted.",
                cx,
            );
            return;
        }

        if let Some(registration) = self.pane_input_handlers.get(&origin.binding.session_id) {
            window.focus(&registration.entity.read(cx).focus_handle(), cx);
        }
        self.set_reported_focus_session(Some(origin.binding.session_id.clone()), cx);
        let request = UiTerminalInputRequest {
            binding: origin.binding.clone(),
            expected_context: Some(origin.context.version()),
            projection: UiInputProjection::Tracked,
            event: TerminalInputEvent::Text(command.to_owned()),
        };
        if !self.enqueue_session_command(
            SessionCommand::UiInput(Box::new(super::session_queue::UiInputWork::new(
                request, None,
            ))),
            cx,
        ) {
            self.set_quick_open_status(
                "终端输入队列未接受命令文本。",
                "The terminal input queue rejected the command text.",
                cx,
            );
        }
    }

    /// After opening the snippet tool, navigate using the stable ID; the same window will be passed
    /// along the host entrance without bypassing the editor protection. The commands unit may be
    /// disabled after the panel is opened. Please check and enable the view before proceeding;
    /// otherwise, `ensure_tool_panel_visible` will return silently, but the editor will still be
    /// opened using the old candidate.
    ///
    /// @author kongweiguang
    fn open_quick_open_snippet(
        &mut self,
        id: &str,
        cx_window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.commands_content_enabled() {
            self.set_quick_open_status(
                "命令片段功能已禁用，未打开编辑器。",
                "Snippets are disabled; the editor was not opened.",
                cx,
            );
            return;
        }
        self.ensure_tool_panel_visible(ToolRailToolId::Snippets, cx_window, cx);
        let Some(commands) = self.commands_view.clone() else {
            self.set_quick_open_status(
                "命令片段服务尚未装配。",
                "The snippet editor is unavailable.",
                cx,
            );
            return;
        };
        let id = id.to_owned();
        commands.update(cx, |view, cx| view.open_snippet_by_id(id, cx_window, cx));
    }

    /// The workflow selection opens existing hosts along the current window, and continues to use
    /// the versioned editor's dirty state transition. It shares commands with other segments, and
    /// when disabled, only the state is updated without triggering any host switching or editor
    /// loading.
    ///
    /// @author kongweiguang
    fn open_quick_open_workflow(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.commands_content_enabled() {
            self.set_quick_open_status(
                "工作流功能已禁用，未打开编辑器。",
                "Workflows are disabled; the editor was not opened.",
                cx,
            );
            return;
        }
        self.ensure_tool_panel_visible(ToolRailToolId::Snippets, window, cx);
        let Some(commands) = self.commands_view.clone() else {
            self.set_quick_open_status(
                "工作流编辑器尚未装配。",
                "The workflow editor is unavailable.",
                cx,
            );
            return;
        };
        let id = id.to_owned();
        commands.update(cx, |view, cx| view.open_workflow_by_id(id, window, cx));
    }

    /// When displaying the host of the agent, it still uses the current window. Only verified items are selected. It is not possible to re-create or restore a session using the ID.
    ///
    /// @author kongweiguang
    fn select_quick_open_agent(
        &mut self,
        id: kerminal_core::model::identity::AgentSessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_tool_panel_visible(ToolRailToolId::AgentLauncher, window, cx);
        let Some(panel) = self.agents_panel.clone() else {
            self.set_quick_open_status(
                "Agent 服务尚未装配。",
                "The Agent service is unavailable.",
                cx,
            );
            return;
        };
        let _ = panel.update(cx, |panel, cx| panel.select_existing_agent(id, cx));
    }

    /// Use the actual mount result to open the tool; if there are already slots in the narrow window but the drawer is hidden, only the drawer will be redisplayed.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_tool_panel_visible(
        &mut self,
        tool: ToolRailToolId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Programmatic interfaces such as search and navigation cannot use shortcut keys. Even if tools are disabled, they still cannot be opened from the drawer, even if persistent slots are still available.
        if !self.tool_rail_tool_enabled(tool) {
            return;
        }
        self.sync_tool_rail_active_tab();
        if tool == ToolRailToolId::Snippets && self.center_panel == CenterPanel::Commands {
            self.open_snippets_content(window, cx);
            return;
        }
        let settings = self.current_tool_rail_settings();
        let slots = self.tool_rail_state.project(&settings).panels;
        if super::workbench::tool_rail_panel_mounted(self, slots, tool, window, cx) {
            return;
        }
        let has_slot = slots.attached == Some(tool)
            || slots.left == Some(tool)
            || slots.bottom == Some(tool)
            || slots.center == Some(tool);
        if has_slot && !(slots.attached == Some(tool) && self.right_dock_collapsed) {
            self.show_compact_tool_panel(tool, window, cx);
        } else {
            self.toggle_tool_rail_panel(tool, window, cx);
            let slots = self.tool_rail_state.project(&settings).panels;
            let has_slot = slots.attached == Some(tool)
                || slots.left == Some(tool)
                || slots.bottom == Some(tool)
                || slots.center == Some(tool);
            if has_slot && !super::workbench::tool_rail_panel_mounted(self, slots, tool, window, cx)
            {
                self.show_compact_tool_panel(tool, window, cx);
            }
        }
    }

    /// Display notifications in both languages when the target has expired or the service is unavailable. Do not treat a “no-op” response as a success in the navigation process.
    ///
    /// @author kongweiguang
    fn set_quick_open_status(
        &mut self,
        chinese: &'static str,
        english: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(crate::locale::text(chinese, english));
        cx.notify();
    }
}

/// The historical text input does not allow the use of special characters or multi-line inputs. Even after selecting a panel, there is no automatic submission of the input data via Enter key.
fn history_command_is_safe(command: &str) -> bool {
    !command.trim().is_empty()
        && command.chars().count() <= 8_000
        && command.len() <= 32_000
        && !command.chars().any(char::is_control)
}

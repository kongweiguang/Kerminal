//! Right-click on the Canvas terminal; select “Always return to the menu” to restore the session where you were in before freezing.
//!
//! @author kongweiguang

use gpui_kit::{
    App, Context, Entity, Window,
    component::{
        WindowExt as _,
        menu::{PopupMenu, PopupMenuItem},
    },
};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{sessions::SessionOwner, workspace::SplitDirection};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyEvent,
};

use crate::{
    features::terminal_tools::{TerminalToolsEvent, TerminalToolsView},
    features::workspace_panes::WorkspacePaneEvent,
    root::{
        RootView, RuntimePanePhase, pane_input::PaneTerminalInputHandler,
        workspace_render::WorkspaceRenderEvent,
    },
    terminal_interaction::TerminalRightClickAction,
};

/// The menu actions bind to the session owner at the time of opening. Searches, selecting items, and entering data do not reset the focus to the desired item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalContextMenuAction {
    CopySelection,
    ClearSelection,
    SelectAll,
    Paste,
    Search,
    ClearScrollback,
    ClearScreen,
    Split {
        direction: SplitDirection,
        before: bool,
    },
}

/// It’s important to distinguish between situations where the target has expired, and those where the actions are no longer applicable. This helps prevent silent rejections or misreporting of successful executions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalContextMenuOutcome {
    Completed,
    TargetChanged,
    SelectionChanged,
    InputRejected,
}

/// The actual menu item for creating a split pane popup; the split pane action explicitly carries four directions, and continues to use the source pane that is frozen when the menu is opened.
///
/// @author kongweiguang
pub(crate) fn build_terminal_context_menu(
    mut menu: PopupMenu,
    root: Entity<RootView>,
    input_handler: Option<Entity<PaneTerminalInputHandler>>,
    tools: Entity<TerminalToolsView>,
    binding: UiSessionBinding,
    has_selection: bool,
    _cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    if has_selection {
        menu = menu
            .item(context_menu_item(
                crate::locale::text("复制", "Copy"),
                root.clone(),
                input_handler.clone(),
                tools.clone(),
                binding.clone(),
                TerminalContextMenuAction::CopySelection,
            ))
            .item(context_menu_item(
                crate::locale::text("清除选择", "Clear selection"),
                root.clone(),
                input_handler.clone(),
                tools.clone(),
                binding.clone(),
                TerminalContextMenuAction::ClearSelection,
            ))
            .separator();
    }

    menu = menu.item(context_menu_item(
        crate::locale::text("全选", "Select all"),
        root.clone(),
        input_handler.clone(),
        tools.clone(),
        binding.clone(),
        TerminalContextMenuAction::SelectAll,
    ));
    menu = menu.separator();
    if let Some(input_handler) = input_handler.as_ref() {
        menu = menu.item(context_menu_item(
            crate::locale::text("粘贴", "Paste"),
            root.clone(),
            Some(input_handler.clone()),
            tools.clone(),
            binding.clone(),
            TerminalContextMenuAction::Paste,
        ));
    }
    menu = menu.item(context_menu_item(
        crate::locale::text("搜索终端", "Search terminal"),
        root.clone(),
        input_handler.clone(),
        tools.clone(),
        binding.clone(),
        TerminalContextMenuAction::Search,
    ));
    menu = menu.separator().item(context_menu_item(
        crate::locale::text("清空终端与历史", "Clear terminal and scrollback"),
        root.clone(),
        input_handler.clone(),
        tools.clone(),
        binding.clone(),
        TerminalContextMenuAction::ClearScrollback,
    ));
    if let Some(input_handler) = input_handler.as_ref() {
        menu = menu.item(context_menu_item(
            crate::locale::text("发送 Ctrl+L", "Send Ctrl+L"),
            root.clone(),
            Some(input_handler.clone()),
            tools.clone(),
            binding.clone(),
            TerminalContextMenuAction::ClearScreen,
        ));
    }
    menu = menu.separator();
    for (action, zh, en) in terminal_split_menu_actions() {
        menu = menu.item(context_menu_item(
            crate::locale::text(zh, en),
            root.clone(),
            input_handler.clone(),
            tools.clone(),
            binding.clone(),
            action,
        ));
    }
    menu
}

/// The right-click menu only supports four-way split pane functionality. Selecting a host for split pane still requires the use of the pane split button, to avoid duplicate entries in the same menu.
///
/// @author kongweiguang
fn terminal_split_menu_actions() -> [(TerminalContextMenuAction, &'static str, &'static str); 4] {
    use SplitDirection::{Horizontal, Vertical};
    [
        (
            TerminalContextMenuAction::Split {
                direction: Horizontal,
                before: false,
            },
            "向右分屏",
            "Split right",
        ),
        (
            TerminalContextMenuAction::Split {
                direction: Horizontal,
                before: true,
            },
            "向左分屏",
            "Split left",
        ),
        (
            TerminalContextMenuAction::Split {
                direction: Vertical,
                before: false,
            },
            "向下分屏",
            "Split below",
        ),
        (
            TerminalContextMenuAction::Split {
                direction: Vertical,
                before: true,
            },
            "向上分屏",
            "Split above",
        ),
    ]
}

/// When binding the menu, click on the entity or tool that corresponds to the input entity when the menu is opened. The processing should be done asynchronously, and no re-reading of the active pane is required.
///
/// @author kongweiguang
fn context_menu_item(
    label: impl Into<gpui_kit::SharedString>,
    root: Entity<RootView>,
    input_handler: Option<Entity<PaneTerminalInputHandler>>,
    tools: Entity<TerminalToolsView>,
    binding: UiSessionBinding,
    action: TerminalContextMenuAction,
) -> PopupMenuItem {
    PopupMenuItem::new(label).on_click(move |_, window, cx| {
        let binding = binding.clone();
        let input_handler = input_handler.clone();
        let tools = tools.clone();
        root.update(cx, |root, cx| {
            let outcome = root.handle_terminal_context_menu_action(
                binding,
                input_handler,
                tools,
                action,
                window,
                cx,
            );
            let (chinese, english) = match outcome {
                TerminalContextMenuOutcome::Completed => return,
                TerminalContextMenuOutcome::TargetChanged => (
                    "终端目标已变化，请重新打开菜单。",
                    "The terminal target changed; reopen the context menu.",
                ),
                TerminalContextMenuOutcome::SelectionChanged => (
                    "终端选择已变化，请重新打开菜单。",
                    "The terminal selection changed; reopen the context menu.",
                ),
                TerminalContextMenuOutcome::InputRejected => (
                    "终端未接受该输入，请确认目标仍可用后重试。",
                    "The terminal rejected this input; verify the target and retry.",
                ),
            };
            root.status = Some(crate::locale::text(chinese, english));
            cx.notify();
        });
    })
}

impl RootView {
    /// The menu only confirms that the original pane remains valid. It is activated only when there is a focus or an input action, to avoid changing the position of the workspace by right-clicking.
    ///
    /// @author kongweiguang
    pub(crate) fn handle_terminal_canvas_right_click(
        &mut self,
        binding: UiSessionBinding,
        input_handler: Option<Entity<PaneTerminalInputHandler>>,
        tools: Entity<TerminalToolsView>,
        action: TerminalRightClickAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let target_is_registered = if action == TerminalRightClickAction::Menu {
            terminal_context_view_target_is_registered(self, &binding, &tools, cx)
        } else {
            input_handler.as_ref().is_some_and(|input_handler| {
                terminal_context_target_is_registered(self, &binding, input_handler, &tools, cx)
            })
        };
        if !target_is_registered {
            return false;
        }
        if terminal_right_click_requires_focus(action) {
            let Some(input_handler) = input_handler.as_ref() else {
                return false;
            };
            if !self.focus_terminal_canvas_target(
                &binding,
                input_handler.clone(),
                tools.clone(),
                window,
                cx,
            ) {
                return false;
            }
        }

        match action {
            TerminalRightClickAction::Menu | TerminalRightClickAction::FocusOnly => true,
            TerminalRightClickAction::Paste => {
                let Some(input_handler) = input_handler else {
                    return false;
                };
                if !terminal_context_target_is_current(self, &binding, &input_handler, &tools, cx) {
                    return false;
                }
                let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
                    return true;
                };
                if text.is_empty() {
                    return true;
                }
                if !terminal_context_target_is_current(self, &binding, &input_handler, &tools, cx) {
                    return false;
                }
                input_handler.update(cx, |handler, cx| {
                    handler.emit_input_event(TerminalInputEvent::Paste(text), cx)
                })
            }
        }
    }

    /// Activate the precise pane before mouse input; skip duplicate persistence and snapshot requests when the binding actually holds the focus.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_terminal_canvas_target(
        &mut self,
        binding: &UiSessionBinding,
        input_handler: Entity<PaneTerminalInputHandler>,
        tools: Entity<TerminalToolsView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !terminal_context_target_is_registered(self, binding, &input_handler, &tools, cx) {
            return false;
        }
        let already_focused = self.focused_terminal_session_id().as_ref()
            == Some(&binding.session_id)
            && input_handler.read(cx).focus_handle().is_focused(window);
        if already_focused {
            return true;
        }
        self.focus_terminal_context_target(binding, input_handler.clone(), window, cx)
            && terminal_context_target_is_current(self, binding, &input_handler, &tools, cx)
    }

    /// The menu actions are rechecked to ensure that the session, owner, generation, and entity
    /// identity are properly set when the split pane is opened. After splitting the pane, the focus
    /// is anchored back to the original terminal, allowing the existing pending-focus check to
    /// still recognize the same user intent even after the menu closes.
    ///
    /// @author kongweiguang
    fn handle_terminal_context_menu_action(
        &mut self,
        binding: UiSessionBinding,
        input_handler: Option<Entity<PaneTerminalInputHandler>>,
        tools: Entity<TerminalToolsView>,
        action: TerminalContextMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TerminalContextMenuOutcome {
        if self.workspace_modal_active(window, cx)
            || self.quit_ready_intent.is_some()
            || window.has_active_dialog(cx)
            || window.has_active_prompt()
        {
            return TerminalContextMenuOutcome::TargetChanged;
        }

        let read_only_action = matches!(
            action,
            TerminalContextMenuAction::CopySelection
                | TerminalContextMenuAction::ClearSelection
                | TerminalContextMenuAction::SelectAll
                | TerminalContextMenuAction::Search
                | TerminalContextMenuAction::ClearScrollback
                | TerminalContextMenuAction::Split { .. }
        );
        let target_is_active = if read_only_action {
            terminal_context_view_target_is_active(self, &binding, &tools, cx)
        } else {
            input_handler.as_ref().is_some_and(|input_handler| {
                terminal_context_menu_target_is_active(self, &binding, input_handler, &tools, cx)
            })
        };
        if !target_is_active {
            return TerminalContextMenuOutcome::TargetChanged;
        }

        if action == TerminalContextMenuAction::ClearScreen
            && let Some(input_handler) = input_handler.as_ref()
            && (!self.focus_terminal_canvas_target(
                &binding,
                input_handler.clone(),
                tools.clone(),
                window,
                cx,
            ) || !terminal_context_target_is_current(self, &binding, input_handler, &tools, cx))
        {
            return TerminalContextMenuOutcome::TargetChanged;
        }

        if split_menu_action_requires_terminal_focus(action)
            && let Some(input_handler) = input_handler.as_ref()
            && (!self.focus_terminal_context_target(&binding, input_handler.clone(), window, cx)
                || !terminal_context_target_is_current(self, &binding, input_handler, &tools, cx))
        {
            return TerminalContextMenuOutcome::TargetChanged;
        }

        if terminal_context_menu_requires_target_anchor(action)
            && !self.anchor_terminal_context_menu_target(&binding, &tools, window, cx)
        {
            return TerminalContextMenuOutcome::TargetChanged;
        }

        match action {
            TerminalContextMenuAction::ClearScreen => {
                let Some(input_handler) = input_handler else {
                    return TerminalContextMenuOutcome::InputRejected;
                };
                if input_handler.update(cx, |handler, cx| {
                    handler.emit_input_event(clear_screen_input_event(), cx)
                }) {
                    TerminalContextMenuOutcome::Completed
                } else {
                    TerminalContextMenuOutcome::InputRejected
                }
            }
            TerminalContextMenuAction::ClearScrollback => {
                self.clear_scrollback_for_binding(binding, cx);
                TerminalContextMenuOutcome::Completed
            }
            TerminalContextMenuAction::Search => {
                if self.open_terminal_search_for_binding(&binding, window, cx) {
                    TerminalContextMenuOutcome::Completed
                } else {
                    TerminalContextMenuOutcome::TargetChanged
                }
            }
            TerminalContextMenuAction::SelectAll => {
                self.start_select_all_for_binding(binding, tools, cx);
                TerminalContextMenuOutcome::Completed
            }
            TerminalContextMenuAction::Paste => {
                if self.handle_terminal_canvas_right_click(
                    binding,
                    input_handler,
                    tools,
                    TerminalRightClickAction::Paste,
                    window,
                    cx,
                ) {
                    TerminalContextMenuOutcome::Completed
                } else {
                    TerminalContextMenuOutcome::TargetChanged
                }
            }
            TerminalContextMenuAction::Split { .. } => {
                let SessionOwner::Ui { tab_id, pane_id } = &binding.owner else {
                    return TerminalContextMenuOutcome::InputRejected;
                };
                let Some(event) = workspace_pane_event_for_menu_action(action, pane_id.clone())
                else {
                    return TerminalContextMenuOutcome::InputRejected;
                };
                self.handle_workspace_render_event(
                    WorkspaceRenderEvent::Pane {
                        tab_id: tab_id.clone(),
                        event,
                    },
                    window,
                    cx,
                );
                TerminalContextMenuOutcome::Completed
            }
            TerminalContextMenuAction::CopySelection
            | TerminalContextMenuAction::ClearSelection => {
                let has_selection = self.terminal_selection_may_be_present(&binding, &tools, cx);
                if !has_selection {
                    return TerminalContextMenuOutcome::SelectionChanged;
                }
                let event = match action {
                    TerminalContextMenuAction::CopySelection => TerminalToolsEvent::CopySelection {
                        session_id: binding.session_id,
                    },
                    TerminalContextMenuAction::ClearSelection => {
                        TerminalToolsEvent::ClearSelection {
                            session_id: binding.session_id,
                        }
                    }
                    TerminalContextMenuAction::Paste
                    | TerminalContextMenuAction::Search
                    | TerminalContextMenuAction::ClearScrollback
                    | TerminalContextMenuAction::ClearScreen
                    | TerminalContextMenuAction::SelectAll => {
                        return TerminalContextMenuOutcome::InputRejected;
                    }
                    TerminalContextMenuAction::Split { .. } => {
                        return TerminalContextMenuOutcome::InputRejected;
                    }
                };
                self.handle_terminal_tools_event_from(tools, &event, window, cx);
                TerminalContextMenuOutcome::Completed
            }
        }
    }

    /// Anchoring the right-click action that depends on the current logical focus back to the menu
    /// when it is opened can prevent freezing issues. First, check the complete workbench
    /// modal/modal window gate, then determine whether to use the running canvas or the read-only
    /// history based on the real-time `pane_input_handlers` registration state. This ensures that
    /// sessions that exit during the menu opening process can smoothly return to the read-only
    /// history anchor point. At the same time, it ensures that no reconnections occur and no errors
    /// are reported when the action is performed on other terminals.
    ///
    /// @author kongweiguang
    fn anchor_terminal_context_menu_target(
        &mut self,
        binding: &UiSessionBinding,
        tools: &Entity<TerminalToolsView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modal_blocked = self.workspace_modal_active(window, cx)
            || self.quit_ready_intent.is_some()
            || window.has_active_dialog(cx)
            || window.has_active_prompt();
        let live_handler = (!modal_blocked)
            .then(|| {
                self.pane_input_handlers
                    .get(&binding.session_id)
                    .filter(|registration| registration.binding == *binding)
                    .map(|registration| registration.entity.clone())
            })
            .flatten()
            .filter(|handler| {
                terminal_context_menu_target_is_active(self, binding, handler, tools, cx)
            });
        let view_target_active =
            !modal_blocked && terminal_context_view_target_is_active(self, binding, tools, cx);

        match resolve_context_menu_anchor_mode(
            modal_blocked,
            live_handler.is_some(),
            view_target_active,
        ) {
            ContextMenuAnchorMode::LiveCanvas => {
                let Some(input_handler) = live_handler else {
                    return false;
                };
                self.focus_terminal_canvas_target(
                    binding,
                    input_handler.clone(),
                    tools.clone(),
                    window,
                    cx,
                ) && terminal_context_target_is_current(self, binding, &input_handler, tools, cx)
                    && self.logical_focused_terminal_view_binding(cx).as_ref() == Some(binding)
            }
            ContextMenuAnchorMode::ReadOnlyHistory => {
                self.focus_terminal_history_target(binding, window, cx)
                    && terminal_context_view_target_is_active(self, binding, tools, cx)
                    && self.logical_focused_terminal_view_binding(cx).as_ref() == Some(binding)
            }
            ContextMenuAnchorMode::Unavailable => false,
        }
    }

    /// The search will take over the physical focus. Therefore, it will first cancel any Canvas
    /// gestures that have passed the full owner/generation verification, as well as the automatic
    /// scrolling chain. This also applies to the retired history page: it does not have a blur
    /// subscription for the pane handler, and cannot rely on the normal input focus callback to end
    /// the dragging process.
    ///
    /// @author kongweiguang
    pub(super) fn open_terminal_search_for_binding(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tools = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let Some(tools) = tools else {
            return false;
        };
        if !terminal_context_view_target_is_active(self, binding, &tools, cx) {
            return false;
        }
        if let Some(registration) = self.pane_input_handlers.get(&binding.session_id) {
            if registration.binding != *binding {
                return false;
            }
            let input_handler = registration.entity.clone();
            if !terminal_context_target_is_registered(self, binding, &input_handler, &tools, cx)
                || !self.focus_terminal_context_target(binding, input_handler.clone(), window, cx)
                || !terminal_context_target_is_registered(self, binding, &input_handler, &tools, cx)
            {
                return false;
            }
        } else if !self.focus_terminal_history_target(binding, window, cx) {
            return false;
        }
        // First, end the gesture of selecting or scrolling by yourself. Then, move the focus to the search box to prevent the old edges from continuing to scroll after the page becomes blurred.
        tools.update(cx, |view, cx| view.cancel_canvas_selection_gesture(cx));
        self.terminal_command_suggestions.clear();
        self.suggestion_menu_binding = None;
        self.sync_suggestion_menu(cx);
        let opened = tools.update(cx, |view, cx| {
            view.open_search_for(&binding.session_id, window, cx)
        });
        if opened {
            self.refresh_transient_terminal(cx);
        } else {
            cx.notify();
        }
        opened
    }

    /// Escape only closes the search control associated with the binding pane, and returns the focus to the terminal input handle of that generation.
    ///
    /// @author kongweiguang
    pub(super) fn close_terminal_search_for_binding(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tools = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let Some(tools) = tools else {
            return false;
        };
        let is_registered =
            if let Some(registration) = self.pane_input_handlers.get(&binding.session_id) {
                registration.binding == *binding
                    && terminal_context_target_is_registered(
                        self,
                        binding,
                        &registration.entity,
                        &tools,
                        cx,
                    )
            } else {
                terminal_context_view_target_is_active(self, binding, &tools, cx)
            };
        if is_registered && tools.read(cx).search_overlay().is_some() {
            tools.update(cx, |view, cx| view.close_search(window, cx));
            self.refresh_transient_terminal(cx);
            return self.restore_terminal_focus_after_search_close(binding, window, cx);
        }
        false
    }

    /// When the search view is already hidden, the focus can still be restored to its original state based on the original session generation process. In other words, the Escape key input will not be ignored during this process.
    ///
    /// @author kongweiguang
    pub(super) fn restore_terminal_focus_after_search_close(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tools = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let Some(tools) = tools else {
            return false;
        };
        let Some(registration) = self.pane_input_handlers.get(&binding.session_id) else {
            return terminal_context_view_target_is_active(self, binding, &tools, cx)
                && self.focus_terminal_history_target(binding, window, cx);
        };
        if registration.binding != *binding {
            return false;
        }
        let input_handler = registration.entity.clone();
        if !terminal_context_target_is_registered(self, binding, &input_handler, &tools, cx) {
            return false;
        }
        if !self.focus_terminal_context_target(binding, input_handler, window, cx) {
            return false;
        }
        self.set_reported_focus_session(Some(binding.session_id.clone()), cx);
        true
    }

    /// Use the atomic owner/generation verification function for the selected applications. Only update the view for those components that are still bound to read-only panes.
    ///
    /// @author kongweiguang
    fn start_select_all_for_binding(
        &mut self,
        binding: UiSessionBinding,
        source: Entity<TerminalToolsView>,
        cx: &mut Context<Self>,
    ) {
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let callback_binding = binding.clone();
        let selection_binding = binding.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled("终端全选已取消"));
                    }
                    sessions.select_all_ui(binding).await?;
                    sessions.selected_text_ui(selection_binding).await
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let still_registered = root
                    .terminal_view_bindings
                    .get(&callback_binding.session_id)
                    .is_some_and(|binding| binding == &callback_binding)
                    && root
                        .terminal_snapshot_for_binding(&callback_binding)
                        .is_some();
                if !still_registered {
                    return;
                }
                let Some(owner) = super::terminal_tools_runtime::resolve_owner(
                    root,
                    &source,
                    &callback_binding.session_id,
                    cx,
                ) else {
                    return;
                };
                if !super::terminal_tools_runtime::owner_is_current(root, &owner, cx) {
                    return;
                }
                if let Err(error) = &result {
                    if error.public_code() != kerminal_application::PublicErrorCode::Cancelled {
                        root.status = Some(error.public_message().into());
                        cx.notify();
                    }
                    return;
                }
                if let Ok(text) = &result {
                    root.terminal_tools_runtime.set_confirmed_selection_present(
                        &owner,
                        text.as_ref().is_some_and(|text| !text.is_empty()),
                    );
                }
                match &callback_binding.owner {
                    SessionOwner::Ui { tab_id, pane_id } => {
                        if root.workspace_runtime.pane(pane_id).is_some_and(|pane| {
                            pane.tab_id == *tab_id
                                && pane.session_id.as_ref() == Some(&callback_binding.session_id)
                        }) {
                            root.request_workspace_pane_snapshot(
                                tab_id.clone(),
                                pane_id.clone(),
                                cx,
                            );
                        }
                    }
                    SessionOwner::Agent { agent_session_id }
                        if root.agent_terminal_session_id.as_ref()
                            == Some(&callback_binding.session_id)
                            && root.selected_agent_session_id.as_ref()
                                == Some(agent_session_id) =>
                    {
                        root.request_agent_snapshot(cx);
                    }
                    SessionOwner::Agent { .. }
                    | SessionOwner::Mcp
                    | SessionOwner::Service { .. } => {}
                }
            });
        });
        task.detach();
    }

    /// Activate the original pane or agent based on the type of owner. Those that are invisible/changed will not replace the current focus.
    ///
    /// @author kongweiguang
    fn focus_terminal_context_target(
        &mut self,
        binding: &UiSessionBinding,
        input_handler: Entity<PaneTerminalInputHandler>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match &binding.owner {
            SessionOwner::Ui { tab_id, pane_id } => {
                self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
            }
            SessionOwner::Agent { .. } => {
                self.focus_agent_terminal(input_handler, window, cx);
            }
            SessionOwner::Mcp | SessionOwner::Service { .. } => return false,
        }
        self.focused_terminal_session_id().as_ref() == Some(&binding.session_id)
    }
}

/// This function continues to use the same behavior as the older version, which involved sending Ctrl+L to the terminal. It does not attempt to disguise this action as a local deletion of the scrollback data.
///
/// @author kongweiguang
pub(crate) const fn clear_screen_input_event() -> TerminalInputEvent {
    TerminalInputEvent::Key(TerminalKeyEvent {
        key: TerminalKey::Character('l'),
        phase: KeyPhase::Press,
        modifiers: InputModifiers {
            shift: false,
            alt: false,
            control: true,
            super_key: false,
        },
    })
}

/// The restricted menu entities still correspond to the selected real resources. Switching tabs, switching agents, or reconnecting will cause the old closures to become invalid.
///
/// @author kongweiguang
fn terminal_context_target_is_current(
    root: &RootView,
    binding: &UiSessionBinding,
    input_handler: &Entity<PaneTerminalInputHandler>,
    tools: &Entity<TerminalToolsView>,
    cx: &App,
) -> bool {
    terminal_context_target_is_registered(root, binding, input_handler, tools, cx)
        && root.focused_terminal_session_id().as_ref() == Some(&binding.session_id)
}

/// The Menu only opens the popover; FocusOnly and Paste still follow the preference requirements to focus the input on the matching terminal.
///
/// @author kongweiguang
fn terminal_right_click_requires_focus(action: TerminalRightClickAction) -> bool {
    action != TerminalRightClickAction::Menu
}

/// The split pane context menu converts the four-way layout intention into existing workspace events based on the source pane.
///
/// @author kongweiguang
fn workspace_pane_event_for_menu_action(
    action: TerminalContextMenuAction,
    pane_id: kerminal_domain::identity::PaneId,
) -> Option<WorkspacePaneEvent> {
    match action {
        TerminalContextMenuAction::Split { direction, before } => Some(WorkspacePaneEvent::Split {
            pane_id,
            direction,
            before,
        }),
        _ => None,
    }
}

/// Only the new split pane action that creates and then takes over the input requires anchoring the source focus; other menu actions follow the original policy.
///
/// @author kongweiguang
fn split_menu_action_requires_terminal_focus(action: TerminalContextMenuAction) -> bool {
    matches!(action, TerminalContextMenuAction::Split { .. })
}

/// This operation clears the logical terminal entry for reusing the Root context. Before executing this operation, it is necessary to precisely anchor the focus at `UiSessionBinding` and verify that the state has been restored there.
///
/// @author kongweiguang
fn terminal_context_menu_requires_target_anchor(action: TerminalContextMenuAction) -> bool {
    matches!(action, TerminalContextMenuAction::ClearScrollback)
}

/// The right-click action distinguishes between the running state of the canvas before focusing, the read-only history after exiting, and the modal/reject-state when there are discrepancies.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContextMenuAnchorMode {
    LiveCanvas,
    ReadOnlyHistory,
    Unavailable,
}

/// Select the anchor path based on the current gate and real-time registration status: When the
/// modal is activated, the focus is not changed; during the menu opening period, it falls back to
/// the read-only history state from the running state, and if there is no replacement, it smoothly
/// returns to the read-only history target.
///
/// @author kongweiguang
fn resolve_context_menu_anchor_mode(
    modal_blocked: bool,
    live_handler_matches: bool,
    view_target_active: bool,
) -> ContextMenuAnchorMode {
    if modal_blocked {
        ContextMenuAnchorMode::Unavailable
    } else if live_handler_matches {
        ContextMenuAnchorMode::LiveCanvas
    } else if view_target_active {
        ContextMenuAnchorMode::ReadOnlyHistory
    } else {
        ContextMenuAnchorMode::Unavailable
    }
}

/// Unified right-click modal blocking determination without a window context, covering Quick Open, split pane host selection, and various workbench modals.
///
/// @author kongweiguang
fn terminal_context_modal_blocked(root: &RootView, cx: &App) -> bool {
    root.connections_modal_is_active()
        || root.connection_prompt_modal_open
        || root.snippet_editor_modal_open
        || root.root_confirmation_owner.is_some()
        || root.pending_quit_intent.is_some()
        || root.quit_ready_intent.is_some()
        || root.quick_open_modal_open
        || root.custom_agent_manager.is_some()
        || root.split_target_picker.read(cx).is_open()
        || root
            .workspace_tabs_view
            .read(cx)
            .is_create_target_picker_open()
}

/// Menu actions can be applied to any split pane within the same active tab; there is no requirement to switch the pane focus before right-clicking to open it.
///
/// @author kongweiguang
fn terminal_context_menu_target_is_active(
    root: &RootView,
    binding: &UiSessionBinding,
    input_handler: &Entity<PaneTerminalInputHandler>,
    tools: &Entity<TerminalToolsView>,
    cx: &App,
) -> bool {
    if !terminal_context_target_is_registered(root, binding, input_handler, tools, cx)
        || terminal_context_modal_blocked(root, cx)
    {
        return false;
    }

    match &binding.owner {
        SessionOwner::Ui { tab_id, .. } => root
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| controller.snapshot().active_tab_id.as_ref() == Some(tab_id)),
        SessionOwner::Agent { agent_session_id } => {
            root.selected_agent_session_id.as_ref() == Some(agent_session_id)
        }
        SessionOwner::Mcp | SessionOwner::Service { .. } => false,
    }
}

/// The historical menu relies only on the read-only view bindings and tool entities retained by the Root. It cannot use the input handle that has been exited as a permission credential.
fn terminal_context_view_target_is_registered(
    root: &RootView,
    binding: &UiSessionBinding,
    tools: &Entity<TerminalToolsView>,
    cx: &App,
) -> bool {
    if root.terminal_view_bindings.get(&binding.session_id) != Some(binding)
        || root.terminal_snapshot_for_binding(binding).is_none()
        || tools.read(cx).session_id() != Some(&binding.session_id)
    {
        return false;
    }
    match &binding.owner {
        SessionOwner::Ui { .. } => root
            .workspace_tools
            .get(&binding.session_id)
            .is_some_and(|current| current.entity_id() == tools.entity_id()),
        SessionOwner::Agent { .. } => root
            .agent_terminal_tools
            .as_ref()
            .is_some_and(|current| current.entity_id() == tools.entity_id()),
        SessionOwner::Mcp | SessionOwner::Service { .. } => false,
    }
}

/// The menu is only available when the current logical target is active and there is no modal state. The old popovers that are switched to different targets do not exceed the boundary of the interface.
///
/// @author kongweiguang
fn terminal_context_view_target_is_active(
    root: &RootView,
    binding: &UiSessionBinding,
    tools: &Entity<TerminalToolsView>,
    cx: &App,
) -> bool {
    if !terminal_context_view_target_is_registered(root, binding, tools, cx)
        || terminal_context_modal_blocked(root, cx)
    {
        return false;
    }
    match &binding.owner {
        SessionOwner::Ui { tab_id, .. } => root
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| controller.snapshot().active_tab_id.as_ref() == Some(tab_id)),
        SessionOwner::Agent { agent_session_id } => {
            root.selected_agent_session_id.as_ref() == Some(agent_session_id)
        }
        SessionOwner::Mcp | SessionOwner::Service { .. } => false,
    }
}

/// Right-clicking on an inactive split pane allows you to activate its corresponding resources first. It is not necessary for the pane to be the focus of the keyboard at this time.
///
/// @author kongweiguang
fn terminal_context_target_is_registered(
    root: &RootView,
    binding: &UiSessionBinding,
    input_handler: &Entity<PaneTerminalInputHandler>,
    tools: &Entity<TerminalToolsView>,
    cx: &App,
) -> bool {
    if !binding_matches_exactly(binding, input_handler.read(cx).binding())
        || tools.read(cx).session_id() != Some(&binding.session_id)
        || !root
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|registration| {
                binding_matches_exactly(binding, &registration.binding)
                    && registration.entity.entity_id() == input_handler.entity_id()
            })
    {
        return false;
    }

    match &binding.owner {
        SessionOwner::Ui { tab_id, pane_id } => {
            root.center_panel == super::CenterPanel::Terminal
                && root.workspace_runtime.pane(pane_id).is_some_and(|pane| {
                    pane.tab_id == *tab_id
                        && pane.session_id.as_ref() == Some(&binding.session_id)
                        && pane.phase == RuntimePanePhase::Ready
                })
                && root.workspace_runtime.session_for_pane(pane_id) == Some(&binding.session_id)
                && root
                    .workspace_tools
                    .get(&binding.session_id)
                    .is_some_and(|current| current.entity_id() == tools.entity_id())
        }
        SessionOwner::Agent { agent_session_id } => {
            root.selected_agent_session_id.as_ref() == Some(agent_session_id)
                && root.agent_terminal_session_id.as_ref() == Some(&binding.session_id)
                && root
                    .agent_terminal_tools
                    .as_ref()
                    .is_some_and(|current| current.entity_id() == tools.entity_id())
        }
        SessionOwner::Mcp | SessionOwner::Service { .. } => false,
    }
}

/// The binding must include the `generation` field to avoid using the old menu closure as part of the same session after reconnection.
///
/// @author kongweiguang
fn binding_matches_exactly(expected: &UiSessionBinding, actual: &UiSessionBinding) -> bool {
    expected == actual
}

#[cfg(test)]
#[path = "../../tests/unit/root_terminal_context_menu.rs"]
mod tests;

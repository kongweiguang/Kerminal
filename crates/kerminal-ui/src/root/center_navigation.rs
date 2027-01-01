//! Switch between the central workspace panel, set the lifecycle of tags, and navigate the shared SFTP workbench module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// Explicit endpoints are registered through a unified navigation system. Existing files can reuse the top-level tab and editing capabilities. Temporary connections must use the entry that carries a lease token.
    ///
    /// @author kongweiguang
    pub fn open_file_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file_endpoint_with_lease(endpoint, None, window, cx);
    }

    /// Explicit folding only persists the folding intention; temporary “drawer” elements do not use this method for sizing. The dimensions of these elements still come from the previous user’s dragging actions, rather than measurements taken using narrow windows.
    ///
    /// @author kongweiguang
    /// The title bar and host column share the same explicit folding mechanism. If they are folded back, they will not unfold in the reverse direction, and the width of the elements dragged by the user will also not be lost.
    ///
    /// @author kongweiguang
    pub(super) fn set_host_sidebar_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if self.host_sidebar_collapsed == collapsed {
            return;
        }
        let was_collapsed = self.host_sidebar_collapsed;
        if !was_collapsed {
            let sidebar_width = self
                .workbench_sidebar_resizable_state
                .read(cx)
                .sizes()
                .first()
                .copied();
            self.workbench_sidebar_restore_width = sidebar_width;
        }
        if !self.right_dock_collapsed && !self.workbench_dock_restore_pending {
            let dock_width = self
                .workbench_dock_resizable_state
                .read(cx)
                .sizes()
                .get(1)
                .copied();
            self.workbench_dock_restore_width = dock_width;
        }

        self.host_sidebar_collapsed = collapsed;
        self.workbench_sidebar_restore_pending =
            !self.host_sidebar_collapsed && self.workbench_sidebar_restore_width.is_some();
        self.workbench_dock_restore_pending = self.workbench_dock_restore_width.is_some();
        self.workbench_layout_restore_generation =
            self.workbench_layout_restore_generation.wrapping_add(1);
        if self.window_role == WindowRole::Primary {
            let mut layout = self.current_workbench_layout_intent();
            layout.host_sidebar_collapsed = self.host_sidebar_collapsed;
            self.request_workbench_layout_intent(layout, cx);
        } else {
            self.secondary_workbench_layout_customized = true;
        }
        cx.notify();
    }

    /// When leaving the current file view, only those unsubmitted batches will be canceled. Other transmissions processed in the background will not be affected by this change.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_visible_transfer_preparation(&mut self, cx: &mut Context<Self>) {
        if self.center_panel != CenterPanel::Files {
            return;
        }
        let pane = match &self.files_workspace_selection {
            workspace_files::FilesWorkspaceSelection::Workbench => self.files_pane.clone(),
            workspace_files::FilesWorkspaceSelection::TransferTab(tab_id) => {
                self.workspace_files.files_pane(tab_id)
            }
        };
        if let Some(pane) = pane {
            pane.update(cx, |pane, cx| pane.cancel_transfer_preparation(cx));
        }
    }

    /// Switching to the main content only clears the previous focus. Files are displayed in a
    /// temporary workspace only when the source file is selected. Independent transfers retain
    /// their own TabId. When the modal draft mode is active, the underlying page remains intact,
    /// and neither the left-side toolbar nor the terminal tools are redirected.
    ///
    /// @author kongweiguang
    pub(super) fn set_center_panel(
        &mut self,
        panel: CenterPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.group_rename_return_surface = None;
        // The settings page serves as a singleton temporary workspace tab. It is maintained through the open_preferences_tab function, which handles the projection of tabs and the transition between focus states.
        if panel == CenterPanel::Preferences {
            self.open_preferences_tab(window, cx);
            return;
        }
        if self.connections_modal_is_active() {
            return;
        }
        if panel == CenterPanel::Commands {
            self.release_snippets_tool_rail(window, cx);
        }
        if panel != CenterPanel::Files {
            self.cancel_visible_transfer_preparation(cx);
        }
        self.cancel_file_sftp_selections(cx);
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        if panel == CenterPanel::Files
            && self.files_workspace_selection == workspace_files::FilesWorkspaceSelection::Workbench
        {
            self.sftp_workbench_tab_open = true;
        }
        if panel != CenterPanel::Terminal || self.center_panel != panel {
            self.clear_pending_pane_focus();
        }
        if self.center_panel != panel {
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            self.set_reported_focus_session(None, cx);
        }
        if panel != CenterPanel::Agents {
            self.focused_agent_terminal = false;
        }
        self.center_panel = panel;
        self.refresh_commands_session(cx);
        self.refresh_workspace_views(cx);
        if panel == CenterPanel::Terminal {
            if let Some(tab_id) = self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.clone())
            {
                let pane_id = self.workspace_controller.as_ref().and_then(|controller| {
                    let snapshot = controller.snapshot();
                    let active = snapshot
                        .terminal_tabs
                        .iter()
                        .find(|tab| tab.id() == &tab_id)?;
                    let layout = active.terminal_layout()?;
                    snapshot
                        .focused_pane_id
                        .as_ref()
                        .filter(|pane_id| layout.contains_pane(pane_id))
                        .cloned()
                        .or_else(|| layout.pane_ids().into_iter().next())
                });
                if let Some(pane_id) = pane_id {
                    self.request_workspace_pane_focus(tab_id.clone(), pane_id.clone(), window, cx);
                    self.request_workspace_pane_snapshot(tab_id, pane_id, cx);
                } else {
                    self.clear_pending_pane_focus();
                    self.set_reported_focus_session(None, cx);
                }
            } else {
                self.clear_pending_pane_focus();
                self.set_reported_focus_session(None, cx);
                // An empty workspace has no pane sub-focus; the shortcut focus remains within the workspace scope, without preempting the editor or existing terminals.
                window.focus(&self.focus_handle, cx);
            }
        } else if panel == CenterPanel::Agents {
            let session_id = self.agent_terminal_session_id.clone();
            let input_handler = session_id.as_ref().and_then(|session_id| {
                let agent_session_id = self.selected_agent_session_id.clone()?;
                self.ensure_pane_input_handler(
                    session_id.clone(),
                    SessionOwner::Agent { agent_session_id },
                    cx,
                )
            });
            if let Some(input_handler) = input_handler {
                let focus_handle = input_handler.read(cx).focus_handle();
                self.focused_agent_terminal = true;
                window.focus(&focus_handle, cx);
            }
            self.set_reported_focus_session(session_id, cx);
            self.request_agent_snapshot(cx);
        }
        if panel == CenterPanel::Terminal {
            self.request_visible_workspace_snapshots(cx);
        }
        self.refresh_proxy_panel(cx);
        self.refresh_active_suggestion_context(cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        cx.notify();
    }

    /// The singleton configuration options are only displayed in the main panel and toolbar when the configuration page is actually visible.
    ///
    /// @author kongweiguang
    pub(super) fn preferences_tab_is_selected(&self) -> bool {
        self.preferences_tab_open && self.center_panel == CenterPanel::Preferences
    }

    /// The host editing modal is suspended during the process of accessing settings pages (such as Profile management). This ensures that setting adjustments and keyboard shortcuts do not get blocked.
    ///
    /// @author kongweiguang
    pub(super) fn connections_modal_is_active(&self) -> bool {
        self.connections_modal_open && !self.connections_modal_suspended_for_preferences
    }

    /// Synchronize the metadata of external plugin tools registered in the current window with the settings panel, so that the rendering name, description, and icon can be configured on the toolbar page.
    ///
    /// @author kongweiguang
    pub(super) fn sync_registered_plugin_tools_to_preferences(&self, cx: &mut Context<Self>) {
        let tools = registered_plugin_tool_presentations(&self.plugin_tools);
        self.preferences_panel.update(cx, |panel, cx| {
            panel.set_registered_plugin_tools(tools, cx);
        });
    }

    /// The temporary workbench only becomes visible in the top bar when the Shared Files panel is displayed.
    ///
    /// @author kongweiguang
    pub(super) fn shared_sftp_workbench_is_selected(&self) -> bool {
        self.sftp_workbench_tab_open
            && self.center_panel == CenterPanel::Files
            && self.files_workspace_selection == workspace_files::FilesWorkspaceSelection::Workbench
    }

    /// After successful navigation, the focus is transferred to the unmounted drawer. The focus in
    /// the upper modal state or that has been moved remains unaffected. The agent drawer’s search
    /// positioning is canceled, but the order in which each tool is opened and its position within
    /// the window remain unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn close_compact_drawer_for_center_navigation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.compact_host_drawer_open && !self.compact_tool_drawer_open {
            return;
        }
        if self.compact_tool_drawer_open
            && self.tool_rail_rendered_compact.1 == Some(ToolRailToolId::AgentLauncher)
        {
            self.reconcile_agent_search_visibility(false, cx);
        }
        let focus_workspace = self
            .compact_drawer_focus_handle
            .contains_focused(window, cx)
            && !self.tool_panel_overlay_focus_is_blocked(window, cx);
        self.compact_host_drawer_open = false;
        self.compact_tool_drawer_open = false;
        self.compact_drawer_return_focus = None;
        if focus_workspace {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// All entries in the shared file workspace share the same display layout and narrow window
    /// drawer arrangement. Failed or wide window layouts remain in their original state.
    /// Independent SFTP transfer tabs are still activated independently by their persistent TabId.
    /// The focus that has been moved and the upper-level modal states are not preempted.
    ///
    /// @author kongweiguang
    pub(super) fn open_shared_sftp_workbench(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.files_pane.is_none() {
            self.status = Some(crate::locale::text(
                "文件服务尚未配置，无法打开 SFTP 工作台。",
                "File services are unavailable, so the SFTP workbench cannot be opened.",
            ));
            cx.notify();
            return false;
        }
        if self.connections_modal_is_active() {
            return false;
        }
        // Explicit re-entry into the workbench will revoke any previous delays in closing processes, thereby preventing unnecessary overhead from being incurred during subsequent operations.
        self.sftp_workbench_close_after_batch = None;
        if self.files_workspace_selection != workspace_files::FilesWorkspaceSelection::Workbench {
            self.cancel_visible_transfer_preparation(cx);
        }
        self.files_workspace_selection = workspace_files::FilesWorkspaceSelection::Workbench;
        self.sftp_workbench_tab_open = true;
        self.clear_pending_pane_focus();
        self.set_reported_focus_session(None, cx);
        self.set_center_panel(CenterPanel::Files, window, cx);
        if self.compact_host_drawer_open || self.compact_tool_drawer_open {
            if self.tool_rail_rendered_compact.0 && self.tool_rail_rendered_compact.1.is_some() {
                let active_tab_id = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.snapshot().active_tab_id.clone());
                self.tool_rail_state
                    .hide_compact_drawer_for_tab(active_tab_id.as_ref());
            }
            self.close_compact_drawer_for_center_navigation(window, cx);
        }
        true
    }

    /// The shortcut keys for the top bar and the confirmation button share the same visible tab identity, preventing the temporary workbench/settings tab from interfering with the backend activity of the controller.
    ///
    /// @author kongweiguang
    pub(super) fn visible_workspace_tab_id(&self) -> Option<TabId> {
        if self.preferences_tab_is_selected() {
            return Some(self.preferences_tab_id.clone());
        }
        if self.shared_sftp_workbench_is_selected() {
            return Some(self.sftp_workbench_tab_id.clone());
        }
        self.workspace_controller
            .as_ref()?
            .snapshot()
            .active_tab_id
            .clone()
    }

    /// By making the settings panel a permanent part of RootView, the saved configurations and confirmed actions will not be lost when switching between terminals.
    ///
    /// @author kongweiguang
    pub(super) fn open_preferences(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_preferences_tab(window, cx);
    }

    /// Returns the currently active `settings.open` and `application.quit` single-key GPUI
    /// shortcuts. These shortcuts are used to dynamically refresh the `⌘,` / `⌘Q` prompts in the
    /// macOS native menu bar, according to user preferences. Additionally, these shortcuts will not
    /// override the original key combinations if the user changes their key assignments.
    ///
    /// @author kongweiguang
    pub fn macos_menu_keybindings(&self) -> (Option<String>, Option<String>) {
        (
            self.keybinding_runtime
                .single_stroke_binding(crate::keybindings::KeybindingAction::SettingsOpen),
            self.keybinding_runtime
                .single_stroke_binding(crate::keybindings::KeybindingAction::ApplicationQuit),
        )
    }

    /// Open and activate the temporary tab associated with the singleton settings of the current window. If the window is already open, it will simply return to its active state, without losing the user’s current classification or scrolling position.
    ///
    /// The workspace provides shortcut keys, toolbars, and menus similar to those in macOS native
    /// applications. When the host editing modal is active (not suspended), the modal preemption
    /// setting is not triggered. The narrow window drawer is collapsed, and the focus moves to the
    /// top control of the settings page in the next frame.
    ///
    /// @author kongweiguang
    pub fn open_preferences_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connections_modal_is_active() {
            return;
        }
        // Explicitly enabling or activating the settings tab will revert the previous effort to temporarily hide the settings tab.
        self.preferences_close_after_batch = None;
        if self.center_panel != CenterPanel::Preferences {
            self.preferences_return_to_sftp_workbench = self.shared_sftp_workbench_is_selected();
        }
        let was_open = self.preferences_tab_open;
        if !was_open {
            self.preferences_panel
                .update(cx, |panel, cx| panel.begin_modal_session(window, cx));
        }
        self.sync_registered_plugin_tools_to_preferences(cx);
        self.cancel_visible_transfer_preparation(cx);
        self.cancel_file_sftp_selections(cx);
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        self.clear_pending_pane_focus();
        self.clear_keybinding_chord();
        self.pending_key_commits.clear();
        self.focused_agent_terminal = false;
        self.set_reported_focus_session(None, cx);
        self.preferences_tab_open = true;
        self.preferences_tab_generation = self.preferences_tab_generation.wrapping_add(1);
        self.center_panel = CenterPanel::Preferences;
        self.refresh_commands_session(cx);
        self.refresh_workspace_views(cx);
        self.refresh_proxy_panel(cx);
        self.refresh_active_suggestion_context(cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        if self.compact_host_drawer_open || self.compact_tool_drawer_open {
            if self.tool_rail_rendered_compact.0 && self.tool_rail_rendered_compact.1.is_some() {
                let active_tab_id = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.snapshot().active_tab_id.clone());
                self.tool_rail_state
                    .hide_compact_drawer_for_tab(active_tab_id.as_ref());
            }
            self.close_compact_drawer_for_center_navigation(window, cx);
        }
        cx.notify();

        let generation = self.preferences_tab_generation;
        let root_entity = cx.entity();
        let preferences_panel = self.preferences_panel.clone();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.preferences_tab_is_selected()
                    || root.preferences_tab_generation != generation
                    || window.has_active_prompt()
                {
                    return;
                }
                preferences_panel.update(cx, |panel, cx| {
                    panel.focus_initial_control(window, cx);
                });
            });
        });
    }

    /// The tag setting is disabled upon request from the document guard. If a confirmation card is generated without any saved changes, and the user is not currently in the tag setting mode, the setting will automatically be restored, and the confirmation card will be displayed again.
    ///
    /// @author kongweiguang
    pub(super) fn request_close_preferences_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.preferences_tab_open {
            return;
        }
        self.preferences_panel
            .update(cx, |panel, cx| panel.request_close(cx));
        if self.preferences_tab_open
            && !self.preferences_tab_is_selected()
            && self.preferences_panel.read(cx).has_leave_confirmation()
        {
            self.open_preferences_tab(window, cx);
        }
    }

    /// After closing the currently active setting tab, the central panel will revert to its
    /// previous state. The preferred option is to return to the previously displayed shared SFTP
    /// workspace. Otherwise, the `Terminal`/`Editor`/`Files`/`Contributed` type will be restored by
    /// pressing the Tab key. By default, the terminal will revert to a blank state.
    ///
    /// @author kongweiguang
    pub(super) fn restore_center_panel_after_preferences_close(
        &mut self,
        return_to_sftp_workbench: bool,
        request_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if return_to_sftp_workbench && self.sftp_workbench_tab_open && self.files_pane.is_some() {
            self.files_workspace_selection = workspace_files::FilesWorkspaceSelection::Workbench;
            self.set_center_panel(CenterPanel::Files, window, cx);
            return;
        }
        let fallback_tab_id = self.workspace_controller.as_ref().and_then(|controller| {
            let snapshot = controller.snapshot();
            let active_tab_id = snapshot.active_tab_id.as_ref()?;
            snapshot
                .terminal_tabs
                .iter()
                .any(|tab| tab.id() == active_tab_id)
                .then(|| active_tab_id.clone())
        });
        if let Some(tab_id) = fallback_tab_id {
            self.activate_workspace_tab_surface(&tab_id, request_focus, window, cx);
        } else if self.sftp_workbench_tab_open && self.files_pane.is_some() {
            self.files_workspace_selection = workspace_files::FilesWorkspaceSelection::Workbench;
            self.set_center_panel(CenterPanel::Files, window, cx);
        } else {
            self.set_center_panel(CenterPanel::Terminal, window, cx);
        }
    }

    /// After passing through the original dirty-close gate, flush the layout queue and close the settings tab. If the host editing process is interrupted, restore the host pop-up window.
    ///
    /// @author kongweiguang
    pub(super) fn close_preferences_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.preferences_tab_open {
            return;
        }
        self.preferences_panel.update(cx, |panel, cx| {
            panel.flush_pending_workbench_layout(cx);
            panel.set_return_to_host_editor(false, cx);
        });
        let was_selected = self.preferences_tab_is_selected();
        let return_to_sftp_workbench =
            std::mem::take(&mut self.preferences_return_to_sftp_workbench);
        self.preferences_tab_open = false;
        self.preferences_close_after_batch = None;
        self.preferences_tab_generation = self.preferences_tab_generation.wrapping_add(1);
        let resume_connections_modal =
            std::mem::take(&mut self.connections_modal_suspended_for_preferences);
        let generation = self.preferences_tab_generation;

        if resume_connections_modal && self.connections_modal_open {
            if was_selected {
                self.restore_center_panel_after_preferences_close(
                    return_to_sftp_workbench,
                    false,
                    window,
                    cx,
                );
            }
            self.clear_pending_pane_focus();
            self.refresh_workspace_views(cx);
            let modal = self.connections_modal_focus_handle.clone();
            window.focus(&modal, cx);
            self.focus_connection_editor(window, cx);
            cx.notify();
            return;
        }

        if was_selected {
            self.restore_center_panel_after_preferences_close(
                return_to_sftp_workbench,
                true,
                window,
                cx,
            );
        }
        self.refresh_workspace_views(cx);
        self.maybe_close_empty_secondary(cx);
        cx.notify();

        if self.custom_agent_manager.is_some()
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
        {
            let root_entity = cx.entity();
            window.on_next_frame(move |window, app| {
                root_entity.update(app, |root, cx| {
                    if root.preferences_tab_generation != generation || window.has_active_prompt() {
                        return;
                    }
                    if let Some(manager) = root.custom_agent_manager.clone() {
                        let focus = manager.read(cx).focus_handle(cx);
                        window.focus(&focus, cx);
                        manager.update(cx, |manager, cx| manager.request_readback_from_root(cx));
                    } else if root.connection_prompt_modal_open {
                        root.focus_connection_prompt(window, cx);
                    } else if root.root_confirmation_owner.is_some() {
                        root.focus_root_confirmation(window, cx);
                    }
                });
            });
        }
    }
}

//! Only the plugin observation interface that is available during construction needs to be verified; the actions still proceed through the production host and workspace state machine.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// Observe the current actual Commands entities and the views confirmed by the tool host, to facilitate verification of the unique mount after drawing.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_commands_snapshot(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> serde_json::Value {
        let commands = self.commands_view.clone();
        let entity_id = commands.as_ref().map(|view| view.entity_id());
        let current = self.tab_tool_contents_are_current();
        let editor_open = super::snippet_editor::is_open(self);
        let context = self.plugin_tool_context(cx);
        let window_active = window.is_window_active() || self.right_rail_acceptance_active_override;
        let rail_view_id = self
            .plugin_tools
            .view_for_mount(ToolRailToolId::Snippets, &context, window_active)
            .map(|view| view.entity_id());
        let rail_mounted = current
            && !editor_open
            && entity_id.is_some()
            && entity_id == rail_view_id
            && self.snippets_mounted_in_tool_rail(window, cx);
        let (compact, focused) = commands.as_ref().map_or((None, false), |view| {
            let (compact, focused) = view.read(cx).plugin_acceptance_layout_and_focus(window, cx);
            (Some(compact), focused)
        });
        serde_json::json!({
            "entityId": entity_id.map(|id| format!("{id:?}")),
            "railViewId": rail_view_id.map(|id| format!("{id:?}")),
            "centerRoute": format!("{:?}", self.center_panel),
            "centerMounted": current && !editor_open && entity_id.is_some()
                && self.center_panel == CenterPanel::Commands,
            "railMounted": rail_mounted,
            "editorMounted": current && editor_open && entity_id.is_some(),
            "compactLayout": compact,
            "searchFocused": focused,
            "viewportCompact": self.tool_rail_rendered_compact.0,
            "activeTabId": self.workspace_controller.as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.as_ref())
                .map(TabId::as_str),
        })
    }

    /// When the production page is opened normally, it can be checked that the existing hosts are located instead of being replaced.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_open_commands(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        self.open_plugin_page("commands", window, cx)
    }

    /// When accepting actions with the same host as the title bar, it is not possible to create the desired layout using separate paths.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_move_commands_to_rail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        self.move_snippets_host(
            crate::features::commands::SnippetHostMoveRequested::ToolRail,
            window,
            cx,
        )
    }

    /// The movement of the acceptance reuse title bar is handled, but the actual host and focus are still determined by the production path.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_move_commands_to_center(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        self.move_snippets_host(
            crate::features::commands::SnippetHostMoveRequested::Center,
            window,
            cx,
        )
    }

    /// Read-only actual instances, saved states, and active identities. Tests cannot use fake snapshots to replace real ones.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_snapshot(&self, cx: &Context<Self>) -> serde_json::Value {
        use crate::plugins::content::ContentScope;
        let tabs = self.workspace_controller.as_ref().map(|controller| {
            controller.snapshot().terminal_tabs.iter().filter_map(|tab| {
                let WorkspaceSessionTab::Extension { id, content_id, state_version, state, .. } = tab else { return None; };
                let scope = ContentScope::Tab(id.clone());
                let live_state = self.content_host.snapshot(&scope, cx).ok();
                Some(serde_json::json!({
                    "tabId": id.as_str(), "contentId": content_id,
                    "savedVersion": state_version, "savedState": state,
                    "phase": self.content_host.phase(&scope).map(|phase| format!("{phase:?}")),
                    "liveVersion": live_state.as_ref().map(|state| state.version),
                    "liveState": live_state.map(|state| state.value),
                    "viewId": self.content_host.view(&scope).map(|view| format!("{:?}", view.entity_id())),
                }))
            }).collect::<Vec<_>>()
        }).unwrap_or_default();
        serde_json::json!({
            "tabs": tabs,
            "activeTabId": self.workspace_controller.as_ref().and_then(|controller| controller.snapshot().active_tab_id.as_ref()).map(TabId::as_str),
            "instanceCount": self.content_host.scopes().len(),
            "centralContent": self.center_panel == CenterPanel::Contributed,
            "status": self.status.as_ref().map(|status| status.as_str()),
            "workspaceReady": self.workspace_controller.is_some(),
            "connectionsModalOpen": self.connections_modal_open,
            "pendingHostOpen": self.pending_plugin_host_open.is_some(),
            "selectedPluginHostId": self.selected_plugin_host_id.as_ref().map(HostId::as_str),
            "navigationGeneration": self.surface_navigation_generation,
        })
    }

    /// Both activation and cancellation go through the same production process; acceptance cannot bypass the cancel, draft, or resource reclaim gate.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_tab_action(
        &mut self,
        tab_id: TabId,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let event = if close {
            WorkspaceTabEvent::Close(tab_id)
        } else {
            WorkspaceTabEvent::Activate(tab_id)
        };
        if self.handle_workspace_tab_event(&event, window, cx) {
            self.activate_current_workspace_surface_after_close(window, cx);
        }
    }

    /// Extract and save the current instance status using the existing production interface. This information will be used for restarting the system after acceptance testing.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_save(&mut self, cx: &mut Context<Self>) {
        self.persist_workspace_snapshot(cx);
    }

    /// The host fixture also needs to be integrated into the real-world provider’s asynchronous process. It is not possible to create the desired test scenarios directly.
    ///
    /// @author kongweiguang
    pub fn plugin_acceptance_open_host(
        &mut self,
        host_id: HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_plugin_host(host_id, window, cx);
    }

    /// After selecting the plugin host type for native acceptance, open the connection editor modal. The form instance will still be created via the production panel.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn plugin_host_form_acceptance_activate(
        &mut self,
        type_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let panel = self
            .connections_panel
            .clone()
            .ok_or_else(|| kerminal_application::AppError::not_found("连接面板不可用"))?;
        panel.update(cx, |panel, cx| {
            panel.acceptance_activate_plugin_form(type_id, window, cx)
        });
        if !self.prepare_connection_editor_modal(window, cx) {
            return Err(kerminal_application::AppError::conflict("连接编辑器未打开"));
        }
        Ok(())
    }

    /// Read-only access to the identity, stage, controls, and panel descriptions of the active plugin form, to ensure that the actual UI state matches the assertion.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn plugin_host_form_acceptance_snapshot(&self, cx: &gpui_kit::App) -> serde_json::Value {
        let panel = self
            .connections_panel
            .as_ref()
            .and_then(|panel| panel.read(cx).acceptance_plugin_form_snapshot(cx));
        serde_json::json!({
            "modalOpen": self.connections_modal_open,
            "panel": panel,
            "rootStatus": self.status.as_ref().map(ToString::to_string),
        })
    }

    /// Accept the actual input fields from the submission form; forms that do not meet the acceptance criteria will be rejected by default, as implemented through the trait.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn plugin_host_form_acceptance_set_field(
        &mut self,
        path: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let panel = self
            .connections_panel
            .clone()
            .ok_or_else(|| kerminal_application::AppError::not_found("连接面板不可用"))?;
        panel.update(cx, |panel, cx| {
            panel.acceptance_plugin_form_set_field(path, value, window, cx)
        })
    }

    /// Test the production button from the same entry point, without bypassing the cancel, freeze, and confirmation states.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn plugin_host_form_acceptance_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let panel = self
            .connections_panel
            .clone()
            .ok_or_else(|| kerminal_application::AppError::not_found("连接面板不可用"))?;
        panel.update(cx, |panel, cx| {
            panel.acceptance_plugin_form_test(window, cx)
        });
        Ok(())
    }

    /// The “Save from Production” button and the corresponding interface remain unchanged. The preparations related to Vault and CAS are still being handled by the official service team.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn plugin_host_form_acceptance_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let panel = self
            .connections_panel
            .clone()
            .ok_or_else(|| kerminal_application::AppError::not_found("连接面板不可用"))?;
        panel.update(cx, |panel, cx| {
            panel.acceptance_plugin_form_save(window, cx)
        });
        Ok(())
    }
}

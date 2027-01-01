//! The unique host assembly of the ToolRail panel conflicts with the projection in the workspace.
//!
//! @author kongweiguang

use std::collections::BTreeSet;
use std::path::PathBuf;

use gpui_kit::{
    AnyElement, AnyView, AppContext as _, Context, Entity, FocusHandle, KeyDownEvent, Window,
    component::WindowExt as _, div, prelude::*, px,
};
use kerminal_application::{
    platform::external_launch::ExternalTargetLease,
    plugins::PluginRegistry,
    preferences::{ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId},
    sessions::UiSessionBinding,
    transfers::TransferOrigin,
};
use kerminal_domain::{
    files::FileEndpoint,
    identity::{HostId, TabId},
};

use crate::{
    features::commands::SnippetHostMoveRequested,
    features::operations::{OperationsEvent, OperationsSection, OperationsView},
    plugins::tools::{ProjectionTicket, ToolContext, ToolProjection, ToolScope},
    theme::ThemeTokens,
};

use crate::features::operations::{
    ActiveOperationsPaneTarget, ToolRailOperationTarget, resolve_tool_rail_operation_target,
};

use super::{
    AppServices, CenterPanel, RootView, SessionOwner, SessionTarget, WorkspaceTargetRef,
    keybinding_focus,
    keybindings::KeybindingFocusScope,
    logical_input_modal_blocked,
    workbench::{
        ToolRailLayout, ToolRailPanelSlots, WorkbenchToolPanelRenderers, WorkbenchToolPanels,
        attached_dock_default_width, focused_workspace_pane,
    },
    workspace_runtime::RuntimePanePhase,
};

/// Clearly open and quickly save the shared focus source; save the Ready/CAS gate that still serially reuses Preferences.
pub(super) struct ToolRailPlacementFocusIntent {
    tool: ToolRailToolId,
    navigation_generation: u64,
    expected_focus: FocusHandle,
}

/// The migration only temporarily stores the focus transition of the original entity. Any subsequent changes to the navigation or physical focus will render this transition ineffective.
struct SnippetHostFocusIntent {
    target: SnippetHostMoveRequested,
    commands: Entity<crate::features::commands::CommandsView>,
    search_focus: FocusHandle,
    expected_focus: FocusHandle,
    navigation_generation: u64,
    focus_generation: u64,
}

/// The right rail, shortcut keys, programmatic navigation, and command panel all share the same
/// view of the enabled status in the frozen plugin directory. The mapping between ToolRail
/// identities and directory tool IDs is only stored here, to avoid inconsistencies caused by
/// different entries being used in different places. Disabling functions only filters the entry
/// points, while the persistent order and docking are still retained by the settings layer. When
/// re-enabling a function, the original preferences are restored. Empty directories indicate that
/// no plugin services are installed for independent interfaces/tests (production combinations
/// always include complete snapshots). In such cases, the original entry points are used to prevent
/// misjudging certain Rail tools as disabled. SSH is considered a core capability, and tmux, system
/// information, containers, and port forwarding are no longer subject to additional restrictions
/// from pseudo-built-in units.
///
/// @author kongweiguang
pub(super) fn tool_rail_tool_enabled(plugins: &PluginRegistry, tool: ToolRailToolId) -> bool {
    plugins.tools().is_empty() || plugins.tool_enabled(tool.as_str())
}

/// The command panel requires a set of disabled tool identities. The judgment used is exactly the
/// same as that in the right rail, ensuring that the visibility of the entrance matches the actual
/// enabled view.
///
/// @author kongweiguang
pub(super) fn disabled_tool_rail_tools(plugins: &PluginRegistry) -> BTreeSet<ToolRailToolId> {
    plugins
        .tools()
        .iter()
        .filter_map(|tool| ToolRailToolId::from_id(tool.id.as_str()).ok())
        .filter(|tool| !tool_rail_tool_enabled(plugins, *tool))
        .collect()
}

/// The segment and workflow content depend on the `commands` content declaration. The programmatic
/// entry does not pass through the Rail icon, and must be rejected using the same enabled view
/// before modifying the central page or host status. Empty directories are still considered as not
/// having any plugin services installed. Commands are always available when registered statically
/// in the core registry with `kerminal`.
///
/// @author kongweiguang
pub(super) fn commands_content_enabled(plugins: &PluginRegistry) -> bool {
    plugins.tools().is_empty() || plugins.content_type_enabled("commands")
}

impl RootView {
    /// The calling point on the root side relies on module-level decisions. The boundary of pure functions also allows the frozen view to be applied directly, without the need to open a window first.
    ///
    /// @author kongweiguang
    pub(super) fn tool_rail_tool_enabled(&self, tool: ToolRailToolId) -> bool {
        tool_rail_tool_enabled(&self.services.plugins, tool)
    }

    /// The host and the Rail icon share the same set of commands for the gate, preventing unnecessary verification at one point.
    ///
    /// @author kongweiguang
    pub(super) fn commands_content_enabled(&self) -> bool {
        commands_content_enabled(&self.services.plugins)
    }

    /// The built-in RDP is a clear graphical goal; it should not trigger a SSH fallback scenario where there is no central pane.
    ///
    /// @author kongweiguang
    fn active_tab_is_rdp(&self) -> bool {
        self.workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                let snapshot = controller.snapshot();
                snapshot.active_tab_id.as_ref().is_some_and(|id| {
                    snapshot
                        .terminal_tabs
                        .iter()
                        .any(|tab| tab.id() == id && super::context_projection::is_rdp_tab(tab))
                })
            })
    }

    /// The active terminal pane takes precedence; RDP has a separate target, and cannot fall back to the SSH host selected in the sidebar.
    ///
    /// @author kongweiguang
    fn active_operations_pane_target(&self) -> ActiveOperationsPaneTarget {
        if self.active_tab_is_rdp() {
            return ActiveOperationsPaneTarget::Unavailable;
        }
        if !center_preserves_terminal_file_context(self.center_panel) {
            return ActiveOperationsPaneTarget::Absent;
        }
        let Some(controller) = self.workspace_controller.as_ref() else {
            return ActiveOperationsPaneTarget::Absent;
        };
        let snapshot = controller.snapshot();
        let Some(tab_id) = snapshot.active_tab_id.as_ref() else {
            return ActiveOperationsPaneTarget::Absent;
        };
        let Some(tab) = snapshot.terminal_tabs.iter().find(|tab| tab.id() == tab_id) else {
            return ActiveOperationsPaneTarget::Unavailable;
        };
        let Some(layout) = tab.terminal_layout() else {
            return ActiveOperationsPaneTarget::Absent;
        };
        if snapshot
            .focused_pane_id
            .as_ref()
            .is_none_or(|pane_id| !layout.contains_pane(pane_id))
        {
            return ActiveOperationsPaneTarget::Unavailable;
        }
        match self
            .active_terminal_files_target()
            .map(|(endpoint, _, _)| endpoint)
        {
            Some(FileEndpoint::Local { .. }) => ActiveOperationsPaneTarget::Local,
            Some(FileEndpoint::Remote { host_id, .. }) => ActiveOperationsPaneTarget::Ssh(host_id),
            _ => ActiveOperationsPaneTarget::Unavailable,
        }
    }

    /// The fixed tools and the complete operation and maintenance pages are projected onto different targets. In the right rail, select the target without modifying the central page’s settings.
    ///
    /// @author kongweiguang
    fn tool_rail_operation_target(&self) -> ToolRailOperationTarget {
        resolve_tool_rail_operation_target(
            self.active_operations_pane_target(),
            self.selected_host_id.clone(),
        )
    }

    /// The menu handler is executed before PopupMenu.dismiss. It also captures the focus back after
    /// the effect-cycle ends, but cannot save the menu handle. Only after a successful acceptance
    /// can the existing navigation generation be advanced. Subsequent navigation, menus, or modal
    /// states cannot be saved and re-focused in time.
    ///
    /// @author kongweiguang
    fn remember_tool_rail_placement_focus(
        &mut self,
        tool: ToolRailToolId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_pending_pane_focus();
        let navigation_generation = self.pane_focus_intent_generation;
        let Some(expected_focus) = window.focused(cx) else {
            return;
        };
        self.pending_tool_rail_placement_focus = Some(ToolRailPlacementFocusIntent {
            tool,
            navigation_generation,
            expected_focus,
        });
        cx.defer_in(window, move |root, window, cx| {
            if !root
                .pending_tool_rail_placement_focus
                .as_ref()
                .is_some_and(|intent| {
                    intent.tool == tool && intent.navigation_generation == navigation_generation
                })
            {
                return;
            }
            if navigation_generation != root.pane_focus_intent_generation
                || root.tool_panel_overlay_focus_is_blocked(window, cx)
            {
                root.pending_tool_rail_placement_focus = None;
                return;
            }
            if let Some(expected_focus) = window.focused(cx) {
                if let Some(intent) = root.pending_tool_rail_placement_focus.as_mut() {
                    intent.expected_focus = expected_focus;
                }
            } else {
                root.pending_tool_rail_placement_focus = None;
            }
        });
    }

    /// It is necessary to explicitly enable the updated RAM projection. The modifications to the
    /// docking mechanism are only confirmed after the SettingsSaved process is completed. Both
    /// operations only consume resources from the original source and do not compete for focus
    /// during rendering. The platform first executes the next-frame callback before drawing, thus
    /// ensuring that the new host completes the rendering within two frames. This is not a polling
    /// mechanism; if nothing is mounted, the request will be rejected.
    ///
    /// @author kongweiguang
    pub(super) fn complete_tool_rail_placement_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(intent) = self.pending_tool_rail_placement_focus.as_ref() else {
            return;
        };
        let tool = intent.tool;
        let navigation_generation = intent.navigation_generation;
        cx.on_next_frame(window, move |root, window, cx| {
            if !root
                .pending_tool_rail_placement_focus
                .as_ref()
                .is_some_and(|intent| {
                    intent.tool == tool && intent.navigation_generation == navigation_generation
                })
            {
                return;
            }
            if navigation_generation != root.pane_focus_intent_generation
                || root
                    .pending_tool_rail_placement_focus
                    .as_ref()
                    .is_none_or(|intent| {
                        window.focused(cx).as_ref() != Some(&intent.expected_focus)
                    })
                || root.tool_panel_overlay_focus_is_blocked(window, cx)
            {
                root.pending_tool_rail_placement_focus = None;
                return;
            }
            cx.on_next_frame(window, move |root, window, cx| {
                if !root
                    .pending_tool_rail_placement_focus
                    .as_ref()
                    .is_some_and(|intent| {
                        intent.tool == tool && intent.navigation_generation == navigation_generation
                    })
                {
                    return;
                }
                let Some(intent) = root.pending_tool_rail_placement_focus.take() else {
                    return;
                };
                let settings = root.current_tool_rail_settings();
                let panels = root.tool_rail_state.project(&settings).panels;
                let center_host_mounted = window.window_handle() == root.window_handle
                    && !root.compact_host_drawer_open
                    && !root.compact_tool_drawer_open
                    && root
                        .focus_handle
                        .contains(&root.compact_drawer_focus_handle, window);
                if center_tool_placement_focus_is_current(
                    navigation_generation,
                    root.pane_focus_intent_generation,
                    window.focused(cx).as_ref() == Some(&intent.expected_focus),
                    panels.center == Some(tool),
                    center_host_mounted,
                    root.tool_panel_overlay_focus_is_blocked(window, cx),
                ) && !root
                    .compact_drawer_focus_handle
                    .contains_focused(window, cx)
                {
                    root.clear_pending_pane_focus();
                    window.focus(&root.compact_drawer_focus_handle, cx);
                }
            });
        });
    }

    /// The browsing entities only isolate directories, select generations, and handle requests related to generations. File services, transfer queues, and executors remain as the same instances under the combined root.
    ///
    /// @author kongweiguang
    pub(super) fn new_files_panel(
        services: &AppServices,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::features::files::FilesPane>> {
        let files = services.files.clone()?;
        let transfers = services.transfers.clone()?;
        let endpoint = services.initial_file_endpoint.clone()?;
        let executor = services.executor.clone();
        let targets = crate::features::files::FileTargetNameLookup::new(
            services.hosts.clone(),
            services.operations.clone(),
        );
        Some(cx.new(|cx| {
            let mut panel = crate::features::files::FilesPane::new(
                files, transfers, executor, targets, endpoint,
            );
            panel.set_interface_density(
                kerminal_application::preferences::InterfaceDensity::Compact,
                cx,
            );
            panel
        }))
    }

    /// The Root sub-module shares the Rail projection from the snapshot; if not loaded, the default setting will be used, and no separate layout owner will be created.
    ///
    /// @author kongweiguang
    pub(super) fn current_tool_rail_settings(&self) -> ToolRailSettings {
        let mut settings = self
            .settings_snapshot
            .as_ref()
            .map(|snapshot| snapshot.tool_rail.clone())
            .unwrap_or_default();
        for tool in self.plugin_tools.registered_tools() {
            let item = kerminal_application::preferences::ToolbarItemId::Tool(tool);
            if !settings.order.contains(&item) {
                settings.order.push(item);
            }
        }
        settings
    }

    /// The scope only uses those activity tags that have been submitted and the selected hosts. It does not attempt to infer targets from the asynchronous view.
    ///
    /// @author kongweiguang
    pub(super) fn plugin_tool_context(&self, cx: &Context<Self>) -> ToolContext {
        let tab = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.clone());
        let binding = self
            .current_logs_target(cx)
            .map(|target| target.binding().clone());
        let selected_host = self
            .selected_host_id
            .clone()
            .or_else(|| self.selected_plugin_host_id.clone());
        ToolContext::new(tab, selected_host).with_active_terminal(binding)
    }

    /// Explicitly start the plugin instance and re-mount the mounted projection; if it fails, maintain the old layout without automatically retrying after redrawing.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_plugin_tool(
        &mut self,
        tool: ToolRailToolId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(tool, ToolRailToolId::Plugin(_)) {
            return true;
        }
        let context = self.plugin_tool_context(cx);
        match self.plugin_tools.ensure(tool, &context, window, cx) {
            Ok(()) => {
                self.plugin_tools.invalidate_projection();
                true
            }
            Err(error) => {
                self.status = Some(format!("工具 {} 无法打开：{error}", tool.as_str()).into());
                cx.notify();
                false
            }
        }
    }

    /// Switch the host to use the explicit width; simulate changes in slots so that the search and
    /// positioning submission can be canceled before the Agent Dock hides. The user’s actions will
    /// also cancel the focus of late agents. The workspace input focus will only be restored when
    /// the current panel is actually hidden. Explicit centering requires the actual host to be
    /// mounted; it is not possible to focus compact and hide nodes.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_tool_rail_panel(
        &mut self,
        tool: ToolRailToolId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Clicking, command panel actions, and procedural navigation are all integrated into this
        // entry point. Tools that are disabled will exit before any projection state is changed.
        // This does not involve creating plugin instances or modifying the persistent layout.
        if !self.tool_rail_tool_enabled(tool) {
            return;
        }
        self.sync_tool_rail_active_tab();
        self.pending_tool_rail_placement_focus = None;
        // It is important to note that switching to any tool means the user has left the current agent’s frame. Those who are late and still not ready cannot regain control of the focus again.
        self.pending_agent_focus_intent = None;
        let settings = self.current_tool_rail_settings();
        let before = self.tool_rail_state.project(&settings);

        if (!contains_tool(before.panels, tool)
            || (before.panels.attached == Some(tool) && self.right_dock_collapsed))
            && !self.prepare_plugin_tool(tool, window, cx)
        {
            return;
        }

        if tool == ToolRailToolId::Snippets
            && (!contains_tool(before.panels, tool)
                || (before.panels.attached == Some(tool) && self.right_dock_collapsed))
            && !self.return_workspace_before_snippets_rail(window, cx)
        {
            return;
        }

        // When the panel located on the right side is folded back, clicking on it will reopen the panel instead of accidentally closing it.
        if before.panels.attached == Some(tool) && self.right_dock_collapsed {
            self.right_dock_collapsed = false;
            if tool == ToolRailToolId::Sftp {
                self.try_bind_files_from_active_terminal(cx);
            }
            self.reset_pending_split_probe_layout(cx);
            cx.notify();
            return;
        }

        if before.panels.attached == Some(ToolRailToolId::AgentLauncher) {
            let mut projected_state = self.tool_rail_state.clone();
            projected_state.toggle(&settings, tool);
            if projected_state.project(&settings).panels.attached
                != Some(ToolRailToolId::AgentLauncher)
            {
                self.reconcile_agent_search_visibility(false, cx);
            }
        }
        self.tool_rail_state.toggle(&settings, tool);
        let after = self.tool_rail_state.project(&settings);
        let before_collapsed = self.right_dock_collapsed;
        if before.panels.attached != after.panels.attached {
            let next_default = after
                .panels
                .attached
                .map(|next_tool| self.current_attached_default_width(next_tool));
            self.tool_rail_state
                .set_attached_tool(after.panels.attached, next_default);
            self.prepare_attached_dock_width_restore(after.panels.attached);
        }
        if after.panels.attached == Some(tool) {
            self.right_dock_collapsed = false;
        }
        if before.panels.attached != after.panels.attached
            || before_collapsed != self.right_dock_collapsed
        {
            self.reset_pending_split_probe_layout(cx);
        }
        if tool == ToolRailToolId::Snippets
            && contains_tool(after.panels, tool)
            && let Some(commands) = self.commands_view.clone()
        {
            commands.update(cx, |commands, cx| commands.select_snippets(cx));
        }
        if tool == ToolRailToolId::Sftp && contains_tool(after.panels, tool) {
            self.try_bind_files_from_active_terminal(cx);
        }
        if contains_tool(before.panels, tool) && !contains_tool(after.panels, tool) {
            self.focus_workspace_after_hiding_tool_panel(window, cx);
        } else if center_tool_panel_focus_on_open(
            before.panels,
            after.panels,
            tool,
            self.tool_panel_overlay_focus_is_blocked(window, cx),
        ) {
            self.remember_tool_rail_placement_focus(tool, window, cx);
            self.complete_tool_rail_placement_focus(window, cx);
        }
        cx.notify();
    }

    /// When the width of the central terminal changes due to the opening and closing of the right
    /// rail, the layout generation of the split pane candidates for measurement needs to be
    /// recreated. This prevents the probe from continuing to use the old width or old generation,
    /// resulting in a permanent stuck state of "verifying the split pane layout" after concurrent
    /// switching.
    ///
    /// @author kongweiguang
    fn reset_pending_split_probe_layout(&mut self, cx: &mut Context<Self>) {
        let Some((preview, _, _)) = self.pending_workspace_split_preview(cx) else {
            return;
        };
        if let Some(render) = self.workspace_renders.get(&preview.tab_id).cloned() {
            render.update(cx, |render, cx| render.reset_resizable_after_keyboard(cx));
        }
    }

    /// The system prompts, upper-level modal windows, and menus initially have the focus set to “Escape”. Only when an explicit tool is activated can the focus be moved to the main content area. The editing focus does not change during repainting operations.
    ///
    /// @author kongweiguang
    pub(super) fn tool_panel_overlay_focus_is_blocked(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        self.tool_panel_focus_is_blocked_except_snippet_editor(window, cx, false)
    }

    /// Only the popovers that have been confirmed as completed can be used to replace the original
    /// segments; other modal and system notifications remain active. It is also required that the
    /// focus remains on the same popover in the focus tree. This exemption does not apply to menus
    /// that are opened later.
    ///
    /// @author kongweiguang
    pub(super) fn tool_panel_focus_is_blocked_except_snippet_editor(
        &self,
        window: &Window,
        cx: &Context<Self>,
        allow_snippet_editor: bool,
    ) -> bool {
        let snippet_editor_owns_focus = allow_snippet_editor
            && self.snippet_editor_modal_open
            && window.focused(cx).is_some_and(|focused| {
                focused == self.snippet_editor_modal_focus_handle
                    || self
                        .snippet_editor_modal_focus_handle
                        .contains(&focused, window)
            });
        // The hidden native acceptance only replaces the OS activity status; all production paths remain in modal state, and the target failure gate remains active.
        let window_active = window.is_window_active();
        #[cfg(feature = "right-rail-acceptance")]
        let window_active = window_active || self.right_rail_acceptance_active_override;
        !window_active
            || window.has_active_prompt()
            || self.host_shutdown_requested
            || self.connection_prompt_modal_open
            || self.split_target_picker.read(cx).is_open()
            || logical_input_modal_blocked(
                self.connections_modal_is_active(),
                (self.snippet_editor_modal_open && !snippet_editor_owns_focus)
                    || self.custom_agent_manager.is_some(),
                self.root_confirmation_owner.is_some(),
                self.pending_quit_intent.is_some() || self.quit_ready_intent.is_some(),
            )
            || (keybinding_focus::classify_focus_scope(&window.context_stack(), false)
                == KeybindingFocusScope::Modal
                && !snippet_editor_owns_focus)
    }

    /// X, Masking and Bubbling use the same precise centering mechanism for owners. It only hides
    /// existing entities without canceling their tasks or discarding edited drafts. Switching
    /// between widths, upper-level confirmation/menus, and late callbacks cannot be transferred to
    /// other tools. The focus of the text will continue to be restored as it was before.
    ///
    /// @author kongweiguang
    pub(super) fn dismiss_center_tool_panel(
        &mut self,
        rendered_tool: ToolRailToolId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.current_tool_rail_settings();
        let panels = self.tool_rail_state.project(&settings).panels;
        if center_tool_panel_close_is_current(
            rendered_tool,
            panels,
            self.tool_rail_rendered_compact.0,
            self.tool_panel_overlay_focus_is_blocked(window, cx),
        ) {
            self.toggle_tool_rail_panel(rendered_tool, window, cx);
        }
    }

    /// The user cancels the synchronization of the agent drawer when it is closed, instead of
    /// unmounting the precise tool separately. The Dock’s collapse branch is not toggled, and
    /// neither its position nor width is changed. Additionally, other tool tasks or drafts are not
    /// destroyed.
    ///
    /// @author kongweiguang
    pub(super) fn dismiss_compact_drawer(
        &mut self,
        rendered_tool: Option<ToolRailToolId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !compact_drawer_close_is_current(
            rendered_tool,
            self.tool_rail_rendered_compact,
            (self.compact_host_drawer_open, self.compact_tool_drawer_open),
            self.tool_panel_overlay_focus_is_blocked(window, cx),
        ) {
            return;
        }
        if rendered_tool == Some(ToolRailToolId::AgentLauncher) && self.compact_tool_drawer_open {
            self.reconcile_agent_search_visibility(false, cx);
        }
        if let Some(tool) = rendered_tool {
            let settings = self.current_tool_rail_settings();
            let before = self.tool_rail_state.project(&settings).panels;
            if !self.tool_rail_state.close(&settings, tool) {
                return;
            }
            let after = self.tool_rail_state.project(&settings).panels;
            if before.attached != after.attached {
                let next_default = after
                    .attached
                    .map(|next_tool| self.current_attached_default_width(next_tool));
                self.tool_rail_state
                    .set_attached_tool(after.attached, next_default);
                self.prepare_attached_dock_width_restore(after.attached);
            }
        }
        self.clear_pending_pane_focus();
        self.pending_tool_rail_placement_focus = None;
        self.close_compact_drawer(window, cx);
    }

    /// The central host only processes the Escape that the child controls have not consumed yet. The old host callback cannot close the tool that was replaced later, and the focus will still return through the existing interface.
    ///
    /// @author kongweiguang
    pub(super) fn handle_center_tool_panel_key_down(
        &mut self,
        rendered_tool: ToolRailToolId,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.current_tool_rail_settings();
        let panels = self.tool_rail_state.project(&settings).panels;
        if !self.tool_rail_rendered_compact.0
            && let Some(tool) = center_tool_panel_escape_target(
                &event.keystroke.key,
                rendered_tool,
                panels,
                self.compact_drawer_focus_handle
                    .contains_focused(window, cx),
                self.tool_panel_overlay_focus_is_blocked(window, cx),
            )
        {
            cx.stop_propagation();
            self.dismiss_center_tool_panel(tool, window, cx);
        }
    }

    /// The left, right, and bottom hosts only receive unconsummed Escape values that bubble up from their subtrees. First, check the owner and fold status of the slots to avoid closing the replacement panel due to late events.
    ///
    /// @author kongweiguang
    pub(super) fn handle_docked_tool_panel_key_down(
        &mut self,
        placement: ToolRailPanelPlacement,
        rendered_tool: ToolRailToolId,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.current_tool_rail_settings();
        let panels = self.tool_rail_state.project(&settings).panels;
        if let Some(tool) = docked_tool_panel_escape_target(
            &event.keystroke.key,
            rendered_tool,
            placement,
            panels,
            self.tool_rail_rendered_compact.0,
            self.right_dock_collapsed,
            self.tool_panel_overlay_focus_is_blocked(window, cx),
        ) {
            cx.stop_propagation();
            self.toggle_tool_rail_panel(tool, window, cx);
        }
    }

    /// Only the current real compact host is closed. “None” represents a fixed host, while “Some”
    /// represents tools captured during rendering, without guessing active targets. The bubble
    /// ensures that child controls are consumed first. Explicitly closed tools remove items opened
    /// at runtime, while automatically collapsing still retains the original state and saved
    /// layout.
    ///
    /// @author kongweiguang
    pub(super) fn handle_compact_drawer_key_down(
        &mut self,
        rendered_tool: Option<ToolRailToolId>,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if compact_drawer_escape_is_current(
            &event.keystroke.key,
            rendered_tool,
            self.tool_rail_rendered_compact,
            (self.compact_host_drawer_open, self.compact_tool_drawer_open),
            self.compact_drawer_focus_handle
                .contains_focused(window, cx),
            self.tool_panel_overlay_focus_is_blocked(window, cx),
        ) {
            cx.stop_propagation();
            self.dismiss_compact_drawer(rendered_tool, window, cx);
        }
    }

    /// After hiding the tool, return to the current text input area and target the desired object.
    /// Reuse the binding of the pane/gate, without reactivating the Tab or changing the agent
    /// target. Modal and system prompts remain focused; only when there is no available text to
    /// enter do the persistent workspace focus receive navigation shortcuts.
    ///
    /// @author kongweiguang
    fn focus_workspace_after_hiding_tool_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_prompt()
            || logical_input_modal_blocked(
                self.connections_modal_is_active(),
                self.snippet_editor_modal_open || self.custom_agent_manager.is_some(),
                self.root_confirmation_owner.is_some(),
                self.pending_quit_intent.is_some(),
            )
            || keybinding_focus::classify_focus_scope(&window.context_stack(), false)
                == KeybindingFocusScope::Modal
        {
            return;
        }

        self.clear_pending_pane_focus();
        self.focused_agent_terminal = false;
        if self.center_panel == CenterPanel::Terminal {
            let target = self.workspace_controller.as_ref().and_then(|controller| {
                let snapshot = controller.snapshot();
                Some((
                    snapshot.active_tab_id.clone()?,
                    focused_workspace_pane(snapshot)?,
                ))
            });
            if let Some((tab_id, pane_id)) = target {
                self.request_workspace_pane_focus(tab_id, pane_id, window, cx);
                return;
            }
        }

        self.set_reported_focus_session(None, cx);
        let editor_focused = self.center_panel == CenterPanel::Editor
            && self.file_editor_workspace.clone().is_some_and(|editor| {
                editor.update(cx, |workspace, cx| {
                    workspace.focus_active_editor(window, cx)
                })
            });
        if !editor_focused {
            window.focus(&self.focus_handle, cx);
        }
        self.cancel_unfocused_pane_compositions(window, cx);
    }

    /// Only the panes of the currently active Ready state and the precise UI owner are displayed;
    /// valid OSC7 directories take precedence over the default startup settings. The directories
    /// are only from the cache managed through the session/revision gate mechanism. Resizing does
    /// not cause the file panes to revert to the old directory.
    ///
    /// @author kongweiguang
    fn active_terminal_files_target(
        &self,
    ) -> Option<(FileEndpoint, Option<ExternalTargetLease>, UiSessionBinding)> {
        if !center_preserves_terminal_file_context(self.center_panel) {
            return None;
        }
        let controller = self.workspace_controller.as_ref()?;
        let snapshot = controller.snapshot();
        let tab_id = snapshot.active_tab_id.as_ref()?;
        let tab = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?;
        let layout = tab.terminal_layout()?;
        let pane_id = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|pane_id| layout.contains_pane(pane_id))?;
        let pane = self.workspace_runtime.pane(pane_id)?;
        if pane.tab_id != *tab_id || pane.phase != RuntimePanePhase::Ready {
            return None;
        }
        let session_id = pane.session_id.as_ref()?;
        let binding = &self.pane_input_handlers.get(session_id)?.binding;
        if !ui_binding_matches_pane(binding, session_id, tab_id, pane_id) {
            return None;
        }
        if let Some(lease) = pane.external_lease.as_ref()
            && !matches!(
                pane.target.as_ref(),
                Some(SessionTarget::Ssh(ssh)) if &ssh.host_id == lease.host_id()
            )
        {
            return None;
        }
        let target = pane.target.as_ref()?;
        let current_cwd = pane
            .current_working_directory
            .as_deref()
            .or(pane.persisted.current_cwd.as_deref());
        let endpoint = match target {
            SessionTarget::Ssh(_) => ssh_files_endpoint(
                target,
                pane.persisted.target.as_ref(),
                pane.persisted.remote_host_id.as_ref(),
                current_cwd,
                pane.persisted.cwd.as_deref(),
            )?,
            SessionTarget::Local(_) => local_files_endpoint(
                target,
                pane.persisted.target.as_ref(),
                pane.persisted.remote_host_id.as_ref(),
                pane.persisted.profile_id.as_deref(),
                current_cwd,
                pane.persisted.cwd.as_deref(),
                self.services.initial_file_endpoint.as_ref(),
            )?,
            _ => return None,
        };
        let lease = pane.external_lease.clone();
        Some((endpoint, lease, binding.clone()))
    }

    /// Only those active files that are actually displayed can be used to browse the directory. Background files and other central tools cannot restore those targets that have become invalid.
    ///
    /// @author kongweiguang
    pub(super) fn active_file_browser_target(
        &self,
    ) -> Option<(FileEndpoint, Option<ExternalTargetLease>)> {
        if self.center_panel != CenterPanel::Editor {
            return None;
        }
        let tab_id = self
            .workspace_controller
            .as_ref()?
            .snapshot()
            .active_tab_id
            .as_ref()?;
        self.workspace_files.file_browser_target(tab_id)
    }

    /// The terminal and file workspace are explicitly divided. The content of files cannot be
    /// activated to become directory followers; both are frozen to their original sources. File
    /// entries only transmit the original file system and lease, without inferring implicit
    /// terminal capabilities from the absence of binding.
    ///
    /// @author kongweiguang
    pub(super) fn try_bind_files_from_active_terminal(&mut self, cx: &mut Context<Self>) {
        if !self.tab_tool_contents_are_current() {
            return;
        }
        let (endpoint, lease, binding, origin) = self
            .active_terminal_files_target()
            .map(|(endpoint, lease, binding)| {
                let origin = match &binding.owner {
                    SessionOwner::Ui { pane_id, .. } => {
                        Some(TransferOrigin::TerminalPane(pane_id.clone()))
                    }
                    _ => None,
                };
                (Some(endpoint), lease, Some(binding), origin)
            })
            .or_else(|| {
                let (endpoint, lease) = self.active_file_browser_target()?;
                let tab_id = self
                    .workspace_controller
                    .as_ref()?
                    .snapshot()
                    .active_tab_id
                    .clone()?;
                Some((
                    Some(endpoint),
                    lease,
                    None,
                    Some(TransferOrigin::WorkspaceFile(tab_id)),
                ))
            })
            .unwrap_or((None, None, None, None));
        let workspace_origins = match origin.as_ref() {
            Some(TransferOrigin::WorkspaceFile(id)) => {
                Some(self.workspace_files.host_transfer_origins(id))
            }
            _ => None,
        };
        if let Some(files) = self.sftp_panel.clone() {
            let right_browser_context = match origin.as_ref() {
                Some(TransferOrigin::WorkspaceFile(id)) => {
                    self.workspace_files.take_right_browser_context(id)
                }
                _ => None,
            };
            files.update(cx, move |files, cx| {
                files.set_transfer_origin(origin.clone(), cx);
                match (origin, endpoint) {
                    (Some(TransferOrigin::WorkspaceFile(workspace_id)), Some(endpoint)) => {
                        if let Some(snapshot) = right_browser_context
                            && !files.restore_file_browser_context(snapshot, cx)
                        {
                            // The target is already bound, loaded, or busy. When the snapshot is invalid, the target remains unchanged, and the old source state is not retried.
                            tracing::debug!("目标右栏已有状态或快照无效，丢弃本次浏览交接");
                        }
                        files.set_file_workspace_target(workspace_id, endpoint, lease, cx);
                        if let Some(origins) = workspace_origins {
                            files.set_transfer_query_scope(
                                kerminal_application::transfers::TransferQueryScope::origins(
                                    origins,
                                ),
                                cx,
                            );
                        }
                    }
                    (_, endpoint) => {
                        files.set_current_terminal_target(endpoint, lease, binding, cx)
                    }
                }
            });
        }
    }

    /// After successfully configuring the CAS, project the new settings and restore the explicit width of the target tool. Do not alter the rearranged restricted layout according to the user's intentions.
    ///
    /// @author kongweiguang
    pub(super) fn remap_tool_rail_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_tool_rail_active_tab();
        let settings = self.current_tool_rail_settings();
        let previous_tool = self.tool_rail_state.attached_tool();
        let layout = self.tool_rail_state.project(&settings);
        if previous_tool != layout.panels.attached {
            let next_default = layout
                .panels
                .attached
                .map(|next_tool| self.current_attached_default_width(next_tool));
            self.tool_rail_state
                .set_attached_tool(layout.panels.attached, next_default);
            self.prepare_attached_dock_width_restore(layout.panels.attached);
        }
        self.reconcile_snippets_host(window, cx);
        cx.notify();
    }

    /// Persist the explicit drag dimensions of the current tool as shared preferences on the right rail. The default value will be reset to the unified size when clearing old overrides.
    ///
    /// @author kongweiguang
    pub(super) fn record_user_attached_width(
        &mut self,
        tool: ToolRailToolId,
        width: gpui_kit::Pixels,
        cx: &mut Context<Self>,
    ) {
        let Some(content) = super::workbench::workbench_content_dimension(
            width,
            super::workbench::RESIZABLE_EDGE_GUTTER,
            130,
            1_360,
        ) else {
            return;
        };
        if self.right_dock_collapsed || !self.tool_rail_state.remember_user_resize(tool, width) {
            return;
        }

        self.workbench_layout_restore_generation =
            self.workbench_layout_restore_generation.wrapping_add(1);
        self.workbench_dock_restore_pending = false;
        self.workbench_dock_restore_width = None;
        if self.window_role == super::WindowRole::Primary {
            let mut layout = self.current_workbench_layout_intent();
            if self.tool_rail_state.attached_width(tool).is_some() {
                for shared_tool in [
                    ToolRailToolId::AgentLauncher,
                    ToolRailToolId::Sftp,
                    ToolRailToolId::Containers,
                    ToolRailToolId::Snippets,
                    ToolRailToolId::Tmux,
                    ToolRailToolId::Ports,
                    ToolRailToolId::System,
                    ToolRailToolId::Logs,
                ] {
                    layout.dock_panel_widths.insert(shared_tool, content);
                }
            } else {
                layout.dock_panel_widths.clear();
            }
            self.request_workbench_layout_intent(layout, cx);
        } else {
            self.secondary_workbench_layout_customized = true;
        }
        cx.notify();
    }

    /// All tools in the right rail share a default width, and changes in the agent's running state do not trigger any size adjustments.
    ///
    /// @author kongweiguang
    pub(super) fn current_attached_default_width(&self, _tool: ToolRailToolId) -> gpui_kit::Pixels {
        attached_dock_default_width(self.tool_rail_state.viewport_width())
    }

    /// Register the current tool target for the next frame, and increase the number of generations. This ensures that the expiration callbacks for resizing function properly when switching between frames occurs quickly.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_attached_dock_width_restore(&mut self, tool: Option<ToolRailToolId>) {
        self.workbench_layout_restore_generation =
            self.workbench_layout_restore_generation.wrapping_add(1);
        if let Some(tool) = tool {
            let default = self.current_attached_default_width(tool);
            self.workbench_dock_restore_width =
                Some(self.tool_rail_state.attached_width(tool).unwrap_or(default));
            self.workbench_dock_restore_pending = true;
        } else {
            self.workbench_dock_restore_width = None;
            self.workbench_dock_restore_pending = false;
        }
    }

    /// Determine the order and folding status of the tools used for event boundary recovery. This helps prevent the misuse of old tag slots before the next frame begins.
    ///
    /// @author kongweiguang
    pub(super) fn sync_tool_rail_active_tab(&mut self) {
        let (active_tab_id, live_tab_ids) = self
            .workspace_controller
            .as_ref()
            .map(|controller| {
                let snapshot = controller.snapshot();
                (
                    snapshot.active_tab_id.clone(),
                    snapshot
                        .terminal_tabs
                        .iter()
                        .map(|tab| tab.id().clone())
                        .collect::<Vec<TabId>>(),
                )
            })
            .unwrap_or_default();
        if let Some(collapsed) = self.tool_rail_state.activate_tab(
            active_tab_id,
            &live_tab_ids,
            self.right_dock_collapsed,
        ) {
            self.right_dock_collapsed = collapsed;
        }
    }

    /// The event boundary shares the same Rail layout and context with the render process, ensuring
    /// that the right-side panel does not continue using the targets of the previous pane in the
    /// first draw frame. Only the items visible to the host are calculated here; no instances are
    /// created, and no plugin callbacks are executed. The same result is reused during the render
    /// phase, and the original fallback mechanism is retained.
    ///
    /// @author kongweiguang
    fn project_tool_rail(&mut self, cx: &Context<Self>) -> (ToolRailLayout, ToolContext) {
        let settings = self.current_tool_rail_settings();
        self.sync_tool_rail_active_tab();
        let previous_tool = self.tool_rail_state.attached_tool();
        let mut layout = self.tool_rail_state.project(&settings);
        let plugin_context = self.plugin_tool_context(cx);
        for slot in [
            &mut layout.panels.attached,
            &mut layout.panels.left,
            &mut layout.panels.top,
            &mut layout.panels.bottom,
            &mut layout.panels.center,
        ] {
            // The slot projection comes from persistent preferences. When disabled, only the host
            // slots of this frame are cleared; the preferences themselves remain unchanged. Once
            // re-enabled, the same order/placement will take effect again.
            if slot.is_some_and(|tool| {
                !self.plugin_tools.is_applicable(tool, &plugin_context)
                    || !self.tool_rail_tool_enabled(tool)
            }) {
                *slot = None;
            }
        }
        if previous_tool != layout.panels.attached {
            let next_default = layout
                .panels
                .attached
                .map(|tool| self.current_attached_default_width(tool));
            self.tool_rail_state
                .set_attached_tool(layout.panels.attached, next_default);
            self.prepare_attached_dock_width_restore(layout.panels.attached);
        }
        (layout, plugin_context)
    }

    /// Only the tools that can be seen based on the submitted layout and context are used, so that
    /// the event boundaries and rendering can share them together. This prevents the creation of
    /// two separate mount collections in different places. `window_active` is also projected
    /// according to its actual state when the window is hidden. When displayed, the activation
    /// event of the window is resubmitted.
    ///
    /// @author kongweiguang
    fn projection_for_layout(
        &mut self,
        layout: &ToolRailLayout,
        plugin_context: &ToolContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolProjection {
        let window_active = window.is_window_active();
        #[cfg(feature = "right-rail-acceptance")]
        let window_active = window_active || self.right_rail_acceptance_active_override;

        let visible = [
            layout.panels.attached,
            layout.panels.left,
            layout.panels.top,
            layout.panels.bottom,
            layout.panels.center,
        ]
        .into_iter()
        .flatten()
        .filter(|tool| {
            self.plugin_tools.is_applicable(*tool, plugin_context)
                && self.tool_rail_tool_enabled(*tool)
                && super::workbench::tool_rail_panel_mounted(self, layout.panels, *tool, window, cx)
        })
        .collect();
        ToolProjection {
            context: plugin_context.clone(),
            visible,
            window_active,
        }
    }

    /// When the actual focus or tag is activated, the current entity in the tab is replaced during
    /// the event's security phase, and the complete tool projection is submitted. This ensures that
    /// new Logs/Operations/SFTP targets and plugin context/visibility take effect before the first
    /// frame of the window is rendered. The creation of plugin instances and context callbacks only
    /// occur during this event phase. The render process still only reads the submitted
    /// projections; replacing the old entities will invalidate the previous defers. The agent/tool
    /// entities are replaced before calculating the new projections. The tab-level drafts and
    /// bindings are retained, and no new targets are written into the old entities during the
    /// transition period.
    ///
    /// @author kongweiguang
    pub(super) fn sync_tool_projection_before_first_draw(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reconcile_agent_panel_for_tab(window, cx);
        self.reconcile_tab_tool_contents(window, cx);
        if !self.tab_tool_contents_are_current() {
            return;
        }
        let (layout, plugin_context) = self.project_tool_rail(cx);
        let projection = self.projection_for_layout(&layout, &plugin_context, window, cx);
        let ticket = self.plugin_tools.stage_projection(projection.clone());
        self.apply_tool_projection(ticket, projection, window, cx);
    }

    /// The toolbar reads the current tag projection; the host migration must have been completed by
    /// a navigation or layout event. Extension creation and lifecycle operations are only performed
    /// when the projection changes or is explicitly activated. The redrawing of the same projection
    /// only receives updates from the built-in view.
    ///
    /// @author kongweiguang
    pub(super) fn workbench_tool_panels(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WorkbenchToolPanels {
        let (layout, plugin_context) = self.project_tool_rail(cx);
        let theme = ThemeTokens::current(window, cx);
        let projection = self.projection_for_layout(&layout, &plugin_context, window, cx);
        let window_active = projection.window_active;
        // First-frame regression evidence captures the visible set only in test or native acceptance builds; production builds do not clone or check `contains` per tool.
        let test_visible_tools =
            cfg!(any(test, feature = "right-rail-acceptance")).then(|| projection.visible.clone());
        let ticket = self.plugin_tools.stage_projection(projection.clone());
        // If the values are the same, they still need to be submitted. The render might have just been saved for the same projection, but the corresponding action hasn’t been performed yet. Or, it could be that some built-in activities need to be updated as well.
        cx.defer_in(window, move |root, window, cx| {
            root.apply_tool_projection(ticket, projection, window, cx);
        });

        let mut renderers = WorkbenchToolPanelRenderers::default();
        for tool in self.plugin_tools.registered_tools() {
            let mounted = self
                .plugin_tools
                .view_for_mount(tool, &plugin_context, window_active);
            if cfg!(any(test, feature = "right-rail-acceptance"))
                && mounted.is_none()
                && test_visible_tools
                    .as_ref()
                    .is_some_and(|visible| visible.contains(&tool))
            {
                // It can be seen that the tool falls back to its placeholder state during rendering, indicating that the first frame does not capture the current window_active projection.
                self.plugin_tools.note_unavailable_fallback_render();
            }
            let renderer = mounted.map_or_else(
                || {
                    if matches!(tool, ToolRailToolId::Plugin(_)) {
                        self.render_plugin_tool_recovery(tool, theme, cx)
                    } else {
                        tool_unavailable_renderer(tool, theme)
                    }
                },
                |view| view.into_any_element(),
            );
            renderers.insert(tool, renderer);
        }

        WorkbenchToolPanels { layout, renderers }
    }

    /// The temporarily unavailable extension tools will explicitly retry at their original
    /// locations. Normal redraws do not require resource allocation, and do not change the docking
    /// layout. Owners that are currently being closed or waiting to be closed will continue to
    /// retry, and will not be recreated here.
    fn render_plugin_tool_recovery(
        &self,
        tool: ToolRailToolId,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let context = self.plugin_tool_context(cx);
        let can_retry = matches!(
            self.plugin_tools.phase(tool, &context),
            None | Some(crate::plugins::tools::ToolPhase::Open)
        );
        div()
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .p_4()
            .text_color(theme.muted)
            .child(crate::locale::text(
                "工具暂时不可用。",
                "The tool is temporarily unavailable.",
            ))
            .children(can_retry.then(|| {
                gpui_kit::component::button::Button::new(gpui_kit::SharedString::from(format!(
                    "retry-plugin-tool-{}",
                    tool.as_str()
                )))
                .label(crate::locale::text("重试", "Retry"))
                .on_click(cx.listener(move |root, _, window, cx| {
                    if !root.host_shutdown_requested
                        && !root.tool_panel_overlay_focus_is_blocked(window, cx)
                    {
                        if root.prepare_plugin_tool(tool, window, cx) {
                            // After the retry is successful, immediately submit a new generation of projections within the click event, to avoid drawing a frame first and then restoring the placeholder state.
                            root.sync_tool_projection_before_first_draw(window, cx);
                        }
                        cx.notify();
                    }
                }))
            }))
            .into_any_element()
    }

    /// Only the still valid mount tickets are applied; the plugin lifecycle is initiated only once
    /// per generation. Older generations will be rejected even if their projection values are the
    /// same. The built-in panel activities and target refreshes continue to be executed every
    /// frame, avoiding the mistake of assuming that “values remain unchanged” means no updates are
    /// needed for the host state.
    ///
    /// When retrieving the terminal snapshot, the plugin uses the same mount method as the gate. The plugin’s activity status only affects the plugin’s lifecycle.
    ///
    /// @author kongweiguang
    fn apply_tool_projection(
        &mut self,
        ticket: ProjectionTicket,
        projection: ToolProjection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.plugin_tools.projection_is_current(ticket) {
            return;
        }
        let needs_attempt = self.plugin_tools.projection_lifecycle_needs_attempt(ticket);
        let mut did_attempt = false;
        if needs_attempt {
            // Mark first, then call back: If the plugin callback triggers reentrancy synchronously, the same instance will not be marked or notified again.
            self.plugin_tools
                .mark_projection_lifecycle_attempted(ticket);
            did_attempt = true;
            for (tool, section) in [
                (ToolRailToolId::Containers, OperationsSection::Containers),
                (ToolRailToolId::Tmux, OperationsSection::Tmux),
                (ToolRailToolId::Ports, OperationsSection::PortForwards),
                (ToolRailToolId::System, OperationsSection::ServerInfo),
            ] {
                if projection.visible.contains(&tool) {
                    let _ = self.ensure_operations_panel(tool, section, window, cx);
                }
            }
            if projection.visible.contains(&ToolRailToolId::Sftp) {
                self.ensure_sftp_panel(window, cx);
            }
        }
        let previous_mounts = projection
            .visible
            .iter()
            .map(|tool| {
                self.plugin_tools
                    .view_for_mount(*tool, &projection.context, projection.window_active)
                    .map(|view| view.entity_id())
            })
            .collect::<Vec<_>>();
        let changed = self.refresh_builtin_tool_instances(&projection, window, cx);
        if did_attempt {
            for tool in &projection.visible {
                if matches!(tool, ToolRailToolId::Plugin(_))
                    && let Err(error) =
                        self.plugin_tools
                            .ensure(*tool, &projection.context, window, cx)
                {
                    self.status = Some(format!("工具 {} 无法打开：{error}", tool.as_str()).into());
                }
            }
        }
        // The current terminal directory in the SFTP panel changes with the OSC 7 snapshot of the
        // same session. However, ToolProjection only tracks the Tab/Host/Session identity. It is
        // necessary to recheck this information during each projection synchronization to avoid
        // being skipped by the needs_attempt gate.
        if projection.visible.contains(&ToolRailToolId::Sftp) {
            self.try_bind_files_from_active_terminal(cx);
        }
        self.refresh_operations_panel_targets(cx);
        self.sync_shared_panel_activity(&projection.visible, projection.window_active, window, cx);
        if did_attempt {
            // The callback may cause the projection to change synchronously; the old version cannot request visibility or snapshot of the agent anymore.
            if !self.plugin_tools.projection_is_current(ticket) {
                return;
            }
            match self.plugin_tools.sync_visibility(
                &projection.context,
                &projection.visible,
                projection.window_active,
                cx,
            ) {
                Ok(()) => {
                    // After the recovery is successful, the old failure notifications should be removed to prevent users from continuing to try to resolve issues related to expired statuses.
                    if self
                        .status
                        .as_ref()
                        .is_some_and(|status| status.to_string().contains("状态未确认"))
                    {
                        self.status = None;
                    }
                }
                Err(error) => {
                    // If the hiding fails, it will not create a visible host panel. Instead, a
                    // status prompt must be used to retain a recoverable entry point. For instances
                    // of the same type, the opportunity for reconfirmation after an explicit
                    // restart or new projection is still available.
                    let unconfirmed = self
                        .plugin_tools
                        .unconfirmed_tools()
                        .into_iter()
                        .map(|tool| tool.as_str().to_owned())
                        .collect::<Vec<_>>()
                        .join("、");
                    let subject = if unconfirmed.is_empty() {
                        "工具".to_owned()
                    } else {
                        format!("工具 {unconfirmed}")
                    };
                    self.status = Some(
                        format!("{subject}状态未确认：{error}；重新打开对应工具可重试").into(),
                    );
                }
            }
            self.request_agent_snapshot(cx);
        }
        let mounts_changed = projection
            .visible
            .iter()
            .map(|tool| {
                self.plugin_tools
                    .view_for_mount(*tool, &projection.context, projection.window_active)
                    .map(|view| view.entity_id())
            })
            .ne(previous_mounts);
        if did_attempt || changed || mounts_changed {
            cx.notify();
        }
    }

    /// The factory only borrows the retained entities of the current tag; when switching to a state
    /// that has not been submitted yet, the old tag handle is not bound to the new tag. The Agent
    /// service can exist independently; only the Agent view needs to verify its own tags. Other
    /// tools still use the workspace tags for projection.
    ///
    /// @author kongweiguang
    fn refresh_builtin_tool_instances(
        &mut self,
        projection: &ToolProjection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.tab_tool_contents_are_current()
            || self.tab_tool_contents_tab_id.as_ref() != projection.context.active_tab()
        {
            return false;
        }
        let operation = |tool| {
            self.tool_rail_operations_views
                .get(&tool)
                .cloned()
                .map(AnyView::from)
        };
        let entries: [(ToolRailToolId, ToolScope, Option<AnyView>); 8] = [
            (
                ToolRailToolId::AgentLauncher,
                ToolScope::Tab,
                self.agents_panel.clone().map(AnyView::from),
            ),
            (
                ToolRailToolId::Sftp,
                ToolScope::Tab,
                self.sftp_panel.clone().map(AnyView::from),
            ),
            (
                ToolRailToolId::Snippets,
                ToolScope::Tab,
                self.commands_view.clone().map(AnyView::from),
            ),
            (
                ToolRailToolId::Tmux,
                ToolScope::Tab,
                operation(ToolRailToolId::Tmux),
            ),
            (
                ToolRailToolId::Ports,
                ToolScope::Tab,
                operation(ToolRailToolId::Ports),
            ),
            (
                ToolRailToolId::System,
                ToolScope::Tab,
                operation(ToolRailToolId::System),
            ),
            (
                ToolRailToolId::Logs,
                ToolScope::Tab,
                self.logs_view.clone().map(AnyView::from),
            ),
            (
                ToolRailToolId::Containers,
                ToolScope::Window,
                operation(ToolRailToolId::Containers),
            ),
        ];
        let mut changed = false;
        for (tool, scope, view) in entries {
            if tool == ToolRailToolId::AgentLauncher
                && self.agent_panel_tab_id.as_ref() != projection.context.active_tab()
            {
                continue;
            }
            match self
                .plugin_tools
                .set_builtin_view(tool, scope, view, &projection.context)
            {
                Ok(updated) => changed |= updated,
                Err(error) => {
                    self.status = Some(format!("工具 {} 无法装配：{error}", tool.as_str()).into())
                }
            }
            if projection.visible.contains(&tool)
                && self.plugin_tools.phase(tool, &projection.context).is_none()
            {
                match self
                    .plugin_tools
                    .ensure(tool, &projection.context, window, cx)
                {
                    Ok(()) => changed = true,
                    Err(error) => {
                        self.status =
                            Some(format!("工具 {} 无法打开：{error}", tool.as_str()).into())
                    }
                }
            }
        }
        if changed
            && let Err(error) = self.plugin_tools.sync_visibility(
                &projection.context,
                &projection.visible,
                projection.window_active,
                cx,
            )
        {
            self.status = Some(format!("工具状态同步失败：{error}").into());
        }
        changed
    }

    /// When SFTP first appears, it defaults to a compact panel layout. This prevents the initial
    /// frame from using the same layout as the shared workspace. At the same time, it inherits the
    /// window memory’s preference for view mode, ensuring that switching between tabs does not
    /// always revert to the default list view.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_sftp_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sftp_panel.is_some() {
            return;
        }
        let panel = Self::new_files_panel(&self.services, cx);
        if let Some(panel) = panel.as_ref() {
            let density = super::preferences::current_interface_density(self);
            let preferred_view_mode = self.preferred_files_view_mode;
            panel.update(cx, |panel, cx| {
                panel.set_compact_layout(true, cx);
                panel.set_interface_density(density, cx);
                panel.set_file_view_mode(preferred_view_mode, cx);
            });
        }
        let subscriptions = panel
            .as_ref()
            .map(|panel| Self::subscribe_files_pane_events(panel, window, cx));
        self.sftp_panel = panel;
        self._sftp_panel_subscriptions = subscriptions;
    }

    /// Re-projection of the real host before navigation. Folding and narrow window drawers will not be mistaken for being displayed due to the old slots.
    ///
    /// @author kongweiguang
    pub(super) fn snippets_mounted_in_tool_rail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let settings = self.current_tool_rail_settings();
        let panels = self.tool_rail_state.project(&settings).panels;
        super::workbench::tool_rail_panel_mounted(
            self,
            panels,
            ToolRailToolId::Snippets,
            window,
            cx,
        )
    }

    /// When the central host has a segment, it closes the tool slot for the current tag, preventing the responsive layout from re-mounting the same entity.
    ///
    /// @author kongweiguang
    pub(super) fn release_snippets_tool_rail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_tool_rail_active_tab();
        let settings = self.current_tool_rail_settings();
        let before = self.tool_rail_state.project(&settings).panels;
        if !self
            .tool_rail_state
            .close(&settings, ToolRailToolId::Snippets)
        {
            return;
        }
        let after = self.tool_rail_state.project(&settings).panels;
        if before.attached != after.attached {
            let next_default = after
                .attached
                .map(|tool| self.current_attached_default_width(tool));
            self.tool_rail_state
                .set_attached_tool(after.attached, next_default);
            self.prepare_attached_dock_width_restore(after.attached);
        }
        if self.compact_tool_drawer_open
            && self.tool_rail_rendered_compact.1 == Some(ToolRailToolId::Snippets)
        {
            self.close_compact_drawer_for_center_navigation(window, cx);
        }
        cx.notify();
    }

    /// Check the host before drawing any changes to the window. Only update the underlying routing when the modal has focus.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_snippets_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_tool_rail_active_tab();
        if self.center_panel != CenterPanel::Commands || self.commands_view.is_none() {
            return;
        }
        let settings = self.current_tool_rail_settings();
        let panels = self.tool_rail_state.project(&settings).panels;
        if !contains_tool(panels, ToolRailToolId::Snippets) {
            return;
        }
        if !self.snippet_editor_modal_open
            && super::workbench::tool_rail_panel_mounted(
                self,
                panels,
                ToolRailToolId::Snippets,
                window,
                cx,
            )
        {
            self.restore_workspace_for_snippets_rail(window, cx);
        } else {
            self.release_snippets_tool_rail(window, cx);
        }
    }

    /// When explicitly migrating segments, the actual content associated with the current tags is restored. This prevents the same entity from being displayed in both the central section and the sidebars.
    ///
    /// @author kongweiguang
    pub(super) fn return_workspace_before_snippets_rail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.center_panel != CenterPanel::Commands {
            return true;
        }
        if self.connections_modal_is_active() {
            return false;
        }
        self.restore_workspace_for_snippets_rail(window, cx);
        self.center_panel != CenterPanel::Commands
    }

    /// When restoring underlying tags, no focus is requested; an empty workspace cannot also take away inputs from the setting or connection modal.
    ///
    /// @author kongweiguang
    fn restore_workspace_for_snippets_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_tab = self.workspace_controller.as_ref().and_then(|controller| {
            let snapshot = controller.snapshot();
            snapshot.active_tab_id.as_ref().and_then(|id| {
                snapshot
                    .terminal_tabs
                    .iter()
                    .any(|tab| tab.id() == id)
                    .then(|| id.clone())
            })
        });
        if let Some(tab_id) = active_tab {
            self.activate_workspace_tab_surface(&tab_id, false, window, cx);
        } else {
            self.center_panel = CenterPanel::Terminal;
            self.clear_pending_pane_focus();
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            self.focused_agent_terminal = false;
            self.set_reported_focus_session(None, cx);
            self.refresh_commands_session(cx);
            self.refresh_workspace_views(cx);
            self.request_visible_workspace_snapshots(cx);
            self.refresh_proxy_panel(cx);
            self.refresh_active_suggestion_context(cx);
            self.cancel_unfocused_pane_compositions(window, cx);
            cx.notify();
        }
    }

    /// Migrate entities with the current tag according to the actual source host, to avoid late
    /// clicks or changes in other pages due to upper-level modifications. The toolbar uses existing
    /// projections and drawer entries, while the central part utilizes existing routes. Finally,
    /// the focus is shared among all common navigations.
    ///
    /// @author kongweiguang
    pub(super) fn move_snippets_host(
        &mut self,
        target: SnippetHostMoveRequested,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        use kerminal_application::AppError;

        if !self.tab_tool_contents_are_current() {
            return Err(AppError::conflict("当前标签的片段视图尚未就绪"));
        }
        if self.commands_view.is_none() {
            return Err(AppError::not_found("命令片段服务尚未配置"));
        }
        if self.tool_panel_overlay_focus_is_blocked(window, cx) {
            return Err(AppError::conflict("请先完成当前操作再移动片段"));
        }
        self.sync_tool_rail_active_tab();
        match target {
            SnippetHostMoveRequested::ToolRail => {
                if self.center_panel != CenterPanel::Commands {
                    return Err(AppError::conflict("片段已不在工作区"));
                }
                if !self.return_workspace_before_snippets_rail(window, cx) {
                    return Err(AppError::conflict("无法恢复当前工作区"));
                }
                self.ensure_tool_panel_visible(ToolRailToolId::Snippets, window, cx);
                if self.tool_rail_rendered_compact.0 && !self.compact_tool_drawer_open {
                    self.show_compact_tool_panel(ToolRailToolId::Snippets, window, cx);
                }
                if self.center_panel == CenterPanel::Commands
                    || !self.snippets_mounted_in_tool_rail(window, cx)
                {
                    return Err(AppError::conflict("片段工具未能移动到工具栏"));
                }
            }
            SnippetHostMoveRequested::Center => {
                if self.center_panel == CenterPanel::Commands
                    || !self.snippets_mounted_in_tool_rail(window, cx)
                {
                    return Err(AppError::conflict("片段已不在工具栏"));
                }
                self.set_center_panel(CenterPanel::Commands, window, cx);
                if self.center_panel != CenterPanel::Commands {
                    return Err(AppError::conflict("片段页面未能移动到工作区"));
                }
            }
        }
        self.open_snippets_content(window, cx);
        let Some(commands) = self.commands_view.clone() else {
            return Err(AppError::not_found("命令片段服务尚未配置"));
        };
        if commands.update(cx, |commands, cx| commands.focus_snippets(window, cx))
            && let Some(search_focus) = window.focused(cx)
        {
            self.pending_tool_rail_placement_focus = None;
            self.clear_pending_pane_focus();
            let expected_focus =
                if target == SnippetHostMoveRequested::ToolRail && self.compact_tool_drawer_open {
                    self.compact_drawer_focus_handle.clone()
                } else {
                    self.focus_handle.clone()
                };
            window.focus(&expected_focus, cx);
            let intent = SnippetHostFocusIntent {
                target,
                commands,
                search_focus,
                expected_focus,
                navigation_generation: self.surface_navigation_generation,
                focus_generation: self.pane_focus_intent_generation,
            };
            // The first frame may still be from the old host; the actual rendered tree and the delayed assembled tool entities will be checked only after the next frame.
            cx.on_next_frame(window, move |root, window, cx| {
                root.complete_snippets_host_focus(intent, 4, false, window, cx);
            });
        }
        Ok(())
    }

    /// Wait for the target to actually enter the focus tree. Limit the number of frames used, and review the source data frame by frame, to avoid any late-stage modifications that could override the new operations.
    ///
    /// @author kongweiguang
    fn complete_snippets_host_focus(
        &mut self,
        intent: SnippetHostFocusIntent,
        remaining_frames: u8,
        rendered_new_host: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.window_handle() != self.window_handle
            || self.surface_navigation_generation != intent.navigation_generation
            || self.pane_focus_intent_generation != intent.focus_generation
            || window.focused(cx).as_ref() != Some(&intent.expected_focus)
            || self.commands_view.as_ref() != Some(&intent.commands)
            || !self.tab_tool_contents_are_current()
            || self.tool_panel_overlay_focus_is_blocked(window, cx)
            || window.has_active_dialog(cx)
        {
            return;
        }
        let target_is_current = match intent.target {
            SnippetHostMoveRequested::Center => self.center_panel == CenterPanel::Commands,
            SnippetHostMoveRequested::ToolRail => {
                self.center_panel != CenterPanel::Commands
                    && self.snippets_mounted_in_tool_rail(window, cx)
            }
        };
        if !target_is_current {
            return;
        }
        if rendered_new_host && self.focus_handle.contains(&intent.search_focus, window) {
            window.focus(&intent.search_focus, cx);
        } else if remaining_frames > 0 {
            cx.on_next_frame(window, move |root, window, cx| {
                root.complete_snippets_host_focus(intent, remaining_frames - 1, true, window, cx);
            });
        }
    }

    /// The regular segment navigation prioritizes reusing the actual host, to avoid the same command entities appearing in both the central panel and the toolbar at the same time.
    ///
    /// @author kongweiguang
    pub(super) fn open_snippets_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Tips for terminals, the command panel, and shortcut keys are all integrated here. When
        // commands are disabled, changes to the host or central page are rejected. The original
        // workspace remains unchanged, ensuring that plugins continue to be displayed in the
        // programmatic navigation even when disabled.
        if !self.commands_content_enabled() {
            return;
        }
        self.sync_tool_rail_active_tab();
        self.reconcile_tab_tool_contents(window, cx);
        self.reconcile_snippets_host(window, cx);
        let Some(commands) = self.commands_view.clone() else {
            self.status = Some(crate::locale::text(
                "命令片段服务尚未装配。",
                "The snippet editor is unavailable.",
            ));
            cx.notify();
            return;
        };
        let focus_blocked = self.tool_panel_overlay_focus_is_blocked(window, cx);
        if self.center_panel == CenterPanel::Commands {
            commands.update(cx, |commands, cx| {
                commands.select_snippets(cx);
                if !focus_blocked {
                    commands.focus_snippets(window, cx);
                }
            });
            return;
        }
        let mounted = self.snippets_mounted_in_tool_rail(window, cx);
        if !mounted {
            let settings = self.current_tool_rail_settings();
            let panels = self.tool_rail_state.project(&settings).panels;
            if contains_tool(panels, ToolRailToolId::Snippets) {
                self.ensure_tool_panel_visible(ToolRailToolId::Snippets, window, cx);
            } else {
                self.set_center_panel(CenterPanel::Commands, window, cx);
            }
        }
        self.cancel_visible_transfer_preparation(cx);
        self.cancel_file_sftp_selections(cx);
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        commands.update(cx, |commands, cx| {
            commands.select_snippets(cx);
            if !focus_blocked {
                commands.focus_snippets(window, cx);
            }
        });
        cx.notify();
    }

    /// The Context projection is updated whenever the workspace or Agent selection changes stabilistically, thereby avoiding the need to notify via set_projection at each frame.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_context_panel_projection(&mut self, cx: &mut Context<Self>) {
        let projection = self.context_workspace_projection_with_app(cx);
        let selected_agent = self.selected_agent_session_id.clone();
        if let Some(panel) = self.context_panel.clone() {
            panel.update(cx, move |panel, cx| {
                if panel.projection() != &projection {
                    panel.set_projection(projection, cx);
                }
                panel.set_selected_agent(selected_agent, cx);
            });
        }
    }

    /// When switching themes explicitly, the maintenance panel is refreshed to avoid triggering notifications for sub-panels with each rendering.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_tool_rail_panel_theme(&mut self, cx: &mut Context<Self>) {
        let theme_mode = self.theme_mode;
        let views = self
            .tool_rail_operations_views
            .values()
            .cloned()
            .chain(self.operations_view.iter().cloned())
            .collect::<Vec<_>>();
        for view in views {
            view.update(cx, |view, cx| view.set_theme_mode(theme_mode, cx));
        }
    }

    /// Create a tool view for the current tags as needed. The container and ports are initialized from the main panel. Please note that any changes only affect the currently selected entities.
    ///
    /// @author kongweiguang
    fn ensure_operations_panel(
        &mut self,
        tool: ToolRailToolId,
        section: OperationsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<OperationsView>> {
        if let Some(view) = self.tool_rail_operations_views.get(&tool).cloned() {
            return Some(view);
        }
        let operations = self.services.operations.clone()?;
        let executor = self.services.executor.clone();
        let initial_tool_target = self.tool_rail_operation_target();
        let (initial_container_context, initial_ports_container_target) =
            if tool == ToolRailToolId::Containers || tool == ToolRailToolId::Ports {
                let (context, ports_target) = self.current_container_panel_projection();
                (
                    Some(context),
                    (tool == ToolRailToolId::Ports)
                        .then_some(ports_target)
                        .flatten(),
                )
            } else {
                (None, None)
            };
        let proxy_panel = (tool == ToolRailToolId::Ports && operations.terminal_proxy().is_some())
            .then(|| {
                cx.new(|_| {
                    crate::features::operations::proxy_panel::ProxyApplicationPanel::new(
                        crate::features::operations::proxy_panel::ProxyPanelProjection::default(),
                    )
                })
            });
        let proxy_subscription = proxy_panel.as_ref().map(|panel| {
            cx.subscribe_in(panel, window, |root, source, event, _, cx| {
                root.handle_proxy_panel_event(source.clone(), event, cx);
            })
        });
        let view = cx.new(|_| {
            let view = OperationsView::new_panel(operations, executor, section);
            let view = match (
                tool,
                initial_container_context,
                initial_ports_container_target,
            ) {
                (ToolRailToolId::Containers, Some(context), _) => {
                    view.with_initial_container_panel_context(context)
                }
                (ToolRailToolId::Ports, _, Some(target)) => {
                    view.with_initial_ports_container_target(initial_tool_target, target)
                }
                _ => view.with_initial_tool_rail_target(initial_tool_target),
            };
            match proxy_panel.clone() {
                Some(panel) => view.with_proxy_panel(panel),
                None => view,
            }
        });
        let theme_mode = self.theme_mode;
        view.update(cx, |view, cx| view.set_theme_mode(theme_mode, cx));
        let subscription = cx.subscribe_in(&view, window, |root, source, event, window, cx| {
            let panes_before = root
                .workspace_runtime
                .panes()
                .map(|(pane_id, _)| pane_id.clone())
                .collect::<Vec<_>>();
            if let OperationsEvent::RootConfirmationChanged = event {
                let is_current = root
                    .tool_rail_operations_views
                    .values()
                    .any(|current| current.entity_id() == source.entity_id());
                if !is_current {
                    return;
                }
                let active = source.read(cx).root_confirmation_active();
                root.sync_operations_root_confirmation(source.clone(), active, window, cx);
            } else if let OperationsEvent::ContainerExecRequested { target, .. } = event {
                let target = target.clone();
                super::operations::handle_operations_event(root, event, source, window, cx);
                if let Some((pane_id, _)) =
                    root.workspace_runtime.panes().find(|(pane_id, pane)| {
                        !panes_before.contains(pane_id)
                            && pane.phase == RuntimePanePhase::RestorePending
                    })
                {
                    root.container_exec_refresh_targets.insert(
                        pane_id.clone(),
                        super::ContainerExecRefreshTarget {
                            operations: source.clone(),
                            host_id: target.host_id,
                            runtime: target.runtime,
                        },
                    );
                }
            } else {
                super::operations::handle_operations_event(root, event, source, window, cx);
            }
        });
        self.tool_rail_operations_views.insert(tool, view.clone());
        self._tool_rail_operations_subscriptions
            .insert(tool, subscription);
        if let (Some(panel), Some(subscription)) = (proxy_panel, proxy_subscription) {
            self.tool_rail_proxy_panels.insert(tool, panel);
            self._tool_rail_proxy_panel_subscriptions
                .insert(tool, subscription);
            self.refresh_proxy_panel(cx);
        }
        Some(view)
    }

    /// Containers use the precise session context. Ports only use it to indicate the container
    /// target and prevent the host from falling back to the previous state. The selection in the
    /// sidebar cannot override the target. The same-origin name, subtitle, and tmux current session
    /// are only used for display/quick operation contexts; they do not overwrite the bindings and
    /// drafts of the old tag tools.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_operations_panel_targets(&mut self, cx: &mut Context<Self>) {
        let tools_current = self.tab_tool_contents_are_current();
        let tmux_binding = super::operations::focused_tmux_quickref_binding(self);
        let tmux_attach_binding = super::operations::focused_tmux_attach_binding(self);
        let tmux_current_session_id = super::operations::focused_tmux_current_session_id(self);
        let tmux_current_session_name = super::operations::focused_tmux_current_session_name(self);
        let fixed_target = self.tool_rail_operation_target();
        let (container_context, ports_container_target) = self.current_container_panel_projection();
        let host_display_names = self
            .host_navigation
            .as_ref()
            .map(|navigation| navigation.read(cx).display_names())
            .unwrap_or_default();
        let host_subtitles = self
            .host_navigation
            .as_ref()
            .map(|navigation| navigation.read(cx).endpoint_subtitles())
            .unwrap_or_default();
        if let Some(view) = self.logs_view.clone() {
            view.update(cx, |view, cx| {
                view.set_host_display_names(host_display_names.clone(), cx);
            });
        }
        let views = self
            .tool_rail_operations_views
            .iter()
            .filter(|_| tools_current)
            .map(|(tool, view)| (view.clone(), Some(fixed_target.clone()), Some(*tool)))
            .chain(
                self.operations_view
                    .iter()
                    .cloned()
                    .map(|view| (view, None, None)),
            )
            .collect::<Vec<_>>();
        let selected_host_id = self.selected_host_id.clone();
        for (view, fixed_target, tool) in views {
            view.update(cx, |view, cx| {
                view.set_host_display_names(host_display_names.clone(), cx);
                view.set_host_subtitles(host_subtitles.clone(), cx);
                if tool == Some(ToolRailToolId::Containers) {
                    view.set_container_panel_context(container_context.clone(), cx);
                } else if let Some(target) = fixed_target {
                    if tool == Some(ToolRailToolId::Ports) {
                        view.set_tool_rail_target_with_container_target(
                            target,
                            ports_container_target.clone(),
                            cx,
                        );
                    } else {
                        view.set_tool_rail_target(target, cx);
                    }
                } else {
                    view.set_host_target(selected_host_id.clone(), cx);
                }
                view.set_tmux_quickref_binding(tmux_binding.clone(), cx);
                view.set_tmux_attach_binding(tmux_attach_binding.clone(), cx);
                view.set_tmux_current_session_id(tmux_current_session_id.clone(), cx);
                view.set_tmux_current_session_name(tmux_current_session_name.clone(), cx);
            });
        }
    }

    /// Synchronize the active status of the exclusive panels in the right rail; they maintain their panel layouts across all four hosts, while the central operation workspace still uses its complete layout independently.
    ///
    /// @author kongweiguang
    fn sync_shared_panel_activity(
        &mut self,
        visible_tools: &[ToolRailToolId],
        window_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(files_pane) = self.sftp_panel.clone() {
            let sftp_active = window_active && visible_tools.contains(&ToolRailToolId::Sftp);
            files_pane.update(cx, |files_pane, cx| {
                files_pane.set_compact_layout(true, cx);
                files_pane.set_active(sftp_active, cx);
            });
        }
        if !self.snippet_editor_modal_open
            && let Some(commands_view) = self.commands_view.clone()
        {
            let compact = visible_tools.contains(&ToolRailToolId::Snippets);
            commands_view.update(cx, |commands_view, cx| {
                commands_view.set_compact_layout(compact, window, cx);
            });
        }
        let operation_views = self
            .tool_rail_operations_views
            .iter()
            .map(|(tool, view)| (*tool, view.clone()))
            .collect::<Vec<_>>();
        for (tool, view) in operation_views {
            let active = window_active && visible_tools.contains(&tool);
            view.update(cx, |view, cx| {
                view.set_compact_layout(true, cx);
                view.set_active(active, cx);
            });
        }

        let context_active = window_active && visible_tools.contains(&ToolRailToolId::Context);
        if let Some(panel) = self.context_panel.clone() {
            panel.update(cx, |panel, cx| panel.set_active(context_active, cx));
        }

        let logs_active = window_active && visible_tools.contains(&ToolRailToolId::Logs);
        let current_target = self.current_logs_target(cx).map(|target| {
            let Some(controller) = self.workspace_controller.as_ref() else {
                return target;
            };
            let Some(pane_id) = controller.snapshot().focused_pane_id.as_ref() else {
                return target;
            };
            if self.workspace_runtime.pane(pane_id).is_none() {
                return target;
            }
            target.with_pane_detail(pane_id, self.workspace_pane_title(pane_id, cx).to_string())
        });
        let snippet_command_source = current_target.as_ref().and_then(|target| {
            let binding = target.binding();
            let tools = self.workspace_tools.get(&binding.session_id)?;
            let block = tools
                .read(cx)
                .latest_submitted_command_block(&binding.session_id, cx)?;
            Some(crate::features::commands::SnippetCommandBlockSource {
                binding: binding.clone(),
                block_id: block.id,
                session_generation: block.session_generation,
                capture_revision: block.capture_revision,
                command: block.command,
            })
        });
        let theme_mode = self.theme_mode;
        // The test build records are projected as targets; the cfg! constant branch ensures that production code uses normal statements and does not access this field.
        if cfg!(test) {
            self.projected_logs_target_for_test = current_target.clone();
        }
        if let Some(view) = self.logs_view.clone() {
            view.update(cx, |view, cx| {
                view.set_target(current_target.clone(), cx);
                view.set_theme_mode(theme_mode, cx);
                view.set_active(logs_active, cx);
            });
        }
        if let Some(view) = self.commands_view.clone() {
            let configuration_actions = self.services.commands_configuration_actions();
            view.update(cx, |view, cx| {
                view.set_snippet_history_target(current_target, cx);
                view.set_snippet_command_source(snippet_command_source, cx);
                view.set_configuration_actions(configuration_actions, cx);
            });
        }
    }

    /// The folded Attached host is not considered active; however, the unique panel entities in other slots can continue to function.
    ///
    /// @author kongweiguang
    fn tool_rail_panel_visible(&self, panels: ToolRailPanelSlots, tool: ToolRailToolId) -> bool {
        tool_rail_panel_is_visible(panels, self.right_dock_collapsed, tool)
    }

    /// The input focus of the Agent is only available when AgentLauncher is actually mounted and not folded by the right dock. The real projection will update the layout cache, so variable borrowing is retained.
    ///
    /// @author kongweiguang
    pub(super) fn agent_tool_panel_is_visible(&mut self) -> bool {
        let settings = self.current_tool_rail_settings();
        let panels = self.tool_rail_state.project(&settings).panels;
        self.tool_rail_panel_visible(panels, ToolRailToolId::AgentLauncher)
            && self
                .plugin_tools
                .projected_tool_visible(ToolRailToolId::AgentLauncher)
    }
}

/// The editor simply switches the central content to the file view mode. However, this does not mean that the current terminal pane is freed from its state. Other central pages do not retain this context.
///
/// @author kongweiguang
fn center_preserves_terminal_file_context(center: CenterPanel) -> bool {
    matches!(center, CenterPanel::Terminal | CenterPanel::Editor)
}

/// Only those SFTP endpoints that are both in running state and have their operations directed to the same SSH host are accepted. The SFTP endpoint is determined based on the closest working directory available.
///
/// @author kongweiguang
fn ssh_files_endpoint(
    target: &SessionTarget,
    persisted_target: Option<&WorkspaceTargetRef>,
    persisted_remote_host_id: Option<&HostId>,
    current_cwd: Option<&str>,
    cwd: Option<&str>,
) -> Option<FileEndpoint> {
    let SessionTarget::Ssh(ssh) = target else {
        return None;
    };
    let WorkspaceTargetRef::Ssh { host_id } = persisted_target? else {
        return None;
    };
    if host_id != &ssh.host_id
        || persisted_remote_host_id.is_some_and(|persisted| persisted != host_id)
    {
        return None;
    }
    let target_cwd = ssh
        .working_directory
        .as_deref()
        .and_then(|path| path.to_str());
    [current_cwd, cwd, target_cwd, Some(".")]
        .into_iter()
        .flatten()
        .find_map(|path| FileEndpoint::remote(host_id.clone(), path).ok())
}

/// Only accepts the local target of the current pane; the starting directory serves only as a one-time fallback option when there is no workspace CWD or Profile CWD.
///
/// @author kongweiguang
fn local_files_endpoint(
    target: &SessionTarget,
    persisted_target: Option<&WorkspaceTargetRef>,
    persisted_remote_host_id: Option<&HostId>,
    persisted_profile_id: Option<&str>,
    current_cwd: Option<&str>,
    cwd: Option<&str>,
    initial_file_endpoint: Option<&FileEndpoint>,
) -> Option<FileEndpoint> {
    let SessionTarget::Local(local) = target else {
        return None;
    };
    let WorkspaceTargetRef::Local { profile_id } = persisted_target? else {
        return None;
    };
    if persisted_remote_host_id.is_some()
        || profile_id
            .as_deref()
            .zip(persisted_profile_id)
            .is_some_and(|(target_profile, pane_profile)| target_profile != pane_profile)
    {
        return None;
    }

    let persisted_directory = [current_cwd, cwd]
        .into_iter()
        .flatten()
        .find(|path| !path.is_empty())
        .map(PathBuf::from);
    let configured_directory = match initial_file_endpoint {
        Some(FileEndpoint::Local { path }) => Some(path.clone()),
        Some(FileEndpoint::Remote { .. } | FileEndpoint::Container { .. }) | None => None,
    };
    persisted_directory
        .or_else(|| local.working_directory.clone())
        .or(configured_directory)
        .map(|path| FileEndpoint::Local { path })
}

/// Do not consider the session binding from the background or another tab/pane as the active UI terminal.
///
/// @author kongweiguang
fn ui_binding_matches_pane(
    binding: &UiSessionBinding,
    session_id: &kerminal_domain::identity::SessionId,
    tab_id: &kerminal_domain::identity::TabId,
    pane_id: &kerminal_domain::identity::PaneId,
) -> bool {
    binding.session_id == *session_id
        && binding.owner
            == (SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            })
}

/// Compare the independent Tools slot with the entity identities that will be mounted repeatedly in the main Commands/Files route.
///
/// @author kongweiguang
fn panels_has_tool(panels: ToolRailPanelSlots, tool: ToolRailToolId) -> bool {
    panels.attached == Some(tool)
        || panels.left == Some(tool)
        || panels.top == Some(tool)
        || panels.bottom == Some(tool)
        || panels.center == Some(tool)
}

/// Use the current projection to check whether it is already open. This helps prevent the need to save a separate version of the visible state.
///
/// @author kongweiguang
fn contains_tool(panels: ToolRailPanelSlots, tool: ToolRailToolId) -> bool {
    panels_has_tool(panels, tool)
}

/// Only the actually mounted and unfolded slots are marked as visible, so that polling and reading tasks can follow the host’s lifecycle.
///
/// @author kongweiguang
fn tool_rail_panel_is_visible(
    panels: ToolRailPanelSlots,
    right_dock_collapsed: bool,
    tool: ToolRailToolId,
) -> bool {
    if panels.attached == Some(tool) {
        return !right_dock_collapsed;
    }
    panels.left == Some(tool)
        || panels.top == Some(tool)
        || panels.bottom == Some(tool)
        || panels.center == Some(tool)
}

/// The temporary focus handle reused by compact is only available for normal centered hosts. Compact_width necessarily implies compact_panels, and two drawers cannot coexist at the same time.
///
/// @author kongweiguang
pub(super) fn expanded_center_tool_panel(
    panels: ToolRailPanelSlots,
    compact_panels: bool,
) -> Option<ToolRailToolId> {
    if compact_panels { None } else { panels.center }
}

/// The focus is only moved when the Center tool is explicitly opened or replaced for the first time. Closing, normal repainting, and other adjustments to the docking position do not affect the control that is currently being edited.
///
/// @author kongweiguang
fn center_tool_panel_focus_on_open(
    before: ToolRailPanelSlots,
    after: ToolRailPanelSlots,
    tool: ToolRailToolId,
    focus_blocked: bool,
) -> bool {
    !focus_blocked && after.center == Some(tool) && before.center != after.center
}

/// The successful acknowledgment allows only one original source transfer. Subsequent navigation/physical focus, higher modality, replacement of owner, or unmounted hosts are all rejected.
///
/// @author kongweiguang
fn center_tool_placement_focus_is_current(
    requested_generation: u64,
    current_generation: u64,
    focus_unchanged: bool,
    center_owner_matches: bool,
    center_host_mounted: bool,
    focus_blocked: bool,
) -> bool {
    requested_generation == current_generation
        && focus_unchanged
        && center_owner_matches
        && center_host_mounted
        && !focus_blocked
}

/// The host and tools share the same handle, so it is necessary to verify both the actual compact
/// projection and the mutually exclusive opening identities. The callback of the old tool does not
/// transfer ownership to the new owner. "None" refers to a fixed host identity, not "any tool".
/// Menus, modal states, and blurs continue to use Root's existing fence.
///
/// @author kongweiguang
fn compact_drawer_escape_is_current(
    key: &str,
    rendered_tool: Option<ToolRailToolId>,
    compact_projection: (bool, Option<ToolRailToolId>),
    drawers_open: (bool, bool),
    focus_in_surface: bool,
    focus_blocked: bool,
) -> bool {
    key.eq_ignore_ascii_case("escape")
        && focus_in_surface
        && compact_drawer_close_is_current(
            rendered_tool,
            compact_projection,
            drawers_open,
            focus_blocked,
        )
}

/// Click X/ Mask does not require the old focus to remain in the text, but it must be a real compact version of the host at that frame. The upper menu and confirmation continue to have input.
///
/// @author kongweiguang
fn compact_drawer_close_is_current(
    rendered_tool: Option<ToolRailToolId>,
    compact_projection: (bool, Option<ToolRailToolId>),
    drawers_open: (bool, bool),
    focus_blocked: bool,
) -> bool {
    if !compact_projection.0 || focus_blocked {
        return false;
    }
    match rendered_tool {
        Some(tool) => drawers_open == (false, true) && compact_projection.1 == Some(tool),
        None => drawers_open == (true, false),
    }
}

/// Explicitly centering the operation only accepts those tools that are still mounted. The old wide window callback cannot be disabled for shared business entities that have been converted to compact mode.
///
/// @author kongweiguang
fn center_tool_panel_close_is_current(
    rendered_tool: ToolRailToolId,
    panels: ToolRailPanelSlots,
    compact_panels: bool,
    focus_blocked: bool,
) -> bool {
    expanded_center_tool_panel(panels, compact_panels) == Some(rendered_tool) && !focus_blocked
}

/// Only the original host that is actually centered and still has a physical focus can be closed. Repeated Escape, old tool callbacks, or higher-level inputs from the owner will not be transferred to the target.
///
/// @author kongweiguang
fn center_tool_panel_escape_target(
    key: &str,
    rendered_tool: ToolRailToolId,
    panels: ToolRailPanelSlots,
    focus_in_surface: bool,
    focus_blocked: bool,
) -> Option<ToolRailToolId> {
    (key.eq_ignore_ascii_case("escape")
        && panels.center == Some(rendered_tool)
        && focus_in_surface
        && !focus_blocked)
        .then_some(rendered_tool)
}

/// The Docked Escape must originate from the visible original host; container folding, compact conversion, menu/modal interactions, and tool replacements do not support old callbacks.
///
/// @author kongweiguang
fn docked_tool_panel_escape_target(
    key: &str,
    rendered_tool: ToolRailToolId,
    placement: ToolRailPanelPlacement,
    panels: ToolRailPanelSlots,
    compact_panels: bool,
    attached_dock_collapsed: bool,
    focus_blocked: bool,
) -> Option<ToolRailToolId> {
    let current_owner = match placement {
        ToolRailPanelPlacement::Attached => panels.attached,
        ToolRailPanelPlacement::Left => panels.left,
        ToolRailPanelPlacement::Top => panels.top,
        ToolRailPanelPlacement::Bottom => panels.bottom,
        ToolRailPanelPlacement::Center => panels.center,
    };
    let placement_is_docked = matches!(
        placement,
        ToolRailPanelPlacement::Attached
            | ToolRailPanelPlacement::Left
            | ToolRailPanelPlacement::Top
            | ToolRailPanelPlacement::Bottom
    );
    (key.eq_ignore_ascii_case("escape")
        && placement_is_docked
        && !compact_panels
        && !(placement == ToolRailPanelPlacement::Attached && attached_dock_collapsed)
        && current_owner == Some(rendered_tool)
        && !focus_blocked)
        .then_some(rendered_tool)
}

/// The unavailable renderers cannot indicate which services are missing. Therefore, lists that contain no items will not be displayed as “successful”.
///
/// @author kongweiguang
fn unavailable_panel(
    id: &'static str,
    zh_message: &'static str,
    en_message: &'static str,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .id(id)
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .text_size(px(12.))
        .text_color(theme.muted)
        .child(crate::locale::text(zh_message, en_message))
        .into_any_element()
}

/// When tools lack real-world examples, they retain their original diagnostic indicators. The selection of views is always handled by the registered factories.
///
/// @author kongweiguang
fn tool_unavailable_renderer(tool: ToolRailToolId, theme: ThemeTokens) -> AnyElement {
    let (id, zh, en) = match tool {
        ToolRailToolId::AgentLauncher => (
            "tool-agent-launcher-unavailable",
            "Agent 服务尚未装配。",
            "The Agent service is unavailable.",
        ),
        ToolRailToolId::Sftp => (
            "tool-sftp-unavailable",
            "文件与传输服务尚未装配。",
            "File and transfer services are unavailable.",
        ),
        ToolRailToolId::Snippets => (
            "tool-snippets-unavailable",
            "命令服务尚未装配。",
            "Command services are unavailable.",
        ),
        ToolRailToolId::Logs => (
            "tool-logs-unavailable",
            "命令历史服务尚未装配。",
            "Command history is unavailable.",
        ),
        ToolRailToolId::Containers
        | ToolRailToolId::Tmux
        | ToolRailToolId::Ports
        | ToolRailToolId::System => (
            operations_unavailable_id(tool),
            "运维服务尚未装配。",
            "Operations services are unavailable.",
        ),
        _ => (
            "tool-plugin-unavailable",
            "工具尚未就绪，请重新打开。",
            "The tool is unavailable. Try opening it again.",
        ),
    };
    unavailable_panel(id, zh, en, theme)
}

/// The control IDs of the fixed Ops renderers are mapped to their corresponding ToolIds, which facilitates easier verification and debugging during the native UI acceptance process.
///
/// @author kongweiguang
fn operations_unavailable_id(tool: ToolRailToolId) -> &'static str {
    match tool {
        ToolRailToolId::Containers => "tool-containers-unavailable",
        ToolRailToolId::Tmux => "tool-tmux-unavailable",
        ToolRailToolId::Ports => "tool-ports-unavailable",
        ToolRailToolId::System => "tool-system-unavailable",
        _ => "tool-operations-unavailable",
    }
}

#[cfg(test)]
#[path = "../../tests/unit/rdp_right_rail.rs"]
mod rdp_right_rail_tests;

#[cfg(test)]
#[path = "../../tests/unit/root_tool_panels.rs"]
mod tests;

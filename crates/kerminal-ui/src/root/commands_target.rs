//! In the Command/Log panel, find the “Activity Target Resolution” section. Then, open the “Context Links” tab. There, you will find the routing module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// Parse sessions based on the controller’s active tab and focused panel, avoiding reliance on outdated tag lists.
    pub(super) fn active_session_id(&self) -> Option<SessionId> {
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
            .filter(|pane_id| layout.contains_pane(pane_id))
            .cloned()
            .or_else(|| layout.pane_ids().into_iter().next())?;
        self.workspace_runtime.session_for_pane(&pane_id).cloned()
    }

    /// The keyboard signals are only sent to agents or central workspaces that have been explicitly selected as focus targets. Switching between panels does not automatically change the target.
    pub(super) fn focused_terminal_session_id(&self) -> Option<SessionId> {
        if self.focused_agent_terminal {
            return self.agent_terminal_session_id.clone();
        }
        (self.center_panel == CenterPanel::Terminal)
            .then(|| self.active_session_id())
            .flatten()
    }

    /// Only the complete UI bindings that have been installed in the Active State panel are exposed to the command panel. Additionally, the names of these bindings are displayed together with their corresponding identifiers.
    ///
    /// When the active pane is not yet ready, has been disconnected, or lacks input handlers that
    /// have been verified through the terminal context, the target will be cleared. Sessions are
    /// not inferred from the sidebar or Agent targets. The old drafts are not refreshed before the
    /// tag changes, and tracking of bindings and names continues within the same tag.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_commands_session(&mut self, cx: &mut Context<Self>) {
        // The Controller decides when to switch, and the rendering process occurs afterward. During the transition period, no new targets should be written into the old tags’ draft entities.
        if !self.tab_tool_contents_are_current() {
            return;
        }
        let (binding, presentation) = self.current_commands_target(cx);
        let session_id = binding.as_ref().map(|binding| binding.session_id.clone());
        if let Some(commands) = self.commands_view.as_ref() {
            commands.update(cx, |view, cx| {
                view.set_session(session_id, cx);
                view.set_session_binding(binding, cx);
                view.set_target_presentation(presentation, cx);
            });
        }
    }

    /// The renaming of the workspace tab only recalculates the names of entities with the same label. Switching between frames does not contaminate the old drafts that have not yet been replaced.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_commands_target_presentation(&self, cx: &mut Context<Self>) {
        if !self.tab_tool_contents_are_current() {
            return;
        }
        let (_, presentation) = self.current_commands_target(cx);
        if let Some(commands) = self.commands_view.as_ref() {
            commands.update(cx, |view, cx| {
                view.set_target_presentation(presentation, cx);
            });
        }
    }

    /// A snapshot simultaneously processes active bindings and displays tags, ensuring that tags and actual sessions originate from different panes.
    ///
    /// @author kongweiguang
    pub(super) fn current_commands_target(
        &self,
        cx: &Context<Self>,
    ) -> (
        Option<UiSessionBinding>,
        Option<crate::features::commands::CommandsTargetPresentation>,
    ) {
        let Some(controller) = self.workspace_controller.as_ref() else {
            return (None, None);
        };
        let snapshot = controller.snapshot();
        let binding = Self::resolve_active_commands_binding(
            snapshot,
            &self.workspace_runtime,
            |session_id| {
                self.pane_input_handlers
                    .get(session_id)
                    .map(|registration| &registration.binding)
            },
        );
        let presentation = binding.as_ref().and_then(|binding| {
            Self::resolve_commands_target_presentation(binding, snapshot, |pane_id| {
                self.workspace_pane_title(pane_id, cx).to_string()
            })
        });
        (binding, presentation)
    }

    /// Parse the unique available UI pane based on the active workspace snapshot; handler binding is the authoritative source of generation.
    ///
    /// Reuses the matching constraints for pane/tab/owner based on command logs, but does not read
    /// the status of the target host or focused components. This ensures that UI actions such as
    /// opening tool panels and moving window focus do not implicitly switch sessions.
    ///
    /// @author kongweiguang
    pub(super) fn resolve_active_commands_binding<'a>(
        snapshot: &kerminal_application::workspace::WorkspaceSessionSnapshot,
        runtime: &WorkspaceRuntime,
        mut binding_for_session: impl FnMut(&SessionId) -> Option<&'a UiSessionBinding>,
    ) -> Option<UiSessionBinding> {
        let tab_id = snapshot.active_tab_id.as_ref()?;
        let tab = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?;
        let layout = tab.terminal_layout()?;
        let pane_id = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|pane_id| layout.contains_pane(pane_id))
            .cloned()
            .or_else(|| layout.pane_ids().into_iter().next())?;
        let pane = runtime.pane(&pane_id)?;
        if pane.tab_id != *tab_id || pane.phase != RuntimePanePhase::Ready {
            return None;
        }
        let session_id = pane.session_id.as_ref()?;
        let binding = binding_for_session(session_id)?;
        if binding.session_id != *session_id
            || binding.owner
                != (SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id,
                })
        {
            return None;
        }
        Some(binding.clone())
    }

    /// The target tags are derived from the trusted UI projections within the same tab or pane. If any of these elements is missing, no identities will be created.
    ///
    /// @author kongweiguang
    pub(super) fn resolve_commands_target_presentation(
        binding: &UiSessionBinding,
        snapshot: &WorkspaceSessionSnapshot,
        mut pane_label_for: impl FnMut(&PaneId) -> String,
    ) -> Option<crate::features::commands::CommandsTargetPresentation> {
        let SessionOwner::Ui { tab_id, pane_id } = &binding.owner else {
            return None;
        };
        if snapshot.active_tab_id.as_ref() != Some(tab_id) {
            return None;
        }
        let tab = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?;
        if !tab
            .terminal_layout()
            .is_some_and(|layout| layout.contains_pane(pane_id))
        {
            return None;
        }
        let label = merge_commands_target_labels(tab.title(), &pane_label_for(pane_id))?;
        Some(crate::features::commands::CommandsTargetPresentation {
            binding: binding.clone(),
            label,
        })
    }

    /// The history only reflects the verified bindings that are currently in focus. When the focus is lost, it displays an empty state, and it is not possible to guess which pane or sidebar host is the first one.
    ///
    /// @author kongweiguang
    pub(super) fn current_logs_target(
        &self,
        _cx: &Context<Self>,
    ) -> Option<crate::features::commands::LogsTarget> {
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
        let registration = self.pane_input_handlers.get(session_id)?;
        let binding = registration.binding.clone();
        if binding.session_id != *session_id
            || binding.owner
                != (SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                })
        {
            return None;
        }
        let target = pane.target.as_ref()?;
        let trusted_host = match (target, pane.persisted.target.as_ref()) {
            (SessionTarget::Ssh(ssh), Some(WorkspaceTargetRef::Ssh { host_id }))
                if host_id == &ssh.host_id
                    && pane
                        .persisted
                        .remote_host_id
                        .as_ref()
                        .is_none_or(|persisted_host| persisted_host == host_id) =>
            {
                None
            }
            (SessionTarget::Telnet(_), Some(WorkspaceTargetRef::Telnet { host_id }))
                if pane
                    .persisted
                    .remote_host_id
                    .as_ref()
                    .is_none_or(|persisted_host| persisted_host == host_id) =>
            {
                Some(host_id.clone())
            }
            (SessionTarget::Serial(_), Some(WorkspaceTargetRef::Serial { host_id }))
                if pane
                    .persisted
                    .remote_host_id
                    .as_ref()
                    .is_none_or(|persisted_host| persisted_host == host_id) =>
            {
                Some(host_id.clone())
            }
            (SessionTarget::Local(_), Some(WorkspaceTargetRef::Local { .. }))
            | (SessionTarget::Container(_), Some(WorkspaceTargetRef::DockerContainer { .. })) => {
                None
            }
            _ => return None,
        };
        crate::features::commands::LogsTarget::from_ui_target(binding, target, trusted_host)
    }

    /// The context navigation uses existing business entries; links should be reviewed separately for pane, generation, viewport, and security URLs. Expired targets are rejected.
    pub(super) fn handle_context_panel_event(
        &mut self,
        event: crate::features::context::ContextPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::features::context::{ContextNavigationTarget, ContextPanelEvent};

        match event {
            ContextPanelEvent::OpenLink {
                identity,
                candidate_id,
            } => self.open_context_terminal_link(&identity, candidate_id, cx),
            ContextPanelEvent::Navigate(target) => match target {
                ContextNavigationTarget::Host(host_id) => {
                    self.reveal_host_in_navigation(&host_id, cx);
                    self.refresh_context_panel_projection(cx);
                }
                ContextNavigationTarget::Tab(tab_id) => {
                    self.activate_workspace_tab(&tab_id, window, cx);
                }
                ContextNavigationTarget::Pane(pane_id) => {
                    let Some(tab_id) = self
                        .workspace_runtime
                        .pane(&pane_id)
                        .map(|pane| pane.tab_id.clone())
                    else {
                        return;
                    };
                    self.activate_workspace_tab(&tab_id, window, cx);
                    self.focus_workspace_pane(tab_id, pane_id, window, cx);
                }
                ContextNavigationTarget::Agent(agent_session_id) => {
                    if let Some(panel) = self.agents_panel.clone() {
                        panel.update(cx, |panel, cx| {
                            let _ = panel.select_existing_agent(agent_session_id, cx);
                        });
                    } else {
                        self.status = Some(crate::locale::text(
                            "Agent 面板当前不可用，无法打开此会话。",
                            "The Agent panel is unavailable, so this session cannot be opened.",
                        ));
                        cx.notify();
                    }
                }
            },
        }
    }

    /// Only the cache candidates for the current panel will be kept active in the terminal center. Events that occur after the center switches will become invalid immediately.
    ///
    /// @author kongweiguang
    pub(super) fn open_context_terminal_link(
        &self,
        identity: &TerminalLinkSnapshotIdentity,
        candidate_id: TerminalLinkCandidateId,
        cx: &mut Context<Self>,
    ) {
        if self.center_panel != CenterPanel::Terminal {
            return;
        }
        let Some(controller) = self.workspace_controller.as_ref() else {
            return;
        };
        let controller_snapshot = controller.snapshot();
        let Some(tab_id) = controller_snapshot.active_tab_id.as_ref() else {
            return;
        };
        let Some(tab) = controller_snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
        else {
            return;
        };
        let Some(layout) = tab.terminal_layout() else {
            return;
        };
        let Some(pane_id) = controller_snapshot
            .focused_pane_id
            .as_ref()
            .filter(|focused| layout.contains_pane(focused))
            .cloned()
            .or_else(|| layout.pane_ids().into_iter().next())
        else {
            return;
        };
        let expected_owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        if identity.binding.owner != expected_owner {
            return;
        }

        let Some(runtime_pane) = self.workspace_runtime.pane(&pane_id) else {
            return;
        };
        let Some(runtime_snapshot) = runtime_pane.snapshot.as_ref() else {
            return;
        };
        if runtime_pane.tab_id != *tab_id
            || runtime_pane.phase != RuntimePanePhase::Ready
            || runtime_pane.session_id.as_ref() != Some(&identity.binding.session_id)
            || runtime_snapshot.session_id != identity.binding.session_id
        {
            return;
        }
        let Some(registration) = self.pane_input_handlers.get(&identity.binding.session_id) else {
            return;
        };
        if registration.binding != identity.binding {
            return;
        }
        let current_identity = TerminalLinkSnapshotIdentity {
            binding: registration.binding.clone(),
            revision: runtime_snapshot.revision,
            scrollback_offset: runtime_snapshot.scrollback_offset,
            size: runtime_snapshot.size,
        };
        if &current_identity != identity {
            return;
        }
        let Some(raw_link) = self
            .terminal_link_discovery_caches
            .get(&pane_id)
            .and_then(|cache| cache.resolve(identity, candidate_id))
        else {
            return;
        };
        let Ok(link) = crate::features::terminal_tools::validate_terminal_link(raw_link.as_str())
        else {
            return;
        };
        cx.open_url(link.as_str());
    }

    /// It allows the context to display the results of the last scan, even if those results are no longer valid. However, when clicking on these results, a full identity verification must still be performed.
    ///
    /// @author kongweiguang
    pub(super) fn terminal_link_snapshot_for_context(
        &self,
        pane_id: &PaneId,
    ) -> Option<Arc<TerminalLinkSnapshot>> {
        self.terminal_link_discovery_caches
            .get(pane_id)?
            .snapshot()
            .cloned()
    }
}

/// Two-level real names are prioritized for retention. Only tags that are exactly identical will be merged together, ensuring that no duplicate names appear in the target rows on the right side.
///
/// @author kongweiguang
fn merge_commands_target_labels(tab_title: &str, pane_title: &str) -> Option<String> {
    let tab_title = tab_title.trim();
    let pane_title = pane_title.trim();
    match (tab_title.is_empty(), pane_title.is_empty()) {
        (true, true) => None,
        (true, false) => Some(pane_title.to_owned()),
        (false, true) => Some(tab_title.to_owned()),
        (false, false) if tab_title == pane_title => Some(tab_title.to_owned()),
        (false, false) => Some(format!("{tab_title} · {pane_title}")),
    }
}

//! Hidden-window observations for host selection and terminal creation workflows.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::Context;
use kerminal_application::workspace::WorkspaceTargetRef;
use kerminal_domain::{
    agents::AgentTargetBinding,
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::SessionTarget,
};

use crate::features::workspace_controller::{
    WorkspacePersistenceState, WorkspaceResourceOperation,
};

use super::{CenterPanel, RootView, workspace_runtime::RuntimePanePhase};

impl RootView {
    /// Drive controls only after host, profile and workspace snapshots are all ready, so acceptance clicks never land on intermediate loading states.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_ready(&self, host_id: &HostId, cx: &Context<Self>) -> bool {
        !self.workspace_load_pending
            && self.settings_snapshot.is_some()
            && self.workspace_controller.is_some()
            && self.host_navigation.as_ref().is_some_and(|navigation| {
                let navigation = navigation.read(cx);
                navigation.display_name_for(host_id).is_some()
                    && navigation.display_default_profile_name().is_some()
            })
    }

    /// Also verify the directory selection and terminal center are not replaced, avoiding a stealthy navigation to details on single-click selection.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_host_selected(
        &self,
        host_id: &HostId,
        _cx: &Context<Self>,
    ) -> bool {
        self.center_panel == CenterPanel::Terminal
            && self.selected_host_id.as_ref() == Some(host_id)
    }

    /// Expose modal occlusion state so hidden-window acceptance can distinguish event-selection success from center content replaced by a modal.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_connections_modal_open(&self) -> bool {
        self.connections_modal_open
    }

    /// Check whether the center details entity is mounted, avoiding misdiagnosing a missing service as an invisible details selector.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_connections_panel_present(&self) -> bool {
        self.connections_panel.is_some()
    }

    /// A local-directory single click clears the remote selection but keeps the central terminal and its session.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_local_profile_selected(&self) -> bool {
        self.center_panel == CenterPanel::Terminal && self.selected_host_id.is_none()
    }

    /// Copy the current candidate binding as a stable observation, verifying host and profile navigation does not rebind the active Agent target.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_agent_target_key(&self) -> Option<AgentTargetBinding> {
        self.agent_target_candidate
            .0
            .as_ref()
            .map(|candidate| candidate.binding.clone())
    }

    /// Observe creation gate, request ownership and visibility together, avoiding misreading a not-yet-started request as already rolled back.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_terminal_creation_state(&self) -> (bool, bool, Option<String>) {
        (
            self.is_creating_session,
            self.pending_terminal_creation_owner.is_some(),
            self.status.as_ref().map(ToString::to_string),
        )
    }

    /// Expose only the admission gate's state label and resource operation identity, so acceptance logs never contain workspace snapshots or connection contents.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_workspace_admission_state(
        &self,
    ) -> (&'static str, Option<(&'static str, String)>) {
        let Some(controller) = self.workspace_controller.as_ref() else {
            return ("Unavailable", None);
        };
        let persistence = match controller.persistence_state() {
            WorkspacePersistenceState::Clean => "Clean",
            WorkspacePersistenceState::Dirty => "Dirty",
            WorkspacePersistenceState::Saving { .. } => "Saving",
            WorkspacePersistenceState::Conflict { .. } => "Conflict",
            WorkspacePersistenceState::OutcomeUnknown { .. } => "OutcomeUnknown",
            WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. } => {
                "ReadbackConfirmedUncommitted"
            }
            WorkspacePersistenceState::Failed => "Failed",
        };
        let pending_resource = controller.pending_resource_operation().map(|operation| {
            let kind = match operation {
                WorkspaceResourceOperation::CreatePane { .. } => "CreatePane",
                WorkspaceResourceOperation::ClosePane { .. } => "ClosePane",
                WorkspaceResourceOperation::CloseTab { .. } => "CloseTab",
            };
            (kind, operation.operation_id().to_owned())
        });
        (persistence, pending_resource)
    }

    /// Project local panes only and dedupe by stable ID, so desktop acceptance can distinguish standalone Tab, Session and failure states.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_local_state(&self) -> (usize, usize, Vec<String>, Vec<String>) {
        let mut tab_ids = BTreeSet::<TabId>::new();
        let mut ready_session_ids = BTreeSet::<SessionId>::new();
        let mut failed_pane_ids = BTreeSet::<PaneId>::new();
        let mut local_pane_count = 0;

        for (pane_id, pane) in self.workspace_runtime.panes() {
            let is_local = matches!(
                pane.persisted.target.as_ref(),
                Some(WorkspaceTargetRef::Local { .. })
            ) || matches!(pane.target.as_ref(), Some(SessionTarget::Local(_)));
            if !is_local {
                continue;
            }

            local_pane_count += 1;
            tab_ids.insert(pane.tab_id.clone());
            match pane.phase {
                RuntimePanePhase::Ready => {
                    if let Some(session_id) = pane.session_id.as_ref() {
                        ready_session_ids.insert(session_id.clone());
                    }
                }
                RuntimePanePhase::RestoreFailed => {
                    failed_pane_ids.insert(pane_id.clone());
                }
                RuntimePanePhase::RestorePending
                | RuntimePanePhase::Closing
                | RuntimePanePhase::CloseFailed => {}
            }
        }

        (
            tab_ids.len(),
            local_pane_count,
            ready_session_ids
                .into_iter()
                .map(|session_id| session_id.to_string())
                .collect(),
            failed_pane_ids
                .into_iter()
                .map(|pane_id| pane_id.to_string())
                .collect(),
        )
    }

    /// Return only local panes in the active Tab that are Ready and have a Session, avoiding split clicks hitting recovering targets.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_active_local_pane_id(&self) -> Option<String> {
        let snapshot = self.workspace_controller.as_ref()?.snapshot();
        let active_tab_id = snapshot.active_tab_id.as_ref()?;
        let pane_id = snapshot.focused_pane_id.as_ref()?;
        let pane = self.workspace_runtime.pane(pane_id)?;
        let is_local = matches!(
            pane.persisted.target.as_ref(),
            Some(WorkspaceTargetRef::Local { .. })
        ) || matches!(pane.target.as_ref(), Some(SessionTarget::Local(_)));

        (is_local
            && pane.tab_id == *active_tab_id
            && pane.phase == RuntimePanePhase::Ready
            && pane.session_id.is_some())
        .then(|| pane_id.to_string())
    }

    /// Isolated acceptance only: read the local live directories and session identities, avoiding inferring split results from persisted launch arguments.
    ///
    /// @author kongweiguang
    pub fn workbench_acceptance_local_panes(&self) -> Vec<(String, String, Option<String>)> {
        let mut panes = self
            .workspace_runtime
            .panes()
            .filter_map(|(pane_id, pane)| {
                if pane.phase != RuntimePanePhase::Ready
                    || !matches!(pane.target.as_ref(), Some(SessionTarget::Local(_)))
                {
                    return None;
                }
                Some((
                    pane_id.to_string(),
                    pane.session_id.as_ref()?.to_string(),
                    pane.current_working_directory
                        .as_ref()
                        .map(ToString::to_string),
                ))
            })
            .collect::<Vec<_>>();
        panes.sort_by(|left, right| left.0.cmp(&right.0));
        panes
    }
}

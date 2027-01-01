//! The production actions required for native acceptance in the right rail.
//!
//! @author kongweiguang

use super::*;

/// Limit the snapshot to be visible on the panel, to prevent any startup commands or workspace content from being included in the report.
#[derive(Clone, Debug)]
pub(crate) struct AgentAcceptancePanelSnapshot {
    pub busy: bool,
    pub loading: bool,
    pub sessions_verified: bool,
    pub status: Option<String>,
    pub selected: Option<AgentSessionView>,
    pub sessions: Vec<AgentSessionView>,
    /// Current history filtering is applied; the nature of the activity must remain unchanged before and after execution.
    pub history_mode: AgentHistoryMode,
}

impl AgentsPanel {
    /// The acceptance process will only continue after the current configuration has been updated in the launcher catalog. States such as “loading” and “failure” will be retained for later reference.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_launcher_ready(
        &self,
        launcher_id: &str,
    ) -> Result<bool, String> {
        if let Some(error) = self.launcher_load_error.as_ref() {
            return Err(error.clone());
        }
        if let Some(error) = self.launcher_selection_error.as_ref() {
            return Err(error.clone());
        }
        if self.launcher_catalog_loading || self.launcher_selection_busy {
            return Ok(false);
        }
        let Some(catalog) = self.launcher_catalog.as_ref() else {
            return Ok(false);
        };
        let expected_key = format!("custom:{launcher_id}");
        Ok(self
            .launcher_key
            .as_ref()
            .is_some_and(|key| key.as_str() == expected_key)
            && catalog.selected_key.as_str() == expected_key
            && catalog
                .options
                .iter()
                .any(|option| option.key.as_str() == expected_key))
    }

    /// Classify failures related to configuration or validators as existing launcher errors. This allows the recipient to understand the errors and stop any subsequent CLI operations.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_record_setup_error(
        &mut self,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.launcher_load_error = Some(message.clone());
        self.status = Some(message);
        self.launcher_catalog_loading = false;
        cx.notify();
    }

    /// After the configuration is completed, use the “Create New Conversation” action to remove any old preferences that were restored from the fixture history.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_show_new_chat(&mut self, cx: &mut Context<Self>) -> bool {
        if self.busy || self.launcher_selection_busy {
            return false;
        }
        self.show_new_chat(cx);
        self.selected_agent.is_none()
    }

    /// Only the configured custom key in this round will be used to trigger the new action.
    /// Repeated initiation or fallback of the built-in method is not allowed. The "Enter" button at
    /// the top now only creates new sessions, so the production entry action is reused directly,
    /// without using a temporary bridge.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_create_agent(
        &mut self,
        launcher_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy
            || self.loading
            || !self.sessions_verified
            || self.right_rail_acceptance_launcher_ready(launcher_id) != Ok(true)
        {
            return false;
        }
        self.create_agent(cx);
        self.busy
    }

    /// Continued processing is only performed for those precise Agent IDs that are still running. The logic for determining eligibility for target binding and recovery is based on previous historical data.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_continue_agent(
        &mut self,
        agent_session_id: &AgentSessionId,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy || self.loading || !self.sessions_verified {
            return false;
        }
        let Some(view) = self
            .sessions
            .iter()
            .find(|view| &view.session.agent_session_id == agent_session_id)
        else {
            return false;
        };
        if !render::has_running_agent_terminal(view) {
            return false;
        }
        let id = view.session.agent_session_id.clone();
        let expected_title = view.session.title.clone();
        self.continue_agent_from_history(
            id,
            expected_title,
            self.history_mode,
            self.scope.clone(),
            self.candidate
                .as_ref()
                .map(|candidate| candidate.binding.clone()),
            cx,
        );
        true
    }

    /// The renaming and reuse of the original historical CAS drafts and input validation ensure that the target and title revision are always associated with the selected session identity.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_rename_agent(
        &mut self,
        agent_session_id: &AgentSessionId,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy || !can_save_agent_session_title(&title) {
            return false;
        }
        let Some(view) = self
            .sessions
            .iter()
            .find(|view| &view.session.agent_session_id == agent_session_id)
        else {
            return false;
        };
        let id = view.session.agent_session_id.clone();
        let expected_title = view.session.title.clone();
        let candidate = self
            .candidate
            .as_ref()
            .map(|candidate| candidate.binding.clone());
        self.begin_rename_agent(
            AgentRenameTarget {
                id: id.clone(),
                expected_title: expected_title.clone(),
            },
            self.history_mode,
            self.scope.clone(),
            candidate,
            window,
            cx,
        );
        if self.rename_target.as_ref() != Some(&(id, expected_title)) {
            return false;
        }
        self.rename_title
            .update(cx, |input, cx| input.set_value(title, window, cx));
        self.save_agent_title(cx);
        self.busy
    }

    /// The confirmation dialog box will appear when the production kit is opened for the first time. Subsequent submissions of production-related actions can only be made if the same owner remains valid.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_archive_agent(
        &mut self,
        agent_session_id: &AgentSessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy || self.loading || !self.sessions_verified {
            return false;
        }
        if let Some(owner) = self.archive_confirmation_owner.clone() {
            if &owner.id != agent_session_id {
                return false;
            }
            return self.confirm_archive_confirmation(&owner, window.window_handle(), cx);
        }
        let Some(view) = self.sessions.iter().find(|view| {
            &view.session.agent_session_id == agent_session_id
                && view.session.status != AgentSessionStatus::Archived
        }) else {
            return false;
        };
        self.open_archive_confirmation(
            AgentArchiveConfirmationOwner {
                id: view.session.agent_session_id.clone(),
                expected_title: view.session.title.clone(),
                mode: self.history_mode,
                scope: self.scope.clone(),
                candidate: self
                    .candidate
                    .as_ref()
                    .map(|candidate| candidate.binding.clone()),
                generation: 0,
            },
            window,
            cx,
        );
        false
    }

    /// Reports that it is ready only when the owner of the specified session has been mounted and the archiving has not yet begun.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_archive_confirmation_ready(
        &self,
        agent_session_id: &AgentSessionId,
    ) -> bool {
        !self.busy
            && self
                .archive_confirmation_owner
                .as_ref()
                .is_some_and(|owner| &owner.id == agent_session_id)
    }

    /// The desktop harness is used to retrieve information about production projections and operational status. The driver does not access any private fields within the AgentPanel.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snapshot(&self) -> AgentAcceptancePanelSnapshot {
        AgentAcceptancePanelSnapshot {
            busy: self.busy,
            loading: self.loading,
            sessions_verified: self.sessions_verified,
            status: self.status.clone(),
            selected: self.selected_view().cloned(),
            sessions: self.sessions.clone(),
            history_mode: self.history_mode,
        }
    }
}

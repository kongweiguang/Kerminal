//! Read-only Root bridge for dual-end transfer native acceptance.
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity};
use kerminal_application::workspace::WorkspaceSessionTab;
use kerminal_domain::{
    files::{FileEndpoint, TransferSummary},
    identity::HostId,
};

use crate::features::files::FilesPane;

use super::{CenterPanel, QuitIntent, RootView, workspace_files::FilesWorkspaceSelection};

impl RootView {
    /// Cold-restart acceptance must wait for the normal quit gate to confirm workspace save; on failure keep the original error instead of ending the event loop early.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_quit_ready(&self) -> Result<bool, String> {
        if let Some(error) = &self.quit_preparation_failure {
            return Err(error.to_string());
        }
        Ok(self.quit_ready_emitted
            && self.host_shutdown_requested
            && self.quit_ready_intent == Some(QuitIntent::Exit))
    }

    /// Query only the file entity currently shown in the center; never mistake a background tab for the active workbench.
    ///
    /// @author kongweiguang
    fn transfer_workspace_acceptance_pane(&self) -> Option<Entity<FilesPane>> {
        if self.center_panel != CenterPanel::Files {
            return None;
        }
        match &self.files_workspace_selection {
            FilesWorkspaceSelection::Workbench => self.files_pane.clone(),
            FilesWorkspaceSelection::TransferTab(tab_id) => self.workspace_files.files_pane(tab_id),
        }
    }

    /// Read the real central panel's target and readiness state; waiting must not trigger any navigation or connect action.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_endpoint(
        &self,
        side: usize,
        cx: &Context<Self>,
    ) -> Option<(Option<FileEndpoint>, bool, Option<String>)> {
        self.transfer_workspace_acceptance_pane()?
            .read(cx)
            .transfer_workspace_acceptance_endpoint(side)
    }

    /// Read the production list's current selection to verify a real row click binds to the expected item.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_selected_names(
        &self,
        side: usize,
        cx: &Context<Self>,
    ) -> Option<Vec<String>> {
        Some(
            self.transfer_workspace_acceptance_pane()?
                .read(cx)
                .transfer_workspace_acceptance_selected_names(side),
        )
    }

    /// Query the current central view's search term without changing input focus or writing drafts on behalf of automation.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_query(
        &self,
        side: usize,
        cx: &Context<Self>,
    ) -> Option<String> {
        self.transfer_workspace_acceptance_pane()?
            .read(cx)
            .transfer_workspace_acceptance_query(side)
    }

    /// Read the current central panel's in-pane tab identity to verify real switching of duplicate host tabs.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_host_tabs(
        &self,
        side: usize,
        cx: &Context<Self>,
    ) -> Option<Vec<(String, Option<HostId>, bool)>> {
        Some(
            self.transfer_workspace_acceptance_pane()?
                .read(cx)
                .transfer_workspace_acceptance_host_tabs(side),
        )
    }

    /// Read the production transfer queue to confirm the real tasks and terminal states formed by window actions.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_rows(
        &self,
        cx: &Context<Self>,
    ) -> Option<Vec<TransferSummary>> {
        Some(
            self.transfer_workspace_acceptance_pane()?
                .read(cx)
                .transfer_workspace_acceptance_rows(),
        )
    }

    /// Read back only the persisted description of the current standalone transfer tab; a shared scratch page must not impersonate a recoverable tab.
    ///
    /// @author kongweiguang
    pub fn transfer_workspace_acceptance_tab(&self) -> Option<WorkspaceSessionTab> {
        let FilesWorkspaceSelection::TransferTab(tab_id) = &self.files_workspace_selection else {
            return None;
        };
        self.workspace_controller
            .as_ref()?
            .snapshot()
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .cloned()
    }
}

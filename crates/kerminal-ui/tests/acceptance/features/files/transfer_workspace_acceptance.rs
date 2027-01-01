//! It’s a read-only projection mode with native acceptance for both ends of the transmission process. All changes still need to be entered via the production interface.
//!
//! @author kongweiguang

use kerminal_core::model::{
    files::{FileEndpoint, TransferSummary},
    identity::HostId,
};

use super::FilesPane;

impl FilesPane {
    /// Return the actual selected target and directory to the ready state, avoiding treating the internal placeholder of unselected targets as the current machine.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_workspace_acceptance_endpoint(
        &self,
        side: usize,
    ) -> Option<(Option<FileEndpoint>, bool, Option<String>)> {
        let panel = self.panels.get(side)?;
        if self.compact_layout || !self.host_picker.enabled {
            return None;
        }
        let endpoint = (!self.host_picker.target_unselected[side]).then(|| panel.endpoint.clone());
        let ready = endpoint.as_ref().is_some_and(|endpoint| {
            !self.host_picker.target_pending[side]
                && !panel.loading
                && panel.requested_endpoint.is_none()
                && panel
                    .listing
                    .as_ref()
                    .is_some_and(|listing| &listing.directory == endpoint)
        });
        Some((endpoint, ready, panel.directory_error.clone()))
    }

    /// Only read-back the file selection of the current panel to avoid directly invoking the selector or transmitting submission logic in an automated manner.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_workspace_acceptance_selected_names(&self, side: usize) -> Vec<String> {
        self.selected_entries(side)
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    /// Read-back the controlled value entered during the search, to confirm that the keyboard events have been received by the workbench.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_workspace_acceptance_query(&self, side: usize) -> Option<String> {
        self.host_picker.query.get(side).cloned()
    }

    /// Read-back the internal stability tags and active items to ensure that multiple tags on the same host are not merged based on HostId.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_workspace_acceptance_host_tabs(
        &self,
        side: usize,
    ) -> Vec<(String, Option<HostId>, bool)> {
        let Some(tabs) = self.host_picker.host_tabs.sides.get(side) else {
            return Vec::new();
        };
        let active = self.host_picker.host_tabs.active[side];
        tabs.iter()
            .map(|tab| {
                (
                    tab.key(),
                    tab.target.host_id().cloned(),
                    active == Some(tab.id),
                )
            })
            .collect()
    }

    /// Return the queue snapshot that has been received by the production subscription. No second transfer service will be created.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_workspace_acceptance_rows(&self) -> Vec<TransferSummary> {
        self.transfer_rows.clone()
    }
}

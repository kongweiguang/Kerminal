//! Coordinates Root's update exit-protection requests; receipts from external dialogs must match the original download handle.
//!
//! @author kongweiguang

use kerminal_application::updates::DownloadedUpdateId;

/// Installation identity that stays constant across the settings, editor, and workspace save gates.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateInstallRequest {
    pub update_id: DownloadedUpdateId,
    pub version: String,
}

/// Admission result for a request in Root's existing protection flow, preventing duplicate clicks or stale requests from overwriting new handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GuardRequestResult {
    Started,
    AlreadyPending,
    Busy,
}

/// A single root window protects only one update installation at a time; the desktop install lifecycle is still held by the composition root.
#[derive(Default)]
pub(crate) struct UpdateInstallGuard {
    pending: Option<UpdateInstallRequest>,
}

impl UpdateInstallGuard {
    /// Admits the first install request; an identical handle is treated as a duplicate submission, and a different handle is rejected while the current protection is active.
    pub(crate) fn begin(
        &mut self,
        update_id: DownloadedUpdateId,
        version: String,
    ) -> GuardRequestResult {
        let request = UpdateInstallRequest { update_id, version };
        match &self.pending {
            None => {
                self.pending = Some(request);
                GuardRequestResult::Started
            }
            Some(pending) if pending == &request => GuardRequestResult::AlreadyPending,
            Some(_) => GuardRequestResult::Busy,
        }
    }

    /// Only consumes success receipts matching the current request, preventing late dialogs from launching an update of another version.
    pub(crate) fn approve(
        &mut self,
        update_id: DownloadedUpdateId,
    ) -> Option<UpdateInstallRequest> {
        self.take_matching(update_id)
    }

    /// On cancel, only cleans up the corresponding handle; callers use this to restore the panel to Ready without affecting new requests.
    pub(crate) fn cancel(&mut self, update_id: DownloadedUpdateId) -> Option<UpdateInstallRequest> {
        self.take_matching(update_id)
    }

    /// Reads the current pending identity so Root can bind settings, editor, and save receipts to the same request.
    pub(crate) fn pending(&self) -> Option<&UpdateInstallRequest> {
        self.pending.as_ref()
    }

    /// Keeps the active request on mismatch; only an exact identity match releases the gate state.
    fn take_matching(&mut self, update_id: DownloadedUpdateId) -> Option<UpdateInstallRequest> {
        if self
            .pending
            .as_ref()
            .is_some_and(|request| request.update_id == update_id)
        {
            return self.pending.take();
        }
        None
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_updates.rs"]
mod tests;

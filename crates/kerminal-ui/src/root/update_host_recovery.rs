//! When restoring the primary instance listener fails after a Windows update, Root keeps the install result and provides a safe exit status.
//!
//! @author kongweiguang

use gpui_kit::{Context, SharedString};
use kerminal_application::updates::{DownloadedUpdateId, UpdateInstallResult};

use super::{RootHostLifecycle, RootView, updates::UpdateInstallRequest};

impl RootView {
    /// Only accepts matching receipts and preserves the original error independently; listener recovery failure neither overwrites the SDK result nor re-opens same-package retries or normal services.
    ///
    /// @author kongweiguang
    pub fn report_update_listener_recovery_failure(
        &mut self,
        update_id: DownloadedUpdateId,
        version: &str,
        original_result: UpdateInstallResult,
        safe_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if !pending_install_matches(self.pending_update_install.as_ref(), update_id, version) {
            return;
        }

        let safe_message = safe_message.into();
        self.host_lifecycle = RootHostLifecycle::ListenerRecoveryFailed;
        self.host_failure_message = Some(safe_message.clone());
        self.status = Some(safe_message.clone());
        self.updates_panel.update(cx, |panel, cx| {
            panel.report_host_listener_recovery_failure(
                update_id,
                original_result,
                safe_message.to_string(),
                cx,
            );
        });
        cx.notify();
    }
}

/// Binds listener receipts to the original update identity, so late-arriving status cannot modify another version's panel or the Root lifecycle.
fn pending_install_matches(
    pending: Option<&UpdateInstallRequest>,
    update_id: DownloadedUpdateId,
    version: &str,
) -> bool {
    pending.is_some_and(|request| request.update_id == update_id && request.version == version)
}

#[cfg(test)]
#[path = "../../tests/unit/root_update_host_recovery.rs"]
mod tests;

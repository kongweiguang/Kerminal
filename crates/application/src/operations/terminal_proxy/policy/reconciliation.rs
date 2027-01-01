//! For unknown results, read-back uses the same mutual exclusion state as recovery to avoid simultaneous injection or revocation of scripts.
//!
//! @author kongweiguang

use kerminal_domain::identity::SessionId;

use super::{
    ApplicationStatus, FutureProxyPolicyData, FutureProxyPolicyStore, ProxyApplicationKey,
    ProxyApplicationResolution, StoredProxyApplication, lock_recover,
};

/// The read-back application distinguishes between cases where there are no records and cases where other shell operations hold mutual exclusion locks.
pub(in crate::operations::terminal_proxy) enum ReconciliationReservation {
    Acquired(StoredProxyApplication),
    Busy,
    Missing,
}

impl FutureProxyPolicyStore {
    /// Read-back of lease agreements is obtained for successful or pending states; applications, restores, and another read-back period are all rejected concurrently.
    pub(in crate::operations::terminal_proxy) fn begin_reconciliation(
        &self,
        key: &ProxyApplicationKey,
    ) -> ReconciliationReservation {
        let mut data = lock_recover(&self.inner);
        let Some(application) = data.applications.get_mut(key) else {
            return ReconciliationReservation::Missing;
        };
        if matches!(
            application.status,
            ApplicationStatus::Applying
                | ApplicationStatus::Reconciling
                | ApplicationStatus::Restoring
        ) {
            return ReconciliationReservation::Busy;
        }
        application.status = ApplicationStatus::Reconciling;
        ReconciliationReservation::Acquired(application.value.clone())
    }

    /// Only those who have performed a read-back on the active proxy can proceed with the cancellation process. In cases where the status is unknown, the recovery entry remains locked.
    pub(in crate::operations::terminal_proxy) fn finish_reconciliation(
        &self,
        key: &ProxyApplicationKey,
        resolution: ProxyApplicationResolution,
    ) {
        self.resolve_application(key, resolution);
    }

    /// After a session is indeed terminated or closed, its exclusive shell credentials are cleared to prevent any residual recovery tokens from remaining.
    pub(in crate::operations::terminal_proxy) fn discard_session_applications(
        &self,
        session_id: &SessionId,
    ) {
        let mut data = lock_recover(&self.inner);
        remove_session_applications(&mut data, session_id, |_| true);
    }

    /// Only when it is proven during runtime that the generations are increasing, will old transport credentials be cleared, while other generations remain independent.
    pub(in crate::operations::terminal_proxy) fn discard_older_session_generations(
        &self,
        session_id: &SessionId,
        current_generation: u64,
    ) {
        let mut data = lock_recover(&self.inner);
        remove_session_applications(&mut data, session_id, |generation| {
            generation < current_generation
        });
    }
}

/// Delete records based on the exact generation of a session, and simultaneously compress the FIFO index.
fn remove_session_applications(
    data: &mut FutureProxyPolicyData,
    session_id: &SessionId,
    should_remove_generation: impl Fn(u64) -> bool,
) {
    let obsolete = data
        .applications
        .keys()
        .filter(|key| {
            key.session_id == *session_id && should_remove_generation(key.session_generation)
        })
        .cloned()
        .collect::<Vec<_>>();
    for key in obsolete {
        data.applications.remove(&key);
        data.application_order.retain(|existing| existing != &key);
    }
}

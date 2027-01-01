// @author kongweiguang
//! The Root update exits the gate in a pure state, without creating any GPUI windows or triggering the desktop closure.

use kerminal_application::updates::DownloadedUpdateId;

use super::{GuardRequestResult, UpdateInstallGuard};

#[test]
/// A root window only protects one installation handle. Repeated requests are idempotent, and different handles cannot overwrite the current gate.
fn guard_rejects_replacement_and_accepts_exact_duplicate() {
    let first_id = DownloadedUpdateId::new();
    let second_id = DownloadedUpdateId::new();
    let mut guard = UpdateInstallGuard::default();

    assert_eq!(
        guard.begin(first_id, "0.4.1".to_owned()),
        GuardRequestResult::Started
    );
    assert_eq!(
        guard.begin(first_id, "0.4.1".to_owned()),
        GuardRequestResult::AlreadyPending
    );
    assert_eq!(
        guard.begin(second_id, "0.4.2".to_owned()),
        GuardRequestResult::Busy
    );
    assert_eq!(
        guard.pending().map(|request| request.update_id),
        Some(first_id)
    );
}

#[test]
/// Other delayed receipt notices for the handle cannot be canceled by the current gate. Only the exact successful receipt notice will consume the request.
fn approval_consumes_only_matching_handle() {
    let update_id = DownloadedUpdateId::new();
    let mut guard = UpdateInstallGuard::default();
    guard.begin(update_id, "0.4.1".to_owned());

    assert!(guard.approve(DownloadedUpdateId::new()).is_none());
    let approved = guard.approve(update_id).expect("matching guard approval");

    assert_eq!(approved.update_id, update_id);
    assert_eq!(approved.version, "0.4.1");
    assert!(guard.pending().is_none());
}

#[test]
/// When the user cancels, the current handle will be retained for later installation. The old cancellation receipts will not be applied to other updates.
fn cancellation_consumes_only_matching_handle() {
    let update_id = DownloadedUpdateId::new();
    let mut guard = UpdateInstallGuard::default();
    guard.begin(update_id, "0.4.1".to_owned());

    assert!(guard.cancel(DownloadedUpdateId::new()).is_none());
    assert!(guard.pending().is_some());
    assert_eq!(
        guard
            .cancel(update_id)
            .expect("matching cancellation")
            .update_id,
        update_id
    );
    assert!(guard.pending().is_none());
}

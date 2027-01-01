//! The busy status and cancel status of the panel for clearing transmission history have returned.
//!
//! @author kongweiguang

use super::TransferQueueUi;
use kerminal_application::{
    AppError,
    transfers::{TransferRecoveryInspection, TransferRecoveryRecord},
};
use kerminal_domain::{
    files::{ConflictPolicy, FileEndpoint, TransferKind, TransferRequest},
    identity::TransferId,
};

/// The recovery samples only carry non-secretive evidence, without creating any target files or actual queue workers.
/// @author kongweiguang
fn recovery_record() -> TransferRecoveryRecord {
    TransferRecoveryRecord {
        id: TransferId::new(),
        origin: None,
        drag_staging: false,
        request: TransferRequest {
            source: FileEndpoint::Local {
                path: "source".into(),
            },
            destination: FileEndpoint::Local {
                path: "destination".into(),
            },
            kind: TransferKind::File,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: None,
        },
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: false,
        commit_unknown: true,
        inspection: TransferRecoveryInspection::DestinationMissing,
        archived: false,
    }
}

/// The active queue and the recovery list share the same read generation. Records that are delayed cannot be reinserted into records that have been replaced by new snapshots.
/// @author kongweiguang
#[test]
fn shared_transfer_refresh_generation_rejects_stale_results() {
    let mut queue = TransferQueueUi::default();
    let manual_before_archive = queue.begin_transfer_refresh();
    let event_before_archive = queue.begin_transfer_refresh();
    let after_archive = queue.begin_transfer_refresh();
    assert!(queue.accepts_transfer_refresh(after_archive));

    let mut visible_live = Vec::<TransferId>::new();
    let mut visible_recovery = Vec::<TransferRecoveryRecord>::new();
    let mut old_unknown = recovery_record();
    old_unknown.archived = false;
    for old_generation in [manual_before_archive, event_before_archive] {
        if queue.accepts_transfer_refresh(old_generation) {
            visible_live = vec![old_unknown.id.clone()];
            visible_recovery = vec![old_unknown.clone()];
        }
    }
    assert!(visible_live.is_empty());
    assert!(visible_recovery.is_empty());
    assert!(queue.accepts_transfer_refresh(after_archive));
}

/// Deletion compensation does not belong to a single generation. After the old snapshot becomes invalid, the new snapshot must take over and can only be consumed once.
///
/// @author kongweiguang
#[test]
fn uncertain_transfer_refresh_survives_stale_generation() {
    let mut queue = TransferQueueUi::default();
    queue.mark_uncertain_transfer_change();
    queue.mark_uncertain_transfer_change();
    let stale = queue.begin_transfer_refresh();
    let current = queue.begin_transfer_refresh();
    assert!(!queue.accepts_transfer_refresh(stale));
    assert!(queue.accepts_transfer_refresh(current));
    assert!(queue.take_uncertain_transfer_change());
    assert!(!queue.take_uncertain_transfer_change());
}

/// The read lock contention is retained in the recovery list state. Late failures are not retried; only the current successful acknowledgments clear any errors.
/// @author kongweiguang
#[test]
fn recovery_list_error_survives_until_current_retry_succeeds() {
    let mut queue = TransferQueueUi::default();
    let failed_generation = queue.begin_transfer_refresh();
    assert!(queue.recovery_list_loading);
    assert!(queue.finish_recovery_refresh(
        failed_generation,
        Err(AppError::infrastructure("storage lock busy")),
    ));
    assert!(!queue.recovery_list_loading);
    assert!(queue.recovery_list_error.is_some());

    let retry_generation = queue.begin_transfer_refresh();
    assert!(queue.recovery_list_loading);
    assert!(queue.recovery_list_error.is_some());
    assert!(!queue.finish_recovery_refresh(
        failed_generation,
        Err(AppError::infrastructure("late failure")),
    ));
    assert!(queue.recovery_list_error.is_some());
    assert!(queue.finish_recovery_refresh(retry_generation, Ok(())));
    assert!(!queue.recovery_list_loading);
    assert!(queue.recovery_list_error.is_none());
}

/// Only one cancel operation is allowed at a time. After cancellation, the service remains busy until it returns a response. You can try again after the process is completed.
///
/// @author kongweiguang
#[test]
fn clear_history_state_guards_reentry_until_completion() {
    let mut queue = TransferQueueUi::default();
    let cancellation = queue
        .begin_clear_completed_history()
        .expect("first clear request starts");

    assert!(queue.is_clearing_for_origin(None));
    assert!(queue.begin_clear_completed_history().is_none());
    assert!(queue.cancel_clear_completed_history());
    assert!(cancellation.is_cancelled());
    assert!(queue.is_clearing_for_origin(None));

    assert!(queue.finish_clear_completed_history());
    assert!(!queue.is_clearing_for_origin(None));
    assert!(
        queue
            .begin_clear_completed_history()
            .is_some_and(|next| !next.is_cancelled())
    );
}

/// Both operations may remove the same original task, and they are mutually exclusive until the actual confirmation is received. Cancel requests cannot be released and retried in advance.
///
/// @author kongweiguang
#[test]
fn history_cleanup_and_retry_are_mutually_exclusive() {
    let mut queue = TransferQueueUi::default();
    let id = TransferId::new();
    assert!(queue.begin_transfer_retry(id.clone()));
    assert!(queue.begin_clear_completed_history().is_none());
    queue.finish_transfer_retry(&id);
    assert!(queue.begin_clear_completed_history().is_some());
    assert!(!queue.begin_transfer_retry(id.clone()));
    assert!(queue.cancel_clear_completed_history());
    assert!(!queue.begin_transfer_retry(id.clone()));
    queue.finish_clear_completed_history();
    assert!(queue.begin_transfer_retry(id));
}

/// When the unmount queue view is canceled, in-transit requests are also canceled to prevent historical data from being deleted without proper UI notifications.
///
/// @author kongweiguang
#[test]
fn dropping_queue_view_cancels_in_flight_history_cleanup() {
    let mut queue = TransferQueueUi::default();
    let cancellation = queue
        .begin_clear_completed_history()
        .expect("clear request starts");

    drop(queue);

    assert!(cancellation.is_cancelled());
}

/// Both canceling and abandoning paused items require a reentrancy guard; abandoning while in transit must be mutually exclusive with clearing history and resuming transmission, to avoid concurrent operations at the same breakpoint.
///
/// @author kongweiguang
#[test]
fn transfer_cancel_and_discard_guard_reentry_and_clear_exclusion() {
    let mut queue = TransferQueueUi::default();
    let id = TransferId::new();

    assert!(queue.begin_transfer_cancel(id.clone()));
    assert!(queue.is_cancelling_transfer(&id));
    assert!(!queue.begin_transfer_cancel(id.clone()));
    queue.finish_transfer_cancel(&id);
    assert!(!queue.is_cancelling_transfer(&id));
    assert!(queue.begin_transfer_cancel(id.clone()));
    queue.finish_transfer_cancel(&id);

    assert!(queue.begin_transfer_discard(id.clone()));
    assert!(queue.is_discarding_transfer(&id));
    assert!(queue.has_pending_discard());
    assert!(!queue.begin_transfer_discard(id.clone()));
    assert!(!queue.begin_transfer_retry(id.clone()));
    assert!(queue.begin_clear_completed_history().is_none());

    queue.finish_transfer_discard(&id);
    assert!(!queue.is_discarding_transfer(&id));
    assert!(!queue.has_pending_discard());
    assert!(queue.begin_clear_completed_history().is_some());
    assert!(!queue.begin_transfer_discard(id.clone()));
    queue.finish_clear_completed_history();
    assert!(queue.begin_transfer_discard(id));
}

//! Regression tests for the transfer-source close guard policy.
//!
//! @author kongweiguang

use super::{recovery_orphan_blocks_close, transfer_summary_blocks_close};
use crate::transfers::{TransferOrigin, TransferRecoveryInspection, TransferRecoveryRecord};
use kerminal_domain::{
    files::{
        ConflictPolicy, FileEndpoint, TransferCommitSummary, TransferFailureKind, TransferKind,
        TransferRequest, TransferStatus, TransferSummary,
    },
    identity::{PaneId, TransferId},
};
use std::collections::HashSet;

/// A plain terminal state is the baseline; the unit tests focus on the lifecycle fields that decide the close guard.
///
/// @author kongweiguang
fn completed_summary() -> TransferSummary {
    TransferSummary {
        id: TransferId::new(),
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
        status: TransferStatus::Succeeded,
        phase: None,
        bytes_transferred: 0,
        total_bytes: Some(0),
        speed_bytes_per_second: 0,
        last_progress_at: None,
        effective_idle_timeout_seconds: None,
        retryable: false,
        resumable: false,
        failure_kind: None,
        safe_error: None,
        actual_destination: None,
        automatic_recovery_used: false,
        retry_successor: None,
        commit_summary: TransferCommitSummary::default(),
        partial_commit: false,
        cleanup_pending: false,
    }
}

/// The recovery fixture preserves source identity, testing orphan vs live ID dedup without starting repositories or workers.
///
/// @author kongweiguang
fn recovery_record(id: TransferId) -> TransferRecoveryRecord {
    TransferRecoveryRecord {
        id,
        origin: Some(TransferOrigin::TerminalPane(PaneId::new())),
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
        drag_staging: false,
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: false,
        commit_unknown: false,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    }
}

/// Confirmed-finished tasks may close; worker join, resumable pauses, unknown commits, and dragged-out deliveries keep the source entry.
///
/// @author kongweiguang
#[test]
fn live_transfer_close_policy_keeps_only_actionable_or_unfinished_owners() {
    let summary = completed_summary();
    assert!(!transfer_summary_blocks_close(&summary, true, false));
    assert!(transfer_summary_blocks_close(&summary, false, false));
    assert!(transfer_summary_blocks_close(&summary, true, true));

    let mut paused = summary.clone();
    paused.status = TransferStatus::Cancelled;
    paused.resumable = true;
    assert!(transfer_summary_blocks_close(&paused, true, false));

    let mut failed_with_checkpoint = summary.clone();
    failed_with_checkpoint.status = TransferStatus::Failed;
    failed_with_checkpoint.resumable = true;
    assert!(transfer_summary_blocks_close(
        &failed_with_checkpoint,
        true,
        false
    ));

    let mut unknown = summary.clone();
    unknown.status = TransferStatus::Failed;
    unknown.failure_kind = Some(TransferFailureKind::CommitUnknown);
    assert!(transfer_summary_blocks_close(&unknown, true, false));

    let mut cleanup = summary;
    cleanup.cleanup_pending = true;
    assert!(transfer_summary_blocks_close(&cleanup, true, false));
}

/// A plain successful live row absorbs older recovery facts with the same ID; only orphan pending items block closing.
///
/// @author kongweiguang
#[test]
fn recovery_close_policy_ignores_live_id_but_blocks_orphan_attention() {
    let id = TransferId::new();
    let record = recovery_record(id.clone());
    let live_ids = HashSet::from([id]);
    assert!(!recovery_orphan_blocks_close(&record, &live_ids));

    let orphan = recovery_record(TransferId::new());
    assert!(recovery_orphan_blocks_close(&orphan, &HashSet::new()));
}

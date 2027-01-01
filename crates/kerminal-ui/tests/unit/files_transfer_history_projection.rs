//! Recently transmitted folds and projections of unknown submissions that need to be cleaned up.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::{
    files::{
        ConflictPolicy, FileEndpoint, TransferFailureKind, TransferKind, TransferRequest,
        TransferStatus, TransferSummary, TransferTask,
    },
    identity::TransferId,
};
use kerminal_core::transfers::{TransferRecoveryInspection, TransferRecoveryRecord};

use super::{
    can_pause_transfer, can_resume_transfer, hidden_attention_count, is_clearable_history,
    is_paused, needs_attention_or_is_active, orphan_recovery_records, project_transfer_queue,
    transfer_percent, transfer_queue_count_label,
};

/// By using real-world domain summaries, the shape of fields that are dependent on UI projections can be preserved. This prevents the need for manual manipulation of inconsistent DTOs.
///
/// @author kongweiguang
fn summary(
    status: TransferStatus,
    failure_kind: Option<TransferFailureKind>,
    cleanup_pending: bool,
) -> TransferSummary {
    let request = TransferRequest {
        source: FileEndpoint::Local {
            path: PathBuf::from("source.txt"),
        },
        destination: FileEndpoint::Local {
            path: PathBuf::from("destination.txt"),
        },
        kind: TransferKind::File,
        conflict_policy: ConflictPolicy::Overwrite,
        idle_timeout_seconds: None,
    };
    let mut summary = TransferTask::queued(TransferId::new(), request)
        .expect("test endpoints are distinct")
        .summary();
    summary.status = status;
    summary.failure_kind = failure_kind;
    summary.cleanup_pending = cleanup_pending;
    summary
}

/// Summarize active, failed, and completed tasks on the right side of the transfer title. Zero values do not occupy any space, while an empty queue clearly indicates that there are no tasks available.
///
/// @author kongweiguang
#[test]
fn transfer_queue_counts_partition_each_terminal_state() {
    assert_eq!(
        transfer_queue_count_label(&[]),
        crate::locale::text("暂无任务", "No tasks")
    );

    let summaries = [
        summary(TransferStatus::Transferring, None, false),
        summary(TransferStatus::Succeeded, None, false),
        summary(TransferStatus::Failed, None, false),
        summary(TransferStatus::Succeeded, None, false),
        summary(TransferStatus::Cancelled, None, false),
    ];
    assert_eq!(
        transfer_queue_count_label(&summaries),
        crate::locale::text(
            "1 进行中 · 1 失败 · 1 已取消 · 2 已完成",
            "1 active · 1 failed · 1 canceled · 2 completed"
        )
    );

    let mut paused = summary(TransferStatus::Cancelled, None, false);
    paused.resumable = true;
    assert_eq!(
        transfer_queue_count_label(&[paused]),
        crate::locale::text("1 已暂停", "1 paused")
    );

    let finished_only = [summary(TransferStatus::Skipped, None, false)];
    assert_eq!(
        transfer_queue_count_label(&finished_only),
        crate::locale::text("1 已完成", "1 completed")
    );
}

/// Folding hides all task rows, but does not affect the statistics for tasks that can be cleaned up or are still in progress.
///
/// @author kongweiguang
#[test]
fn collapsed_history_hides_rows_without_changing_counts() {
    let summaries = [
        summary(TransferStatus::Succeeded, None, false),
        summary(TransferStatus::Transferring, None, false),
        summary(TransferStatus::Failed, None, false),
        summary(TransferStatus::Succeeded, None, false),
    ];
    for count in 0..=summaries.len() {
        let projection = project_transfer_queue(&summaries[..count], false, |_| false);
        let expanded = project_transfer_queue(&summaries[..count], true, |_| false);
        assert!(projection.visible_rows.is_empty());
        assert_eq!(
            projection.clearable_history_count,
            expanded.clearable_history_count
        );
        assert_eq!(
            projection.active_or_attention_count,
            expanded.active_or_attention_count
        );
    }
}

/// It can be restored. The cancel operation will display the task as pending and continue with the original task. The semantics of normal cancel, failure, and submission stages remain unchanged.
///
/// @author kongweiguang
#[test]
fn pause_and_resume_require_the_relevant_transfer_state() {
    let mut task = summary(TransferStatus::Cancelled, None, false);
    assert!(!is_paused(&task));
    assert!(!can_resume_transfer(&task));
    assert!(is_clearable_history(&task));
    task.resumable = true;
    assert!(is_paused(&task));
    assert!(can_resume_transfer(&task));
    assert!(!is_clearable_history(&task));
    assert!(needs_attention_or_is_active(&task));
    task.status = TransferStatus::Failed;
    assert!(!is_paused(&task));
    assert!(can_resume_transfer(&task));
    task.resumable = false;
    assert!(!can_resume_transfer(&task));
    task.status = TransferStatus::Transferring;
    assert!(!can_pause_transfer(&task));
    task.bytes_transferred = 1;
    assert!(can_pause_transfer(&task));
    task.request.kind = TransferKind::Directory;
    assert!(!can_pause_transfer(&task));
    task.request.kind = TransferKind::File;
    task.status = TransferStatus::Committing;
    assert!(!can_pause_transfer(&task));
}

/// Hidden unknown submission and recovery materials, according to the task’s guidelines for deduplication, still cannot be included in the eligible to-be-removed history.
///
/// @author kongweiguang
#[test]
fn collapsed_history_reports_hidden_attention_without_clearing_it() {
    let pending = summary(
        TransferStatus::Failed,
        Some(TransferFailureKind::CommitUnknown),
        true,
    );
    let recovery = TransferRecoveryRecord {
        id: pending.id.clone(),
        origin: None,
        drag_staging: false,
        request: pending.request.clone(),
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: true,
        commit_unknown: true,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    };
    assert!(!is_clearable_history(&pending));
    assert!(needs_attention_or_is_active(&pending));
    let summaries = [
        summary(TransferStatus::Transferring, None, false),
        summary(TransferStatus::Succeeded, None, false),
        summary(TransferStatus::Succeeded, None, false),
        pending,
    ];
    let projection = project_transfer_queue(&summaries, false, |_| false);
    assert_eq!(projection.clearable_history_count, 2);
    assert_eq!(projection.active_or_attention_count, 2);
    assert!(projection.visible_rows.is_empty());
    assert_eq!(
        hidden_attention_count(&summaries, &[recovery], |_| false),
        2
    );
}

/// The successful temporary storage of data does not mean that the system’s target copies have been released. The “fold” option still indicates this, and the “trash bin” can only be used to delete ordinary historical data.
///
/// @author kongweiguang
#[test]
fn pending_system_delivery_remains_attention_until_the_target_releases_it() {
    let pending = summary(TransferStatus::Succeeded, None, false);
    let id = pending.id.clone();
    let summaries = [pending, summary(TransferStatus::Succeeded, None, false)];
    let projection = project_transfer_queue(&summaries, false, |candidate| candidate == &id);
    assert_eq!(projection.clearable_history_count, 1);
    assert_eq!(projection.active_or_attention_count, 1);
    assert_eq!(
        hidden_attention_count(&summaries, &[], |candidate| candidate == &id),
        1
    );
    let released = project_transfer_queue(&summaries, false, |_| false);
    assert_eq!(released.clearable_history_count, 2);
    assert_eq!(released.active_or_attention_count, 0);
}

/// Do not report incorrect complete byte counts before submitting the file. Files of unknown length, empty files, and overly large files should all be reported as such.
///
/// @author kongweiguang
#[test]
fn transfer_percentage_requires_a_successful_commit() {
    let mut task = summary(TransferStatus::Transferring, None, false);
    assert_eq!(transfer_percent(&task), None);
    task.total_bytes = Some(0);
    assert_eq!(transfer_percent(&task), None);
    task.total_bytes = Some(200);
    task.bytes_transferred = 123;
    assert_eq!(transfer_percent(&task), Some(61));
    task.bytes_transferred = 200;
    task.status = TransferStatus::Committing;
    assert_eq!(transfer_percent(&task), Some(99));
    task.status = TransferStatus::Failed;
    assert_eq!(transfer_percent(&task), Some(99));
    task.total_bytes = Some(u64::MAX);
    task.bytes_transferred = u64::MAX;
    assert_eq!(transfer_percent(&task), Some(99));
    task.status = TransferStatus::Succeeded;
    task.total_bytes = Some(0);
    assert_eq!(transfer_percent(&task), Some(100));
}

/// When expanded, all records are displayed in the same chronological order. The sorting or hiding of elements does not change.
///
/// @author kongweiguang
#[test]
fn expanded_history_preserves_all_queue_rows_in_order() {
    let ordinary = summary(TransferStatus::Succeeded, None, false);
    let unknown = summary(
        TransferStatus::Failed,
        Some(TransferFailureKind::CommitUnknown),
        false,
    );
    let active = summary(TransferStatus::Transferring, None, false);
    let summaries = [ordinary, active, unknown];
    let projection = project_transfer_queue(&summaries, true, |_| false);

    assert_eq!(projection.visible_rows.len(), 3);
    assert_eq!(
        projection.visible_rows[2].failure_kind,
        Some(TransferFailureKind::CommitUnknown)
    );
    assert_eq!(
        projection.visible_rows[1].status,
        TransferStatus::Transferring
    );
    assert_eq!(projection.visible_rows[0].status, TransferStatus::Succeeded);
    assert_eq!(projection.clearable_history_count, 1);
    assert_eq!(projection.active_or_attention_count, 2);
}

/// When the same task appears in both the real-time summary and the recovery records, only one card
/// will be rendered. Only orphan records without a real-time summary will be displayed separately
/// as individual rows.
///
/// @author kongweiguang
#[test]
fn recovery_records_only_render_when_their_summary_is_absent() {
    let pending = summary(
        TransferStatus::Failed,
        Some(TransferFailureKind::CommitUnknown),
        true,
    );
    let linked = TransferRecoveryRecord {
        id: pending.id.clone(),
        origin: None,
        drag_staging: false,
        request: pending.request.clone(),
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: true,
        commit_unknown: true,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    };
    let orphan = TransferRecoveryRecord {
        id: TransferId::new(),
        ..linked.clone()
    };

    let merged = orphan_recovery_records(
        std::slice::from_ref(&linked),
        std::slice::from_ref(&pending),
    );
    assert!(
        merged.is_empty(),
        "the summary card already represents this recovery record"
    );

    let records = [linked, orphan.clone()];
    let standalone = orphan_recovery_records(&records, &[pending]);
    assert_eq!(standalone.len(), 1);
    assert_eq!(standalone[0].id, orphan.id);
}

/// Synonymous states and stages are displayed together, with only those stages that require attention are highlighted (e.g., checkpoint verification, source file validation, preparation for transmission).
///
/// @author kongweiguang
#[test]
fn transfer_status_phase_label_merges_synonymous_status_and_phase() {
    use kerminal_core::model::files::TransferPhase;

    let direction = crate::locale::text("上传", "Upload");

    let mut transferring = summary(TransferStatus::Transferring, None, false);
    transferring.phase = Some(TransferPhase::Transferring);
    assert_eq!(
        super::transfer_status_phase_label(direction.as_ref(), &transferring, false, false),
        format!(
            "{} · {}",
            direction,
            crate::locale::text("传输中", "Transferring")
        )
    );

    let mut committing = summary(TransferStatus::Committing, None, false);
    committing.phase = Some(TransferPhase::Committing);
    assert_eq!(
        super::transfer_status_phase_label(direction.as_ref(), &committing, false, false),
        format!(
            "{} · {}",
            direction,
            crate::locale::text("提交中", "Committing")
        )
    );

    let mut verifying_resume = summary(TransferStatus::Transferring, None, false);
    verifying_resume.phase = Some(TransferPhase::Verifying);
    verifying_resume.bytes_transferred = 1024;
    assert_eq!(
        super::transfer_status_phase_label(direction.as_ref(), &verifying_resume, false, false),
        format!(
            "{} · {} · {}",
            direction,
            crate::locale::text("传输中", "Transferring"),
            crate::locale::text("核对续传断点", "Checking resume checkpoint")
        )
    );

    let mut paused = summary(TransferStatus::Cancelled, None, false);
    paused.resumable = true;
    paused.phase = Some(TransferPhase::Transferring);
    assert_eq!(
        super::transfer_status_phase_label(direction.as_ref(), &paused, false, false),
        format!(
            "{} · {}",
            direction,
            crate::locale::text("已暂停", "Paused")
        )
    );
}

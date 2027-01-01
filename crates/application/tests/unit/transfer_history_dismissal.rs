//! Regression tests for panel cleanup: durable archiving, source isolation, and partial cancellation.
//!
//! @author kongweiguang

use super::*;
use crate::transfers::{
    InMemoryTransferRecoveryRepository, TransferRecoveryPage, TransferRecoveryRecord,
    TransferRecoveryRepository,
};

/// Once a paused task gains a successor it should become plain history, never leaving an old card that can neither continue nor ever be cleaned up.
///
/// @author kongweiguang
#[test]
fn retry_successor_releases_predecessor_pause_attention() {
    let (_, mut record, _, _) = cancelling_checkpoint_record();
    record.task.confirm_cancelled(true).unwrap();
    assert!(record.summary().resumable);
    record.task.set_retry_successor(TransferId::new()).unwrap();
    assert!(!record.summary().resumable);
    assert!(super::super::is_removable_history_record(&record));
}

/// Finished live tasks may keep evidence archived; orphans may only be dismissed without pending evidence, while unknown commits and pauses stay visible.
///
/// @author kongweiguang
#[tokio::test]
async fn dismissal_archives_safe_history_and_preserves_unresolved_evidence() {
    let (service, _, _, _) = service_for(BackendMode::NoChanges);
    let origin = TransferOrigin::SharedWorkbench;
    let (safe_id, mut safe) = terminal_record(TransferFailureKind::Connection, 1);
    safe.origin = Some(origin.clone());
    let ownership = TransferStagingOwnership {
        staging_destination: FileEndpoint::Local {
            path: "stage.partial".into(),
        },
        actual_destination: safe.task.request().destination.clone(),
        staging_owner: safe_id.clone(),
        staging_token: "a".repeat(32),
    };
    safe.staging_ownership = vec![ownership.clone()];
    service.persist_recovery_record(&safe).await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .insert(safe_id.clone(), safe);

    let (orphan_id, mut orphan) = terminal_record(TransferFailureKind::Connection, 2);
    orphan.origin = Some(origin.clone());
    service.persist_recovery_record(&orphan).await.unwrap();

    let (unknown_id, mut unknown) = terminal_record(TransferFailureKind::CommitUnknown, 3);
    unknown.origin = Some(origin.clone());
    service.persist_recovery_record(&unknown).await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .insert(unknown_id.clone(), unknown);

    let (paused_id, mut paused, _, _) = cancelling_checkpoint_record();
    paused.task.confirm_cancelled(true).unwrap();
    paused.origin = Some(origin.clone());
    service.persist_recovery_record(&paused).await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .insert(paused_id.clone(), paused);

    let (pending_id, mut pending) = terminal_record(TransferFailureKind::Connection, 4);
    pending.origin = Some(origin.clone());
    service.persist_recovery_record(&pending).await.unwrap();
    let mut pending_saved = service
        .inner
        .recovery_repository
        .list(CancellationToken::new())
        .await
        .unwrap()
        .into_iter()
        .find(|saved| saved.id == pending_id)
        .unwrap();
    pending_saved.cleanup_pending = true;
    service
        .inner
        .recovery_repository
        .upsert(pending_saved, CancellationToken::new())
        .await
        .unwrap();

    let (other_id, mut other) = terminal_record(TransferFailureKind::Connection, 5);
    other.origin = Some(TransferOrigin::TerminalPane(PaneId::new()));
    service.persist_recovery_record(&other).await.unwrap();

    service
        .dismiss_completed_for_origin(&origin, CancellationToken::new())
        .await
        .unwrap();
    assert!(service.get(&safe_id).await.is_err());
    assert!(service.get(&paused_id).await.is_ok());
    assert!(service.get(&unknown_id).await.is_ok());
    let remaining = service
        .inner
        .recovery_repository
        .list(CancellationToken::new())
        .await
        .unwrap();
    assert!(
        !remaining
            .iter()
            .any(|saved| saved.id == safe_id || saved.id == orphan_id)
    );
    for id in [&paused_id, &unknown_id, &pending_id, &other_id] {
        assert!(remaining.iter().any(|saved| &saved.id == id));
    }
    let archived = service
        .list_archived_recovery(None, 10, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(archived.records.len(), 2);
    assert_eq!(
        archived
            .records
            .iter()
            .find(|saved| saved.id == safe_id)
            .unwrap()
            .staging_ownership,
        vec![ownership]
    );
}

struct CancelAfterArchive {
    inner: InMemoryTransferRecoveryRepository,
    cancel_once: AtomicBool,
    error_once: AtomicBool,
}

#[async_trait]
impl TransferRecoveryRepository for CancelAfterArchive {
    /// Reuse real in-memory repository semantics, injecting cancellation only after archive confirmation.
    /// @author kongweiguang
    async fn list(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        self.inner.list(cancellation).await
    }

    /// Do not alter save behavior, so the test double cannot mask immutable archive constraints.
    /// @author kongweiguang
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        self.inner.upsert(record, cancellation).await
    }

    /// Deletion still obeys the repository cancellation gate.
    /// @author kongweiguang
    async fn remove(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        self.inner.remove(id, cancellation).await
    }

    /// Pin cancellation or unknown acknowledgement after a successful write, covering the boundary where the cold archive was written but active-file convergence failed.
    /// @author kongweiguang
    async fn archive(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        self.inner.archive(id, cancellation.clone()).await?;
        if self.cancel_once.swap(false, Ordering::AcqRel) {
            cancellation.cancel();
        }
        if self.error_once.swap(false, Ordering::AcqRel) {
            return Err(AppError::outcome_unknown("fixture archive receipt lost"));
        }
        Ok(())
    }

    /// The test verifies evidence persistence through the formal cold-archive projection.
    /// @author kongweiguang
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        cancellation: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        self.inner.list_archived(cursor, limit, cancellation).await
    }
}

/// The first archive confirmation removes the live card; mid-way cancellation keeps unarchived tasks continuable without reopening the cold archive.
///
/// @author kongweiguang
#[tokio::test]
async fn dismissal_cancellation_keeps_only_uncommitted_live_records() {
    let (base, _, _, _) = service_for(BackendMode::NoChanges);
    let service = TransferService::new_with_recovery_repository(
        base.inner.backends.to_vec(),
        Handle::current(),
        base.inner.options.clone(),
        base.inner.sftp_policy.clone(),
        Arc::new(CancelAfterArchive {
            inner: InMemoryTransferRecoveryRepository::default(),
            cancel_once: AtomicBool::new(true),
            error_once: AtomicBool::new(false),
        }),
        None,
    )
    .unwrap();
    let origin = TransferOrigin::SharedWorkbench;
    for sequence in 1..=2 {
        let (id, mut record) = terminal_record(TransferFailureKind::Connection, sequence);
        record.origin = Some(origin.clone());
        service.persist_recovery_record(&record).await.unwrap();
        service.inner.records.lock().await.insert(id, record);
    }
    let error = service
        .dismiss_completed_for_origin(&origin, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    let live = service.list_for_origin(&origin).await;
    assert_eq!(live.len(), 1);
    let archived = service
        .list_archived_recovery(None, 10, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(archived.records.len(), 1);
    assert_ne!(live[0].id, archived.records[0].id);
    service
        .dismiss_completed_for_origin(&origin, CancellationToken::new())
        .await
        .unwrap();
    assert!(service.list_for_origin(&origin).await.is_empty());
    assert!(
        service
            .list_recovery_for_origin(&origin, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        service
            .list_archived_recovery(None, 10, CancellationToken::new())
            .await
            .unwrap()
            .records
            .len(),
        2
    );
}

/// A lost acknowledgement after archive commit must not resume the old ID; the original material is kept, and plain retry uses a new ID to avoid the immutable cold archive.
///
/// @author kongweiguang
#[tokio::test]
async fn dismissal_unknown_archive_receipt_revokes_only_live_resume() {
    let (base, _, _, _) = service_for(BackendMode::NoChanges);
    let service = TransferService::new_with_recovery_repository(
        base.inner.backends.to_vec(),
        Handle::current(),
        base.inner.options.clone(),
        base.inner.sftp_policy.clone(),
        Arc::new(CancelAfterArchive {
            inner: InMemoryTransferRecoveryRepository::default(),
            cancel_once: AtomicBool::new(false),
            error_once: AtomicBool::new(true),
        }),
        None,
    )
    .unwrap();
    let origin = TransferOrigin::SharedWorkbench;
    let (id, mut record, checkpoint, _) = cancelling_checkpoint_record();
    let mut request = record.task.request().clone();
    request.source = FileEndpoint::remote(HostId::new(), "/source.bin").unwrap();
    let mut task = TransferTask::queued(id.clone(), request).unwrap();
    task.begin_connecting().unwrap();
    task.begin_transferring(Some(checkpoint.source_revision.size))
        .unwrap();
    task.select_actual_destination(checkpoint.actual_destination.clone())
        .unwrap();
    task.record_progress(
        checkpoint.confirmed_bytes,
        Some(checkpoint.source_revision.size),
    )
    .unwrap();
    task.fail(
        TransferFailureKind::Connection,
        "fixture failed".into(),
        true,
        true,
    )
    .unwrap();
    record.task = task;
    record.origin = Some(origin.clone());
    service.persist_recovery_record(&record).await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .insert(id.clone(), record);
    assert!(service.get(&id).await.unwrap().resumable);

    let error = service
        .dismiss_completed_for_origin(&origin, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert!(!service.get(&id).await.unwrap().resumable);
    assert!(service.resume(&id).await.is_err());
    let archived = service
        .list_archived_recovery(None, 10, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(archived.records.len(), 1);
    assert_eq!(archived.records[0].checkpoint, Some(checkpoint));
    let retried = service.retry(&id).await.expect("new ID remains retryable");
    assert_ne!(retried.id, id);
    service
        .dismiss_completed_for_origin(&origin, CancellationToken::new())
        .await
        .unwrap();
    assert!(service.get(&id).await.is_err());
}

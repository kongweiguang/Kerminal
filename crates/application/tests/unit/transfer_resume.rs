//! State, ownership, and pre-write gate regression of same-record resume.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_domain::{
    files::{
        ConflictPolicy, FileEndpoint, FileRevision, TransferFailureKind, TransferKind,
        TransferRequest, TransferStatus,
    },
    identity::{HostId, TransferId},
};
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::super::{
    InMemoryTransferRecoveryRepository, SftpTransferPolicySnapshot, SftpTransferPolicyStore,
    ShutdownWorkerOwner, TransferBackend, TransferCheckpoint, TransferCleanupState,
    TransferExecutionContext, TransferExecutionError, TransferExecutionFailure, TransferPhase,
    TransferProgressUpdate, TransferQueueOptions, TransferRecoveryRecord,
    TransferRecoveryRepository, TransferResourceCleanup, TransferService, TransferStagingOwnership,
};
use crate::{
    AppError, AppResult, PublicErrorCode,
    platform::external_launch::{ExternalTargetLease, ExternalTargetLeaseOwner},
    preferences::SftpPerformanceSettings,
    transfers::{TransferExecutionResult, TransferOrigin, TransferRecoveryPage},
};

struct ResumeBackend {
    attempts: AtomicUsize,
    initial_digest: Option<String>,
    initial_checkpoint_bytes: u64,
    first_started: Notify,
    continued: Notify,
    release: Notify,
    resumed: Mutex<
        Vec<(
            TransferId,
            TransferCheckpoint,
            Option<SftpTransferPolicySnapshot>,
        )>,
    >,
}

#[async_trait]
impl TransferBackend for ResumeBackend {
    /// The controlled backend only verifies queue constraints and performs no real file or network operations.
    fn supports(&self, _request: &TransferRequest) -> bool {
        true
    }

    /// Pin the SFTP strategy to verify settings changes never replace the original task snapshot.
    fn uses_sftp_policy(&self, _request: &TransferRequest) -> bool {
        true
    }

    /// The first round publishes verifiable staging and waits for pause; resume provides the full summary after confirming all bytes.
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        context: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let destination = FileEndpoint::Local {
            path: "target (1).bin".into(),
        };
        context
            .progress
            .begin_transfer(Some(100))
            .await
            .expect("begin transfer");
        if let Some(checkpoint) = context.resume_from.clone() {
            self.resumed.lock().expect("test mutex").push((
                context.transfer_id.clone(),
                checkpoint.clone(),
                context.sftp_policy,
            ));
            self.continued.notify_one();
            tokio::select! {
                _ = self.release.notified() => {}
                _ = context.cancellation.cancelled() => return Err(TransferExecutionError::Cancelled {
                    checkpoint: context.resume_from,
                    actual_destination: Some(destination),
                }),
            }
            context.progress.report(TransferProgressUpdate {
                confirmed_bytes: 100,
                total_bytes: Some(100),
                phase: TransferPhase::Transferring,
                actual_destination: Some(destination.clone()),
                checkpoint: None,
                activity_sequence: 1,
            });
            let final_digest = checkpoint
                .source_revision
                .content_digest
                .clone()
                .unwrap_or_else(|| {
                    if checkpoint.confirmed_bytes == 100 {
                        checkpoint.confirmed_prefix_sha256.clone()
                    } else {
                        "d".repeat(64)
                    }
                });
            let mut final_checkpoint = checkpoint;
            final_checkpoint.confirmed_bytes = 100;
            final_checkpoint.confirmed_prefix_sha256 = final_digest.clone();
            final_checkpoint.source_revision.content_digest = Some(final_digest);
            context
                .progress
                .begin_commit(destination.clone(), 100, Some(100), Some(final_checkpoint))
                .await
                .expect("commit permit");
            context
                .progress
                .record_committed_entry(100)
                .await
                .expect("commit receipt");
            context
                .progress
                .finish_commit()
                .await
                .expect("commit barrier");
            return Ok(TransferExecutionResult {
                actual_destination: destination,
                total_bytes: Some(100),
                skipped: false,
                unchanged: false,
            });
        }
        let checkpoint = TransferCheckpoint {
            source_revision: FileRevision {
                size: 100,
                modified: None,
                permissions: None,
                content_digest: self.initial_digest.clone(),
            },
            confirmed_bytes: self.initial_checkpoint_bytes,
            confirmed_prefix_sha256: "c".repeat(64),
            staging_owner: context.transfer_id.clone(),
            staging_destination: FileEndpoint::Local {
                path: ".target.partial".into(),
            },
            staging_token: "a".repeat(32),
            actual_destination: destination.clone(),
        };
        context
            .progress
            .register_staging(TransferStagingOwnership {
                staging_destination: checkpoint.staging_destination.clone(),
                actual_destination: destination.clone(),
                staging_owner: checkpoint.staging_owner.clone(),
                staging_token: checkpoint.staging_token.clone(),
            })
            .await
            .expect("register staging");
        context.progress.report(TransferProgressUpdate {
            confirmed_bytes: self.initial_checkpoint_bytes,
            total_bytes: Some(100),
            phase: TransferPhase::Transferring,
            actual_destination: Some(destination.clone()),
            checkpoint: Some(checkpoint.clone()),
            activity_sequence: 1,
        });
        self.first_started.notify_one();
        context.cancellation.cancelled().await;
        Err(TransferExecutionError::Cancelled {
            checkpoint: Some(checkpoint),
            actual_destination: Some(destination),
        })
    }
}

#[derive(Default)]
struct SwitchableRepository {
    inner: InMemoryTransferRecoveryRepository,
    fail_writes: AtomicBool,
}

#[async_trait]
impl TransferRecoveryRepository for SwitchableRepository {
    /// Reads still go to the real in-memory implementation, isolating failure scenarios of the write gate.
    async fn list(&self, token: CancellationToken) -> AppResult<Vec<TransferRecoveryRecord>> {
        self.inner.list(token).await
    }
    /// Refuse full save when the test specifies, ensuring failure never starts a new worker.
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        token: CancellationToken,
    ) -> AppResult<()> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("受控恢复写入失败"));
        }
        self.inner.upsert(record, token).await
    }
    /// Deletion uses the in-memory repository as-is, preventing the double from altering lifecycle semantics.
    async fn remove(&self, id: &TransferId, token: CancellationToken) -> AppResult<()> {
        self.inner.remove(id, token).await
    }
    /// Explicitly proxy the archive interface, preventing the double from masking business constraints.
    async fn archive(&self, id: &TransferId, token: CancellationToken) -> AppResult<()> {
        self.inner.archive(id, token).await
    }
    /// Explicitly proxy archive paging, keeping the repository contract complete.
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        token: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        self.inner.list_archived(cursor, limit, token).await
    }
}

/// Each test owns independent backend gates and repositories, never touching user configuration or shared directories.
///
/// @author kongweiguang
fn fixture(
    shutdown_timeout: Duration,
) -> (
    TransferService,
    Arc<ResumeBackend>,
    Arc<SwitchableRepository>,
    TransferRequest,
) {
    fixture_with_checkpoint(shutdown_timeout, Some("b".repeat(64)), 40)
}

/// Independently specify initial summaries and progress, covering both legacy checkpoints and checkpoints that reached end-of-file without reading EOF.
///
/// @author kongweiguang
fn fixture_with_checkpoint(
    shutdown_timeout: Duration,
    initial_digest: Option<String>,
    initial_checkpoint_bytes: u64,
) -> (
    TransferService,
    Arc<ResumeBackend>,
    Arc<SwitchableRepository>,
    TransferRequest,
) {
    let backend = Arc::new(ResumeBackend {
        attempts: AtomicUsize::new(0),
        initial_digest,
        initial_checkpoint_bytes,
        first_started: Notify::new(),
        continued: Notify::new(),
        release: Notify::new(),
        resumed: Mutex::new(Vec::new()),
    });
    let repository = Arc::new(SwitchableRepository::default());
    let options = TransferQueueOptions {
        shutdown_timeout,
        ..TransferQueueOptions::default()
    };
    let service = TransferService::new_with_recovery_repository(
        vec![backend.clone()],
        tokio::runtime::Handle::current(),
        options,
        SftpTransferPolicyStore::new(SftpPerformanceSettings::default()).expect("policy"),
        repository.clone(),
        None,
    )
    .expect("queue");
    let request = TransferRequest {
        source: FileEndpoint::Local {
            path: "source.bin".into(),
        },
        destination: FileEndpoint::Local {
            path: "target.bin".into(),
        },
        kind: TransferKind::File,
        conflict_policy: ConflictPolicy::Rename,
        idle_timeout_seconds: None,
    };
    (service, backend, repository, request)
}

/// Wait for specific real states instead of inferring background thread execution from broadcast timing or fixed delays.
///
/// @author kongweiguang
async fn wait_status(service: &TransferService, id: &TransferId, status: TransferStatus) {
    timeout(Duration::from_secs(3), async {
        loop {
            if service.get(id).await.expect("record").status == status {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("status deadline");
}

/// Cancel only after confirming the specified checkpoint entered the queue, avoiding test scheduling covering the real progress-acknowledgement boundary.
///
/// @author kongweiguang
async fn pause(
    service: &TransferService,
    backend: &ResumeBackend,
    request: TransferRequest,
    lease: Option<&ExternalTargetLease>,
) -> TransferId {
    let task = match lease {
        Some(lease) => service.enqueue_with_external_target(request, lease).await,
        None => service.enqueue(request).await,
    }
    .expect("enqueue");
    backend.first_started.notified().await;
    timeout(Duration::from_secs(3), async {
        loop {
            if service
                .get(&task.id)
                .await
                .expect("record")
                .bytes_transferred
                == backend.initial_checkpoint_bytes
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("checkpoint deadline");
    service.cancel(&task.id).await.expect("cancel");
    wait_status(service, &task.id, TransferStatus::Cancelled).await;
    task.id
}

/// Partial checkpoints without a full summary and pre-EOF full-length checkpoints must all be preserved, resumed, and have summaries completed at commit.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_accepts_checkpoints_without_complete_source_digest() {
    for confirmed_bytes in [40, 100] {
        let (service, backend, repository, request) =
            fixture_with_checkpoint(Duration::from_secs(2), None, confirmed_bytes);
        let id = pause(&service, &backend, request, None).await;
        assert!(service.get(&id).await.unwrap().resumable);
        let saved = repository.list(CancellationToken::new()).await.unwrap();
        let checkpoint = saved[0].checkpoint.as_ref().unwrap();
        assert_eq!(checkpoint.confirmed_bytes, confirmed_bytes);
        assert_eq!(checkpoint.source_revision.content_digest, None);

        assert_eq!(service.resume(&id).await.unwrap().id, id);
        timeout(Duration::from_secs(2), backend.continued.notified())
            .await
            .expect("resume deadline");
        let resumed = backend.resumed.lock().unwrap()[0].1.clone();
        assert_eq!(resumed, *checkpoint);
        backend.release.notify_one();
        wait_status(&service, &id, TransferStatus::Succeeded).await;
        service.shutdown().await.unwrap();
    }
}

/// Legacy full summaries, metadata, and same-offset prefixes once confirmed must never be replaced by progress or receipts.
///
/// @author kongweiguang
#[tokio::test]
async fn checkpoint_updates_cannot_replace_confirmed_evidence() {
    let (service, backend, _, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    {
        let mut records = service.inner.records.lock().await;
        let record = records.get_mut(&id).unwrap();
        let original = record.checkpoint.clone().unwrap();
        assert!(super::super::checkpoint_can_advance(record, &original, 40));

        let mut candidates = Vec::new();
        let mut downgraded = original.clone();
        downgraded.source_revision.content_digest = None;
        candidates.push(downgraded);
        let mut replaced = original.clone();
        replaced.source_revision.content_digest = Some("d".repeat(64));
        candidates.push(replaced);
        let mut changed_metadata = original.clone();
        changed_metadata.source_revision.modified = Some("different".into());
        candidates.push(changed_metadata);
        let mut changed_owner = original.clone();
        changed_owner.staging_owner = TransferId::new();
        candidates.push(changed_owner);
        let mut changed_token = original.clone();
        changed_token.staging_token = "f".repeat(32);
        candidates.push(changed_token);
        let mut changed_prefix = original.clone();
        changed_prefix.confirmed_prefix_sha256 = "d".repeat(64);
        candidates.push(changed_prefix);
        let mut regressed = original.clone();
        regressed.confirmed_bytes = 39;
        candidates.push(regressed);
        for candidate in candidates {
            assert!(!super::super::checkpoint_can_advance(
                record, &candidate, 40
            ));
        }

        record
            .checkpoint
            .as_mut()
            .unwrap()
            .source_revision
            .content_digest = None;
        assert!(!super::super::checkpoint_can_advance(record, &original, 40));
    }
    service.shutdown().await.unwrap();
}

/// Cancelling again before resume starts must preserve the original checkpoint; resumption stays possible after that worker round exits.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelling_queued_resume_keeps_checkpoint_for_next_resume() {
    let (service, backend, _, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    let checkpoint = service
        .inner
        .records
        .lock()
        .await
        .get(&id)
        .unwrap()
        .checkpoint
        .clone()
        .unwrap();

    let (queued, cancelled) = tokio::task::unconstrained(async {
        let queued = service.resume(&id).await.expect("first resume");
        let cancelled = service.cancel(&id).await.expect("queued cancellation");
        (queued, cancelled)
    })
    .await;
    assert_eq!(queued.id, id);
    assert_eq!(queued.status, TransferStatus::Queued);
    assert!(!queued.retryable && !queued.resumable);
    assert_eq!(cancelled.id, id);
    assert_eq!(cancelled.status, TransferStatus::Cancelled);
    assert!(cancelled.retryable && cancelled.resumable);
    assert_eq!(
        (cancelled.bytes_transferred, cancelled.total_bytes),
        (40, Some(100))
    );
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        service
            .inner
            .records
            .lock()
            .await
            .get(&id)
            .unwrap()
            .checkpoint,
        Some(checkpoint.clone())
    );

    let resumed = service.resume(&id).await.expect("second resume");
    assert_eq!(resumed.id, id);
    assert_eq!(resumed.status, TransferStatus::Queued);
    timeout(Duration::from_secs(2), backend.continued.notified())
        .await
        .expect("resumed worker deadline");
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(backend.resumed.lock().unwrap()[0].1, checkpoint);
    assert_eq!(service.list().await.len(), 1);
    backend.release.notify_one();
    wait_status(&service, &id, TransferStatus::Succeeded).await;
    service.shutdown().await.expect("join");
}

/// Concurrent continues start only one round, with original ID, ordering, source configuration, and staging owner always unchanged.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_preserves_identity_checkpoint_and_frozen_policy_under_concurrency() {
    let (service, backend, repository, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    let (sequence, checkpoint, policy) = {
        let mut records = service.inner.records.lock().await;
        let record = records.get_mut(&id).expect("paused record");
        record.origin = Some(TransferOrigin::SharedWorkbench);
        (
            record.sequence,
            record.checkpoint.clone().unwrap(),
            record.sftp_policy,
        )
    };
    service
        .inner
        .sftp_policy
        .update(SftpPerformanceSettings {
            idle_timeout_seconds: 240,
            ..SftpPerformanceSettings::default()
        })
        .unwrap();
    let (first, second) = tokio::join!(service.resume(&id), service.resume(&id));
    assert_eq!(first.unwrap().id, id);
    assert_eq!(second.unwrap().id, id);
    timeout(Duration::from_secs(2), backend.continued.notified())
        .await
        .unwrap();
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 2);
    let observed = backend.resumed.lock().unwrap().clone();
    assert_eq!(observed, vec![(id.clone(), checkpoint.clone(), policy)]);
    assert_eq!(
        service
            .inner
            .records
            .lock()
            .await
            .get(&id)
            .unwrap()
            .sequence,
        sequence
    );
    assert_eq!(service.list().await.len(), 1);
    assert_eq!(
        service
            .list_for_origin(&TransferOrigin::SharedWorkbench)
            .await
            .len(),
        1
    );
    let saved = repository.list(CancellationToken::new()).await.unwrap();
    assert_eq!(saved[0].origin, Some(TransferOrigin::SharedWorkbench));
    service.cancel(&id).await.unwrap();
    wait_status(&service, &id, TransferStatus::Cancelled).await;
    assert_eq!(service.resume(&id).await.unwrap().id, id);
    timeout(Duration::from_secs(2), backend.continued.notified())
        .await
        .unwrap();
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        backend.resumed.lock().unwrap().last().unwrap().1,
        checkpoint
    );
    backend.release.notify_one();
    wait_status(&service, &id, TransferStatus::Succeeded).await;
    service.shutdown().await.expect("join");
}

/// Both timeout and caller-future abort keep the same old handle; a new round may only start after the late receipt finishes.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_retains_delayed_worker_across_timeout_and_caller_cancellation() {
    let (service, backend, _, request) = fixture(Duration::from_millis(180));
    let id = pause(&service, &backend, request, None).await;
    let previous = service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker
        .take()
        .unwrap();
    previous.await.unwrap();
    let gate = Arc::new(Notify::new());
    let worker_gate = gate.clone();
    let worker_service = service.clone();
    let worker_id = id.clone();
    let late = tokio::spawn(async move {
        worker_gate.notified().await;
        worker_service
            .finish_failure(
                &worker_id,
                TransferExecutionFailure::new(
                    TransferFailureKind::Connection,
                    false,
                    false,
                    None,
                    None,
                    TransferCleanupState::Released,
                ),
            )
            .await;
    });
    service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker = Some(late);
    assert_eq!(
        service.resume(&id).await.unwrap_err().public_code(),
        PublicErrorCode::Timeout
    );
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    let resume_service = service.clone();
    let resume_id = id.clone();
    let waiting = tokio::spawn(async move { resume_service.resume(&resume_id).await });
    sleep(Duration::from_millis(20)).await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert!(service.inner.shutdown_workers.lock().await.iter().any(|owner| matches!(owner, ShutdownWorkerOwner::Running { id: owner_id, .. } if owner_id == &id)));
    gate.notify_one();
    assert_eq!(service.resume(&id).await.unwrap().id, id);
    timeout(Duration::from_secs(2), backend.continued.notified())
        .await
        .unwrap();
    assert_eq!(
        service.get(&id).await.unwrap().status,
        TransferStatus::Transferring
    );
    backend.release.notify_one();
    wait_status(&service, &id, TransferStatus::Succeeded).await;
    service.shutdown().await.unwrap();
}

/// Pre-write persistence failure keeps the original terminal state and checkpoint; no new worker may be created before explicit retry succeeds.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_persistence_failure_leaves_original_record_unchanged() {
    let (service, backend, repository, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    let previous = service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker
        .take()
        .unwrap();
    previous.await.unwrap();
    let before = service.get(&id).await.unwrap();
    repository.fail_writes.store(true, Ordering::SeqCst);
    assert!(service.resume(&id).await.is_err());
    assert_eq!(service.get(&id).await.unwrap(), before);
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    repository.fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(service.resume(&id).await.unwrap().id, id);
    timeout(Duration::from_secs(2), backend.continued.notified())
        .await
        .unwrap();
    backend.release.notify_one();
    wait_status(&service, &id, TransferStatus::Succeeded).await;
    service.shutdown().await.unwrap();
}

struct PendingCleanup;

#[async_trait]
impl TransferResourceCleanup for PendingCleanup {
    /// The cleanup double keeps owner identity; the test only verifies rejection at the resume entry.
    async fn cleanup_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

/// Incomplete cleanup, corrupted checkpoints, and existing successors each refuse resume, with original execution counts unchanged.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_rejects_pending_cleanup_untrusted_checkpoint_and_successor() {
    let (service, backend, _, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    let previous = service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker
        .take()
        .unwrap();
    previous.await.unwrap();
    {
        let mut records = service.inner.records.lock().await;
        records.get_mut(&id).unwrap().cleanup_owner = Some(Arc::new(PendingCleanup));
    }
    assert!(service.resume(&id).await.is_err());
    {
        let mut records = service.inner.records.lock().await;
        let record = records.get_mut(&id).unwrap();
        record.cleanup_owner = None;
        record.checkpoint.as_mut().unwrap().staging_token = "invalid".into();
    }
    assert!(service.resume(&id).await.is_err());
    {
        let mut records = service.inner.records.lock().await;
        let record = records.get_mut(&id).unwrap();
        record.checkpoint.as_mut().unwrap().staging_token = "a".repeat(32);
        record.task.set_retry_successor(TransferId::new()).unwrap();
    }
    assert!(service.resume(&id).await.is_err());
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    service.shutdown().await.unwrap();
}

/// Owners whose join failed must be persistently retained; neither later resume nor close may treat the exception as reclaimed.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_retains_worker_join_failure() {
    let (service, backend, _, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    let previous = service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker
        .take()
        .unwrap();
    previous.await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker = Some(tokio::spawn(async {
        panic!("受控 worker 退出异常");
    }));
    assert_eq!(
        service.resume(&id).await.unwrap_err().public_code(),
        PublicErrorCode::Infrastructure
    );
    assert_eq!(
        service.resume(&id).await.unwrap_err().public_code(),
        PublicErrorCode::Infrastructure
    );
    assert!(service.inner.shutdown_workers.lock().await.iter().any(|owner| matches!(owner, ShutdownWorkerOwner::JoinFailed { id: owner_id, .. } if owner_id == &id)));
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    assert!(service.shutdown().await.is_err());
}

/// With neither handle nor completion receipt, never assume the old thread already exited.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_rejects_missing_worker_completion_evidence() {
    let (service, backend, _, request) = fixture(Duration::from_secs(2));
    let id = pause(&service, &backend, request, None).await;
    let previous = service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .worker
        .take()
        .unwrap();
    previous.await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .attempt_finished = false;
    assert_eq!(
        service.resume(&id).await.unwrap_err().public_code(),
        PublicErrorCode::Conflict
    );
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    service
        .inner
        .records
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .attempt_finished = true;
    service.shutdown().await.unwrap();
}

struct LeaseOwner;

impl ExternalTargetLeaseOwner for LeaseOwner {
    /// All test scopes can be re-retained, isolating HostId validation itself.
    fn retain_scope(&self, _host_id: &HostId) -> AppResult<()> {
        Ok(())
    }
    /// Test scopes hold no external resources and only honor the release interface.
    fn release_scope(&self, _host_id: &HostId) {}
}

/// External targets must re-present the exact original HostId; wrong targets and missing leases must never start resume.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_requires_matching_external_target_lease() {
    let (service, backend, _, mut request) = fixture(Duration::from_secs(2));
    let host = HostId::parse("external:resume-test").unwrap();
    let lease = ExternalTargetLease::new_registered(host.clone(), Arc::new(LeaseOwner)).unwrap();
    let other = ExternalTargetLease::new_registered(
        HostId::parse("external:other").unwrap(),
        Arc::new(LeaseOwner),
    )
    .unwrap();
    request.source = FileEndpoint::remote(host, "/source.bin").unwrap();
    let id = pause(&service, &backend, request, Some(&lease)).await;
    assert!(service.resume(&id).await.is_err());
    assert!(
        service
            .resume_with_external_target(&id, &other)
            .await
            .is_err()
    );
    assert_eq!(
        service
            .resume_with_external_target(&id, &lease)
            .await
            .unwrap()
            .id,
        id
    );
    timeout(Duration::from_secs(2), backend.continued.notified())
        .await
        .unwrap();
    backend.release.notify_one();
    wait_status(&service, &id, TransferStatus::Succeeded).await;
    service.shutdown().await.unwrap();
}

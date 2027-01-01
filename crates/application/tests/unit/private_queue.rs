//! Asynchronous race regression tests for transfer commit permission and cancellation.
//!
//! @author kongweiguang

#[path = "transfer_history_dismissal.rs"]
mod history_dismissal;
#[path = "transfer_query_scope.rs"]
mod query_scope;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::{TransferRecord, prune_history};
use crate::transfers::{
    TransferBackend, TransferCheckpoint, TransferCleanupState, TransferExecutionContext,
    TransferExecutionError, TransferExecutionFailure, TransferExecutionResult, TransferOrigin,
    TransferPhase, TransferProgressUpdate, TransferQueueEvent, TransferQueueOptions,
    TransferResourceCleanup, TransferService, TransferStagingOwnership,
};
use crate::{
    AppError, AppResult, PublicErrorCode,
    platform::external_launch::{ExternalTargetLease, ExternalTargetLeaseOwner},
    preferences::SftpPerformanceSettings,
};
use async_trait::async_trait;
use kerminal_domain::{
    files::{
        ConflictPolicy, FileEndpoint, FileRevision, TransferFailureKind, TransferKind,
        TransferRequest, TransferStatus, TransferTask,
    },
    identity::{HostId, PaneId, TabId, TransferId},
};
use tokio::{
    runtime::Handle,
    sync::{Notify, broadcast, oneshot},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum BackendMode {
    NoChanges,
    NoChangesAfterNoEffectItem,
    CancelAfterNoChangesBarrier,
    CancelDuringTraversal,
    PanicBeforeCommit,
    FailBeforeCommit,
    FailWithPendingCleanup,
    CancelBeforeAcknowledgment,
    CancelAfterAcknowledgment,
    LoseCommitReceipt,
    CancelBetweenItems,
    FailAfterFirstReceipt,
    CommitThenRetainCleanupOwner,
    ProgressTelemetry,
    PhaseTransitions,
}

struct FakeTransferBackend {
    mode: BackendMode,
    cleanup_owner: Arc<RetryableCleanup>,
    started: Notify,
    release_commit_request: Notify,
    commit_request_enqueued: Mutex<Option<oneshot::Sender<()>>>,
    acknowledgment_received: Notify,
    release_after_acknowledgment: Notify,
    first_receipt_recorded: Notify,
    release_after_first_receipt: Notify,
    no_changes_finalized: Notify,
    release_after_nochanges: Notify,
    verification_reported: Notify,
    release_after_verification: Notify,
    transfer_reported: Notify,
    release_after_transfer: Notify,
    rename_applied: AtomicBool,
}

struct RetryableCleanup {
    attempts: AtomicUsize,
    cleaned: AtomicBool,
}

#[async_trait]
impl TransferResourceCleanup for RetryableCleanup {
    /// Simulate timeout the first time and confirm the same owner resources are released the second time.
    async fn cleanup_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        if self.attempts.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err(AppError::timeout("受控清理超时"));
        }
        self.cleaned.store(true, Ordering::Release);
        Ok(())
    }
}

impl FakeTransferBackend {
    /// Build independent gates and transfer-result records for each race test, avoiding shared-state interference under parallel test execution.
    ///
    /// @author kongweiguang
    fn new(mode: BackendMode) -> (Self, oneshot::Receiver<()>) {
        let (commit_request_enqueued, request_receiver) = oneshot::channel();
        (
            Self {
                mode,
                cleanup_owner: Arc::new(RetryableCleanup {
                    attempts: AtomicUsize::new(0),
                    cleaned: AtomicBool::new(false),
                }),
                started: Notify::new(),
                release_commit_request: Notify::new(),
                commit_request_enqueued: Mutex::new(Some(commit_request_enqueued)),
                acknowledgment_received: Notify::new(),
                release_after_acknowledgment: Notify::new(),
                first_receipt_recorded: Notify::new(),
                release_after_first_receipt: Notify::new(),
                no_changes_finalized: Notify::new(),
                release_after_nochanges: Notify::new(),
                verification_reported: Notify::new(),
                release_after_verification: Notify::new(),
                transfer_reported: Notify::new(),
                release_after_transfer: Notify::new(),
                rename_applied: AtomicBool::new(false),
            },
            request_receiver,
        )
    }
}

#[async_trait]
impl TransferBackend for FakeTransferBackend {
    /// The test adapter only simulates Remote-to-Local transfer requests.
    fn supports(&self, request: &TransferRequest) -> bool {
        matches!(request.source, FileEndpoint::Remote { .. })
            && matches!(request.destination, FileEndpoint::Local { .. })
    }

    /// The test backend simulates SFTP policy consumers, verifying new tasks capture the latest threshold while old summaries stay unchanged.
    fn uses_sftp_policy(&self, _request: &TransferRequest) -> bool {
        true
    }

    /// Use controlled commit permission to simulate the pre/post atomic-rename boundary, and optionally a lost server receipt after success.
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        context: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        let destination = context.request.destination.clone();
        if matches!(self.mode, BackendMode::FailWithPendingCleanup) {
            return Err(TransferExecutionError::Failed(
                TransferExecutionFailure::new(
                    TransferFailureKind::Connection,
                    true,
                    false,
                    None,
                    Some(destination),
                    TransferCleanupState::pending(self.cleanup_owner.clone()),
                ),
            ));
        }
        if matches!(
            self.mode,
            BackendMode::NoChanges
                | BackendMode::NoChangesAfterNoEffectItem
                | BackendMode::CancelAfterNoChangesBarrier
                | BackendMode::CancelDuringTraversal
        ) {
            context
                .progress
                .begin_transfer(Some(0))
                .await
                .expect("directory traversal starts before final classification");
            context.progress.report(TransferProgressUpdate {
                confirmed_bytes: 0,
                total_bytes: Some(0),
                phase: TransferPhase::Transferring,
                actual_destination: Some(destination.clone()),
                checkpoint: None,
                activity_sequence: 0,
            });
            if matches!(
                self.mode,
                BackendMode::NoChangesAfterNoEffectItem | BackendMode::CancelAfterNoChangesBarrier
            ) {
                context
                    .progress
                    .begin_commit(destination.clone(), 0, Some(0), None)
                    .await
                    .expect("an item may enter commit before the server confirms no change");
                let summary = context
                    .progress
                    .confirm_no_change()
                    .await
                    .expect("an explicit no-side-effect response releases the item permit");
                assert_eq!(summary.committed_entries(), 0);
            }
            if matches!(
                self.mode,
                BackendMode::NoChanges
                    | BackendMode::NoChangesAfterNoEffectItem
                    | BackendMode::CancelAfterNoChangesBarrier
            ) {
                let summary = context
                    .progress
                    .finish_no_changes()
                    .await
                    .expect("complete traversal can finalize without receipts");
                assert_eq!(summary.committed_entries(), 0);
                if matches!(self.mode, BackendMode::CancelAfterNoChangesBarrier) {
                    self.no_changes_finalized.notify_one();
                    self.release_after_nochanges.notified().await;
                }
                return Ok(TransferExecutionResult {
                    actual_destination: destination,
                    total_bytes: Some(0),
                    skipped: false,
                    unchanged: true,
                });
            }
            self.started.notify_one();
            context.cancellation.cancelled().await;
            return Err(TransferExecutionError::Cancelled {
                checkpoint: None,
                actual_destination: Some(destination),
            });
        }
        let total_bytes = match self.mode {
            BackendMode::CancelBetweenItems | BackendMode::FailAfterFirstReceipt => 2,
            BackendMode::NoChanges
            | BackendMode::NoChangesAfterNoEffectItem
            | BackendMode::CancelAfterNoChangesBarrier
            | BackendMode::CancelDuringTraversal => 0,
            _ => 1,
        };
        context
            .progress
            .begin_transfer(Some(total_bytes))
            .await
            .expect("transfer state is acknowledged before byte progress");
        if matches!(self.mode, BackendMode::PhaseTransitions) {
            context.progress.report(TransferProgressUpdate {
                confirmed_bytes: 0,
                total_bytes: Some(total_bytes),
                phase: TransferPhase::Verifying,
                actual_destination: Some(destination.clone()),
                checkpoint: None,
                activity_sequence: 0,
            });
            self.verification_reported.notify_one();
            self.release_after_verification.notified().await;
        }
        if matches!(self.mode, BackendMode::ProgressTelemetry) {
            sleep(Duration::from_millis(25)).await;
        }
        if matches!(self.mode, BackendMode::FailBeforeCommit) {
            return Err(TransferExecutionError::Failed(
                TransferExecutionFailure::new(
                    TransferFailureKind::Connection,
                    true,
                    false,
                    None,
                    Some(destination),
                    TransferCleanupState::Released,
                ),
            ));
        }
        context.progress.report(TransferProgressUpdate {
            confirmed_bytes: 1,
            total_bytes: Some(total_bytes),
            phase: TransferPhase::Transferring,
            actual_destination: Some(destination.clone()),
            checkpoint: None,
            activity_sequence: 0,
        });
        if matches!(self.mode, BackendMode::PhaseTransitions) {
            self.transfer_reported.notify_one();
            self.release_after_transfer.notified().await;
        }

        if matches!(self.mode, BackendMode::PanicBeforeCommit) {
            self.started.notify_one();
            panic!("受控测试后端在提交许可前 panic");
        }

        if matches!(self.mode, BackendMode::CancelBeforeAcknowledgment) {
            self.started.notify_one();
            self.release_commit_request.notified().await;
        }

        let enqueued = self
            .commit_request_enqueued
            .lock()
            .expect("test mutex is not poisoned")
            .take()
            .expect("commit request is issued once");
        let result = context.progress.request_commit(
            destination.clone(),
            total_bytes,
            Some(total_bytes),
            None,
            Some(enqueued),
        );

        if result.await.is_err() {
            return Err(TransferExecutionError::Cancelled {
                checkpoint: None,
                actual_destination: Some(destination),
            });
        }

        match self.mode {
            BackendMode::NoChanges
            | BackendMode::NoChangesAfterNoEffectItem
            | BackendMode::CancelAfterNoChangesBarrier
            | BackendMode::CancelDuringTraversal => {
                unreachable!("目录 no-change 场景已在前置路径结束")
            }
            BackendMode::PanicBeforeCommit => unreachable!("panic 场景已提前结束"),
            BackendMode::FailBeforeCommit => unreachable!("传输前失败场景已提前结束"),
            BackendMode::FailWithPendingCleanup => unreachable!("待清理场景已提前结束"),
            BackendMode::CancelBeforeAcknowledgment => {
                self.rename_applied.store(true, Ordering::Release);
            }
            BackendMode::CancelAfterAcknowledgment => {
                self.acknowledgment_received.notify_one();
                self.release_after_acknowledgment.notified().await;
                self.rename_applied.store(true, Ordering::Release);
                context
                    .progress
                    .record_committed_entry(1)
                    .await
                    .expect("queue records the confirmed target receipt");
                context
                    .progress
                    .finish_commit()
                    .await
                    .expect("all confirmed receipts pass the final barrier");
            }
            BackendMode::LoseCommitReceipt => {
                self.rename_applied.store(true, Ordering::Release);
                return Err(TransferExecutionError::Failed(
                    TransferExecutionFailure::new(
                        TransferFailureKind::CommitUnknown,
                        true,
                        true,
                        None,
                        Some(destination),
                        TransferCleanupState::Released,
                    ),
                ));
            }
            BackendMode::CancelBetweenItems => {
                self.rename_applied.store(true, Ordering::Release);
                context
                    .progress
                    .record_committed_entry(1)
                    .await
                    .expect("first directory entry receipt is retained");
                self.first_receipt_recorded.notify_one();
                self.release_after_first_receipt.notified().await;
                return Err(TransferExecutionError::Cancelled {
                    checkpoint: None,
                    actual_destination: Some(destination),
                });
            }
            BackendMode::FailAfterFirstReceipt => {
                self.rename_applied.store(true, Ordering::Release);
                context
                    .progress
                    .record_committed_entry(1)
                    .await
                    .expect("first directory entry receipt is retained");
                return Err(TransferExecutionError::Failed(
                    TransferExecutionFailure::new(
                        TransferFailureKind::Connection,
                        true,
                        false,
                        None,
                        Some(destination),
                        TransferCleanupState::Released,
                    ),
                ));
            }
            BackendMode::CommitThenRetainCleanupOwner => {
                self.rename_applied.store(true, Ordering::Release);
                context
                    .progress
                    .record_committed_entry(1)
                    .await
                    .expect("confirmed target receipt is retained before cleanup");
                context
                    .progress
                    .finish_commit()
                    .await
                    .expect("data result is linearized before best-effort cleanup");
                context
                    .progress
                    .retain_cleanup_owner(self.cleanup_owner.clone())
                    .await
                    .expect("pending cleanup owner is acknowledged by the queue");
            }
            BackendMode::ProgressTelemetry | BackendMode::PhaseTransitions => {
                self.rename_applied.store(true, Ordering::Release);
                context
                    .progress
                    .record_committed_entry(1)
                    .await
                    .expect("telemetry sample follows a confirmed target receipt");
                context
                    .progress
                    .finish_commit()
                    .await
                    .expect("telemetry sample remains visible at final barrier");
            }
        }

        Ok(TransferExecutionResult {
            actual_destination: destination,
            total_bytes: Some(total_bytes),
            skipped: false,
            unchanged: false,
        })
    }
}

struct CountingExternalTargetOwner {
    scopes: AtomicUsize,
}

impl ExternalTargetLeaseOwner for CountingExternalTargetOwner {
    /// The test repository only accepts still-active scopes and observes enqueue/cleanup boundaries with atomic counters.
    fn retain_scope(&self, _host_id: &HostId) -> AppResult<()> {
        if self.scopes.load(Ordering::Acquire) == 0 {
            return Err(AppError::not_found("测试临时目标已释放"));
        }
        self.scopes.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Record scope release counts, ensuring the queue never leaves one-shot targets behind beyond plain history cleanup.
    fn release_scope(&self, _host_id: &HostId) {
        self.scopes.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Create a test holder with an initial registered scope; subsequent retain/release can be precisely observed by lifecycle tests.
fn external_target_lease() -> (ExternalTargetLease, Arc<CountingExternalTargetOwner>) {
    let owner = Arc::new(CountingExternalTargetOwner {
        scopes: AtomicUsize::new(1),
    });
    let lease = ExternalTargetLease::new_registered(
        HostId::parse("external:files-test").expect("temporary host ID is valid"),
        owner.clone(),
    )
    .expect("registered external host creates an initial lease");
    (lease, owner)
}

/// Wait for the scope count to cross the worker wind-down boundary, avoiding mistaking task-state publication preceding cleanup for release completion.
async fn wait_for_external_scopes(owner: &CountingExternalTargetOwner, expected: usize) {
    timeout(Duration::from_secs(2), async {
        loop {
            if owner.scopes.load(Ordering::Acquire) == expected {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("external target scopes settle before the bounded test deadline");
}

/// Create a service sharing one backend plus legitimate cross-endpoint requests, enabling precise control of background worker timing.
fn service_for(
    mode: BackendMode,
) -> (
    TransferService,
    Arc<FakeTransferBackend>,
    TransferRequest,
    oneshot::Receiver<()>,
) {
    service_for_kind(mode, TransferKind::File)
}

/// Use an independent source type for per-item directory commit scenarios, verifying separation of partial confirmation and staging bytes.
fn service_for_kind(
    mode: BackendMode,
    kind: TransferKind,
) -> (
    TransferService,
    Arc<FakeTransferBackend>,
    TransferRequest,
    oneshot::Receiver<()>,
) {
    service_for_kind_with_timeout(mode, kind, TransferQueueOptions::default().shutdown_timeout)
}

/// Inject short shutdown budgets for lifecycle tests, avoiding real waits as long as default queue deadlines.
/// @author kongweiguang
fn service_for_kind_with_timeout(
    mode: BackendMode,
    kind: TransferKind,
    shutdown_timeout: Duration,
) -> (
    TransferService,
    Arc<FakeTransferBackend>,
    TransferRequest,
    oneshot::Receiver<()>,
) {
    let options = TransferQueueOptions {
        shutdown_timeout,
        ..TransferQueueOptions::default()
    };
    service_for_kind_with_options(mode, kind, options)
}

/// Let cleanup-boundary tests independently limit history capacity without changing other transfer-service budgets.
///
/// @author kongweiguang
fn service_for_kind_with_options(
    mode: BackendMode,
    kind: TransferKind,
    options: TransferQueueOptions,
) -> (
    TransferService,
    Arc<FakeTransferBackend>,
    TransferRequest,
    oneshot::Receiver<()>,
) {
    let (backend, request_receiver) = FakeTransferBackend::new(mode);
    let backend = Arc::new(backend);
    let service = TransferService::new(vec![backend.clone()], Handle::current(), options)
        .expect("valid queue options");
    let request = TransferRequest {
        source: FileEndpoint::remote(HostId::new(), "/source.bin").expect("valid remote path"),
        destination: FileEndpoint::Local {
            path: PathBuf::from("target.bin"),
        },
        kind,
        conflict_policy: ConflictPolicy::Overwrite,
        idle_timeout_seconds: None,
    };
    (service, backend, request, request_receiver)
}

/// Build a condensed terminal record of a plain transfer without drag staging, directly covering history retention policy without running the async backend.
///
/// @author kongweiguang
fn terminal_record(kind: TransferFailureKind, sequence: u64) -> (TransferId, TransferRecord) {
    let destination = FileEndpoint::Local {
        path: PathBuf::from("destination.bin"),
    };
    let request = TransferRequest {
        source: FileEndpoint::Local {
            path: PathBuf::from("source.bin"),
        },
        destination: destination.clone(),
        kind: TransferKind::File,
        conflict_policy: ConflictPolicy::Overwrite,
        idle_timeout_seconds: None,
    };
    let mut task = TransferTask::queued(TransferId::new(), request)
        .expect("test fixture uses distinct endpoints");
    task.begin_connecting().expect("queued task can connect");
    task.begin_transferring(Some(1))
        .expect("connected task can transfer");
    if kind == TransferFailureKind::CommitUnknown {
        task.record_progress(1, Some(1))
            .expect("test fixture records the outgoing byte");
        task.begin_commit(destination)
            .expect("test fixture enters the commit boundary");
    }
    task.fail(kind, "受控终态".to_owned(), true, false)
        .expect("test fixture reaches its requested failure state");
    let id = task.id().clone();
    (
        id,
        TransferRecord {
            task,
            origin: None,
            drag_staging: false,
            drag_evidence_pending: false,
            checkpoint: None,
            staging_ownership: Vec::new(),
            sftp_policy: None,
            source_sftp: None,
            destination_sftp: None,
            phase: None,
            effective_idle_timeout_seconds: 60,
            speed_bytes_per_second: 0,
            last_progress_at: None,
            progress_sample: None,
            external_target_lease: None,
            cleanup_owner: None,
            cancellation: CancellationToken::new(),
            commit_finalized: false,
            no_changes_finalized: false,
            attempt_finished: true,
            worker: None,
            worker_join_pending: false,
            sequence,
        },
    )
}

/// Build a cancelling task with confirmed prefix, isolating the timing of failure and staging-release receipts.
///
/// @author kongweiguang
fn cancelling_checkpoint_record() -> (
    TransferId,
    TransferRecord,
    TransferCheckpoint,
    TransferStagingOwnership,
) {
    let (id, mut record) = terminal_record(TransferFailureKind::Connection, 1);
    let mut task = TransferTask::queued(id.clone(), record.task.request().clone()).unwrap();
    let destination = task.request().destination.clone();
    task.begin_connecting().unwrap();
    task.begin_transferring(Some(10)).unwrap();
    task.select_actual_destination(destination.clone()).unwrap();
    task.record_progress(5, Some(10)).unwrap();
    assert!(task.request_cancel());
    let ownership = TransferStagingOwnership {
        staging_destination: FileEndpoint::Local {
            path: PathBuf::from(".fixture.partial"),
        },
        actual_destination: destination.clone(),
        staging_owner: id.clone(),
        staging_token: "a".repeat(32),
    };
    let checkpoint = TransferCheckpoint {
        source_revision: FileRevision {
            size: 10,
            modified: None,
            permissions: None,
            content_digest: None,
        },
        confirmed_bytes: 5,
        confirmed_prefix_sha256: "c".repeat(64),
        staging_owner: ownership.staging_owner.clone(),
        staging_destination: ownership.staging_destination.clone(),
        staging_token: ownership.staging_token.clone(),
        actual_destination: destination,
    };
    record.task = task;
    record.checkpoint = Some(checkpoint.clone());
    record.staging_ownership = vec![ownership.clone()];
    (id, record, checkpoint, ownership)
}

/// In the cancel-vs-failure race the failure receipt decides checkpoint trustworthiness; with a valid checkpoint even transient failure remains continuable.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_failure_respects_checkpoint_revocation() {
    for (kind, resumable) in [
        (TransferFailureKind::Conflict, false),
        (TransferFailureKind::InvalidSource, false),
        (TransferFailureKind::Connection, false),
        (TransferFailureKind::Connection, true),
    ] {
        let (service, _, _, _) = service_for(BackendMode::NoChanges);
        let (id, record, checkpoint, _) = cancelling_checkpoint_record();
        service
            .inner
            .records
            .lock()
            .await
            .insert(id.clone(), record);
        let failure = TransferExecutionFailure::new(
            kind,
            true,
            resumable,
            resumable.then_some(checkpoint.clone()),
            Some(checkpoint.actual_destination.clone()),
            TransferCleanupState::Released,
        );
        service.finish_failure(&id, failure).await;
        let summary = service.get(&id).await.unwrap();
        assert_eq!(summary.status, TransferStatus::Cancelled);
        assert_eq!(summary.resumable, resumable, "{kind:?}");
        let records = service.inner.records.lock().await;
        assert_eq!(records[&id].checkpoint.is_some(), resumable, "{kind:?}");
    }
}

/// Staging whose cleanup is already confirmed can no longer back a checkpoint; even a release receipt later than the cancel terminal state must not display continuation.
///
/// @author kongweiguang
#[tokio::test]
async fn released_staging_revokes_checkpoint_before_and_after_cancellation() {
    for release_before_cancellation in [true, false] {
        let (service, _, _, _) = service_for(BackendMode::NoChanges);
        let (id, record, checkpoint, ownership) = cancelling_checkpoint_record();
        service
            .inner
            .records
            .lock()
            .await
            .insert(id.clone(), record);
        if !release_before_cancellation {
            service
                .finish_cancelled(
                    &id,
                    Some(checkpoint.clone()),
                    Some(checkpoint.actual_destination.clone()),
                )
                .await;
            assert!(service.get(&id).await.unwrap().resumable);
        }
        service
            .apply_staging_ownership(&id, ownership, false)
            .await
            .unwrap();
        if release_before_cancellation {
            service.finish_cancelled(&id, None, None).await;
        }
        assert!(!service.get(&id).await.unwrap().resumable);
        let records = service.inner.records.lock().await;
        assert!(records[&id].checkpoint.is_none());
        assert!(super::is_removable_history_record(&records[&id]));
    }
}

/// A full traversal with zero changes enters its own terminal state; the commit-receipt summary must stay empty.
#[tokio::test]
async fn complete_directory_traversal_can_finish_unchanged_without_receipts() {
    let (service, _, mut request, _) =
        service_for_kind(BackendMode::NoChanges, TransferKind::Directory);
    request.conflict_policy = ConflictPolicy::Overwrite;
    let queued = service
        .enqueue(request)
        .await
        .expect("queue accepts directory transfer");
    wait_for_status(&service, &queued.id, TransferStatus::Unchanged).await;
    let summary = service
        .get(&queued.id)
        .await
        .expect("task remains queryable");
    assert_eq!(summary.commit_summary.committed_entries(), 0);
    assert_eq!(summary.commit_summary.committed_bytes(), 0);
    assert!(!summary.partial_commit);
    assert!(!summary.retryable);
}

/// MCP queries read the current SFTP policy for the default idle threshold, not the stale copy from queue creation.
/// @author kongweiguang
#[tokio::test]
async fn default_idle_timeout_tracks_live_sftp_policy_updates() {
    let (service, _, _, _) = service_for(BackendMode::NoChanges);
    let settings = SftpPerformanceSettings {
        idle_timeout_seconds: 240,
        ..SftpPerformanceSettings::default()
    };
    service
        .inner
        .sftp_policy
        .update(settings)
        .expect("valid SFTP policy can be applied live");

    assert_eq!(service.default_idle_timeout_seconds(), 240);
}

/// Queue workers admit with the enqueue-time snapshot in the record; new tasks read the hot-updated concurrency limit.
///
/// @author kongweiguang
#[tokio::test]
async fn queued_sftp_task_keeps_enqueue_concurrency_limit_after_update() {
    let (service, _, request, _) =
        service_for_kind(BackendMode::NoChanges, TransferKind::Directory);
    let host = request
        .source
        .host_id()
        .cloned()
        .expect("fixture source is remote");
    let old_policy = service
        .inner
        .sftp_policy
        .update(SftpPerformanceSettings {
            global_transfers: 1,
            host_transfers: 1,
            ..SftpPerformanceSettings::default()
        })
        .expect("valid initial policy is applied");
    let blocker = service
        .inner
        .sftp_policy
        .acquire_with_host_limits_at_snapshot([(host, None)], old_policy, &CancellationToken::new())
        .await
        .expect("test blocker owns the initial SFTP slot");

    let queued = service
        .enqueue(request.clone())
        .await
        .expect("first transfer is accepted");
    wait_for_status(&service, &queued.id, TransferStatus::Connecting).await;

    service
        .inner
        .sftp_policy
        .update(SftpPerformanceSettings {
            global_transfers: 2,
            host_transfers: 2,
            ..SftpPerformanceSettings::default()
        })
        .expect("new task limits are applied");
    let new_task = service
        .enqueue(request)
        .await
        .expect("second transfer is accepted with the new policy");
    wait_for_status(&service, &new_task.id, TransferStatus::Unchanged).await;
    sleep(Duration::from_millis(25)).await;

    assert_eq!(
        service
            .get(&queued.id)
            .await
            .expect("queued transfer remains available")
            .status,
        TransferStatus::Connecting,
        "an enqueue snapshot must keep the old host admission limit"
    );

    drop(blocker);
    wait_for_status(&service, &queued.id, TransferStatus::Unchanged).await;
    service
        .shutdown()
        .await
        .expect("all queue workers are joined after their permits are released");
}

/// New task snapshots read the updated policy, while existing tasks keep the idle budget value from enqueue time.
/// @author kongweiguang
#[tokio::test]
async fn task_summary_freezes_effective_idle_timeout_at_enqueue() {
    let (service, _, request, _) =
        service_for_kind(BackendMode::NoChanges, TransferKind::Directory);
    let first = service
        .enqueue(request.clone())
        .await
        .expect("first directory task is accepted");
    assert_eq!(first.effective_idle_timeout_seconds, Some(180));

    let settings = SftpPerformanceSettings {
        idle_timeout_seconds: 240,
        ..SftpPerformanceSettings::default()
    };
    service
        .inner
        .sftp_policy
        .update(settings)
        .expect("new SFTP idle policy is accepted");

    let first_after_update = service
        .get(&first.id)
        .await
        .expect("first task remains queryable");
    assert_eq!(first_after_update.effective_idle_timeout_seconds, Some(180));
    let second = service
        .enqueue(request)
        .await
        .expect("second directory task is accepted");
    assert_eq!(second.effective_idle_timeout_seconds, Some(240));
}

/// Only newly confirmed bytes update time and speed; the final commit barrier can backfill the merged latest progress snapshot.
#[tokio::test]
async fn task_summary_reports_real_progress_telemetry() {
    let (service, _, request, _) = service_for(BackendMode::ProgressTelemetry);
    let task = service.enqueue(request).await.expect("request is accepted");
    wait_for_status(&service, &task.id, TransferStatus::Succeeded).await;

    let summary = service.get(&task.id).await.expect("task remains queryable");
    assert_eq!(summary.bytes_transferred, 1);
    assert!(summary.speed_bytes_per_second > 0);
    assert!(summary.last_progress_at.is_some());
}

/// Keep zero transferred bytes and show Verifying during pre-read validation; switch to Transferring once copying starts, and clear the phase at terminal state.
///
/// @author kongweiguang
#[tokio::test]
async fn task_summary_projects_verification_then_transfer_phase_only_while_running() {
    let (service, backend, request, _) = service_for(BackendMode::PhaseTransitions);
    let task = service.enqueue(request).await.expect("request is accepted");

    timeout(
        Duration::from_secs(2),
        backend.verification_reported.notified(),
    )
    .await
    .expect("backend reports its source verification stage");
    let verifying = wait_for_phase(&service, &task.id, TransferPhase::Verifying).await;
    assert_eq!(verifying.bytes_transferred, 0);
    backend.release_after_verification.notify_one();

    timeout(Duration::from_secs(2), backend.transfer_reported.notified())
        .await
        .expect("backend reports the start of actual copying");
    let transferring = wait_for_phase(&service, &task.id, TransferPhase::Transferring).await;
    assert_eq!(transferring.bytes_transferred, 1);
    backend.release_after_transfer.notify_one();

    wait_for_status(&service, &task.id, TransferStatus::Succeeded).await;
    let terminal = service.get(&task.id).await.expect("task remains queryable");
    assert_eq!(terminal.phase, None);
}

/// Release the external scope only after the directory is fully traversed and confirmed unchanged; test file transfers must never impersonate no-change directory results.
///
/// @author kongweiguang
#[tokio::test]
async fn external_transfer_lease_is_released_after_confirmed_worker_cleanup() {
    let (service, _, mut request, _) =
        service_for_kind(BackendMode::NoChanges, TransferKind::Directory);
    let (lease, owner) = external_target_lease();
    request.source = FileEndpoint::remote(lease.host_id().clone(), "/source.bin")
        .expect("temporary source endpoint is valid");

    assert!(service.enqueue(request.clone()).await.is_err());
    let queued = service
        .enqueue_with_external_target(request, &lease)
        .await
        .expect("matching lease explicitly authorizes the temporary endpoint");
    assert_eq!(owner.scopes.load(Ordering::Acquire), 2);

    wait_for_status(&service, &queued.id, TransferStatus::Unchanged).await;
    wait_for_external_scopes(&owner, 1).await;
    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("clean worker history is removable");
    assert_eq!((removed, remaining), (1, 0));
    drop(lease);
    assert_eq!(owner.scopes.load(Ordering::Acquire), 0);
}

/// Cleanup failure keeps the real owner; plain transfer retry must wait for the cleanup-dedicated path to confirm resource release.
///
/// @author kongweiguang
#[tokio::test]
async fn pending_cleanup_owner_is_retained_until_explicit_retry_succeeds() {
    let (service, backend, mut request, _) = service_for(BackendMode::FailWithPendingCleanup);
    let (lease, external_owner) = external_target_lease();
    request.source = FileEndpoint::remote(lease.host_id().clone(), "/source.bin")
        .expect("temporary source endpoint is valid");
    let task = service
        .enqueue_with_external_target(request, &lease)
        .await
        .expect("matching lease authorizes the transfer");

    wait_for_status(&service, &task.id, TransferStatus::Failed).await;
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 2);
    let retry_error = service
        .retry(&task.id)
        .await
        .expect_err("a pending cleanup owner blocks a new transfer attempt");
    assert_eq!(retry_error.public_code(), PublicErrorCode::Conflict);
    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("history cleanup leaves records with cleanup owners actionable");
    assert_eq!((removed, remaining), (0, 1));
    assert!(
        service
            .get(&task.id)
            .await
            .expect("the pending owner remains queryable")
            .cleanup_pending
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    assert!(
        service
            .retry_cleanup_until(&task.id, deadline)
            .await
            .is_err()
    );
    assert!(!backend.cleanup_owner.cleaned.load(Ordering::Acquire));
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 2);

    service
        .retry_cleanup_until(
            &task.id,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect("the retained owner confirms cleanup on retry");
    assert!(backend.cleanup_owner.cleaned.load(Ordering::Acquire));
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 1);
    assert_eq!(
        service
            .clear_completed(CancellationToken::new())
            .await
            .expect("history is removable only after cleanup confirmation")
            .0,
        1
    );
    drop(lease);
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 0);
}

/// Exit reuses the same absolute deadline to clean owners; the first failure never drops the handle and later shutdown may continue to completion.
#[tokio::test]
async fn shutdown_retries_pending_cleanup_without_losing_owner() {
    let (service, backend, mut request, _) = service_for(BackendMode::FailWithPendingCleanup);
    let (lease, external_owner) = external_target_lease();
    request.source = FileEndpoint::remote(lease.host_id().clone(), "/source.bin")
        .expect("temporary source endpoint is valid");
    let task = service
        .enqueue_with_external_target(request, &lease)
        .await
        .expect("matching lease authorizes the transfer");
    wait_for_status(&service, &task.id, TransferStatus::Failed).await;

    assert!(
        service
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .is_err()
    );
    assert!(!backend.cleanup_owner.cleaned.load(Ordering::Acquire));
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 2);

    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("second shutdown retries the retained owner");
    assert!(backend.cleanup_owner.cleaned.load(Ordering::Acquire));
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 1);
    drop(lease);
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 0);
}

/// Retry after external task failure must re-present the same target lease from the current workspace, never secretly retaining credentials from history.
#[tokio::test]
async fn external_retry_requires_and_retains_current_workspace_lease() {
    let (service, _, mut request, _) = service_for(BackendMode::FailBeforeCommit);
    let (lease, owner) = external_target_lease();
    request.source = FileEndpoint::remote(lease.host_id().clone(), "/source.bin")
        .expect("temporary source endpoint is valid");
    let original = service
        .enqueue_with_external_target(request, &lease)
        .await
        .expect("matching lease explicitly authorizes the temporary endpoint");
    wait_for_status(&service, &original.id, TransferStatus::Failed).await;
    wait_for_external_scopes(&owner, 1).await;

    assert!(service.retry(&original.id).await.is_err());
    let successor = service
        .retry_with_external_target(&original.id, &lease)
        .await
        .expect("retry retains a fresh scope from the active workspace");
    assert_ne!(successor.id, original.id);
    assert_eq!(owner.scopes.load(Ordering::Acquire), 2);
    wait_for_status(&service, &successor.id, TransferStatus::Failed).await;
    wait_for_external_scopes(&owner, 1).await;
    drop(lease);
    assert_eq!(owner.scopes.load(Ordering::Acquire), 0);
}

/// Tasks of the same host and path are still separated by pane or workbench; retry inherits the source and directed cleanup never affects other sources.
///
/// @author kongweiguang
#[tokio::test]
async fn origin_isolates_same_host_history_retry_and_clear() {
    let (service, _, request, _) = service_for(BackendMode::FailBeforeCommit);
    let origins = [
        TransferOrigin::TerminalPane(PaneId::new()),
        TransferOrigin::TerminalPane(PaneId::new()),
        TransferOrigin::SftpWorkspace(TabId::new()),
        TransferOrigin::SftpWorkspace(TabId::new()),
    ];
    let mut ids = Vec::new();
    for origin in &origins {
        let task = service
            .enqueue_for_origin(request.clone(), origin.clone(), None)
            .await
            .expect("scoped request accepted");
        wait_for_status(&service, &task.id, TransferStatus::Failed).await;
        ids.push(task.id);
    }
    let unassigned = service.enqueue(request).await.expect("unassigned request");
    wait_for_status(&service, &unassigned.id, TransferStatus::Failed).await;

    for (index, origin) in origins.iter().enumerate() {
        let visible = service.list_for_origin(origin).await;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, ids[index]);
        assert!(
            service
                .ensure_origin(&unassigned.id, origin, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(
            service
                .ensure_origin(
                    &ids[(index + 1) % ids.len()],
                    origin,
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
    }
    let successor = service.retry(&ids[0]).await.expect("retry original task");
    assert_ne!(successor.id, ids[0]);
    wait_for_status(&service, &successor.id, TransferStatus::Failed).await;
    assert_eq!(service.list_for_origin(&origins[0]).await.len(), 2);
    assert_eq!(
        service
            .clear_completed_for_origin(&origins[0], CancellationToken::new())
            .await
            .expect("clear selected source"),
        (2, 0)
    );
    assert_eq!(service.list().await.len(), 4);
    assert!(service.get(&unassigned.id).await.is_ok());
    for (index, origin) in origins.iter().enumerate().skip(1) {
        let visible = service.list_for_origin(origin).await;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, ids[index]);
    }
}

/// Paused terminal states keep real checkpoints and staging ownership; even a zero history limit must never clean them.
///
/// @author kongweiguang
#[tokio::test]
async fn paused_history_survives_pruning_and_scoped_clear() {
    let (service, _, _, _) = service_for(BackendMode::FailBeforeCommit);
    let origin = TransferOrigin::TerminalPane(PaneId::new());
    let (id, mut record, _, _) = cancelling_checkpoint_record();
    record.task.confirm_cancelled(true).unwrap();
    record.origin = Some(origin.clone());
    let mut records = BTreeMap::from([(id.clone(), record)]);
    let markers = Mutex::new(std::collections::HashMap::new());
    let epoch = AtomicU64::new(0);
    let (events, _) = broadcast::channel(1);
    prune_history(&mut records, 0, &markers, &epoch, &events);
    assert!(records.contains_key(&id));
    *service.inner.records.lock().await = records;
    assert_eq!(
        service
            .clear_completed_for_origin(&origin, CancellationToken::new())
            .await
            .unwrap(),
        (0, 1)
    );
    assert!(service.get(&id).await.unwrap().resumable);
}

/// Paused tasks may only be archived after the old worker exits; archiving must preserve checkpoints and staging ownership.
///
/// @author kongweiguang
#[tokio::test]
async fn paused_archive_waits_for_worker_and_preserves_recovery_evidence() {
    use crate::transfers::{TransferCheckpoint, TransferStagingOwnership};
    use kerminal_domain::files::FileRevision;

    let (service, _, _, _) = service_for(BackendMode::FailBeforeCommit);
    let origin = TransferOrigin::TerminalPane(PaneId::new());
    let other = TransferOrigin::TerminalPane(PaneId::new());
    let (id, mut record) = terminal_record(TransferFailureKind::Connection, 1);
    let mut task = TransferTask::queued(id.clone(), record.task.request().clone()).unwrap();
    task.begin_connecting().unwrap();
    task.begin_transferring(Some(10)).unwrap();
    task.record_progress(5, Some(10)).unwrap();
    assert!(task.request_cancel());
    task.confirm_cancelled(true).unwrap();
    let destination = task.request().destination.clone();
    let staging = FileEndpoint::Local {
        path: PathBuf::from(".fixture.partial"),
    };
    let checkpoint = TransferCheckpoint {
        source_revision: FileRevision {
            size: 10,
            modified: None,
            permissions: None,
            content_digest: Some("b".repeat(64)),
        },
        confirmed_bytes: 5,
        confirmed_prefix_sha256: "c".repeat(64),
        staging_owner: id.clone(),
        staging_destination: staging.clone(),
        staging_token: "a".repeat(32),
        actual_destination: destination.clone(),
    };
    let ownership = TransferStagingOwnership {
        staging_destination: staging,
        actual_destination: destination,
        staging_owner: id.clone(),
        staging_token: checkpoint.staging_token.clone(),
    };
    let release = Arc::new(Notify::new());
    let worker_release = release.clone();
    record.task = task;
    record.origin = Some(origin.clone());
    record.checkpoint = Some(checkpoint.clone());
    record.staging_ownership = vec![ownership.clone()];
    record.worker = Some(tokio::spawn(async move { worker_release.notified().await }));
    service.persist_recovery_record(&record).await.unwrap();
    service
        .inner
        .records
        .lock()
        .await
        .insert(id.clone(), record);

    assert!(
        service
            .ensure_origin(&id, &other, CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(
        service
            .clear_completed_for_origin(&origin, CancellationToken::new())
            .await
            .unwrap(),
        (0, 1)
    );
    assert!(
        service
            .archive_recovery(&id, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        service
            .list_archived_recovery(None, 10, CancellationToken::new())
            .await
            .unwrap()
            .records
            .is_empty()
    );
    assert!(service.get(&id).await.unwrap().resumable);

    release.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            if service
                .inner
                .records
                .lock()
                .await
                .get(&id)
                .unwrap()
                .worker
                .as_ref()
                .unwrap()
                .is_finished()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old worker exits");
    service
        .ensure_origin(&id, &origin, CancellationToken::new())
        .await
        .unwrap();
    service
        .archive_recovery(&id, CancellationToken::new())
        .await
        .expect("archive after worker exits");
    assert!(service.get(&id).await.is_err());
    let archived = service
        .list_archived_recovery(None, 10, CancellationToken::new())
        .await
        .unwrap()
        .records;
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].origin, Some(origin));
    assert_eq!(archived[0].checkpoint, Some(checkpoint));
    assert_eq!(archived[0].staging_ownership, vec![ownership]);
    assert!(archived[0].archived);
    service.shutdown().await.expect("queue shutdown");
}

/// Plain history cleanup preserves CommitUnknown and external target scopes for user verification of real commit outcomes.
///
/// @author kongweiguang
#[tokio::test]
async fn external_unknown_commit_scope_survives_history_cleanup_for_manual_readback() {
    let (service, _, mut request, _) = service_for(BackendMode::LoseCommitReceipt);
    let (lease, owner) = external_target_lease();
    request.source = FileEndpoint::remote(lease.host_id().clone(), "/source.bin")
        .expect("temporary source endpoint is valid");
    let task = service
        .enqueue_with_external_target(request, &lease)
        .await
        .expect("matching lease explicitly authorizes the temporary endpoint");
    wait_for_status(&service, &task.id, TransferStatus::Failed).await;
    wait_for_external_scopes(&owner, 2).await;
    assert_eq!(
        service
            .get(&task.id)
            .await
            .expect("unknown task remains queryable")
            .failure_kind,
        Some(TransferFailureKind::CommitUnknown)
    );

    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("history cleanup must skip a result that still needs inspection");
    assert_eq!((removed, remaining), (0, 1));
    assert_eq!(owner.scopes.load(Ordering::Acquire), 2);
    assert_eq!(
        service
            .get(&task.id)
            .await
            .expect("unknown task stays available for readback")
            .failure_kind,
        Some(TransferFailureKind::CommitUnknown)
    );
    drop(lease);
    assert_eq!(owner.scopes.load(Ordering::Acquire), 1);
}

/// An explicit no-change receipt releases the single-item permission before continuing traversal, and never fabricates a directory commit receipt.
#[tokio::test]
async fn confirmed_no_effect_item_can_finish_directory_unchanged() {
    let (service, _, request, _) = service_for_kind(
        BackendMode::NoChangesAfterNoEffectItem,
        TransferKind::Directory,
    );
    let queued = service
        .enqueue(request)
        .await
        .expect("queue accepts directory transfer");
    wait_for_status(&service, &queued.id, TransferStatus::Unchanged).await;
    let summary = service
        .get(&queued.id)
        .await
        .expect("task remains queryable");
    assert_eq!(summary.commit_summary.committed_entries(), 0);
    assert_eq!(summary.commit_summary.committed_bytes(), 0);
    assert!(!summary.partial_commit);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("finished worker is joined");
}

/// After the no-change barrier linearizes, a late cancel may only read Unchanged and must never overwrite the final result backwards.
#[tokio::test]
async fn no_changes_barrier_wins_over_late_cancel() {
    let (service, backend, request, _) = service_for_kind(
        BackendMode::CancelAfterNoChangesBarrier,
        TransferKind::Directory,
    );
    let queued = service
        .enqueue(request)
        .await
        .expect("queue accepts directory transfer");
    backend.no_changes_finalized.notified().await;
    let after_cancel = service
        .cancel(&queued.id)
        .await
        .expect("late cancel is idempotent");
    assert_eq!(after_cancel.status, TransferStatus::Unchanged);
    backend.release_after_nochanges.notify_one();
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("worker cleanup remains joined after the barrier");
    assert_eq!(
        service
            .get(&queued.id)
            .await
            .expect("task remains queryable")
            .status,
        TransferStatus::Unchanged
    );
}

/// A cancel arriving before traversal completes can only end as Cancelled; incompletely checked directories must never be marked unchanged.
#[tokio::test]
async fn cancellation_during_directory_traversal_cannot_be_unchanged() {
    let (service, backend, request, _) =
        service_for_kind(BackendMode::CancelDuringTraversal, TransferKind::Directory);
    let queued = service
        .enqueue(request)
        .await
        .expect("queue accepts directory transfer");
    backend.started.notified().await;
    service
        .cancel(&queued.id)
        .await
        .expect("cancel is accepted");
    wait_for_status(&service, &queued.id, TransferStatus::Cancelled).await;
    let summary = service
        .get(&queued.id)
        .await
        .expect("cancelled task remains queryable");
    assert_eq!(summary.commit_summary.committed_entries(), 0);
    assert_eq!(summary.commit_summary.committed_bytes(), 0);
    assert_ne!(summary.status, TransferStatus::Unchanged);
}

/// Observe authoritative queue snapshots within bounded time instead of relying on potentially lost broadcast events to advance assertions.
async fn wait_for_status(
    service: &TransferService,
    id: &kerminal_domain::identity::TransferId,
    expected: TransferStatus,
) {
    timeout(Duration::from_secs(2), async {
        loop {
            if service
                .get(id)
                .await
                .expect("task remains available")
                .status
                == expected
            {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queue reaches expected status");
}

/// Read the specified run phase while the controlled backend pauses, avoiding observing only the merged final snapshot.
///
/// @author kongweiguang
async fn wait_for_phase(
    service: &TransferService,
    id: &kerminal_domain::identity::TransferId,
    expected: TransferPhase,
) -> kerminal_domain::files::TransferSummary {
    timeout(Duration::from_secs(2), async {
        loop {
            let summary = service.get(id).await.expect("task remains available");
            if summary.phase == Some(expected) {
                return summary;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queue publishes expected transfer phase")
}

#[tokio::test]
/// Cancel while the commit request queues for permission must win the linearization order; the backend must not execute rename.
async fn cancellation_before_commit_acknowledgment_keeps_destination_unmodified() {
    let (service, backend, request, enqueued) =
        service_for(BackendMode::CancelBeforeAcknowledgment);
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.started.notified().await;
    wait_for_status(&service, &task.id, TransferStatus::Transferring).await;

    let records = service.inner.records.lock().await;
    backend.release_commit_request.notify_one();
    enqueued.await.expect("backend enqueues commit request");
    let mut records = records;
    let record = records.get_mut(&task.id).expect("task record exists");
    assert!(record.task.request_cancel());
    record.cancellation.cancel();
    drop(records);

    wait_for_status(&service, &task.id, TransferStatus::Cancelled).await;
    assert!(!backend.rename_applied.load(Ordering::Acquire));
}

#[tokio::test]
/// Cancellation of the current target item is deferred to the receipt; the final barrier should let the success result win the race.
async fn cancellation_during_final_item_is_deferred_and_final_receipt_wins() {
    let (service, backend, request, enqueued) = service_for(BackendMode::CancelAfterAcknowledgment);
    let task = service.enqueue(request).await.expect("request is accepted");
    enqueued.await.expect("backend enqueues commit request");
    backend.acknowledgment_received.notified().await;

    let cancellation = service
        .cancel(&task.id)
        .await
        .expect("cancel intent is accepted while an item is committing");
    assert_eq!(cancellation.status, TransferStatus::Committing);
    backend.release_after_acknowledgment.notify_one();
    wait_for_status(&service, &task.id, TransferStatus::Succeeded).await;
    assert!(backend.rename_applied.load(Ordering::Acquire));
}

#[tokio::test]
/// Cancelling after one directory item is confirmed keeps that item summary and forbids safe retry of the partial transfer.
async fn cancellation_between_directory_items_keeps_confirmed_partial_summary() {
    let (service, backend, request, enqueued) =
        service_for_kind(BackendMode::CancelBetweenItems, TransferKind::Directory);
    let task = service.enqueue(request).await.expect("request is accepted");
    enqueued
        .await
        .expect("backend reaches the first commit boundary");
    backend.first_receipt_recorded.notified().await;

    let cancellation = service
        .cancel(&task.id)
        .await
        .expect("cancel intent is accepted between directory items");
    assert_eq!(cancellation.status, TransferStatus::Cancelling);
    backend.release_after_first_receipt.notify_one();

    wait_for_status(&service, &task.id, TransferStatus::Cancelled).await;
    let result = service.get(&task.id).await.expect("task remains available");
    assert_eq!(result.commit_summary.committed_entries(), 1);
    assert_eq!(result.commit_summary.committed_bytes(), 1);
    assert!(result.partial_commit);
    assert!(!result.retryable);
}

#[tokio::test]
/// A definite failure after directory item receipts were received projects the real partial result instead of marking commit-unknown.
async fn known_failure_after_directory_receipt_keeps_partial_summary() {
    let (service, backend, request, enqueued) =
        service_for_kind(BackendMode::FailAfterFirstReceipt, TransferKind::Directory);
    let task = service.enqueue(request).await.expect("request is accepted");
    enqueued
        .await
        .expect("backend reaches the first commit boundary");

    wait_for_status(&service, &task.id, TransferStatus::Failed).await;
    let result = service.get(&task.id).await.expect("task remains available");
    assert_eq!(result.failure_kind, Some(TransferFailureKind::Connection));
    assert_eq!(result.commit_summary.committed_entries(), 1);
    assert_eq!(result.commit_summary.committed_bytes(), 1);
    assert!(result.partial_commit);
    assert!(!result.retryable);
    assert!(backend.rename_applied.load(Ordering::Acquire));
}

#[tokio::test]
/// A lost receipt after rename execution must converge to non-retryable CommitUnknown, never faking success.
async fn successful_rename_with_lost_receipt_is_commit_unknown_and_not_retryable() {
    let (service, backend, request, enqueued) = service_for(BackendMode::LoseCommitReceipt);
    let task = service.enqueue(request).await.expect("request is accepted");
    enqueued.await.expect("backend enqueues commit request");

    wait_for_status(&service, &task.id, TransferStatus::Failed).await;
    let result = service.get(&task.id).await.expect("task remains available");
    assert_eq!(
        result.failure_kind,
        Some(TransferFailureKind::CommitUnknown)
    );
    assert!(!result.retryable);
    assert!(backend.rename_applied.load(Ordering::Acquire));
    let retry_error = service
        .retry(&task.id)
        .await
        .expect_err("an unknown commit must not be replayed");
    assert_eq!(retry_error.public_code(), PublicErrorCode::OutcomeUnknown);
}

/// Terminal-state cleanup joins the worker first, then removes plain history records needing no manual verification.
///
/// @author kongweiguang
#[tokio::test]
async fn clear_completed_joins_worker_before_removing_ordinary_terminal_history() {
    let (service, backend, request, _) = service_for_kind_with_timeout(
        BackendMode::CancelAfterNoChangesBarrier,
        TransferKind::Directory,
        Duration::from_secs(2),
    );
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.no_changes_finalized.notified().await;

    let clear_service = service.clone();
    let clear = tokio::spawn(async move {
        clear_service
            .clear_completed(CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(2), async {
        loop {
            if service
                .inner
                .records
                .lock()
                .await
                .get(&task.id)
                .is_some_and(|record| record.worker.is_none())
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("history cleanup takes the handle before waiting for the paused terminal worker");
    backend.release_after_nochanges.notify_one();

    let (removed, remaining) = timeout(Duration::from_secs(2), clear)
        .await
        .expect("worker join completes after it is released")
        .expect("clear task does not panic")
        .expect("terminal history is joined before removal");
    assert_eq!(removed, 1);
    assert_eq!(remaining, 0);
    assert!(service.get(&task.id).await.is_err());
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("cleared worker was already joined");
}

/// History cleanup waits on the worker ownership lock bounded by an absolute deadline; after timeout it can retry and complete the join.
///
/// @author kongweiguang
#[tokio::test]
async fn clear_completed_lock_contention_keeps_worker_owner_for_retry() {
    let (service, backend, request, _) = service_for_kind_with_timeout(
        BackendMode::CancelAfterNoChangesBarrier,
        TransferKind::Directory,
        Duration::from_millis(20),
    );
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.no_changes_finalized.notified().await;
    let owner_lock = service.inner.shutdown_workers.lock().await;

    assert!(
        service
            .clear_completed(CancellationToken::new())
            .await
            .is_err()
    );
    drop(owner_lock);
    backend.release_after_nochanges.notify_one();

    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("a later pass joins the worker retained after lock contention");
    assert_eq!(removed, 1);
    assert_eq!(remaining, 0);
    assert!(service.get(&task.id).await.is_err());
}

/// After the user cancels cleanup in the lock-waiting phase, the history record stays queryable and can be cleaned again once the lock releases.
///
/// @author kongweiguang
#[tokio::test]
async fn clear_completed_cancellation_before_deletion_preserves_history_for_retry() {
    let (service, _, request, _) =
        service_for_kind(BackendMode::NoChanges, TransferKind::Directory);
    let task = service.enqueue(request).await.expect("request is accepted");
    wait_for_status(&service, &task.id, TransferStatus::Unchanged).await;

    let shutdown_lock = service.inner.shutdown_lock.lock().await;
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let clear_service = service.clone();
    let clear = tokio::spawn(async move { clear_service.clear_completed(task_cancellation).await });
    tokio::task::yield_now().await;
    cancellation.cancel();

    let error = timeout(Duration::from_secs(2), clear)
        .await
        .expect("cancelled lock wait completes")
        .expect("clear task does not panic")
        .expect_err("cancelled history cleanup must not remove records");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(
        service
            .get(&task.id)
            .await
            .expect("history remains queryable after cancellation")
            .status,
        TransferStatus::Unchanged
    );
    drop(shutdown_lock);

    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("a later attempt removes the safe terminal record");
    assert_eq!((removed, remaining), (1, 0));
    assert!(service.get(&task.id).await.is_err());
}

/// Cleanup only selects removable terminal states; active transfers must never disappear nor subsequent cancellation be affected.
///
/// @author kongweiguang
#[tokio::test]
async fn clear_completed_leaves_active_transfer_available() {
    let (service, backend, request, _) =
        service_for_kind(BackendMode::CancelDuringTraversal, TransferKind::Directory);
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.started.notified().await;

    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("active work does not block safe history cleanup");
    assert_eq!((removed, remaining), (0, 1));
    assert_eq!(
        service
            .get(&task.id)
            .await
            .expect("active transfer remains visible")
            .status,
        TransferStatus::Transferring
    );

    service
        .cancel(&task.id)
        .await
        .expect("active transfer can cancel");
    wait_for_status(&service, &task.id, TransferStatus::Cancelled).await;
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("cancelled active worker is joined during cleanup");
}

/// History capacity only trims the oldest plain terminal states; CommitUnknown must be retained until manual verification.
/// Trimming synchronously removes drag-out marks; orphan caches must not accumulate even when nobody reads the list in the background.
///
/// @author kongweiguang
#[test]
fn history_pruning_retains_unknown_commit_beyond_ordinary_limit() {
    let (unknown_id, unknown) = terminal_record(TransferFailureKind::CommitUnknown, 1);
    let (old_id, old) = terminal_record(TransferFailureKind::Connection, 2);
    let (recent_id, recent) = terminal_record(TransferFailureKind::Connection, 3);
    let mut records = BTreeMap::from([
        (unknown_id.clone(), unknown),
        (old_id.clone(), old),
        (recent_id.clone(), recent),
    ]);

    let markers = Mutex::new(std::collections::HashMap::from([
        (unknown_id.clone(), false),
        (old_id.clone(), false),
        (recent_id.clone(), false),
    ]));
    let removal_epoch = AtomicU64::new(0);
    let (events, mut receiver) = broadcast::channel(1);
    prune_history(&mut records, 1, &markers, &removal_epoch, &events);

    assert!(records.contains_key(&unknown_id));
    assert!(!records.contains_key(&old_id));
    assert!(records.contains_key(&recent_id));
    assert_eq!(records.len(), 2);
    let markers = markers.lock().expect("fixture marker lock is healthy");
    assert_eq!(markers.len(), 2);
    assert!(!markers.contains_key(&old_id));
    assert_eq!(removal_epoch.load(Ordering::Acquire), 1);
    assert_eq!(receiver.try_recv(), Ok(TransferQueueEvent::Changed));
}

/// Cleaning finished tasks directly releases their drag-out marks, requiring neither file-panel opening nor list queries.
///
/// @author kongweiguang
#[tokio::test]
async fn clear_completed_releases_drag_markers_without_a_list_observer() {
    let (service, _, _, _) = service_for(BackendMode::NoChanges);
    let (id, mut record) = terminal_record(TransferFailureKind::Connection, 1);
    record.drag_staging = true;
    service
        .inner
        .records
        .lock()
        .await
        .insert(id.clone(), record);
    service
        .inner
        .drag_staging_ids
        .lock()
        .expect("healthy marker cache")
        .insert(id.clone(), false);
    assert!(service.is_drag_staging(&id));
    assert_eq!(
        service
            .clear_completed(CancellationToken::new())
            .await
            .expect("settled history can be cleared"),
        (1, 0)
    );
    assert!(!service.is_drag_staging(&id));
}

/// Lists return in reverse enqueue-sequence order, never relying on random UUIDs or task terminal states to infer recency.
///
/// @author kongweiguang
#[tokio::test]
async fn transfer_list_returns_newest_enqueued_first() {
    let (service, _, _, _) = service_for(BackendMode::NoChanges);
    let (first_id, first) = terminal_record(TransferFailureKind::Connection, 1);
    let (second_id, second) = terminal_record(TransferFailureKind::CommitUnknown, 2);
    let (third_id, third) = terminal_record(TransferFailureKind::Connection, 3);
    {
        let mut records = service.inner.records.lock().await;
        records.insert(first_id.clone(), first);
        records.insert(second_id.clone(), second);
        records.insert(third_id.clone(), third);
    }
    let ids = service
        .list()
        .await
        .into_iter()
        .map(|summary| summary.id)
        .collect::<Vec<_>>();
    assert_eq!(ids, vec![third_id, second_id, first_id]);
}

/// Complete shutdown cancellation before commit-control requests queue, verifying workers never trigger target writes after revocation.
///
/// @author kongweiguang
#[tokio::test]
async fn shutdown_cancels_and_joins_precommit_worker() {
    let (service, backend, request, enqueued) =
        service_for(BackendMode::CancelBeforeAcknowledgment);
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.started.notified().await;
    let retry_service = service.clone();
    let shutdown = tokio::spawn(async move {
        retry_service
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
    });
    wait_for_status(&service, &task.id, TransferStatus::Cancelling).await;
    backend.release_commit_request.notify_one();
    enqueued.await.expect("backend reaches the commit boundary");

    shutdown
        .await
        .expect("shutdown task does not panic")
        .expect("precommit worker cooperatively stops before the deadline");

    let summary = service.get(&task.id).await.expect("task remains available");
    assert_eq!(summary.status, TransferStatus::Cancelled);
    assert!(!backend.rename_applied.load(Ordering::Acquire));
}

/// The shutdown deadline never drops committed execution futures; without a real backend result it keeps Committing and reports cleanup timeout.
#[tokio::test]
async fn shutdown_deadline_keeps_unacknowledged_commit_active_and_can_resume_join() {
    let (service, backend, request, enqueued) = service_for(BackendMode::CancelAfterAcknowledgment);
    let task = service.enqueue(request).await.expect("request is accepted");
    enqueued.await.expect("backend reaches the commit boundary");
    backend.acknowledgment_received.notified().await;

    let first_shutdown = service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_millis(10))
        .await;
    assert!(
        first_shutdown.is_err(),
        "unfinished worker must not report clean shutdown"
    );

    let summary = service.get(&task.id).await.expect("task remains available");
    assert_eq!(summary.status, TransferStatus::Committing);
    assert!(!summary.retryable);

    backend.release_after_acknowledgment.notify_one();
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("a later cleanup pass joins the worker after its real result arrives");
    let summary = service.get(&task.id).await.expect("task remains available");
    assert_eq!(summary.status, TransferStatus::Succeeded);
}

#[tokio::test]
/// Lock contention is bounded by the same absolute shutdown deadline; closing again continues cleaning the held worker and completes cancellation.
async fn shutdown_lock_contention_times_out_and_a_later_pass_joins_worker() {
    let (service, backend, request, _enqueued) =
        service_for(BackendMode::CancelBeforeAcknowledgment);
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.started.notified().await;
    let intake = service.inner.intake_lock.lock().await;

    assert!(
        service
            .shutdown_until(tokio::time::Instant::now() + Duration::from_millis(10))
            .await
            .is_err()
    );
    drop(intake);

    let retry_service = service.clone();
    let retry_shutdown = tokio::spawn(async move {
        retry_service
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
    });
    wait_for_status(&service, &task.id, TransferStatus::Cancelling).await;
    backend.release_commit_request.notify_one();
    retry_shutdown
        .await
        .expect("second shutdown task does not panic")
        .expect("second shutdown joins the retained worker");

    let result = service.get(&task.id).await.expect("task remains available");
    assert_eq!(result.status, TransferStatus::Cancelled);
    assert!(!backend.rename_applied.load(Ordering::Acquire));
}

/// Trigger panic only after the worker confirms start, verifying JoinError is preserved and repeated shutdown never fakes success.
///
/// @author kongweiguang
#[tokio::test]
async fn shutdown_retains_worker_join_failure_across_retries() {
    let (service, backend, request, _) = service_for(BackendMode::PanicBeforeCommit);
    let task = service.enqueue(request).await.expect("request is accepted");
    backend.started.notified().await;

    assert!(
        service
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .is_err()
    );
    let summary = service
        .get(&task.id)
        .await
        .expect("failed worker remains visible");
    assert_eq!(summary.status, TransferStatus::Failed);
    assert_eq!(summary.failure_kind, Some(TransferFailureKind::Internal));

    assert!(
        service
            .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .is_err()
    );
}

/// Cleanup owners are kept after successful data commit; mismatched release must not drop the owner, and only successful retry cleans history and credentials.
///
/// @author kongweiguang
#[tokio::test]
async fn successful_transfer_projects_pending_cleanup_until_matching_owner_releases() {
    let (service, backend, mut request, _) = service_for(BackendMode::CommitThenRetainCleanupOwner);
    let (lease, external_owner) = external_target_lease();
    request.source = FileEndpoint::remote(lease.host_id().clone(), "/source.bin")
        .expect("temporary source endpoint is valid");
    let task = service
        .enqueue_with_external_target(request, &lease)
        .await
        .expect("matching lease authorizes the transfer");

    timeout(Duration::from_secs(2), async {
        loop {
            let summary = service.get(&task.id).await.expect("task remains queryable");
            if summary.cleanup_pending {
                assert_eq!(summary.status, TransferStatus::Succeeded);
                assert_eq!(summary.commit_summary.committed_entries(), 1);
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queue projects the acknowledged cleanup owner");

    let (removed, remaining) = service
        .clear_completed(CancellationToken::new())
        .await
        .expect("history cleanup skips the record while its cleanup owner is pending");
    assert_eq!((removed, remaining), (0, 1));
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 2);
    let stale_owner: Arc<dyn TransferResourceCleanup> = Arc::new(RetryableCleanup {
        attempts: AtomicUsize::new(0),
        cleaned: AtomicBool::new(false),
    });
    assert!(
        service
            .apply_release_cleanup_owner(&task.id, stale_owner)
            .await
            .is_err()
    );
    assert!(
        service
            .get(&task.id)
            .await
            .expect("task remains queryable")
            .cleanup_pending
    );

    assert!(
        service
            .retry_cleanup_until(
                &task.id,
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await
            .is_err()
    );
    assert!(
        service
            .get(&task.id)
            .await
            .expect("failed cleanup keeps its owner")
            .cleanup_pending
    );
    service
        .retry_cleanup_until(
            &task.id,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect("same owner confirms cleanup on retry");
    assert!(backend.cleanup_owner.cleaned.load(Ordering::Acquire));
    assert!(
        !service
            .get(&task.id)
            .await
            .expect("task remains queryable")
            .cleanup_pending
    );
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 1);
    assert_eq!(
        service
            .clear_completed(CancellationToken::new())
            .await
            .expect("owner released")
            .0,
        1
    );
    drop(lease);
    assert_eq!(external_owner.scopes.load(Ordering::Acquire), 0);
}

/// Queue change events only wake subscribers; state must be re-read from the server-authoritative list.
///
/// @author kongweiguang
#[tokio::test]
async fn transfer_change_wakeup_is_followed_by_authoritative_list_state() {
    let (service, _, request, _) = service_for(BackendMode::NoChanges);
    let mut subscription = service.subscribe();
    let accepted = service.enqueue(request).await.expect("request is accepted");

    let wakeup = timeout(
        Duration::from_secs(2),
        subscription.recv(CancellationToken::new()),
    )
    .await
    .expect("queue change wakes the subscriber");
    assert_eq!(wakeup, Some(()));

    let transfers = service.list().await;
    assert!(
        transfers
            .iter()
            .any(|summary| { summary.id.as_str() == accepted.id.as_str() })
    );

    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("test queue worker is joined before the test ends");
}

/// Massive source-summary progress must pass through real queue broadcast; dropped frames still only require re-reading tasks, never reading the file directory.
///
/// @author kongweiguang
#[tokio::test]
async fn transfer_verification_lag_only_requests_queue_snapshot() {
    let (service, backend, request, _) =
        service_for_kind(BackendMode::CancelDuringTraversal, TransferKind::Directory);
    let accepted = service.enqueue(request).await.expect("request is accepted");
    backend.started.notified().await;
    wait_for_phase(&service, &accepted.id, TransferPhase::Transferring).await;
    let mut subscription = service.subscribe();

    for activity_sequence in 1..=4_387 {
        service
            .apply_progress(
                &accepted.id,
                TransferProgressUpdate {
                    confirmed_bytes: 0,
                    total_bytes: Some(0),
                    phase: TransferPhase::Verifying,
                    actual_destination: Some(accepted.request.destination.clone()),
                    checkpoint: None,
                    activity_sequence,
                },
            )
            .await
            .expect("verification progress is accepted");
    }
    assert_eq!(
        subscription.recv_event(CancellationToken::new()).await,
        Some(TransferQueueEvent::Changed),
    );
    assert_eq!(
        subscription.recv_event(CancellationToken::new()).await,
        Some(TransferQueueEvent::Changed),
    );
    let rows = service.list().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phase, Some(TransferPhase::Verifying));
    assert_eq!(rows[0].bytes_transferred, 0);

    service
        .cancel(&accepted.id)
        .await
        .expect("cancel test worker");
    wait_for_status(&service, &accepted.id, TransferStatus::Cancelled).await;
    service.shutdown().await.expect("test worker is joined");
}

/// When completion, cleanup, and their broadcasts all fall inside the dropped-frame window, empty snapshots must not mask confirmed commits; each subscriber compensates only once.
///
/// @author kongweiguang
#[tokio::test]
async fn transfer_completed_and_cleared_during_lag_requires_one_resync_per_subscription() {
    let (service, _, request, _) = service_for(BackendMode::ProgressTelemetry);
    let mut first = service.subscribe();
    let mut second = service.subscribe();
    assert!(service.list().await.is_empty());
    let accepted = service.enqueue(request).await.expect("request is accepted");
    wait_for_status(&service, &accepted.id, TransferStatus::Succeeded).await;
    assert_eq!(
        service
            .get(&accepted.id)
            .await
            .expect("completed")
            .commit_summary
            .committed_entries(),
        1,
    );
    assert_eq!(
        service
            .clear_completed(CancellationToken::new())
            .await
            .expect("clear settled task")
            .0,
        1,
    );
    for _ in 0..1_000 {
        let _ = service.inner.events.send(TransferQueueEvent::Changed);
    }
    assert!(service.list().await.is_empty());
    for subscription in [&mut first, &mut second] {
        assert_eq!(
            subscription.recv_event(CancellationToken::new()).await,
            Some(TransferQueueEvent::Resync),
        );
        assert_eq!(
            subscription.recv_event(CancellationToken::new()).await,
            Some(TransferQueueEvent::Changed),
        );
    }
    service.shutdown().await.expect("test worker is joined");
}

/// If the trim notification arrives after an existing Changed, the second wake after deletion must carry an observable generation change.
///
/// @author kongweiguang
#[tokio::test]
async fn transfer_history_pruning_wakes_subscription_after_existing_change() {
    let (service, _, _, _) = service_for(BackendMode::NoChanges);
    let mut subscription = service.subscribe();
    let (old_id, old) = terminal_record(TransferFailureKind::Connection, 1);
    let (new_id, new) = terminal_record(TransferFailureKind::Connection, 2);
    {
        let mut records = service.inner.records.lock().await;
        records.insert(old_id.clone(), old);
        records.insert(new_id.clone(), new);
        let _ = service.inner.events.send(TransferQueueEvent::Changed);
        prune_history(
            &mut records,
            1,
            &service.inner.drag_staging_ids,
            &service.inner.history_removal_epoch,
            &service.inner.events,
        );
    }
    assert_eq!(
        subscription.recv_event(CancellationToken::new()).await,
        Some(TransferQueueEvent::Resync),
    );
    assert_eq!(
        subscription.recv_event(CancellationToken::new()).await,
        Some(TransferQueueEvent::Changed),
    );
    let rows = service.list().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, new_id);
}

/// Manual archiving that removes live terminal states may also erase commit facts; it must use the same compensation generation as cleanup and capacity trimming.
///
/// @author kongweiguang
#[tokio::test]
async fn transfer_recovery_archive_removal_requires_resync() {
    let (service, _, _, _) = service_for(BackendMode::NoChanges);
    let (id, record) = terminal_record(TransferFailureKind::CommitUnknown, 1);
    service
        .persist_recovery_record(&record)
        .await
        .expect("persist recovery fixture");
    service
        .inner
        .records
        .lock()
        .await
        .insert(id.clone(), record);
    let mut subscription = service.subscribe();
    service
        .archive_recovery(&id, CancellationToken::new())
        .await
        .expect("archive recovery");
    assert!(service.list().await.is_empty());
    assert_eq!(
        subscription.recv_event(CancellationToken::new()).await,
        Some(TransferQueueEvent::Resync),
    );
    assert_eq!(
        subscription.recv_event(CancellationToken::new()).await,
        Some(TransferQueueEvent::Changed),
    );
}

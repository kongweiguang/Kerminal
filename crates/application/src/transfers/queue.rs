//! Bounded transfer queue: Concurrency, idempotent retries, cancellation, and idle recovery form an end-to-end loop at the application layer.
//!
//! @author kongweiguang

mod close_guard;
mod query;
mod resume;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    path::Path,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kerminal_domain::{
    files::{
        TransferCommitSummary, TransferFailureKind, TransferKind, TransferRequest, TransferStatus,
        TransferSummary, TransferTask,
    },
    identity::{HostId, TransferId},
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast, watch},
    task::JoinHandle,
    time::{Instant, sleep, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::{
    InMemoryTransferRecoveryRepository, SftpTransferPolicySnapshot, SftpTransferPolicyStore,
    TransferBackend, TransferCheckpoint, TransferCleanupState, TransferControlRequest,
    TransferExecutionContext, TransferExecutionError, TransferExecutionFailure, TransferOrigin,
    TransferPhase, TransferProgressReporter, TransferProgressUpdate, TransferQueueEvent,
    TransferQueueSubscription, TransferRecoveryInspection, TransferRecoveryRecord,
    TransferRecoveryRepository, TransferResourceCleanup, TransferStagingOwnership,
};
use crate::{
    AppError, AppResult,
    connections::management::{HostManagementService, HostSftpOptions},
    platform::external_launch::ExternalTargetLease,
    preferences::SftpPerformanceSettings,
};

/// Queue resources are allocated based on a predefined budget. The desktop configuration layer provides explicit input values, and a low-threshold setting is used to handle slow backend scenarios during testing.
#[derive(Clone, Debug)]
pub struct TransferQueueOptions {
    pub max_concurrent: usize,
    pub max_concurrent_per_host: usize,
    pub max_queued: usize,
    pub max_history: usize,
    pub idle_timeout: Duration,
    pub recovery_delay: Duration,
    pub shutdown_timeout: Duration,
}

impl Default for TransferQueueOptions {
    /// The default concurrency level is set to a conservative level. Only one attempt at restoring from a reliable breakpoint will be made, if there is no progress for a long time.
    fn default() -> Self {
        Self {
            max_concurrent: 3,
            max_concurrent_per_host: 2,
            max_queued: 100,
            max_history: 500,
            idle_timeout: Duration::from_secs(180),
            recovery_delay: Duration::from_secs(2),
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}

/// The queue service handle can be cloned; each transmission backend is responsible for protocol IO, and the queue centrally maintains business status.
#[derive(Clone)]
pub struct TransferService {
    inner: Arc<TransferServiceInner>,
}

struct TransferServiceInner {
    backends: Arc<[Arc<dyn TransferBackend>]>,
    runtime: Handle,
    options: TransferQueueOptions,
    sftp_policy: SftpTransferPolicyStore,
    recovery_repository: Arc<dyn TransferRecoveryRepository>,
    host_management: Option<Arc<HostManagementService>>,
    records: Mutex<BTreeMap<TransferId, TransferRecord>>,
    /// The markers will shrink along with the historical snapshots. All views can distinguish between the temporary storage and the final target copies.
    drag_staging_ids: StdMutex<HashMap<TransferId, bool>>,
    host_slots: Mutex<HashMap<HostId, Arc<Semaphore>>>,
    global_slots: Arc<Semaphore>,
    events: broadcast::Sender<TransferQueueEvent>,
    /// It is incremented only when the element is actually removed from the active queue. This prevents false detections of progress updates as directory changes.
    history_removal_epoch: Arc<AtomicU64>,
    next_sequence: AtomicU64,
    shutting_down: AtomicBool,
    intake_lock: Mutex<()>,
    shutdown_lock: Mutex<()>,
    shutdown_workers: Mutex<Vec<ShutdownWorkerOwner>>,
    shutdown_deadline: watch::Sender<Option<Instant>>,
}

struct TransferRecord {
    task: TransferTask,
    /// The source data is frozen before it is processed. Subsequent updates or retries cannot be performed while switching between different interfaces.
    origin: Option<TransferOrigin>,
    /// Even after restarting, it’s still necessary to distinguish between the temporary storage process and the final transmission phase.
    drag_staging: bool,
    /// The effective drag operation still retains a temporary storage mechanism; therefore, it is not possible to manually delete the corresponding queue records.
    drag_evidence_pending: bool,
    checkpoint: Option<TransferCheckpoint>,
    staging_ownership: Vec<TransferStagingOwnership>,
    sftp_policy: Option<SftpTransferPolicySnapshot>,
    source_sftp: Option<HostSftpOptions>,
    destination_sftp: Option<HostSftpOptions>,
    /// The phase is merely an in-memory projection and does not affect business bytes, timeout activity sequences, or the commit state machine.
    phase: Option<TransferPhase>,
    /// The threshold values captured during team membership assignment are specific to this task. The setting for hot update only affects newly created transfers.
    effective_idle_timeout_seconds: u64,
    /// The throughput is calculated based only on the newly confirmed bytes during this task. Any previously used prefixes are not taken into consideration when calculating the speed.
    speed_bytes_per_second: u64,
    last_progress_at: Option<u64>,
    progress_sample: Option<(u64, Instant)>,
    /// Active tasks retain their temporary targets; they are only preserved across states when there is no known submission or confirmation of cleanup has been made.
    external_target_lease: Option<ExternalTargetLease>,
    /// Resources that have not been confirmed to have been released are still retained by the original backend owner. It’s not sufficient to assume that connections have been closed just based on the release of temporary target credentials.
    cleanup_owner: Option<Arc<dyn TransferResourceCleanup>>,
    cancellation: CancellationToken,
    commit_finalized: bool,
    no_changes_finalized: bool,
    /// The recovery materials can only be deleted after the backend processing is completed. The success of the data barrier does not mean that the resource cleanup is complete.
    attempt_finished: bool,
    worker: Option<JoinHandle<()>>,
    /// The shared container will retain the record until the join of that worker is confirmed.
    worker_join_pending: bool,
    sequence: u64,
}

impl TransferRecord {
    /// The summary only indicates the current available capabilities. Tasks that have lost their temporary storage status, or those for which subsequent tasks have been generated, cannot be displayed anymore.
    ///
    /// @author kongweiguang
    fn summary(&self) -> TransferSummary {
        let mut summary = self.task.summary();
        summary.cleanup_pending = self.cleanup_owner.is_some();
        summary.resumable &= summary.retry_successor.is_none()
            && self
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint_matches_staging(self, checkpoint));
        summary.phase = match summary.status {
            TransferStatus::Connecting
            | TransferStatus::Transferring
            | TransferStatus::Committing
            | TransferStatus::Cancelling => self.phase,
            _ => None,
        };
        summary.speed_bytes_per_second = self.speed_bytes_per_second;
        summary.last_progress_at = self.last_progress_at;
        summary.effective_idle_timeout_seconds = Some(self.effective_idle_timeout_seconds);
        summary
    }
}

/// The coordinator will keep track of any abnormal joins that occur during processing, thereby preventing false positives in subsequent calls. This helps to ensure accurate cleaning operations.
enum ShutdownWorkerOwner {
    Running {
        id: TransferId,
        handle: JoinHandle<()>,
    },
    JoinFailed {
        id: TransferId,
        cancelled: bool,
        panicked: bool,
    },
}

/// A snapshot for single-round execution, which isolates queue coordination parameters and the execution context that is visible to the backend.
///
/// @author kongweiguang
struct TransferAttemptInput<'a> {
    id: &'a TransferId,
    backend: Arc<dyn TransferBackend>,
    request: TransferRequest,
    resume_from: Option<TransferCheckpoint>,
    actual_destination: Option<kerminal_domain::files::FileEndpoint>,
    cancellation: CancellationToken,
    sftp_policy: Option<SftpTransferPolicySnapshot>,
    source_sftp: Option<HostSftpOptions>,
    destination_sftp: Option<HostSftpOptions>,
    effective_idle_timeout_seconds: u64,
}

enum AttemptOutcome {
    Completed(super::TransferExecutionResult),
    Failed(TransferExecutionFailure),
    Cancelled {
        checkpoint: Option<TransferCheckpoint>,
        actual_destination: Option<kerminal_domain::files::FileEndpoint>,
    },
    Idle,
}

enum IdleAction {
    Recover,
    Finished,
}

struct AttemptPermit {
    _sftp: Option<super::policy::SftpTransferPermit>,
    _other: Vec<OwnedSemaphorePermit>,
}

impl TransferService {
    /// Verify all budgets and freeze the backend collection to prevent unbounded queues or zero concurrency deadlocks after the service starts.
    pub fn new(
        backends: Vec<Arc<dyn TransferBackend>>,
        runtime: Handle,
        options: TransferQueueOptions,
    ) -> AppResult<Self> {
        let global_transfers = options.max_concurrent.clamp(1, 16);
        let host_transfers = options
            .max_concurrent_per_host
            .clamp(1, 8)
            .min(global_transfers);
        let policy = SftpTransferPolicyStore::new(SftpPerformanceSettings {
            global_transfers,
            host_transfers,
            ..SftpPerformanceSettings::default()
        })?;
        Self::new_with_sftp_policy(backends, runtime, options, policy)
    }

    /// Reuse the composition root’s policy store, so that setting hot updates can affect subsequent admission and new task snapshots.
    pub fn new_with_sftp_policy(
        backends: Vec<Arc<dyn TransferBackend>>,
        runtime: Handle,
        options: TransferQueueOptions,
        sftp_policy: SftpTransferPolicyStore,
    ) -> AppResult<Self> {
        Self::new_with_recovery_repository(
            backends,
            runtime,
            options,
            sftp_policy,
            Arc::new(InMemoryTransferRecoveryRepository::default()),
            None,
        )
    }

    /// The restoration storage and host directories are explicitly provided during the setup process. During the construction phase, no IO operations are required. If the restoration list reading fails, you can try again directly on the interface.
    ///
    /// @author kongweiguang
    pub fn new_with_recovery_repository(
        backends: Vec<Arc<dyn TransferBackend>>,
        runtime: Handle,
        options: TransferQueueOptions,
        sftp_policy: SftpTransferPolicyStore,
        recovery_repository: Arc<dyn TransferRecoveryRepository>,
        host_management: Option<Arc<HostManagementService>>,
    ) -> AppResult<Self> {
        if backends.is_empty()
            || options.max_concurrent == 0
            || options.max_concurrent > 32
            || options.max_concurrent_per_host == 0
            || options.max_concurrent_per_host > options.max_concurrent
            || options.max_queued == 0
            || options.max_queued > 1_000
            || options.max_history == 0
            || options.max_history > 5_000
            || options.idle_timeout.is_zero()
            || options.idle_timeout > Duration::from_secs(3_600)
            || options.recovery_delay > Duration::from_secs(30)
            || options.shutdown_timeout.is_zero()
            || options.shutdown_timeout > Duration::from_secs(60)
        {
            return Err(AppError::invalid("传输队列资源预算无效"));
        }
        let (events, _) = broadcast::channel(256);
        let (shutdown_deadline, _) = watch::channel(None);
        Ok(Self {
            inner: Arc::new(TransferServiceInner {
                backends: backends.into(),
                runtime,
                options: options.clone(),
                sftp_policy,
                recovery_repository,
                host_management,
                records: Mutex::new(BTreeMap::new()),
                drag_staging_ids: StdMutex::new(HashMap::new()),
                host_slots: Mutex::new(HashMap::new()),
                global_slots: Arc::new(Semaphore::new(options.max_concurrent)),
                events,
                history_removal_epoch: Arc::new(AtomicU64::new(0)),
                next_sequence: AtomicU64::new(1),
                shutting_down: AtomicBool::new(false),
                intake_lock: Mutex::new(()),
                shutdown_lock: Mutex::new(()),
                shutdown_workers: Mutex::new(Vec::new()),
                shutdown_deadline,
            }),
        })
    }

    /// Serialize the process of enqueueing tasks when exiting the intake lock, and register them with the worker to prevent any forgotten background tasks during shutdown.
    ///
    /// @author kongweiguang
    pub async fn enqueue(&self, request: TransferRequest) -> AppResult<TransferSummary> {
        self.enqueue_inner(request, None, false, None).await
    }

    /// Verifies whether the temporary external target used in the request is properly allocated, and whether its lease terms are strictly adhered to.
    ///
    /// Reusing the same verification mechanism across multiple entry points helps ensure that compatibility issues caused by missing external target matching checks are avoided.
    ///
    /// @author kongweiguang
    fn validate_external_target_lease(
        request: &TransferRequest,
        lease: Option<&ExternalTargetLease>,
    ) -> AppResult<()> {
        let request_external_host = external_host_for_request(request)?;
        match (&request_external_host, lease) {
            (Some(_), None) => Err(AppError::conflict(
                "临时外部目标需要由当前文件工作区持有 lease 后入队",
            )),
            (Some(host_id), Some(lease)) if host_id != lease.host_id() => {
                Err(AppError::invalid("临时外部目标与传输端点不匹配"))
            }
            (None, Some(_)) => Err(AppError::invalid("传输请求没有使用临时外部目标")),
            _ => Ok(()),
        }
    }

    /// Get the cleanup tasks according to the fixed sequence (`shutdown_lock` -> `intake_lock`), and verify that the original tasks have been completed.
    ///
    /// @author kongweiguang
    async fn acquire_recovery_gates(
        &self,
        id: &TransferId,
        cancellation: &CancellationToken,
        cancelled_message: &'static str,
    ) -> AppResult<(
        tokio::sync::MutexGuard<'_, ()>,
        tokio::sync::MutexGuard<'_, ()>,
    )> {
        let shutdown = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled(cancelled_message)),
            guard = self.inner.shutdown_lock.lock() => guard,
        };
        let intake = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled(cancelled_message)),
            guard = self.inner.intake_lock.lock() => guard,
        };
        self.ensure_open()?;
        self.ensure_recovery_idle(id).await?;
        Ok((shutdown, intake))
    }

    /// It is necessary to explicitly reserve a “active transmission scope” for one-time external connections. Regular MCP/backup host requests cannot use this entry instead.
    ///
    /// @author kongweiguang
    pub async fn enqueue_with_external_target(
        &self,
        request: TransferRequest,
        lease: &ExternalTargetLease,
    ) -> AppResult<TransferSummary> {
        Self::validate_external_target_lease(&request, Some(lease))?;
        let retained_lease = lease.retain()?;
        self.enqueue_inner(request, Some(retained_lease), false, None)
            .await
    }

    /// After obtaining an independent temporary lease, freeze the source of the workspace to ensure that both the first snapshot and the recovery materials have the same ownership.
    ///
    /// @author kongweiguang
    pub async fn enqueue_for_origin(
        &self,
        request: TransferRequest,
        origin: TransferOrigin,
        lease: Option<&ExternalTargetLease>,
    ) -> AppResult<TransferSummary> {
        let retained = lease.map(ExternalTargetLease::retain).transpose()?;
        self.enqueue_inner(request, retained, false, Some(origin))
            .await
    }

    /// Retain no-source entries for use by non-workplace callers, and do not infer the workplace identity from endpoints.
    ///
    /// @author kongweiguang
    pub async fn enqueue_drag_staging(
        &self,
        request: TransferRequest,
        lease: Option<&ExternalTargetLease>,
    ) -> AppResult<TransferSummary> {
        self.enqueue_drag_staging_inner(request, lease, None).await
    }

    /// Freeze the source before publishing the first queue snapshot to ensure that dragging out the temporary storage and restoring evidence are done within the initiated workspace.
    ///
    /// @author kongweiguang
    pub async fn enqueue_drag_staging_for_origin(
        &self,
        request: TransferRequest,
        origin: TransferOrigin,
        lease: Option<&ExternalTargetLease>,
    ) -> AppResult<TransferSummary> {
        self.enqueue_drag_staging_inner(request, lease, Some(origin))
            .await
    }

    /// There is a mechanism for sharing source information between various endpoints, along with temporary lease validation measures. This helps ensure that compatibility issues are avoided when using the same protection boundaries across different systems.
    ///
    /// @author kongweiguang
    async fn enqueue_drag_staging_inner(
        &self,
        request: TransferRequest,
        lease: Option<&ExternalTargetLease>,
        origin: Option<TransferOrigin>,
    ) -> AppResult<TransferSummary> {
        if !matches!(
            &request.destination,
            kerminal_domain::files::FileEndpoint::Local { .. }
        ) {
            return Err(AppError::invalid("拖出准备只能暂存到本机"));
        }
        let retained = match lease {
            Some(lease) => {
                Self::validate_external_target_lease(&request, Some(lease))?;
                Some(lease.retain()?)
            }
            None => None,
        };
        self.enqueue_inner(request, retained, true, origin).await
    }

    /// The tag only describes the tasks currently in the memory queue. It does not attempt to infer the transmission destination from temporary path names.
    ///
    /// @author kongweiguang
    pub fn is_drag_staging(&self, id: &TransferId) -> bool {
        self.inner
            .drag_staging_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(id)
    }

    /// When an active target holds a copied item, the interface cannot mark this task as “can be cleared”.
    ///
    /// @author kongweiguang
    pub fn is_drag_staging_pending_delivery(&self, id: &TransferId) -> bool {
        self.inner
            .drag_staging_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .copied()
            .unwrap_or(false)
    }

    /// Verify the request and set the task protection thresholds. Place the temporary scope within
    /// the record associated with the worker, thereby isolating the pane during its lifecycle. All
    /// operations related to Local→Local also go through the unified backend system. However, only
    /// tasks that involve Remote operations require the application of SFTP policies and host
    /// quotas.
    ///
    /// @author kongweiguang
    async fn enqueue_inner(
        &self,
        request: TransferRequest,
        external_target_lease: Option<ExternalTargetLease>,
        drag_staging: bool,
        origin: Option<TransferOrigin>,
    ) -> AppResult<TransferSummary> {
        let _intake = self.inner.intake_lock.lock().await;
        self.ensure_open()?;
        Self::validate_external_target_lease(&request, external_target_lease.as_ref())?;
        if request
            .idle_timeout_seconds
            .is_some_and(|seconds| !(30..=3_600).contains(&seconds))
        {
            return Err(AppError::invalid("传输无进度阈值必须在 30 至 3600 秒之间"));
        }
        let backend = self.backend_for(&request)?;
        let sftp_policy = backend
            .uses_sftp_policy(&request)
            .then(|| self.inner.sftp_policy.snapshot());
        let (source_sftp, destination_sftp) = if sftp_policy.is_some() {
            (
                self.sftp_options_for_endpoint(&request.source).await?,
                self.sftp_options_for_endpoint(&request.destination).await?,
            )
        } else {
            (None, None)
        };
        let effective_idle_timeout_seconds = request
            .idle_timeout_seconds
            .map(u64::from)
            .or_else(|| {
                sftp_policy
                    .as_ref()
                    .map(|policy| policy.idle_timeout().as_secs())
            })
            .unwrap_or(self.inner.options.idle_timeout.as_secs());

        let id = TransferId::new();
        let task = TransferTask::queued(id.clone(), request)
            .map_err(|_| AppError::invalid("传输源和目标不能相同"))?;
        let summary = {
            let mut records = self.inner.records.lock().await;
            let active_count = records
                .values()
                .filter(|record| !is_terminal(record.task.status()))
                .count();
            if active_count >= self.inner.options.max_queued + self.inner.options.max_concurrent {
                return Err(AppError::conflict("传输队列已达到容量上限"));
            }
            let record = TransferRecord {
                task,
                origin,
                drag_staging,
                drag_evidence_pending: drag_staging,
                checkpoint: None,
                staging_ownership: Vec::new(),
                sftp_policy,
                source_sftp,
                destination_sftp,
                phase: None,
                effective_idle_timeout_seconds,
                speed_bytes_per_second: 0,
                last_progress_at: None,
                progress_sample: None,
                external_target_lease,
                cleanup_owner: None,
                cancellation: CancellationToken::new(),
                commit_finalized: false,
                no_changes_finalized: false,
                attempt_finished: false,
                worker: None,
                worker_join_pending: false,
                sequence: self.inner.next_sequence.fetch_add(1, Ordering::Relaxed),
            };
            self.persist_recovery_record(&record).await?;
            let summary = record.summary();
            records.insert(id.clone(), record);
            if drag_staging {
                self.inner
                    .drag_staging_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(id.clone(), true);
            }
            publish(&self.inner.events);
            // The first return value shares the same snapshot as the list query, ensuring that the default protection values do not differ in two locations.
            summary
        };
        self.spawn_worker(id).await;
        Ok(summary)
    }

    /// Return the authoritative snapshots in reverse order of insertion time; UUID does not represent time, and retries are treated as new tasks with new serial numbers.
    ///
    /// @author kongweiguang
    pub async fn list(&self) -> Vec<TransferSummary> {
        let records = self.inner.records.lock().await;
        self.inner
            .drag_staging_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|id, _| records.contains_key(id));
        let mut ordered = records.values().collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|record| std::cmp::Reverse(record.sequence));
        ordered.into_iter().map(|record| record.summary()).collect()
    }

    /// The single source and the collection share the same snapshot projection, ensuring that old callers do not result in different sorting or ownership when querying with different names.
    ///
    /// @author kongweiguang
    pub async fn list_for_origin(&self, origin: &TransferOrigin) -> Vec<TransferSummary> {
        self.list_for_scope(&super::TransferQueryScope::origins([origin.clone()]))
            .await
    }

    /// The recovered items are loaded in read-only mode. Workers or SSH leases are not restored. Active tasks remain available in the regular queue.
    pub async fn list_recovery(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        let mut recovery = self.inner.recovery_repository.list(cancellation).await?;
        let records = self.inner.records.lock().await;
        recovery.retain(|record| {
            records.get(&record.id).is_none_or(|live| {
                is_terminal(live.task.status())
                    && ((live.drag_staging && !live.drag_evidence_pending)
                        || live.task.failure_kind() == Some(TransferFailureKind::CommitUnknown)
                        || live.cleanup_owner.is_some())
            })
        });
        Ok(recovery)
    }

    /// For precise identity in single-source reuse collection queries and canceled gate operations, records that were not previously bound cannot be attributed based on endpoints.
    ///
    /// @author kongweiguang
    pub async fn list_recovery_for_origin(
        &self,
        origin: &TransferOrigin,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        self.list_recovery_for_scope(
            &super::TransferQueryScope::origins([origin.clone()]),
            cancellation,
        )
        .await
    }

    /// The action is verified for its source before execution. If there are any missing activity records, then persistent orphan materials will be rechecked.
    ///
    /// @author kongweiguang
    pub async fn ensure_origin(
        &self,
        id: &TransferId,
        origin: &TransferOrigin,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if let Some(record) = self.inner.records.lock().await.get(id) {
            return if record.origin.as_ref() == Some(origin) {
                Ok(())
            } else {
                Err(AppError::not_found("传输任务不属于当前工作区"))
            };
        }
        if self
            .inner
            .recovery_repository
            .list(cancellation)
            .await?
            .iter()
            .any(|record| &record.id == id && record.origin.as_ref() == Some(origin))
        {
            Ok(())
        } else {
            Err(AppError::not_found("传输任务不属于当前工作区"))
        }
    }

    /// Perform read-only verification of the original transaction. During execution, the owner
    /// cannot be verified, and thus a second transmission will not be initiated. Archived facts are
    /// no longer sent to the backend, to prevent outdated conclusions from being overwritten due to
    /// insufficient evidence.
    /// @author kongweiguang
    pub async fn inspect_recovery(
        &self,
        id: &TransferId,
        cancellation: CancellationToken,
    ) -> AppResult<TransferRecoveryRecord> {
        let (_shutdown, _intake) = self
            .acquire_recovery_gates(id, &cancellation, "传输恢复核对已取消")
            .await?;
        let mut record = self
            .inner
            .recovery_repository
            .list(cancellation.clone())
            .await?
            .into_iter()
            .find(|record| &record.id == id)
            .ok_or_else(|| {
                AppError::not_found("传输恢复记录不存在或已归档；归档证据不能重新核对")
            })?;
        if record.archived {
            return Err(AppError::conflict("归档证据不能重新核对或覆盖原结论"));
        }
        if external_host_for_request(&record.request)?.is_some() {
            return Err(AppError::conflict(
                "临时外部目标已失效；保留记录并人工核对原目标",
            ));
        }
        record.inspection = self
            .backend_for(&record.request)?
            .inspect_recovery(&record, cancellation.clone())
            .await?;
        self.inner
            .recovery_repository
            .upsert(record.clone(), cancellation)
            .await?;
        publish(&self.inner.events);
        Ok(record)
    }

    /// Archiving involves storing data in a durable manner before releasing the stored capacity for reuse. The active cleanup owner must complete the cleanup process; no successful transmission can be claimed without proper processing.
    /// @author kongweiguang
    pub async fn archive_recovery(
        &self,
        id: &TransferId,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let (_shutdown, _intake) = self
            .acquire_recovery_gates(id, &cancellation, "传输恢复归档已取消")
            .await?;
        // Each atomic lock is cleared from the ownership state and the evidence-related state after being used once. This prevents conflicts over the record locks on two consecutive occasions.
        {
            let records = self.inner.records.lock().await;
            if let Some(live) = records.get(id) {
                if live.cleanup_owner.is_some() {
                    return Err(AppError::conflict("原传输仍有资源 owner，请先重试清理"));
                }
                if live.drag_evidence_pending {
                    return Err(AppError::conflict("拖出仍在使用准备副本，暂不能归档"));
                }
            }
        }
        self.inner
            .recovery_repository
            .archive(id, cancellation)
            .await?;
        let mut records = self.inner.records.lock().await;
        if records.get(id).is_some_and(|live| {
            is_terminal(live.task.status())
                && live.cleanup_owner.is_none()
                && live.external_target_lease.is_none()
                && live
                    .worker
                    .as_ref()
                    .is_none_or(|worker| worker.is_finished())
        }) {
            records.remove(id);
            self.inner
                .drag_staging_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(id);
            self.inner
                .history_removal_epoch
                .fetch_add(1, Ordering::Release);
        }
        publish(&self.inner.events);
        Ok(())
    }

    /// Cold history is stored using bounded pages. It is isolated from active queues and reconciliation processes. Therefore, it cannot affect the behavior of workers, nor can it change the results of archived data.
    /// @author kongweiguang
    pub async fn list_archived_recovery(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        cancellation: CancellationToken,
    ) -> AppResult<super::TransferRecoveryPage> {
        super::recovery::validate_archive_page_limit(limit)?;
        self.inner
            .recovery_repository
            .list_archived(cursor, limit, cancellation)
            .await
    }

    /// It is necessary for the receipt to be completed, and the original worker must have exited before the write operation can be performed. This ensures that any overwriting of late-transmitted data will not occur.
    ///
    /// @author kongweiguang
    async fn ensure_recovery_idle(&self, id: &TransferId) -> AppResult<()> {
        let records = self.inner.records.lock().await;
        if records.get(id).is_some_and(|record| {
            !is_terminal(record.task.status())
                || !record.attempt_finished
                || record.worker_join_pending
                || record
                    .worker
                    .as_ref()
                    .is_some_and(|worker| !worker.is_finished())
        }) {
            Err(AppError::conflict("原传输仍在收尾，请完成后再核对"))
        } else {
            Ok(())
        }
    }

    /// The default values of the host are only captured during admission. Disabling SFTP does not affect the SSH terminal, nor does it force the termination of ongoing tasks.
    /// @author kongweiguang
    async fn sftp_options_for_endpoint(
        &self,
        endpoint: &kerminal_domain::files::FileEndpoint,
    ) -> AppResult<Option<HostSftpOptions>> {
        let kerminal_domain::files::FileEndpoint::Remote { host_id, .. } = endpoint else {
            return Ok(None);
        };
        if host_id.as_str().starts_with("external:") {
            return Ok(None);
        }
        let Some(management) = &self.inner.host_management else {
            return Ok(None);
        };
        let host = management
            .load_host(host_id)
            .await?
            .ok_or_else(|| AppError::not_found("传输主机不存在"))?;
        if !HostSftpOptions::enabled_for(host.protocol, host.sftp_options.enabled) {
            return Err(AppError::unsupported(
                "此主机已禁用 SFTP，请先在连接设置中启用",
            ));
        }
        Ok(Some(host.sftp_options))
    }

    /// Persist to disk the complete recovery snapshot while holding the lock, ensuring that the actual target and owner are persisted to disk before permission is granted. The old progress will not overwrite the new state.
    async fn persist_recovery_record(&self, record: &TransferRecord) -> AppResult<()> {
        let summary = record.summary();
        let cancellation = CancellationToken::new();
        if matches!(
            summary.status,
            TransferStatus::Succeeded | TransferStatus::Skipped | TransferStatus::Unchanged
        ) && !record.drag_staging
            && record.cleanup_owner.is_none()
            && record.attempt_finished
        {
            return self
                .inner
                .recovery_repository
                .remove(&summary.id, cancellation)
                .await;
        }
        let commit_unknown = summary.failure_kind == Some(TransferFailureKind::CommitUnknown)
            || record.task.commit_item_in_progress();
        let mut checkpoint = record.checkpoint.clone();
        if commit_unknown && checkpoint.is_none() {
            checkpoint = self
                .inner
                .recovery_repository
                .list(cancellation.clone())
                .await?
                .into_iter()
                .find(|saved| saved.id == summary.id)
                .and_then(|saved| saved.checkpoint);
        }
        self.inner
            .recovery_repository
            .upsert(
                TransferRecoveryRecord {
                    id: summary.id,
                    origin: record.origin.clone(),
                    request: summary.request,
                    drag_staging: record.drag_staging,
                    actual_destination: summary.actual_destination,
                    checkpoint,
                    staging_ownership: record.staging_ownership.clone(),
                    cleanup_pending: record.cleanup_owner.is_some(),
                    commit_unknown,
                    inspection: TransferRecoveryInspection::Insufficient,
                    archived: false,
                },
                cancellation,
            )
            .await
    }

    /// The default values of the current SFTP policy are provided for use in new task forms. The summaries that have been enqueued use their respective frozen thresholds.
    ///
    /// @author kongweiguang
    pub fn default_idle_timeout_seconds(&self) -> u64 {
        self.inner.sftp_policy.snapshot().idle_timeout().as_secs()
    }

    /// Read a single state snapshot by ID. For unknown IDs, a “not-found” error will be reported.
    pub async fn get(&self, id: &TransferId) -> AppResult<TransferSummary> {
        self.inner
            .records
            .lock()
            .await
            .get(id)
            .map(|record| record.summary())
            .ok_or_else(|| AppError::not_found("传输任务不存在"))
    }

    /// The cleanup needs to wait for the backend to attempt to exit completely. The final submission of the receipt does not prove that the resources have been properly cleaned up.
    ///
    /// @author kongweiguang
    pub async fn get_settled(&self, id: &TransferId) -> AppResult<Option<TransferSummary>> {
        let records = self.inner.records.lock().await;
        let record = records
            .get(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        Ok(
            (record.attempt_finished && is_terminal(record.task.status()))
                .then(|| record.summary()),
        )
    }

    /// The directory can only be deleted after all tasks have been completed, and there are no unknown owners that need to be cleaned up.
    ///
    /// @author kongweiguang
    pub async fn validate_drag_staging_release(&self, directory: &Path) -> AppResult<()> {
        let records = self.inner.records.lock().await;
        for record in records
            .values()
            .filter(|record| is_drag_record_in_directory(record, directory))
        {
            if !record.attempt_finished
                || !is_terminal(record.task.status())
                || record.cleanup_owner.is_some()
                || record.task.failure_kind() == Some(TransferFailureKind::CommitUnknown)
            {
                return Err(AppError::outcome_unknown(
                    "拖出准备的传输或清理仍未确认结束",
                ));
            }
        }
        Ok(())
    }

    /// The local storage is cleared only after the deletion is completed, ensuring that any persistent recovery records are preserved. In case of failures, the remaining data will be retained for manual verification.
    ///
    /// @author kongweiguang
    pub async fn release_drag_staging_evidence(&self, directory: &Path) -> AppResult<()> {
        let _shutdown = self.inner.shutdown_lock.lock().await;
        let _intake = self.inner.intake_lock.lock().await;
        let mut records = self.inner.records.lock().await;
        let ids = records
            .iter()
            .filter(|(_, record)| is_drag_record_in_directory(record, directory))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            let record = records
                .get(&id)
                .ok_or_else(|| AppError::not_found("拖出准备记录不存在"))?;
            if !record.attempt_finished
                || !is_terminal(record.task.status())
                || record.cleanup_owner.is_some()
                || record.task.failure_kind() == Some(TransferFailureKind::CommitUnknown)
            {
                return Err(AppError::outcome_unknown(
                    "拖出准备的传输或清理仍未确认结束",
                ));
            }
            self.inner
                .recovery_repository
                .remove(&id, CancellationToken::new())
                .await?;
            if let Some(record) = records.get_mut(&id) {
                record.drag_evidence_pending = false;
            }
            if let Some(pending) = self
                .inner
                .drag_staging_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_mut(&id)
            {
                *pending = false;
            }
        }
        publish(&self.inner.events);
        Ok(())
    }

    /// When the outcome is unknown, it’s necessary to retain all persistent evidence and make the recovery list visible. This includes any outdated data related to delayed completion of tasks.
    ///
    /// @author kongweiguang
    pub async fn expose_drag_staging_evidence(&self, directory: &Path) {
        let mut records = self.inner.records.lock().await;
        for (id, record) in records
            .iter_mut()
            .filter(|(_, record)| is_drag_record_in_directory(record, directory))
        {
            record.drag_evidence_pending = false;
            if let Some(pending) = self
                .inner
                .drag_staging_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_mut(id)
            {
                *pending = false;
            }
        }
        publish(&self.inner.events);
    }

    /// First, join the workers associated with terminated tasks to clean up their state. Then, remove the historical data. Before linearization, cancellations can be performed, while owners that need verification or cleanup should be retained.
    ///
    /// @author kongweiguang
    pub async fn clear_completed(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<(usize, usize)> {
        self.clear_completed_inner(None, false, cancellation).await
    }

    /// Use the existing cleanup locks and worker reclaim barriers to remove only the security states from the specified source.
    ///
    /// @author kongweiguang
    pub async fn clear_completed_for_origin(
        &self,
        origin: &TransferOrigin,
        cancellation: CancellationToken,
    ) -> AppResult<(usize, usize)> {
        self.clear_completed_inner(Some(origin), false, cancellation)
            .await
    }

    /// While cleaning the panel, the restored copies of completed records are also archived. First, the evidence related to durability is archived, and then the active records are released. The old contract remains independent.
    ///
    /// @author kongweiguang
    pub async fn dismiss_completed_for_origin(
        &self,
        origin: &TransferOrigin,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        self.clear_completed_inner(Some(origin), true, cancellation)
            .await
            .map(|_| ())
    }

    /// The eligibility for source and archiving is determined within the same lock mechanism. Archiving is performed after waiting for the worker to complete its tasks. If there is a failure, a record is kept as a traceable history for subsequent processing.
    ///
    /// @author kongweiguang
    async fn clear_completed_inner(
        &self,
        origin: Option<&TransferOrigin>,
        archive_recovery: bool,
        cancellation: CancellationToken,
    ) -> AppResult<(usize, usize)> {
        let deadline = Instant::now() + self.inner.options.shutdown_timeout;
        let _shutdown = cancellable_clear(&cancellation, async {
            timeout_at(deadline, self.inner.shutdown_lock.lock())
                .await
                .map_err(|_| AppError::timeout("等待传输清理锁"))
        })
        .await?;
        let _intake = cancellable_clear(&cancellation, async {
            timeout_at(deadline, self.inner.intake_lock.lock())
                .await
                .map_err(|_| AppError::timeout("等待传输入队锁"))
        })
        .await?;
        self.ensure_open()?;

        // The shared worker container continues to hold the handle during the waiting period. Even if it times out and is returned, the ownership will not be lost after detaching from the handle.
        let mut owned_workers = cancellable_clear(&cancellation, async {
            timeout_at(deadline, self.inner.shutdown_workers.lock())
                .await
                .map_err(|_| AppError::timeout("等待传输 worker 所有权锁"))
        })
        .await?;
        let terminal_ids = {
            let mut records = cancellable_clear(&cancellation, async {
                timeout_at(deadline, self.inner.records.lock())
                    .await
                    .map_err(|_| AppError::timeout("等待传输记录锁"))
            })
            .await?;
            let mut terminal_ids = Vec::new();
            for (id, record) in records.iter_mut() {
                if origin.is_none_or(|origin| record.origin.as_ref() == Some(origin))
                    && is_removable_history_record(record)
                {
                    terminal_ids.push(id.clone());
                    if let Some(handle) = record.worker.take() {
                        owned_workers.push(ShutdownWorkerOwner::Running {
                            id: id.clone(),
                            handle,
                        });
                    }
                }
            }
            terminal_ids
        };

        let mut join_failed = false;
        let mut index = 0;
        while index < owned_workers.len() {
            let id = match &owned_workers[index] {
                ShutdownWorkerOwner::Running { id, .. }
                | ShutdownWorkerOwner::JoinFailed { id, .. } => id.clone(),
            };
            let is_terminal_id = terminal_ids.contains(&id);
            if !is_terminal_id
                && (origin.is_some()
                    || matches!(&owned_workers[index], ShutdownWorkerOwner::Running { .. }))
            {
                index += 1;
                continue;
            }
            let joined = match &mut owned_workers[index] {
                ShutdownWorkerOwner::Running { handle, .. } => {
                    cancellable_clear(&cancellation, async {
                        Ok(if handle.is_finished() {
                            Some((&mut *handle).await)
                        } else {
                            match timeout_at(deadline, &mut *handle).await {
                                Ok(result) => Some(result),
                                Err(_) if handle.is_finished() => Some((&mut *handle).await),
                                Err(_) => None,
                            }
                        })
                    })
                    .await?
                }
                ShutdownWorkerOwner::JoinFailed {
                    cancelled,
                    panicked,
                    ..
                } => {
                    cancellable_clear(
                        &cancellation,
                        self.record_worker_join_failure_until(&id, *cancelled, *panicked, deadline),
                    )
                    .await?;
                    join_failed = true;
                    index += 1;
                    continue;
                }
            };
            match joined {
                None => {
                    return Err(AppError::timeout(
                        "终态传输 worker 清理超过期限；JoinHandle 已保留供后续清理",
                    ));
                }
                Some(Ok(())) => {
                    owned_workers.remove(index);
                }
                Some(Err(error)) => {
                    let cancelled = error.is_cancelled();
                    let panicked = error.is_panic();
                    tracing::error!(
                        transfer_id = %id,
                        cancelled,
                        panicked,
                        "清理传输历史时 worker join 失败"
                    );
                    owned_workers[index] = ShutdownWorkerOwner::JoinFailed {
                        id: id.clone(),
                        cancelled,
                        panicked,
                    };
                    cancellable_clear(
                        &cancellation,
                        self.record_worker_join_failure_until(&id, cancelled, panicked, deadline),
                    )
                    .await?;
                    join_failed = true;
                    index += 1;
                }
            }
        }
        if join_failed {
            return Err(AppError::infrastructure("传输历史 worker 未能正常结束"));
        }

        let mut records = cancellable_clear(&cancellation, async {
            timeout_at(deadline, self.inner.records.lock())
                .await
                .map_err(|_| AppError::timeout("等待传输记录清理"))
        })
        .await?;
        // Record the candidates for recheck within the lock; remove them immediately after item-by-item confirmation. Subsequent cancels will not roll back any submitted items.
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输历史清理已取消"));
        }
        let removed = terminal_ids
            .into_iter()
            .filter(|id| {
                records.get(id).is_some_and(|record| {
                    is_removable_history_record(record) && record.worker.is_none()
                })
            })
            .collect::<Vec<_>>();
        if archive_recovery {
            let recovery = self
                .inner
                .recovery_repository
                .list(cancellation.clone())
                .await?;
            for id in &removed {
                if cancellation.is_cancelled() {
                    return Err(AppError::cancelled("传输历史清理已取消"));
                }
                if recovery.iter().any(|saved| &saved.id == id) {
                    // Disk atomic submission does not stop after the file is discarded in the “future” state. It is necessary to wait for an official confirmation from the archiver.
                    if let Err(error) = self
                        .inner
                        .recovery_repository
                        .archive(id, cancellation.clone())
                        .await
                    {
                        // The request may have already been submitted. Please keep a permanent record of this action. Only the qualification to continue submitting requests with the old ID will be revoked. Normal retries will still use the new ID.
                        if let Some(record) = records.get_mut(id) {
                            record.checkpoint = None;
                        }
                        publish(&self.inner.events);
                        return Err(error);
                    }
                }
                // Once the archiving confirmation is completed, the cards will be removed immediately. If the next cancellation attempt is made, no sealed but still revisable cards should remain.
                records.remove(id);
                self.inner
                    .drag_staging_ids
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(id);
                self.inner
                    .history_removal_epoch
                    .fetch_add(1, Ordering::Release);
                let _ = self.inner.events.send(TransferQueueEvent::Cleared);
            }
            for saved in recovery {
                if !removed.contains(&saved.id)
                    && origin.is_some_and(|origin| saved.origin.as_ref() == Some(origin))
                    && !records.contains_key(&saved.id)
                    && saved.can_dismiss_without_live_task()
                {
                    self.inner
                        .recovery_repository
                        .archive(&saved.id, cancellation.clone())
                        .await?;
                    publish(&self.inner.events);
                }
            }
        } else {
            let mut markers = self
                .inner
                .drag_staging_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for id in &removed {
                records.remove(id);
                markers.remove(id);
            }
        }
        let remaining = records
            .values()
            .filter(|record| origin.is_none_or(|origin| record.origin.as_ref() == Some(origin)))
            .count();
        if !archive_recovery && !removed.is_empty() {
            self.inner
                .history_removal_epoch
                .fetch_add(1, Ordering::Release);
            let _ = self.inner.events.send(TransferQueueEvent::Cleared);
        }
        Ok((removed.len(), remaining))
    }

    /// Cancel waiting tasks or register delayed cancellations during submission, to avoid interrupting already approved atomic operations.
    pub async fn cancel(&self, id: &TransferId) -> AppResult<TransferSummary> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        match record.task.status() {
            TransferStatus::Succeeded
            | TransferStatus::Skipped
            | TransferStatus::Unchanged
            | TransferStatus::Failed
            | TransferStatus::Cancelled => {
                return Ok(record.summary());
            }
            _ => {}
        }
        if record.task.request_cancel() {
            if !record.task.commit_item_in_progress() {
                record.cancellation.cancel();
            }
            let summary = record.summary();
            publish(&self.inner.events);
            Ok(summary)
        } else {
            Ok(record.summary())
        }
    }

    /// Create a unique successor task within the intake lock. Repeat the call process until all necessary successors are obtained, while retaining valid checkpoints and the rename target.
    pub async fn retry(&self, id: &TransferId) -> AppResult<TransferSummary> {
        self.retry_inner(id, None).await
    }

    /// Temporary task targets are only created when the caller still holds a matching scope. Once the one-time credentials are used up, they are no longer retained in the history.
    ///
    /// @author kongweiguang
    pub async fn retry_with_external_target(
        &self,
        id: &TransferId,
        lease: &ExternalTargetLease,
    ) -> AppResult<TransferSummary> {
        self.retry_inner(id, Some(lease)).await
    }

    /// Retry the process with the same resource owner. Only after confirming that the resource is actually released, proceed to release the temporary target scope.
    ///
    /// @author kongweiguang
    pub async fn retry_cleanup_until(&self, id: &TransferId, deadline: Instant) -> AppResult<()> {
        let _shutdown = timeout_at(deadline, self.inner.shutdown_lock.lock())
            .await
            .map_err(|_| AppError::timeout("等待传输清理锁"))?;
        self.retry_cleanup_locked(id, deadline).await
    }

    /// The shutdown process shares this path with the user’s cleanup retry mechanism. The owner is only removed from the records after receiving a clear release confirmation.
    ///
    /// @author kongweiguang
    async fn retry_cleanup_locked(&self, id: &TransferId, deadline: Instant) -> AppResult<()> {
        let owner = {
            let records = timeout_at(deadline, self.inner.records.lock())
                .await
                .map_err(|_| AppError::timeout("等待传输清理记录锁"))?;
            let record = records
                .get(id)
                .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
            record.cleanup_owner.as_ref().cloned()
        };
        let Some(owner) = owner else {
            return Ok(());
        };
        timeout_at(deadline, owner.cleanup_until(deadline))
            .await
            .map_err(|_| AppError::timeout("传输资源清理超过期限"))??;

        let mut records = timeout_at(deadline, self.inner.records.lock())
            .await
            .map_err(|_| AppError::timeout("等待传输清理回执锁"))?;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        let still_same_owner = record
            .cleanup_owner
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &owner));
        if !still_same_owner {
            return Err(AppError::conflict("传输资源 owner 已变化，未确认清理结果"));
        }
        record.cleanup_owner = None;
        record.external_target_lease.take();
        self.persist_recovery_record(record).await?;
        publish(&self.inner.events);
        Ok(())
    }

    /// Reuse the original request and trusted checkpoints; external target credentials must be provided again from the current workspace and retained independently.
    ///
    /// @author kongweiguang
    async fn retry_inner(
        &self,
        id: &TransferId,
        external_lease: Option<&ExternalTargetLease>,
    ) -> AppResult<TransferSummary> {
        if self.is_drag_staging(id) {
            return Err(AppError::conflict("拖出准备已结束，请重新拖动以创建新任务"));
        }
        let _intake = self.inner.intake_lock.lock().await;
        self.ensure_open()?;
        let successor = TransferId::new();
        {
            let mut records = self.inner.records.lock().await;
            let old = records
                .get(id)
                .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
            if old.task.summary().failure_kind == Some(TransferFailureKind::CommitUnknown) {
                return Err(AppError::outcome_unknown("提交结果未确认，不能安全重试"));
            }
            if old.cleanup_owner.is_some() {
                return Err(AppError::conflict("传输资源尚未确认释放，不能安全重试"));
            }
            if let Some(existing) = old.task.retry_successor() {
                return records
                    .get(existing)
                    .map(|record| record.summary())
                    .ok_or_else(|| AppError::infrastructure("传输后继记录缺失"));
            }
            if !old.task.retryable() {
                return Err(AppError::conflict("该传输结果不能安全重试"));
            }
            let external_target_lease = match external_host_for_request(old.task.request())? {
                Some(host_id) => {
                    let lease = external_lease.ok_or_else(|| {
                        AppError::conflict("临时外部目标已释放；请重新接入后再重试")
                    })?;
                    if lease.host_id() != &host_id {
                        return Err(AppError::invalid("重试目标与当前临时外部连接不匹配"));
                    }
                    Some(lease.retain()?)
                }
                None => {
                    if external_lease.is_some() {
                        return Err(AppError::invalid("重试请求没有使用临时外部目标"));
                    }
                    None
                }
            };
            let active_count = records
                .values()
                .filter(|record| !is_terminal(record.task.status()))
                .count();
            if active_count >= self.inner.options.max_queued + self.inner.options.max_concurrent {
                return Err(AppError::conflict("传输队列已达到容量上限"));
            }
            let request = old.task.request().clone();
            let origin = old.origin.clone();
            let effective_idle_timeout_seconds = old.effective_idle_timeout_seconds;
            let source_sftp = old.source_sftp.clone();
            let destination_sftp = old.destination_sftp.clone();
            let backend = self.backend_for(&request)?;
            let sftp_policy = backend
                .uses_sftp_policy(&request)
                .then(|| self.inner.sftp_policy.snapshot());
            let checkpoint = if old.task.resumable() {
                old.checkpoint.clone()
            } else {
                None
            };
            let stable_destination = old.task.actual_destination().cloned();
            let staging_ownership = old.staging_ownership.clone();
            let mut task = TransferTask::queued(successor.clone(), request)
                .map_err(|_| AppError::invalid("传输请求已失效"))?;
            if let Some(checkpoint) = &checkpoint {
                task.restore_confirmed_progress(
                    checkpoint.confirmed_bytes,
                    Some(checkpoint.source_revision.size),
                )
                .map_err(|_| AppError::conflict("可信传输断点不符合任务大小"))?;
            }
            if let Some(destination) = stable_destination {
                task.select_actual_destination(destination)
                    .map_err(|_| AppError::conflict("无法保留原传输目标"))?;
            }
            let record = TransferRecord {
                task,
                origin,
                drag_staging: false,
                drag_evidence_pending: false,
                checkpoint,
                staging_ownership,
                sftp_policy,
                source_sftp,
                destination_sftp,
                phase: None,
                effective_idle_timeout_seconds,
                speed_bytes_per_second: 0,
                last_progress_at: None,
                progress_sample: None,
                external_target_lease,
                cleanup_owner: None,
                cancellation: CancellationToken::new(),
                commit_finalized: false,
                no_changes_finalized: false,
                attempt_finished: false,
                worker: None,
                worker_join_pending: false,
                sequence: self.inner.next_sequence.fetch_add(1, Ordering::Relaxed),
            };
            self.persist_recovery_record(&record).await?;
            records
                .get_mut(id)
                .ok_or_else(|| AppError::not_found("传输任务不存在"))?
                .task
                .set_retry_successor(successor.clone())
                .map_err(|_| AppError::conflict("该传输任务已被重试"))?;
            records.insert(successor.clone(), record);
            publish(&self.inner.events);
        }
        self.spawn_worker(successor.clone()).await;
        self.get(&successor).await
    }

    /// Subscribe to the bounded queue wake-up signal; first record the deleted generation, then subscribe to the broadcast to avoid missing the record removal during establishment.
    ///
    /// @author kongweiguang
    pub fn subscribe(&self) -> TransferQueueSubscription {
        let observed_history_removal_epoch =
            self.inner.history_removal_epoch.load(Ordering::Acquire);
        TransferQueueSubscription {
            receiver: self.inner.events.subscribe(),
            history_removal_epoch: self.inner.history_removal_epoch.clone(),
            observed_history_removal_epoch,
        }
    }

    /// The queue is currently disabled using the default budget settings. For the desktop version, the `shutdown_until` parameter can be used to set a deadline for the queue to be processed within a single application.
    pub async fn shutdown(&self) -> AppResult<()> {
        self.shutdown_until(Instant::now() + self.inner.options.shutdown_timeout)
            .await
    }

    /// serialize concurrently and close the queue, adhering to the caller's absolute deadline; workers that have not completed their tasks will be left with the service handle and return after a cleanup timeout.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        let _shutdown = timeout_at(deadline, self.inner.shutdown_lock.lock())
            .await
            .map_err(|_| AppError::timeout("传输队列关闭等待"))?;
        self.inner.shutdown_deadline.send_replace(Some(deadline));
        self.inner.shutting_down.store(true, Ordering::Release);
        self.inner.sftp_policy.close();

        // The intake critical section only records requests and workers; all waits use the same absolute deadline.
        let _intake = timeout_at(deadline, self.inner.intake_lock.lock())
            .await
            .map_err(|_| AppError::timeout("等待传输入队锁关闭"))?;
        let mut workers = timeout_at(deadline, self.inner.shutdown_workers.lock())
            .await
            .map_err(|_| AppError::timeout("等待传输 worker 所有权锁关闭"))?;
        let mut records = timeout_at(deadline, self.inner.records.lock())
            .await
            .map_err(|_| AppError::timeout("等待传输记录锁关闭"))?;
        for (id, record) in records.iter_mut() {
            if !is_terminal(record.task.status()) && record.task.request_cancel() {
                if !record.task.commit_item_in_progress() {
                    record.cancellation.cancel();
                }
                publish(&self.inner.events);
            }
            if let Some(handle) = record.worker.take() {
                record.worker_join_pending = true;
                workers.push(ShutdownWorkerOwner::Running {
                    id: id.clone(),
                    handle,
                });
            }
        }
        drop(records);

        let mut join_failed = false;
        let mut index = 0;
        while index < workers.len() {
            let id = match &workers[index] {
                ShutdownWorkerOwner::Running { id, .. }
                | ShutdownWorkerOwner::JoinFailed { id, .. } => id.clone(),
            };
            let join_result = match &mut workers[index] {
                ShutdownWorkerOwner::Running { handle, .. } => {
                    if handle.is_finished() {
                        Some((&mut *handle).await)
                    } else {
                        match timeout_at(deadline, &mut *handle).await {
                            Ok(result) => Some(result),
                            Err(_) if handle.is_finished() => Some((&mut *handle).await),
                            Err(_) => None,
                        }
                    }
                }
                ShutdownWorkerOwner::JoinFailed {
                    cancelled,
                    panicked,
                    ..
                } => {
                    join_failed = true;
                    self.record_worker_join_failure_until(&id, *cancelled, *panicked, deadline)
                        .await?;
                    index += 1;
                    continue;
                }
            };
            match join_result {
                Some(Ok(())) => {
                    workers.remove(index);
                }
                Some(Err(error)) => {
                    let cancelled = error.is_cancelled();
                    let panicked = error.is_panic();
                    workers[index] = ShutdownWorkerOwner::JoinFailed {
                        id: id.clone(),
                        cancelled,
                        panicked,
                    };
                    tracing::error!(
                        transfer_id = %id,
                        cancelled,
                        panicked,
                        "传输 worker 异常终止"
                    );
                    self.record_worker_join_failure_until(&id, cancelled, panicked, deadline)
                        .await?;
                    join_failed = true;
                    index += 1;
                }
                None => {
                    return Err(AppError::timeout(
                        "传输 worker 清理超过关闭期限；应用尚未完成资源关闭",
                    ));
                }
            }
        }
        drop(workers);
        if join_failed {
            return Err(AppError::infrastructure(
                "传输 worker 异常终止，队列状态已标记为失败或提交结果未知",
            ));
        }
        drop(_intake);
        let cleanup_ids = {
            let records = timeout_at(deadline, self.inner.records.lock())
                .await
                .map_err(|_| AppError::timeout("等待待清理传输记录"))?;
            records
                .iter()
                .filter_map(|(id, record)| record.cleanup_owner.as_ref().map(|_| id.clone()))
                .collect::<Vec<_>>()
        };
        for id in cleanup_ids {
            self.retry_cleanup_locked(&id, deadline).await?;
        }
        Ok(())
    }

    /// Only routes requests when the real backend capabilities match exactly, to avoid race conditions between two adapters attempting to write to the same target.
    fn backend_for(&self, request: &TransferRequest) -> AppResult<Arc<dyn TransferBackend>> {
        let mut supported = self
            .inner
            .backends
            .iter()
            .filter(|backend| backend.supports(request));
        let backend = supported
            .next()
            .cloned()
            .ok_or_else(|| AppError::unsupported("当前端点组合没有可用传输实现"))?;
        if supported.next().is_some() {
            return Err(AppError::infrastructure("传输请求匹配到多个后端"));
        }
        Ok(backend)
    }

    /// After the queue service stops, new enqueue/retry requests will be rejected to prevent background tasks from continuing to run during the shutdown process.
    fn ensure_open(&self) -> AppResult<()> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            Err(AppError::conflict("传输队列正在关闭"))
        } else {
            Ok(())
        }
    }

    /// Only after holding the record lock and registering the handle can the worker read the task. This prevents the task from being clipped and lost in the final state, as well as ensuring ownership of the join and recovery materials.
    async fn spawn_worker(&self, id: TransferId) {
        let mut records = self.inner.records.lock().await;
        let Some(record) = records.get_mut(&id) else {
            return;
        };
        let service = self.clone();
        let worker_id = id.clone();
        let handle = self.inner.runtime.spawn(async move {
            service.run_worker(worker_id).await;
        });
        record.worker = Some(handle);
    }

    /// Each round, only bounded concurrent permits are allowed. During the idle recovery period, the connection quota is released so that other tasks can proceed.
    async fn run_worker(&self, id: TransferId) {
        self.run_worker_inner(id.clone()).await;
        let mut records = self.inner.records.lock().await;
        if let Some(record) = records.get_mut(&id) {
            record.attempt_finished = true;
            if self.persist_recovery_record(record).await.is_err() {
                tracing::error!(transfer_id = %id, "传输终态恢复材料未确认保存；保留提交前证据等待核对");
            }
            publish(&self.inner.events);
        }
    }

    /// After the execution is completed, the outer layer will unify and persist the final state. Any premature return cannot skip the recovery process for cleanup.
    async fn run_worker_inner(&self, id: TransferId) {
        let (request, cancellation, sftp_policy, source_sftp, destination_sftp) = {
            let records = self.inner.records.lock().await;
            let Some(record) = records.get(&id) else {
                return;
            };
            (
                record.task.request().clone(),
                record.cancellation.clone(),
                record.sftp_policy,
                record.source_sftp.clone(),
                record.destination_sftp.clone(),
            )
        };
        let Ok(backend) = self.backend_for(&request) else {
            self.finish_failure(
                &id,
                TransferExecutionFailure::new(
                    TransferFailureKind::Unsupported,
                    false,
                    false,
                    None,
                    None,
                    TransferCleanupState::Released,
                ),
            )
            .await;
            return;
        };

        loop {
            if cancellation.is_cancelled() {
                self.finish_cancelled(&id, None, None).await;
                break;
            }
            if self.transition_connecting(&id).await.is_err() {
                if cancellation.is_cancelled() {
                    self.finish_cancelled(&id, None, None).await;
                } else {
                    self.finish_failure(
                        &id,
                        TransferExecutionFailure::new(
                            TransferFailureKind::Internal,
                            false,
                            false,
                            None,
                            None,
                            TransferCleanupState::Released,
                        ),
                    )
                    .await;
                }
                break;
            }
            let permits = match self
                .acquire_permits(
                    &request,
                    sftp_policy,
                    source_sftp.as_ref(),
                    destination_sftp.as_ref(),
                    &cancellation,
                )
                .await
            {
                Ok(permits) => permits,
                Err(()) => {
                    self.finish_cancelled(&id, None, None).await;
                    break;
                }
            };
            let (checkpoint, actual_destination, effective_idle_timeout_seconds) = {
                let records = self.inner.records.lock().await;
                let Some(record) = records.get(&id) else {
                    return;
                };
                (
                    record.checkpoint.clone(),
                    record.task.actual_destination().cloned(),
                    record.effective_idle_timeout_seconds,
                )
            };
            let attempt_cancel = cancellation.child_token();
            let outcome = self
                .run_attempt(TransferAttemptInput {
                    id: &id,
                    backend: backend.clone(),
                    request: request.clone(),
                    resume_from: checkpoint.clone(),
                    actual_destination,
                    cancellation: attempt_cancel,
                    sftp_policy,
                    source_sftp: source_sftp.clone(),
                    destination_sftp: destination_sftp.clone(),
                    effective_idle_timeout_seconds,
                })
                .await;
            drop(permits);
            match outcome {
                AttemptOutcome::Completed(result) => {
                    self.finish_success(&id, result).await;
                    break;
                }
                AttemptOutcome::Failed(failure) => {
                    self.finish_failure(&id, failure).await;
                    break;
                }
                AttemptOutcome::Cancelled {
                    checkpoint,
                    actual_destination,
                } => {
                    self.finish_cancelled(&id, checkpoint, actual_destination)
                        .await;
                    break;
                }
                AttemptOutcome::Idle => match self.handle_idle(&id).await {
                    IdleAction::Recover => {
                        tokio::select! {
                            _ = cancellation.cancelled() => {
                                self.finish_cancelled(&id, None, None).await;
                                break;
                            }
                            _ = sleep(self.inner.options.recovery_delay) => {}
                        }
                    }
                    IdleAction::Finished => break,
                },
            }
        }
    }

    /// Apply for a snapshot permission to queue under the shared count, to prevent deadlocks during cross-host replication and to avoid duplicate calculations of active tasks between versions.
    /// @author kongweiguang
    async fn acquire_permits(
        &self,
        request: &TransferRequest,
        sftp_policy: Option<SftpTransferPolicySnapshot>,
        source_sftp: Option<&HostSftpOptions>,
        destination_sftp: Option<&HostSftpOptions>,
        cancellation: &CancellationToken,
    ) -> Result<AttemptPermit, ()> {
        if let Some(snapshot) = sftp_policy {
            let hosts = [
                (&request.source, source_sftp),
                (&request.destination, destination_sftp),
            ]
            .into_iter()
            .filter_map(|(endpoint, options)| {
                endpoint.host_id().map(|host| {
                    (
                        host.clone(),
                        options.and_then(|value| value.concurrency).map(usize::from),
                    )
                })
            });
            let permit = self
                .inner
                .sftp_policy
                .acquire_with_host_limits_at_snapshot(hosts, snapshot, cancellation)
                .await
                .map_err(|_| ())?;
            return Ok(AttemptPermit {
                _sftp: Some(permit),
                _other: Vec::new(),
            });
        }

        let mut permits = Vec::new();
        let global = tokio::select! {
            _ = cancellation.cancelled() => return Err(()),
            result = self.inner.global_slots.clone().acquire_owned() => result.map_err(|_| ())?,
        };
        permits.push(global);

        let hosts = request
            .source
            .host_id()
            .into_iter()
            .chain(request.destination.host_id())
            .cloned()
            .collect::<BTreeSet<_>>();
        for host_id in hosts {
            let semaphore = {
                let mut slots = self.inner.host_slots.lock().await;
                slots
                    .entry(host_id)
                    .or_insert_with(|| {
                        Arc::new(Semaphore::new(self.inner.options.max_concurrent_per_host))
                    })
                    .clone()
            };
            let permit = tokio::select! {
                _ = cancellation.cancelled() => return Err(()),
                result = semaphore.acquire_owned() => result.map_err(|_| ())?,
            };
            permits.push(permit);
        }
        Ok(AttemptPermit {
            _sftp: None,
            _other: permits,
        })
    }

    /// It performs a snapshot of the idle timeout, cancel tokens, and policies for each round, to
    /// avoid any changes in the queue from rewriting the constraints that are currently being
    /// enforced. The progress snapshot is only refreshed for display purposes; the status is
    /// confirmed by control messages. If an idle attempt fails, the actual receipt and the latest
    /// reliable breakpoint must be retained.
    ///
    /// @author kongweiguang
    async fn run_attempt(&self, attempt: TransferAttemptInput<'_>) -> AttemptOutcome {
        let TransferAttemptInput {
            id,
            backend,
            request,
            resume_from,
            actual_destination,
            cancellation,
            sftp_policy,
            source_sftp,
            destination_sftp,
            effective_idle_timeout_seconds,
        } = attempt;
        let idle_timeout = Duration::from_secs(effective_idle_timeout_seconds);
        let (sender, mut progress) = tokio::sync::watch::channel(TransferProgressUpdate::default());
        let (control_sender, mut control_requests) = tokio::sync::mpsc::channel(4);
        let context = TransferExecutionContext {
            transfer_id: id.clone(),
            request,
            resume_from,
            actual_destination,
            cancellation: cancellation.clone(),
            progress: TransferProgressReporter::new(sender, control_sender),
            sftp_policy,
            source_sftp,
            destination_sftp,
            shutdown_deadline: self.inner.shutdown_deadline.subscribe(),
        };
        let mut execution = Box::pin(backend.execute(context));
        let mut last_update = TransferProgressUpdate::default();
        let mut last_activity = Instant::now();
        let mut progress_open = true;
        let mut control_requests_open = true;
        let mut commit_item_in_progress = false;
        let mut commit_started = false;
        let mut commit_finalized = false;
        let mut idle_expired = false;
        let mut cancellation_observed = false;
        let mut control_rejected = false;
        let mut no_changes_finalized = false;

        loop {
            let deadline = last_activity + idle_timeout;
            tokio::select! {
                biased;
                _ = cancellation.cancelled(), if !commit_item_in_progress && !commit_finalized && !no_changes_finalized && !cancellation_observed => {
                    // Cancel only notifies the backend to stop cooperation; no actions are performed until it reports that the channel and staging have been cleaned up.
                    cancellation_observed = true;
                }
                changed = progress.changed(), if progress_open => {
                    if changed.is_err() {
                        progress_open = false;
                        continue;
                    }
                    let update = progress.borrow_and_update().clone();
                    if has_activity(&last_update, &update) {
                        last_activity = Instant::now();
                    }
                    last_update = update.clone();
                    if self.apply_progress(id, update).await.is_err() {
                        control_rejected = true;
                        cancellation.cancel();
                        cancellation_observed = true;
                    }
                }
                control_request = control_requests.recv(), if control_requests_open => {
                    let Some(request) = control_request else {
                        control_requests_open = false;
                        continue;
                    };
                    let (request_kind, succeeded, cancelled, acknowledgment_failed) = match request {
                        TransferControlRequest::BeginTransfer { total_bytes, acknowledgment } => {
                            let result = self.apply_begin_transfer(id, total_bytes).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (0, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::BeginCommit {
                            destination,
                            confirmed_bytes,
                            total_bytes,
                            checkpoint,
                            acknowledgment,
                        } => {
                            let result = self.apply_commit_barrier(
                                id,
                                destination,
                                confirmed_bytes,
                                total_bytes,
                                checkpoint.map(|checkpoint| *checkpoint),
                            )
                            .await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (1, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::RecordCommittedEntry {
                            committed_bytes,
                            acknowledgment,
                        } => {
                            let result = self.apply_record_committed_entry(id, committed_bytes).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (2, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::ConfirmNoChange { acknowledgment } => {
                            let result = self.apply_confirm_no_change(id).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (5, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::FinishCommit { acknowledgment } => {
                            let result = self.apply_finish_commit(id).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (3, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::FinishNoChanges { acknowledgment } => {
                            let result = self.apply_finish_no_changes(id).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (4, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::RetainCleanupOwner { owner, acknowledgment } => {
                            let result = self.apply_retain_cleanup_owner(id, owner).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (6, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::ReleaseCleanupOwner { owner, acknowledgment } => {
                            let result = self.apply_release_cleanup_owner(id, owner).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (7, succeeded, cancelled, acknowledgment_failed)
                        }
                        TransferControlRequest::UpdateStagingOwnership { ownership, retained, acknowledgment } => {
                            let result = self.apply_staging_ownership(id, ownership, retained).await;
                            let cancelled = is_cancelled_result(&result);
                            let succeeded = result.is_ok();
                            let acknowledgment_failed = acknowledgment.send(result).is_err();
                            (if retained { 8 } else { 9 }, succeeded, cancelled, acknowledgment_failed)
                        }
                    };
                    if request_kind == 1 && succeeded && acknowledgment_failed {
                        // Permissions that have not been delivered to the backend must be revoked, to prevent misidentification of ongoing operations based on the queue’s internal state.
                        self.abort_unacknowledged_commit_item(id).await;
                    } else if request_kind == 1 && succeeded {
                        commit_started = true;
                        commit_item_in_progress = true;
                    }
                    if request_kind == 2 && succeeded {
                        commit_item_in_progress = false;
                    }
                    if request_kind == 5 && succeeded {
                        commit_item_in_progress = false;
                    }
                    if request_kind == 3 && succeeded {
                        commit_finalized = true;
                    }
                    if request_kind == 4 && succeeded {
                        no_changes_finalized = true;
                    }
                    if (request_kind < 6 || request_kind == 8)
                        && (cancelled || !succeeded || (acknowledgment_failed && request_kind != 4))
                    {
                        cancellation.cancel();
                        cancellation_observed = true;
                        control_rejected |= (!succeeded || acknowledgment_failed) && !cancelled;
                    }
                }
                result = &mut execution => {
                    let final_update = progress.borrow().clone();
                    if final_update != last_update {
                        if self.apply_progress(id, final_update.clone()).await.is_err() {
                            control_rejected = true;
                            cancellation.cancel();
                        }
                        last_update = final_update;
                    }
                    if control_rejected {
                        return match result {
                            Err(TransferExecutionError::Failed(failure)) => {
                                AttemptOutcome::Failed(failure)
                            }
                            Err(TransferExecutionError::Cancelled {
                                actual_destination,
                                ..
                            }) if commit_item_in_progress => {
                                AttemptOutcome::Failed(TransferExecutionFailure::new(
                                    TransferFailureKind::CommitUnknown,
                                    false,
                                    false,
                                    None,
                                    actual_destination.or(last_update.actual_destination),
                                    TransferCleanupState::Released,
                                ))
                            }
                            _ => AttemptOutcome::Failed(TransferExecutionFailure::new(
                                TransferFailureKind::Internal,
                                false,
                                false,
                                None,
                                last_update.actual_destination,
                                TransferCleanupState::Released,
                            )),
                        };
                    }
                    if idle_expired {
                        let checkpoint = match result {
                            Err(TransferExecutionError::Failed(failure))
                                if !failure.cleanup_state().is_released()
                                    || failure.kind() == TransferFailureKind::CommitUnknown
                                    || !failure.resumable() =>
                            {
                                return AttemptOutcome::Failed(failure);
                            }
                            Err(TransferExecutionError::Failed(failure)) => failure
                                .checkpoint()
                                .cloned()
                                .map(|checkpoint| (checkpoint, failure.actual_destination().cloned())),
                            Err(TransferExecutionError::Cancelled {
                                checkpoint: Some(checkpoint),
                                actual_destination,
                            }) => Some((checkpoint, actual_destination)),
                            _ => None,
                        };
                        if let Some((checkpoint, actual_destination)) = checkpoint
                            && self.apply_idle_checkpoint(id, &last_update, checkpoint, actual_destination).await.is_err()
                        {
                            return AttemptOutcome::Failed(TransferExecutionFailure::new(
                                TransferFailureKind::Internal, false, false, None,
                                last_update.actual_destination,
                                TransferCleanupState::Released,
                            ));
                        }
                        return AttemptOutcome::Idle;
                    }
                    return match result {
                        Ok(result) if result.skipped && !result.unchanged && !commit_started && !no_changes_finalized => AttemptOutcome::Completed(result),
                        // The domain's unchangeable barriers have been verified to be zero, with no acknowledgments or active submissions occurring. Items that have been attempted but confirmed to have no side effects should not prevent reaching a legitimate final state.
                        Ok(result) if result.unchanged && no_changes_finalized && !result.skipped => AttemptOutcome::Completed(result),
                        Ok(result) if commit_finalized && !result.skipped && !result.unchanged => AttemptOutcome::Completed(result),
                        Ok(_) => AttemptOutcome::Failed(TransferExecutionFailure::new(
                            TransferFailureKind::Internal, false, false, None, None,
                            TransferCleanupState::Released,
                        )),
                        Err(TransferExecutionError::Cancelled { checkpoint, actual_destination }) => {
                            if commit_item_in_progress {
                                AttemptOutcome::Failed(TransferExecutionFailure::new(
                                    TransferFailureKind::CommitUnknown, false, false, None,
                                    actual_destination.or(last_update.actual_destination),
                                    TransferCleanupState::Released,
                                ))
                            } else {
                                AttemptOutcome::Cancelled {
                                    checkpoint: checkpoint.or(last_update.checkpoint),
                                    actual_destination: actual_destination.or(last_update.actual_destination),
                                }
                            }
                        }
                        Err(TransferExecutionError::Failed(failure)) if commit_item_in_progress => {
                            if failure.kind() == TransferFailureKind::CommitUnknown {
                                AttemptOutcome::Failed(failure)
                            } else {
                                AttemptOutcome::Failed(TransferExecutionFailure::new(
                                    TransferFailureKind::CommitUnknown, false, false, None,
                                    failure.actual_destination().cloned().or(last_update.actual_destination),
                                    failure.cleanup_state().clone(),
                                ))
                            }
                        }
                        Err(TransferExecutionError::Failed(failure)) if failure.kind() == TransferFailureKind::CommitUnknown => {
                            AttemptOutcome::Failed(TransferExecutionFailure::new(
                                TransferFailureKind::Internal, false, false, None,
                                failure.actual_destination().cloned().or(last_update.actual_destination),
                                failure.cleanup_state().clone(),
                            ))
                        }
                        Err(TransferExecutionError::Failed(failure)) => AttemptOutcome::Failed(failure),
                    };
                }
                _ = tokio::time::sleep_until(deadline), if !idle_expired && !commit_item_in_progress && !commit_finalized && !no_changes_finalized => {
                    cancellation.cancel();
                    idle_expired = true;
                }
            }
        }
    }

    /// Surrender the complete ownership of the entity before creation. When release is confirmed, any lost ownership of the breakpoint will be reclaimed.
    ///
    /// @author kongweiguang
    async fn apply_staging_ownership(
        &self,
        id: &TransferId,
        ownership: TransferStagingOwnership,
        retained: bool,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        if !valid_staging_token(&ownership.staging_token)
            || ownership.staging_destination == ownership.actual_destination
            || !ownership
                .staging_destination
                .same_filesystem(&ownership.actual_destination)
            || !ownership
                .actual_destination
                .same_filesystem(&record.task.request().destination)
            || !same_parent_directory(
                &ownership.staging_destination,
                &ownership.actual_destination,
            )
        {
            return Err(AppError::invalid("暂存所有权路径或 token 无效"));
        }
        if retained
            && (record.cancellation.is_cancelled()
                || matches!(
                    record.task.status(),
                    TransferStatus::Cancelling | TransferStatus::Cancelled
                ))
        {
            return Err(AppError::cancelled("传输已取消，禁止创建新的暂存对象"));
        }
        if retained && is_terminal(record.task.status()) {
            return Err(AppError::conflict("终态传输不能创建新的暂存对象"));
        }
        if retained && record.task.actual_destination().is_none() {
            record
                .task
                .select_actual_destination(ownership.actual_destination.clone())
                .map_err(|_| AppError::conflict("无法登记实际暂存目标"))?;
        }
        if let Some(current) = record
            .staging_ownership
            .iter()
            .find(|current| current.staging_destination == ownership.staging_destination)
        {
            if current != &ownership {
                return Err(AppError::conflict(
                    "同一路径已有不同暂存 owner，拒绝覆盖或释放",
                ));
            }
            if !retained {
                record
                    .staging_ownership
                    .retain(|current| current != &ownership);
                if record
                    .checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| !checkpoint_matches_staging(record, checkpoint))
                {
                    record.checkpoint = None;
                }
            }
        } else if retained {
            if record.staging_ownership.len() >= 512 {
                return Err(AppError::conflict("传输暂存所有权记录已达上限"));
            }
            record.staging_ownership.push(ownership);
        } else {
            return Ok(());
        }
        self.persist_recovery_record(record).await?;
        publish(&self.inner.events);
        Ok(())
    }

    /// The snapshot only updates the display of tasks that are currently being transferred; state
    /// migration is handled by control messages. Breakpoints must continue from the registered
    /// source and temporary evidence, to avoid merging or delayed progress overwriting reliable
    /// records.
    ///
    /// @author kongweiguang
    async fn apply_progress(
        &self,
        id: &TransferId,
        update: TransferProgressUpdate,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        let previous_destination = record.task.actual_destination().cloned();
        let previous_checkpoint = record.checkpoint.clone();
        match record.task.status() {
            TransferStatus::Transferring => {
                if let Some(destination) = update.actual_destination.clone().or_else(|| {
                    update
                        .checkpoint
                        .as_ref()
                        .map(|checkpoint| checkpoint.actual_destination.clone())
                }) {
                    record
                        .task
                        .select_actual_destination(destination)
                        .map_err(|_| AppError::conflict("实际传输目标不能在执行中改变"))?;
                }
                let previous_bytes = record.task.bytes_transferred();
                record
                    .task
                    .record_progress(update.confirmed_bytes, update.total_bytes)
                    .map_err(|_| AppError::conflict("传输确认字节不连续"))?;
                update_progress_telemetry(record, previous_bytes, update.confirmed_bytes);
                // The actual commit boundaries are only confirmed by messages from reliable sources; the “Committing” actions in the watch phase cannot be released prematurely.
                if update.phase != TransferPhase::Committing {
                    record.phase = Some(update.phase);
                }
            }
            TransferStatus::Committing | TransferStatus::Cancelling => return Ok(()),
            TransferStatus::Connecting if update.confirmed_bytes == 0 => return Ok(()),
            _ => return Err(AppError::conflict("传输进度超出当前状态")),
        }
        if let Some(checkpoint) = update.checkpoint
            && checkpoint_can_advance(record, &checkpoint, update.confirmed_bytes)
        {
            record.checkpoint = Some(checkpoint);
        }
        if previous_destination != record.task.actual_destination().cloned()
            || previous_checkpoint != record.checkpoint
        {
            self.persist_recovery_record(record).await?;
        }
        publish(&self.inner.events);
        Ok(())
    }

    /// Determine the linearization point using a reliable count of final bytes and a single commit license. The single file’s breakpoints must already have complete summaries.
    ///
    /// @author kongweiguang
    async fn apply_commit_barrier(
        &self,
        id: &TransferId,
        destination: kerminal_domain::files::FileEndpoint,
        confirmed_bytes: u64,
        total_bytes: Option<u64>,
        checkpoint: Option<TransferCheckpoint>,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        match record.task.status() {
            TransferStatus::Transferring => {
                let previous_bytes = record.task.bytes_transferred();
                record
                    .task
                    .record_progress(confirmed_bytes, total_bytes)
                    .map_err(|_| AppError::conflict("最终确认字节不符合传输进度"))?;
                update_progress_telemetry(record, previous_bytes, confirmed_bytes);
                if let Some(checkpoint) = checkpoint {
                    if checkpoint.actual_destination != destination
                        || checkpoint.confirmed_bytes != checkpoint.source_revision.size
                        || checkpoint.source_revision.content_digest.is_none()
                        || !checkpoint_can_advance(record, &checkpoint, confirmed_bytes)
                    {
                        return Err(AppError::conflict("提交时传入的断点未通过校验"));
                    }
                    record.checkpoint = Some(checkpoint);
                }
                record
                    .task
                    .select_actual_destination(destination.clone())
                    .map_err(|_| AppError::conflict("实际提交目标不能改变"))?;
            }
            TransferStatus::Committing
                if record.task.commit_between_items()
                    && record.task.actual_destination() == Some(&destination)
                    && record.task.bytes_transferred() == confirmed_bytes
                    && total_bytes
                        .is_none_or(|total| record.summary().total_bytes == Some(total))
                    && checkpoint.is_none() => {}
            TransferStatus::Cancelling | TransferStatus::Cancelled => {
                return Err(AppError::cancelled("传输已取消"));
            }
            _ => return Err(AppError::conflict("传输当前不能进入提交阶段")),
        }
        record
            .task
            .begin_commit(destination)
            .map_err(|_| AppError::conflict("提交阶段转换无效"))?;
        if let Err(error) = self.persist_recovery_record(record).await {
            // No permission has been granted for working with the backend resources, so the current operation can be revoked. The storage results are unknown, and the disk data remains intact, preventing any actual write operations from being performed.
            let _ = record.task.abort_unacknowledged_commit_item();
            return Err(error);
        }
        record.phase = Some(TransferPhase::Committing);
        publish(&self.inner.events);
        Ok(())
    }

    /// It only counts after the atomic operation on the remote or local machine is successful in the backend, and stops subsequent target writes when cancellation is delayed.
    ///
    /// @author kongweiguang
    async fn apply_record_committed_entry(
        &self,
        id: &TransferId,
        committed_bytes: u64,
    ) -> AppResult<TransferCommitSummary> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        let summary = record
            .task
            .record_committed_entry(committed_bytes)
            .map_err(|_| AppError::conflict("当前没有可确认的目标项回执"))?;
        record.checkpoint = None;
        record.phase = None;
        if record.task.status() == TransferStatus::Cancelling {
            record.cancellation.cancel();
        }
        self.persist_recovery_record(record).await?;
        publish(&self.inner.events);
        Ok(summary)
    }

    /// Only accept acknowledgments from the backend that clearly have no side effects. The current submission permission will be released, while any previous changes made will remain intact.
    ///
    /// @author kongweiguang
    async fn apply_confirm_no_change(&self, id: &TransferId) -> AppResult<TransferCommitSummary> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        let summary = record
            .task
            .confirm_commit_item_unchanged()
            .map_err(|_| AppError::conflict("当前没有可确认的无副作用提交项"))?;
        record.phase = None;
        if record.task.status() == TransferStatus::Cancelling {
            record.cancellation.cancel();
        }
        publish(&self.inner.events);
        Ok(summary)
    }

    /// The release is successful after all receipts are confirmed and the total byte count is complete. The final barrier and late cancellations are handled in a linear manner by the record lock.
    ///
    /// @author kongweiguang
    async fn apply_finish_commit(&self, id: &TransferId) -> AppResult<TransferCommitSummary> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        if record
            .summary()
            .total_bytes
            .is_some_and(|total| record.task.bytes_transferred() != total)
        {
            return Err(AppError::conflict("提交回执前的传输字节尚未完整确认"));
        }
        let summary = record
            .task
            .finish_commit()
            .map_err(|_| AppError::conflict("目标项回执未全部完成或最终屏障重复"))?;
        record
            .task
            .complete()
            .map_err(|_| AppError::conflict("传输最终结果屏障无效"))?;
        record.commit_finalized = true;
        record.checkpoint = None;
        record.phase = None;
        publish(&self.inner.events);
        prune_history(
            &mut records,
            self.inner.options.max_history,
            &self.inner.drag_staging_ids,
            &self.inner.history_removal_epoch,
            &self.inner.events,
        );
        Ok(summary)
    }

    /// Use the record lock as a linearization point to publish an unchanged final state, ensuring that late cancellations do not overwrite the complete directory results.
    ///
    /// @author kongweiguang
    async fn apply_finish_no_changes(&self, id: &TransferId) -> AppResult<TransferCommitSummary> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        let summary = record
            .task
            .finish_no_changes()
            .map_err(|_| AppError::conflict("无变更结果不符合目录传输状态"))?;
        record.checkpoint = None;
        record.no_changes_finalized = true;
        record.phase = None;
        publish(&self.inner.events);
        prune_history(
            &mut records,
            self.inner.options.max_history,
            &self.inner.drag_staging_ids,
            &self.inner.history_removal_epoch,
            &self.inner.events,
        );
        Ok(summary)
    }

    /// It only accepts resources that are related to the same task. Both final state projections and historical pruning processes require the identification of the “owner” of those resources.
    async fn apply_retain_cleanup_owner(
        &self,
        id: &TransferId,
        owner: Arc<dyn TransferResourceCleanup>,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        if !is_terminal(record.task.status()) {
            return Err(AppError::conflict("仅终态传输可以登记资源清理 owner"));
        }
        if let Some(current) = &record.cleanup_owner {
            if !Arc::ptr_eq(current, &owner) {
                return Err(AppError::conflict("该任务已有不同的资源清理 owner"));
            }
        } else {
            record.cleanup_owner = Some(owner);
        }
        self.persist_recovery_record(record).await?;
        publish(&self.inner.events);
        Ok(())
    }

    /// The record is only released when the queue still has resources with the same owner registered. Old acknowledgments cannot be used to remove resources that were registered later.
    async fn apply_release_cleanup_owner(
        &self,
        id: &TransferId,
        owner: Arc<dyn TransferResourceCleanup>,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        match record.cleanup_owner.as_ref() {
            Some(current) if Arc::ptr_eq(current, &owner) => {
                record.cleanup_owner = None;
                record.external_target_lease.take();
                self.persist_recovery_record(record).await?;
                publish(&self.inner.events);
            }
            Some(_) => return Err(AppError::conflict("清理 owner 已变化，拒绝陈旧释放回执")),
            None => return Ok(()),
        }
        prune_history(
            &mut records,
            self.inner.options.max_history,
            &self.inner.drag_staging_ids,
            &self.inner.history_removal_epoch,
            &self.inner.events,
        );
        Ok(())
    }

    /// When the control channel proves that the backend has not received permission, this item will be revoked. The statistics of the directories that have been confirmed previously will remain intact.
    ///
    /// @author kongweiguang
    async fn abort_unacknowledged_commit_item(&self, id: &TransferId) {
        let mut records = self.inner.records.lock().await;
        let Some(record) = records.get_mut(id) else {
            return;
        };
        if record.task.abort_unacknowledged_commit_item().is_ok() {
            record.phase = None;
            if record.task.status() == TransferStatus::Cancelling {
                record.cancellation.cancel();
            }
            publish(&self.inner.events);
        }
    }

    /// To proceed from “Connecting” to “Transferring”, a request must be made by the backend, followed by waiting for confirmation. This includes the transfer of empty files as well.
    ///
    /// @author kongweiguang
    async fn apply_begin_transfer(
        &self,
        id: &TransferId,
        total_bytes: Option<u64>,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        match record.task.status() {
            TransferStatus::Cancelling | TransferStatus::Cancelled => {
                return Err(AppError::cancelled("传输已取消"));
            }
            TransferStatus::Connecting => {}
            _ => return Err(AppError::conflict("当前任务不能开始传输")),
        }
        record
            .task
            .begin_transferring(total_bytes)
            .map_err(|_| AppError::conflict("传输阶段转换无效"))?;
        record.phase = Some(TransferPhase::Preparing);
        record.progress_sample = Some((record.task.bytes_transferred(), Instant::now()));
        record.speed_bytes_per_second = 0;
        publish(&self.inner.events);
        Ok(())
    }

    /// After obtaining resources, the worker enters the Connecting state; canceled queued tasks will no longer be restarted incorrectly.
    ///
    /// @author kongweiguang
    async fn transition_connecting(&self, id: &TransferId) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        if record.task.status() == TransferStatus::Cancelled {
            return Err(AppError::cancelled("传输已取消"));
        }
        record
            .task
            .begin_connecting()
            .map_err(|_| AppError::conflict("传输任务当前不能启动"))?;
        record.phase = None;
        publish(&self.inner.events);
        Ok(())
    }

    /// The cancel of an idle state can synchronize the generation of breakpoints that are updated after the last progress frame. The source summary can only be completed in one way after it is finished.
    ///
    /// @author kongweiguang
    async fn apply_idle_checkpoint(
        &self,
        id: &TransferId,
        update: &TransferProgressUpdate,
        checkpoint: TransferCheckpoint,
        actual_destination: Option<kerminal_domain::files::FileEndpoint>,
    ) -> AppResult<()> {
        let mut records = self.inner.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输任务不存在"))?;
        let confirmed_bytes = record
            .task
            .bytes_transferred()
            .max(update.confirmed_bytes)
            .max(checkpoint.confirmed_bytes);
        if !matches!(
            record.task.status(),
            TransferStatus::Transferring | TransferStatus::Cancelling
        ) || record.task.request().kind != TransferKind::File
            || record.task.actual_destination() != Some(&checkpoint.actual_destination)
            || actual_destination
                .as_ref()
                .is_some_and(|destination| destination != &checkpoint.actual_destination)
            || update
                .actual_destination
                .as_ref()
                .is_some_and(|destination| destination != &checkpoint.actual_destination)
            || confirmed_bytes > checkpoint.source_revision.size
            || record
                .task
                .total_bytes()
                .is_some_and(|total| total != checkpoint.source_revision.size)
            || update
                .total_bytes
                .is_some_and(|total| total != checkpoint.source_revision.size)
            || !checkpoint_can_advance(record, &checkpoint, confirmed_bytes)
        {
            return Ok(());
        }
        let previous_bytes = record.task.bytes_transferred();
        let progress_result = if record.task.status() == TransferStatus::Cancelling {
            record.task.record_cancellation_checkpoint_progress(
                confirmed_bytes,
                Some(checkpoint.source_revision.size),
            )
        } else {
            record
                .task
                .record_progress(confirmed_bytes, Some(checkpoint.source_revision.size))
        };
        progress_result.map_err(|_| AppError::conflict("空闲断点的确认字节不符合传输状态"))?;
        update_progress_telemetry(record, previous_bytes, confirmed_bytes);
        record.checkpoint = Some(checkpoint);
        self.persist_recovery_record(record).await?;
        publish(&self.inner.events);
        Ok(())
    }

    /// The idle timeout only restores valid checkpoints that have been registered for temporary ownership. All submissions during the submission phase are converted into “commitUnknown”.
    ///
    /// @author kongweiguang
    async fn handle_idle(&self, id: &TransferId) -> IdleAction {
        let mut records = self.inner.records.lock().await;
        let Some(record) = records.get_mut(id) else {
            return IdleAction::Finished;
        };
        if record.task.commit_item_in_progress() {
            let _ = record.task.fail(
                TransferFailureKind::CommitUnknown,
                "无法确认目标文件是否已提交".to_owned(),
                false,
                false,
            );
            record.checkpoint = None;
            record.phase = None;
            publish(&self.inner.events);
            return IdleAction::Finished;
        }
        let checkpoint = record.checkpoint.clone().filter(|checkpoint| {
            valid_checkpoint(
                checkpoint,
                record.task.bytes_transferred(),
                record.task.actual_destination(),
            ) && record.task.actual_destination() == Some(&checkpoint.actual_destination)
                && record
                    .task
                    .total_bytes()
                    .is_none_or(|total| total == checkpoint.source_revision.size)
                && checkpoint_matches_staging(record, checkpoint)
        });
        if record.task.status() == TransferStatus::Cancelling {
            let _ = record.task.confirm_cancelled(checkpoint.is_some());
            if record.cleanup_owner.is_none() {
                record.external_target_lease.take();
            }
            record.phase = None;
            publish(&self.inner.events);
            return IdleAction::Finished;
        }
        if let Some(checkpoint) = checkpoint.clone()
            && record
                .task
                .begin_automatic_recovery_from_checkpoint(
                    checkpoint.confirmed_bytes,
                    Some(checkpoint.source_revision.size),
                )
                .is_ok()
        {
            record.checkpoint = Some(checkpoint);
            record.phase = None;
            record.progress_sample = None;
            record.speed_bytes_per_second = 0;
            record.last_progress_at = None;
            publish(&self.inner.events);
            return IdleAction::Recover;
        }
        let resumable = checkpoint.is_some();
        let _ = record.task.fail(
            TransferFailureKind::IdleTimeout,
            "传输长时间没有确认进度".to_owned(),
            true,
            resumable,
        );
        record.external_target_lease.take();
        record.phase = None;
        publish(&self.inner.events);
        IdleAction::Finished
    }

    /// The successful result must go through both byte transmission and official submission stages. It is also necessary for all total bytes to be confirmed.
    ///
    /// @author kongweiguang
    async fn finish_success(&self, id: &TransferId, result: super::TransferExecutionResult) {
        let mut records = self.inner.records.lock().await;
        let Some(record) = records.get_mut(id) else {
            return;
        };
        record.phase = None;
        if record.commit_finalized {
            // Finish_commit has been successfully released at the linearization point. The backend is responsible for terminating the execution and managing resources accordingly.
            if record.task.status() != TransferStatus::Succeeded
                || record.task.actual_destination() != Some(&result.actual_destination)
            {
                tracing::error!(transfer_id = %id, "最终回执已发布但 backend 结果不匹配");
            }
            if record.cleanup_owner.is_none() {
                record.external_target_lease.take();
            }
            return;
        }
        if record.no_changes_finalized {
            if record.task.status() != TransferStatus::Unchanged
                || !result.unchanged
                || result.skipped
                || record.task.actual_destination() != Some(&result.actual_destination)
            {
                tracing::error!(transfer_id = %id, "无变更屏障已发布但 backend 结果不匹配");
            }
            if record.cleanup_owner.is_none() {
                record.external_target_lease.take();
            }
            return;
        }
        if result.skipped {
            if record.task.status() == TransferStatus::Cancelling {
                let _ = record.task.confirm_cancelled(false);
            } else if record.task.status() != TransferStatus::Transferring
                || record.task.bytes_transferred() != 0
                || record.task.actual_destination() != Some(&result.actual_destination)
                || record.task.skip().is_err()
            {
                let _ = record.task.fail(
                    TransferFailureKind::Internal,
                    "跳过结果与传输状态不一致".to_owned(),
                    false,
                    false,
                );
            }
            record.checkpoint = None;
            record.external_target_lease.take();
            publish(&self.inner.events);
            prune_history(
                &mut records,
                self.inner.options.max_history,
                &self.inner.drag_staging_ids,
                &self.inner.history_removal_epoch,
                &self.inner.events,
            );
            return;
        }
        let commit_unknown = record.task.commit_item_in_progress();
        let valid_result = record.task.status() == TransferStatus::Succeeded
            && record.task.actual_destination() == Some(&result.actual_destination)
            && result
                .total_bytes
                .is_none_or(|total| record.task.bytes_transferred() == total);
        if !valid_result {
            let kind = if commit_unknown {
                TransferFailureKind::CommitUnknown
            } else {
                TransferFailureKind::Internal
            };
            let _ = record
                .task
                .fail(kind, super::failure_message(kind).to_owned(), false, false);
            record.checkpoint = None;
            if kind != TransferFailureKind::CommitUnknown {
                record.external_target_lease.take();
            }
            publish(&self.inner.events);
            return;
        }
        // The success status is indicated by the `finish_commit` control message, which indicates that all required receipts have been received.
        record.external_target_lease.take();
    }

    /// Backend failures are categorized based on their stability levels, and then assigned to specific domains. Instances where the cancellation of breakpoints is confirmed cannot use the same previous retry mechanisms.
    ///
    /// @author kongweiguang
    async fn finish_failure(&self, id: &TransferId, failure: TransferExecutionFailure) {
        let mut records = self.inner.records.lock().await;
        let Some(record) = records.get_mut(id) else {
            return;
        };
        record.phase = None;
        if is_terminal(record.task.status()) {
            if let Some(owner) = failure.cleanup_state().cleanup_owner() {
                record.cleanup_owner = Some(owner);
            }
            let commit_unknown =
                record.task.failure_kind() == Some(TransferFailureKind::CommitUnknown);
            if record.cleanup_owner.is_none() && !commit_unknown {
                record.external_target_lease.take();
            }
            publish(&self.inner.events);
            return;
        }
        record.cleanup_owner = failure.cleanup_state().cleanup_owner();
        let failure_kind = if failure.kind() == TransferFailureKind::CommitUnknown
            && !record.task.commit_item_in_progress()
        {
            TransferFailureKind::Internal
        } else {
            failure.kind()
        };
        let safe_message = if failure_kind == failure.kind() {
            failure.safe_message()
        } else {
            super::failure_message(TransferFailureKind::Internal)
        };
        if failure_kind == TransferFailureKind::CommitUnknown {
            let _ = record.task.fail(
                TransferFailureKind::CommitUnknown,
                safe_message.to_owned(),
                false,
                false,
            );
            record.checkpoint = None;
        } else if record.task.status() == TransferStatus::Cancelling
            && failure.kind() != TransferFailureKind::CommitUnknown
            && failure.cleanup_state().is_released()
        {
            if !failure.resumable() {
                record.checkpoint = None;
            } else if let Some(checkpoint) = failure.checkpoint().cloned()
                && failure
                    .actual_destination()
                    .is_none_or(|destination| destination == &checkpoint.actual_destination)
                && checkpoint_can_advance(record, &checkpoint, checkpoint.confirmed_bytes)
            {
                record.checkpoint = Some(checkpoint);
            }
            let _ = record.task.confirm_cancelled(record.checkpoint.is_some());
        } else {
            if let Some(checkpoint) = failure.checkpoint().cloned()
                && failure
                    .actual_destination()
                    .is_none_or(|destination| destination == &checkpoint.actual_destination)
                && checkpoint_can_advance(record, &checkpoint, checkpoint.confirmed_bytes)
            {
                record.checkpoint = Some(checkpoint);
            }
            let _ = record.task.fail(
                failure_kind,
                safe_message.to_owned(),
                failure.retryable(),
                failure.resumable() && record.checkpoint.is_some(),
            );
        }
        if record.cleanup_owner.is_none() && failure_kind != TransferFailureKind::CommitUnknown {
            record.external_target_lease.take();
        }
        publish(&self.inner.events);
        prune_history(
            &mut records,
            self.inner.options.max_history,
            &self.inner.drag_staging_ids,
            &self.inner.history_removal_epoch,
            &self.inner.events,
        );
    }

    /// The cancelation will only be confirmed after the backend confirms that the resources have been released. The cancelation receipt must continue to retain the evidence of the registered breakpoints.
    ///
    /// @author kongweiguang
    async fn finish_cancelled(
        &self,
        id: &TransferId,
        checkpoint: Option<TransferCheckpoint>,
        actual_destination: Option<kerminal_domain::files::FileEndpoint>,
    ) {
        let mut records = self.inner.records.lock().await;
        let Some(record) = records.get_mut(id) else {
            return;
        };
        record.phase = None;
        let commit_unknown = record.task.commit_item_in_progress()
            || record.task.failure_kind() == Some(TransferFailureKind::CommitUnknown);
        if record.task.commit_item_in_progress() {
            let _ = record.task.fail(
                TransferFailureKind::CommitUnknown,
                super::failure_message(TransferFailureKind::CommitUnknown).to_owned(),
                false,
                false,
            );
            record.checkpoint = None;
        } else if record.task.status() != TransferStatus::Cancelled {
            if let Some(destination) = actual_destination.as_ref()
                && matches!(
                    record.task.status(),
                    TransferStatus::Queued
                        | TransferStatus::Connecting
                        | TransferStatus::Transferring
                )
            {
                let _ = record.task.select_actual_destination(destination.clone());
            }
            if record.task.status() != TransferStatus::Cancelling {
                let _ = record.task.request_cancel();
            }
            if let Some(checkpoint) = checkpoint
                && actual_destination
                    .as_ref()
                    .is_none_or(|destination| destination == &checkpoint.actual_destination)
                && checkpoint_can_advance(record, &checkpoint, checkpoint.confirmed_bytes)
            {
                record.checkpoint = Some(checkpoint);
            }
            if record.task.status() == TransferStatus::Cancelling {
                let _ = record.task.confirm_cancelled(record.checkpoint.is_some());
            }
        }
        if !commit_unknown && record.cleanup_owner.is_none() {
            record.external_target_lease.take();
        }
        publish(&self.inner.events);
        prune_history(
            &mut records,
            self.inner.options.max_history,
            &self.inner.drag_staging_ids,
            &self.inner.history_removal_epoch,
            &self.inner.events,
        );
    }

    /// When workers encounter exceptions, they will reach a safe state based on the submitted boundaries. The waiting time for locks is also synchronized with the same exit deadline.
    ///
    /// @author kongweiguang
    async fn record_worker_join_failure_until(
        &self,
        id: &TransferId,
        cancelled: bool,
        panicked: bool,
        deadline: Instant,
    ) -> AppResult<()> {
        let mut records = timeout_at(deadline, self.inner.records.lock())
            .await
            .map_err(|_| AppError::timeout("等待传输异常退出记录"))?;
        let Some(record) = records.get_mut(id) else {
            return Ok(());
        };
        if is_terminal(record.task.status()) {
            return Ok(());
        }
        record.phase = None;
        let committing = record.task.commit_item_in_progress();
        let kind = if committing {
            TransferFailureKind::CommitUnknown
        } else {
            TransferFailureKind::Internal
        };
        let message = if committing {
            super::failure_message(TransferFailureKind::CommitUnknown)
        } else {
            "传输后台任务异常终止"
        };
        let _ = record.task.fail(kind, message.to_owned(), false, false);
        record.checkpoint = None;
        tracing::error!(transfer_id = %id, cancelled, panicked, "传输 worker 异常退出已记录");
        publish(&self.inner.events);
        Ok(())
    }
}

/// The change broadcast is only responsible for waking up subscribers. The authoritative digest is always read by the list component, thereby avoiding the need to replicate complete projections for frequently occurring events.
///
/// @author kongweiguang
fn publish(sender: &broadcast::Sender<TransferQueueEvent>) {
    let _ = sender.send(TransferQueueEvent::Changed);
}

/// Reliable control requests only categorize explicit cancellations as cooperative stops; all other rejections are considered protocol errors.
fn is_cancelled_result<T>(result: &AppResult<T>) -> bool {
    matches!(
        result,
        Err(error) if error.public_code() == crate::PublicErrorCode::Cancelled
    )
}

/// It determines whether a task has completed its execution, enabling consistent use of capacity calculations and bounded historical data cleanup processes.
fn is_terminal(status: TransferStatus) -> bool {
    matches!(
        status,
        TransferStatus::Succeeded
            | TransferStatus::Skipped
            | TransferStatus::Unchanged
            | TransferStatus::Failed
            | TransferStatus::Cancelled
    )
}

/// The directory belongs to the only temporary owner involved in this operation. It only matches those items that are directly under this owner. The purpose of the task is not determined based on the name of the directory itself.
///
/// @author kongweiguang
fn is_drag_record_in_directory(record: &TransferRecord, directory: &Path) -> bool {
    record.drag_staging
        && matches!(&record.task.request().destination, kerminal_domain::files::FileEndpoint::Local { path } if path.parent() == Some(directory))
}

/// All obsolete checkpoint records will be removed from the system. Old checkpoints that have lost their temporary status will no longer prevent the cleanup process from proceeding.
///
/// @author kongweiguang
fn is_removable_history_record(record: &TransferRecord) -> bool {
    is_terminal(record.task.status())
        && !(record.task.status() == TransferStatus::Cancelled && record.summary().resumable)
        && !record.drag_evidence_pending
        && record.cleanup_owner.is_none()
        && record.external_target_lease.is_none()
        && record.task.failure_kind() != Some(TransferFailureKind::CommitUnknown)
}

/// Respond to cancellations while waiting for queue locks or workers, and retain the handle in the shared container for subsequent cleanup.
///
/// @author kongweiguang
async fn cancellable_clear<T>(
    cancellation: &CancellationToken,
    operation: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("传输历史清理已取消")),
        result = operation => result,
    }
}

/// Extract the unique temporary target referenced in the request. It is not possible to hide both one-time profiles within a single lease.
///
/// @author kongweiguang
fn external_host_for_request(request: &TransferRequest) -> AppResult<Option<HostId>> {
    let mut external_host = None;
    for endpoint in [&request.source, &request.destination] {
        let Some(host_id) = endpoint
            .host_id()
            .filter(|host_id| host_id.as_str().starts_with("external:"))
        else {
            continue;
        };
        if external_host
            .as_ref()
            .is_some_and(|existing: &HostId| existing != host_id)
        {
            return Err(AppError::unsupported("单次传输不能混用两个临时外部连接"));
        }
        external_host = Some(host_id.clone());
    }
    Ok(external_host)
}

/// Only those events related to progress or confirmation of transmission phase are accepted as part of the idle timing mechanism. This helps prevent pure UI-related activities from obscuring any stuck data flows.
fn has_activity(previous: &TransferProgressUpdate, next: &TransferProgressUpdate) -> bool {
    next.activity_sequence != previous.activity_sequence
}

/// The speed and duration of updates are adjusted only when there is a significant increase in the number of bytes involved in the task. This approach eliminates the need to consider factors such as recovery offsets, duplicate frames, and heartbeat messages during the control phase.
///
/// @author kongweiguang
fn update_progress_telemetry(
    record: &mut TransferRecord,
    previous_bytes: u64,
    confirmed_bytes: u64,
) {
    if confirmed_bytes <= previous_bytes {
        return;
    }

    let sampled_at = Instant::now();
    let (sample_bytes, sample_time) = record
        .progress_sample
        .unwrap_or((previous_bytes, sampled_at));
    let delta_bytes = confirmed_bytes.saturating_sub(sample_bytes);
    let elapsed_seconds = sampled_at
        .saturating_duration_since(sample_time)
        .as_secs_f64();
    if delta_bytes > 0 && elapsed_seconds > 0.0 {
        record.speed_bytes_per_second = ((delta_bytes as f64 / elapsed_seconds)
            .round()
            .min(u64::MAX as f64)) as u64;
    }
    record.progress_sample = Some((confirmed_bytes, sampled_at));
    record.last_progress_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64);
}

/// The checkpoint summary must be a fixed-length hexadecimal string. Abnormal or corrupted summaries cannot be used to maintain a trusted recovery state.
fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Breakpoints that do not reach the end of the input can have incomplete summaries. However, any summaries that exist must be valid and consistent with the complete prefix.
///
/// @author kongweiguang
fn valid_checkpoint(
    checkpoint: &TransferCheckpoint,
    confirmed_bytes: u64,
    actual_destination: Option<&kerminal_domain::files::FileEndpoint>,
) -> bool {
    let owner = checkpoint.staging_owner.as_str();
    checkpoint.confirmed_bytes <= confirmed_bytes
        && checkpoint.confirmed_bytes <= checkpoint.source_revision.size
        && valid_sha256(&checkpoint.confirmed_prefix_sha256)
        && checkpoint
            .source_revision
            .content_digest
            .as_deref()
            .is_none_or(|source_digest| {
                valid_sha256(source_digest)
                    && (checkpoint.confirmed_bytes != checkpoint.source_revision.size
                        || source_digest.eq_ignore_ascii_case(&checkpoint.confirmed_prefix_sha256))
            })
        && !owner.is_empty()
        && valid_staging_token(&checkpoint.staging_token)
        && !checkpoint
            .staging_destination
            .same_object(&checkpoint.actual_destination)
        && checkpoint
            .staging_destination
            .same_filesystem(&checkpoint.actual_destination)
        && same_parent_directory(
            &checkpoint.staging_destination,
            &checkpoint.actual_destination,
        )
        && actual_destination
            .is_none_or(|destination| destination == &checkpoint.actual_destination)
}

/// All entrances share a unified gate system; metadata and temporary identities cannot be changed. A complete summary can only be completed once after EOF.
///
/// @author kongweiguang
fn checkpoint_can_advance(
    record: &TransferRecord,
    checkpoint: &TransferCheckpoint,
    confirmed_bytes: u64,
) -> bool {
    if record.task.request().kind != TransferKind::File
        || record
            .task
            .total_bytes()
            .is_some_and(|total| total != checkpoint.source_revision.size)
        || !valid_checkpoint(
            checkpoint,
            confirmed_bytes,
            record.task.actual_destination(),
        )
        || !checkpoint_matches_staging(record, checkpoint)
    {
        return false;
    }
    let Some(previous) = &record.checkpoint else {
        return true;
    };
    let previous_revision = &previous.source_revision;
    let current_revision = &checkpoint.source_revision;
    previous_revision.size == current_revision.size
        && previous_revision.modified == current_revision.modified
        && previous_revision.permissions == current_revision.permissions
        && previous.staging_owner == checkpoint.staging_owner
        && previous.staging_token == checkpoint.staging_token
        && previous.staging_destination == checkpoint.staging_destination
        && previous.actual_destination == checkpoint.actual_destination
        && previous.confirmed_bytes <= checkpoint.confirmed_bytes
        && (previous.confirmed_bytes != checkpoint.confirmed_bytes
            || previous.confirmed_prefix_sha256 == checkpoint.confirmed_prefix_sha256)
        && match (
            previous_revision.content_digest.as_deref(),
            current_revision.content_digest.as_deref(),
        ) {
            (None, None) => true,
            (None, Some(_)) => checkpoint.confirmed_bytes == current_revision.size,
            (Some(previous), Some(current)) => previous == current,
            (Some(_), None) => false,
        }
}

/// Automatic renewal only accepts identities that have been permanently registered for this task. It is not possible to obtain ownership based on a seemingly valid path.
///
/// @author kongweiguang
fn checkpoint_matches_staging(record: &TransferRecord, checkpoint: &TransferCheckpoint) -> bool {
    record.staging_ownership.iter().any(|ownership| {
        ownership.staging_owner == checkpoint.staging_owner
            && ownership.staging_token == checkpoint.staging_token
            && ownership.staging_destination == checkpoint.staging_destination
            && ownership.actual_destination == checkpoint.actual_destination
    })
}

/// The temporary storage marker token must be a fixed-length lowercase hexadecimal string. It should avoid containing any path information or other text elements.
fn valid_staging_token(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// When comparing the parent paths of endpoints, use “Path” for local semantics, and “Pure POSIX RemotePath” for remote semantics.
///
/// @author kongweiguang
fn same_parent_directory(
    staging: &kerminal_domain::files::FileEndpoint,
    destination: &kerminal_domain::files::FileEndpoint,
) -> bool {
    use kerminal_domain::files::FileEndpoint;
    match (staging, destination) {
        (FileEndpoint::Local { path: left }, FileEndpoint::Local { path: right }) => {
            left.parent() == right.parent()
        }
        (
            FileEndpoint::Remote {
                host_id: left_host,
                path: left,
            },
            FileEndpoint::Remote {
                host_id: right_host,
                path: right,
            },
        ) => left_host == right_host && left.parent() == right.parent(),
        (
            FileEndpoint::Container {
                host_id: left_host,
                runtime: left_runtime,
                container_id: left_id,
                path: left,
            },
            FileEndpoint::Container {
                host_id: right_host,
                runtime: right_runtime,
                container_id: right_id,
                path: right,
            },
        ) => {
            left_host == right_host
                && left_runtime == right_runtime
                && left_id == right_id
                && left.parent() == right.parent()
        }
        _ => false,
    }
}

/// Only the history of ordinary final states is clipped; unknown submissions, owners to be cleaned
/// up, and temporary target leases must remain in the queue for recovery or verification. When
/// deleting records, the drag-out marker is released simultaneously, and the generation is advanced
/// accordingly. Additional waking-up ensures that any change notifications can still be observed
/// before clipping occurs. The caller always holds the records lock first, followed by the marker
/// lock.
///
/// @author kongweiguang
fn prune_history(
    records: &mut BTreeMap<TransferId, TransferRecord>,
    max_history: usize,
    drag_staging_ids: &StdMutex<HashMap<TransferId, bool>>,
    history_removal_epoch: &AtomicU64,
    events: &broadcast::Sender<TransferQueueEvent>,
) {
    let mut terminal = records
        .iter()
        .filter(|(_, record)| {
            is_removable_history_record(record)
                && !record.worker_join_pending
                && record
                    .worker
                    .as_ref()
                    .is_none_or(|worker| worker.is_finished())
        })
        .map(|(id, record)| (record.sequence, id.clone()))
        .collect::<Vec<_>>();
    if terminal.len() <= max_history {
        return;
    }
    terminal.sort_unstable_by_key(|(sequence, _)| *sequence);
    let excess = terminal.len().saturating_sub(max_history);
    let mut markers = drag_staging_ids
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for (_, id) in terminal.into_iter().take(excess) {
        records.remove(&id);
        markers.remove(&id);
    }
    history_removal_epoch.fetch_add(1, Ordering::Release);
    publish(events);
}

#[cfg(test)]
#[path = "../../tests/unit/private_queue.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/transfer_idle_checkpoint.rs"]
mod idle_checkpoint_tests;

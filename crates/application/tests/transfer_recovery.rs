//! Controlled regression of the recovery read-only entries and pre-write persistence gates, without starting filesystem or network transfers.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    preferences::SftpPerformanceSettings,
    transfers::{
        InMemoryTransferRecoveryRepository, SftpTransferPolicyStore, TransferBackend,
        TransferExecutionContext, TransferExecutionError, TransferExecutionResult, TransferOrigin,
        TransferQueueOptions, TransferRecoveryInspection, TransferRecoveryPage,
        TransferRecoveryRecord, TransferRecoveryRepository, TransferService,
        TransferStagingOwnership,
    },
};
use kerminal_domain::{
    files::{ConflictPolicy, FileEndpoint, TransferKind, TransferRequest, TransferStatus},
    identity::{PaneId, TabId, TransferId},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio_util::sync::CancellationToken;

struct ReadOnlyBackend {
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl TransferBackend for ReadOnlyBackend {
    /// The controlled backend only supports test-local endpoints, preventing tests from being misrouted to real SSH.
    fn supports(&self, _: &TransferRequest) -> bool {
        true
    }

    /// Recovery entries must not trigger execute; the call count pins this boundary without writing to any target.
    async fn execute(
        &self,
        _: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Err(TransferExecutionError::Cancelled {
            checkpoint: None,
            actual_destination: None,
        })
    }

    /// Only target-missing evidence is returned; verification is never treated as a new transfer or a success of the old task.
    async fn inspect_recovery(
        &self,
        _: &TransferRecoveryRecord,
        _: CancellationToken,
    ) -> AppResult<TransferRecoveryInspection> {
        Ok(TransferRecoveryInspection::DestinationMissing)
    }
}

struct FailingRepository;

struct FailSecondWriteRepository {
    writes: AtomicUsize,
    inner: InMemoryTransferRecoveryRepository,
}

#[async_trait]
impl TransferRecoveryRepository for FailSecondWriteRepository {
    /// All reads stay normal, focusing the failure boundary on the second reliable write before staging creation.
    async fn list(&self, token: CancellationToken) -> AppResult<Vec<TransferRecoveryRecord>> {
        self.inner.list(token).await
    }
    /// Enqueue material succeeds but persisting the stage intent fails; the backend must not create objects without permission.
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        token: CancellationToken,
    ) -> AppResult<()> {
        if self.writes.fetch_add(1, Ordering::SeqCst) == 1 {
            return Err(AppError::infrastructure("受控暂存登记失败"));
        }
        self.inner.upsert(record, token).await
    }
    /// Deletion still follows the original in-memory repository contract and never swallows material owned by others.
    async fn remove(&self, id: &TransferId, token: CancellationToken) -> AppResult<()> {
        self.inner.remove(id, token).await
    }

    /// The double explicitly proxies archiving; default implementations must not mask interface omissions of the real repository.
    /// @author kongweiguang
    async fn archive(&self, id: &TransferId, token: CancellationToken) -> AppResult<()> {
        self.inner.archive(id, token).await
    }

    /// History and active share the same in-memory double; the paging budget is still enforced by the real implementation.
    /// @author kongweiguang
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        token: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        self.inner.list_archived(cursor, limit, token).await
    }
}

struct StagingBackend {
    side_effects: Arc<AtomicUsize>,
}

#[async_trait]
impl TransferBackend for StagingBackend {
    /// The controlled backend never touches the filesystem; permission is the only boundary allowed to increment simulated side-effect counts.
    fn supports(&self, _: &TransferRequest) -> bool {
        true
    }

    /// Simulates the first reliable registration before marker creation; a failed acknowledgement ends directly without creating marker or data objects.
    async fn execute(
        &self,
        context: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        let ownership = TransferStagingOwnership {
            staging_destination: FileEndpoint::Local {
                path: ".kr-owned.partial".into(),
            },
            actual_destination: context.request.destination.clone(),
            staging_owner: context.transfer_id.clone(),
            staging_token: "a".repeat(32),
        };
        if context.progress.register_staging(ownership).await.is_ok() {
            self.side_effects.fetch_add(1, Ordering::SeqCst);
        }
        Err(TransferExecutionError::Cancelled {
            checkpoint: None,
            actual_destination: Some(context.request.destination),
        })
    }
}

#[async_trait]
impl TransferRecoveryRepository for FailingRepository {
    /// The first read is legitimately empty; the isolated test focuses on the pre-write gate.
    async fn list(&self, _: CancellationToken) -> AppResult<Vec<TransferRecoveryRecord>> {
        Ok(Vec::new())
    }
    /// When persistence failure is simulated, the application must refuse to start the worker.
    async fn upsert(&self, _: TransferRecoveryRecord, _: CancellationToken) -> AppResult<()> {
        Err(AppError::infrastructure("受控保存失败"))
    }
    /// The test has no terminal-state material to delete, keeping deletion idempotent and side-effect free.
    async fn remove(&self, _: &TransferId, _: CancellationToken) -> AppResult<()> {
        Ok(())
    }

    /// Controlled write failures also cover archive writes; the test double must never falsely report material as durably saved.
    /// @author kongweiguang
    async fn archive(&self, _: &TransferId, _: CancellationToken) -> AppResult<()> {
        Err(AppError::infrastructure("受控归档失败"))
    }

    /// Empty history is a capability this double explicitly declares, not a reliance on trait default fallbacks.
    /// @author kongweiguang
    async fn list_archived(
        &self,
        _: Option<TransferId>,
        _: usize,
        _: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        Ok(TransferRecoveryPage {
            records: Vec::new(),
            next_cursor: None,
        })
    }
}

/// Generate legitimate business facts without credentials, runtime owners, or real user directories.
fn recovery_record() -> TransferRecoveryRecord {
    TransferRecoveryRecord {
        id: TransferId::new(),
        origin: None,
        drag_staging: false,
        request: TransferRequest {
            source: FileEndpoint::Local {
                path: "fixture-source".into(),
            },
            destination: FileEndpoint::Local {
                path: "fixture-destination".into(),
            },
            kind: TransferKind::File,
            conflict_policy: ConflictPolicy::Rename,
            idle_timeout_seconds: None,
        },
        actual_destination: Some(FileEndpoint::Local {
            path: "fixture-destination (1)".into(),
        }),
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: false,
        commit_unknown: true,
        inspection: TransferRecoveryInspection::Insufficient,
        archived: false,
    }
}

/// Build the service with explicitly injected repositories, without running real IO or creating a second runtime.
fn service(
    repository: Arc<dyn TransferRecoveryRepository>,
    executions: Arc<AtomicUsize>,
) -> TransferService {
    TransferService::new_with_recovery_repository(
        vec![Arc::new(ReadOnlyBackend { executions })],
        tokio::runtime::Handle::current(),
        TransferQueueOptions::default(),
        SftpTransferPolicyStore::new(SftpPerformanceSettings::default()).expect("fixture policy"),
        repository,
        None,
    )
    .expect("fixture queue")
}

/// After restart, sources only trust persisted identity; same-endpoint and legacy source-less records must not leak into other panels.
///
/// @author kongweiguang
#[tokio::test]
async fn orphan_recovery_records_are_visible_only_to_their_exact_origin() {
    let repository = Arc::new(InMemoryTransferRecoveryRepository::default());
    let origins = [
        TransferOrigin::TerminalPane(PaneId::new()),
        TransferOrigin::TerminalPane(PaneId::new()),
        TransferOrigin::SftpWorkspace(TabId::new()),
        TransferOrigin::SftpWorkspace(TabId::new()),
    ];
    let mut records = Vec::new();
    for origin in &origins {
        let mut item = recovery_record();
        item.origin = Some(origin.clone());
        repository
            .upsert(item.clone(), CancellationToken::new())
            .await
            .unwrap();
        records.push(item);
    }
    let unassigned = recovery_record();
    repository
        .upsert(unassigned.clone(), CancellationToken::new())
        .await
        .unwrap();
    let queue = service(repository, Arc::new(AtomicUsize::new(0)));
    assert_eq!(
        queue
            .list_recovery(CancellationToken::new())
            .await
            .unwrap()
            .len(),
        5
    );
    for (index, origin) in origins.iter().enumerate() {
        assert_eq!(
            queue
                .list_recovery_for_origin(origin, CancellationToken::new())
                .await
                .unwrap(),
            vec![records[index].clone()]
        );
        assert!(
            queue
                .ensure_origin(&unassigned.id, origin, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(
            queue
                .ensure_origin(&records[index].id, origin, CancellationToken::new())
                .await
                .is_ok()
        );
    }
}

/// Neither restart nor cold-archived history creates workers; post-archive verification entries must refuse while preserving earlier evidence conclusions.
/// @author kongweiguang
#[tokio::test]
async fn restart_inspection_never_replays_transfer() {
    let repository = Arc::new(InMemoryTransferRecoveryRepository::default());
    let record = recovery_record();
    repository
        .upsert(record.clone(), CancellationToken::new())
        .await
        .expect("save fixture");
    let executions = Arc::new(AtomicUsize::new(0));
    let queue = service(repository.clone(), executions.clone());
    assert!(queue.list().await.is_empty());
    assert_eq!(
        queue
            .list_recovery(CancellationToken::new())
            .await
            .expect("recovery")
            .len(),
        1
    );
    let inspected = queue
        .inspect_recovery(&record.id, CancellationToken::new())
        .await
        .expect("read-only inspect");
    assert_eq!(
        inspected.inspection,
        TransferRecoveryInspection::DestinationMissing
    );
    assert!(inspected.commit_unknown);
    queue
        .archive_recovery(&record.id, CancellationToken::new())
        .await
        .expect("archive evidence");
    assert!(
        queue
            .list_archived_recovery(None, 50, CancellationToken::new())
            .await
            .expect("archive history")
            .records[0]
            .archived
    );
    assert!(
        repository
            .list_archived(None, 50, CancellationToken::new())
            .await
            .expect("archive retained")
            .records[0]
            .archived
    );
    assert!(
        queue
            .list_recovery(CancellationToken::new())
            .await
            .expect("active list")
            .is_empty()
    );
    assert!(
        queue
            .inspect_recovery(&record.id, CancellationToken::new())
            .await
            .is_err()
    );
    let page = queue
        .list_archived_recovery(None, 50, CancellationToken::new())
        .await
        .expect("unchanged archive");
    assert_eq!(
        page.records[0].inspection,
        TransferRecoveryInspection::DestinationMissing
    );
    assert!(
        repository
            .upsert(record, CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(executions.load(Ordering::SeqCst), 0);
}

/// Enqueue is refused when recovery material is not persisted; never write the target first and then report recording failure.
#[tokio::test]
async fn persistence_failure_prevents_backend_execution() {
    let executions = Arc::new(AtomicUsize::new(0));
    let queue = service(Arc::new(FailingRepository), executions.clone());
    assert!(queue.enqueue(recovery_record().request).await.is_err());
    assert!(queue.list().await.is_empty());
    assert_eq!(executions.load(Ordering::SeqCst), 0);
}

/// Cold archiving does not abandon old resource owners; material is read through the bounded history entry instead of occupying active capacity.
/// @author kongweiguang
#[tokio::test]
async fn archive_keeps_unresolved_cleanup_visible() {
    let repository = Arc::new(InMemoryTransferRecoveryRepository::default());
    let mut record = recovery_record();
    record.cleanup_pending = true;
    repository
        .upsert(record.clone(), CancellationToken::new())
        .await
        .expect("save fixture");
    let queue = service(repository, Arc::new(AtomicUsize::new(0)));
    queue
        .inspect_recovery(&record.id, CancellationToken::new())
        .await
        .expect("inspect");
    queue
        .archive_recovery(&record.id, CancellationToken::new())
        .await
        .expect("archive retained owner");
    let records = queue
        .list_archived_recovery(None, 50, CancellationToken::new())
        .await
        .expect("pending owner");
    assert!(records.records[0].archived && records.records[0].cleanup_pending);
}

/// Directory or temporary targets may never gain automatic verification evidence; explicit manual archiving still preserves unknown facts instead of fabricating success.
/// @author kongweiguang
#[tokio::test]
async fn manual_archive_allows_insufficient_evidence_without_changing_facts() {
    let repository = Arc::new(InMemoryTransferRecoveryRepository::default());
    let mut record = recovery_record();
    record.request.kind = TransferKind::Directory;
    record.cleanup_pending = true;
    repository
        .upsert(record.clone(), CancellationToken::new())
        .await
        .expect("save unknown fixture");
    let executions = Arc::new(AtomicUsize::new(0));
    let queue = service(repository, executions.clone());
    queue
        .archive_recovery(&record.id, CancellationToken::new())
        .await
        .expect("manual archive");
    let archived = queue
        .list_archived_recovery(None, 50, CancellationToken::new())
        .await
        .expect("archived history")
        .records
        .remove(0);
    assert!(archived.archived && archived.commit_unknown && archived.cleanup_pending);
    assert_eq!(
        archived.inspection,
        TransferRecoveryInspection::Insufficient
    );
    assert_eq!(archived.checkpoint, record.checkpoint);
    assert_eq!(executions.load(Ordering::SeqCst), 0);
}

/// Creation intent must be kept even before the first trusted byte checkpoint; a failed acknowledgement must not be mistaken as permission to create staging.
#[tokio::test]
async fn staging_registration_failure_prevents_first_staging_creation() {
    let repository = Arc::new(FailSecondWriteRepository {
        writes: AtomicUsize::new(0),
        inner: InMemoryTransferRecoveryRepository::default(),
    });
    let side_effects = Arc::new(AtomicUsize::new(0));
    let queue = TransferService::new_with_recovery_repository(
        vec![Arc::new(StagingBackend {
            side_effects: side_effects.clone(),
        })],
        tokio::runtime::Handle::current(),
        TransferQueueOptions::default(),
        SftpTransferPolicyStore::new(SftpPerformanceSettings::default()).expect("fixture policy"),
        repository.clone(),
        None,
    )
    .expect("fixture queue");
    let queued = queue
        .enqueue(recovery_record().request)
        .await
        .expect("initial material persists");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if matches!(
                queue.get(&queued.id).await.expect("owned task").status,
                TransferStatus::Failed | TransferStatus::Cancelled
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("controlled worker stops");
    queue.shutdown().await.expect("worker ownership released");
    assert_eq!(side_effects.load(Ordering::SeqCst), 0);
    let records = repository
        .list(CancellationToken::new())
        .await
        .expect("retained create intent");
    assert_eq!(records[0].staging_ownership.len(), 1);
    assert!(records[0].checkpoint.is_none());
}

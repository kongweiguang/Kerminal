//! Hands drag-out sources to the unified transfer queue; system drag-and-drop only receives staging paths confirmed complete.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kerminal_domain::{
    files::{
        ConflictPolicy, FileEndpoint, TransferFailureKind, TransferKind, TransferRequest,
        TransferStatus, TransferSummary,
    },
    identity::TransferId,
};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult,
    files::FileService,
    platform::external_launch::ExternalTargetLease,
    transfers::{TransferOrigin, TransferService},
};

/// The staging owner constrains paths and cleanup; when transfer stop cannot be confirmed the entire directory must be preserved.
#[async_trait::async_trait]
pub trait DragStaging: Send + Sync + 'static {
    /// Only accepts single-level file names that map safely onto the local filesystem.
    fn path_for(&self, name: &str) -> AppResult<PathBuf>;

    /// Returns the actual staging root, giving unknown outcomes a verifiable location to offer the user.
    fn directory(&self) -> PathBuf;

    /// Automatic cleanup is abandoned when the outcome is unknown, avoiding deletion of files the transfer may still hold.
    fn preserve(&self);

    /// Confirms the material is genuinely preserved, avoiding showing the user a directory that was already deleted.
    fn is_preserved(&self) -> bool;

    /// The private directory is explicitly deleted only after confirming no active transfers or target reads remain.
    async fn cleanup(&self) -> AppResult<()>;
}

/// One drag freezes entry types and the temporary connection lease; switching panels must not retarget it.
#[derive(Clone)]
pub struct DragOutSource {
    pub endpoint: FileEndpoint,
    pub name: String,
    pub kind: TransferKind,
    pub external_target_lease: Option<ExternalTargetLease>,
}

/// Completed staging paths are handed to the system layer together with ownership; path lifetime must not end before the target reads them.
pub struct PreparedDragOut {
    pub paths: Vec<(PathBuf, bool)>,
    pub session: Arc<DragOutSession>,
}

/// Each drag jointly owns the staging root and all recovery records until both target and file streams release them.
pub struct DragOutSession {
    staging: Arc<dyn DragStaging>,
    transfers: TransferService,
    uncertain: AtomicBool,
    cleaned: AtomicBool,
    cleanup_lock: tokio::sync::Mutex<()>,
}

impl DragOutSession {
    /// Provides a local recovery location without exposing remote identities or authentication material.
    ///
    /// @author kongweiguang
    pub fn directory(&self) -> PathBuf {
        self.staging.directory()
    }

    /// Synchronously freeze the unknown state so COM finalization can protect the owner immediately without waiting for the application executor.
    ///
    /// @author kongweiguang
    pub fn preserve(&self) {
        self.uncertain.store(true, Ordering::Release);
        self.staging.preserve();
    }

    /// When the outcome is unknown the recovery list must remain visible, including old drags whose original UI target is gone.
    ///
    /// @author kongweiguang
    pub async fn retain_unknown(&self) {
        self.preserve();
        self.transfers
            .expose_drag_staging_evidence(&self.directory())
            .await;
    }

    /// Before deletion, re-verify all queue tasks, then clean up disk, then remove persistent recovery records.
    ///
    /// @author kongweiguang
    pub async fn cleanup(&self) -> AppResult<()> {
        let _cleanup = self.cleanup_lock.lock().await;
        if self.cleaned.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.uncertain.load(Ordering::Acquire) {
            return Err(AppError::outcome_unknown("拖出结果未知，已保留暂存目录"));
        }
        let directory = self.directory();
        if let Err(error) = self
            .transfers
            .validate_drag_staging_release(&directory)
            .await
        {
            self.retain_unknown().await;
            return Err(error);
        }
        if let Err(error) = self.staging.cleanup().await {
            self.retain_unknown().await;
            return Err(error);
        }
        if let Err(error) = self
            .transfers
            .release_drag_staging_evidence(&directory)
            .await
        {
            self.retain_unknown().await;
            return Err(error);
        }
        self.cleaned.store(true, Ordering::Release);
        Ok(())
    }

    /// Only display the root location externally when the directory is genuinely preserved.
    ///
    /// @author kongweiguang
    pub fn is_preserved(&self) -> bool {
        self.staging.is_preserved()
    }

    /// Once the async outcome is unknown, regular cleanup is forbidden even if the transfer later reaches a terminal state.
    ///
    /// @author kongweiguang
    pub fn is_uncertain(&self) -> bool {
        self.uncertain.load(Ordering::Acquire)
    }
}

/// Stage item-by-item through the unified queue; any single failure blocks publication of the entire file path group.
///
/// @author kongweiguang
pub async fn prepare_drag_out(
    files: FileService,
    transfers: TransferService,
    cancellation: CancellationToken,
    sources: Vec<DragOutSource>,
) -> AppResult<PreparedDragOut> {
    let captured = Arc::new(Mutex::new(None::<Arc<DragOutSession>>));
    let observed = captured.clone();
    let result =
        prepare_drag_out_observed(files, transfers, cancellation, sources, move |session| {
            *observed.lock().unwrap_or_else(|error| error.into_inner()) = Some(session);
        })
        .await;
    if result.is_err() {
        let session = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(session) = session {
            let _ = session.cleanup().await;
        }
    }
    result
}

/// The no-source-observation entry is retained so existing callers still get the same staging lifecycle.
///
/// @author kongweiguang
pub async fn prepare_drag_out_observed(
    files: FileService,
    transfers: TransferService,
    cancellation: CancellationToken,
    sources: Vec<DragOutSource>,
    on_staging: impl FnOnce(Arc<DragOutSession>) + Send,
) -> AppResult<PreparedDragOut> {
    prepare_drag_out_observed_inner(files, transfers, cancellation, sources, None, on_staging).await
}

/// The workspace source is fixed before the system later requests data; the whole staging batch and recovery records share one identity.
///
/// @author kongweiguang
pub async fn prepare_drag_out_observed_for_origin(
    files: FileService,
    transfers: TransferService,
    cancellation: CancellationToken,
    sources: Vec<DragOutSource>,
    origin: TransferOrigin,
    on_staging: impl FnOnce(Arc<DragOutSession>) + Send,
) -> AppResult<PreparedDragOut> {
    prepare_drag_out_observed_inner(
        files,
        transfers,
        cancellation,
        sources,
        Some(origin),
        on_staging,
    )
    .await
}

/// Publish the staging owner before creating tasks; the compatibility entry and workspace entry share failure, cancellation, and cleanup semantics.
///
/// @author kongweiguang
async fn prepare_drag_out_observed_inner(
    files: FileService,
    transfers: TransferService,
    cancellation: CancellationToken,
    sources: Vec<DragOutSource>,
    origin: Option<TransferOrigin>,
    on_staging: impl FnOnce(Arc<DragOutSession>) + Send,
) -> AppResult<PreparedDragOut> {
    if sources.is_empty() {
        return Err(AppError::invalid("没有可拖出的文件或目录"));
    }
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("文件拖出已取消"));
    }

    let staging = files.create_drag_staging().await?;
    staging.preserve();
    let session = Arc::new(DragOutSession {
        staging: staging.clone(),
        transfers: transfers.clone(),
        uncertain: AtomicBool::new(false),
        cleaned: AtomicBool::new(false),
        cleanup_lock: tokio::sync::Mutex::new(()),
    });
    on_staging(session.clone());
    let mut destinations = HashSet::with_capacity(sources.len());
    let mut paths = Vec::with_capacity(sources.len());
    for source in sources {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("文件拖出已取消"));
        }
        let path = staging.path_for(&source.name)?;
        if !destinations.insert(source.name.to_lowercase()) {
            return Err(AppError::conflict("选择的项目在本机存在同名冲突"));
        }
        let destination = FileEndpoint::Local { path: path.clone() };
        let request = TransferRequest {
            source: source.endpoint,
            destination: destination.clone(),
            kind: source.kind,
            conflict_policy: ConflictPolicy::Skip,
            idle_timeout_seconds: None,
        };
        let mut subscription = transfers.subscribe();
        let summary = match &origin {
            Some(origin) => {
                transfers
                    .enqueue_drag_staging_for_origin(
                        request,
                        origin.clone(),
                        source.external_target_lease.as_ref(),
                    )
                    .await?
            }
            None => {
                transfers
                    .enqueue_drag_staging(request, source.external_target_lease.as_ref())
                    .await?
            }
        };
        let result = loop {
            if cancellation.is_cancelled() {
                break None;
            }
            match transfers.get_settled(&summary.id).await {
                Ok(Some(current)) => break Some(current),
                Ok(None) => {}
                Err(_) => break None,
            }
            if subscription.recv(cancellation.clone()).await.is_none() {
                break None;
            }
        };
        let Some(result) = result else {
            let result = cancel_and_drain(&transfers, &summary.id).await;
            if result.as_ref().is_none_or(transfer_cleanup_uncertain) {
                session.retain_unknown().await;
            }
            return Err(AppError::cancelled("文件拖出已取消或传输状态不可用"));
        };
        if transfer_cleanup_uncertain(&result) {
            session.retain_unknown().await;
        }
        if result.status != TransferStatus::Succeeded
            || result.actual_destination.as_ref() != Some(&destination)
            || result.cleanup_pending
        {
            return Err(AppError::infrastructure(
                "拖出文件暂存未完成，请检查传输列表",
            ));
        }
        paths.push((path, source.kind == TransferKind::Directory));
    }
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("文件拖出已取消"));
    }
    Ok(PreparedDragOut { paths, session })
}

/// Terminal states may still retain backend cleanup owners or unknown commits, so staging directories cannot be deleted based on state alone.
///
/// @author kongweiguang
fn transfer_cleanup_uncertain(summary: &TransferSummary) -> bool {
    summary.cleanup_pending || summary.failure_kind == Some(TransferFailureKind::CommitUnknown)
}

/// After cancellation, wait for a definite terminal state; on timeout hand back unknown state and let the staging owner preserve the material.
///
/// @author kongweiguang
async fn cancel_and_drain(transfers: &TransferService, id: &TransferId) -> Option<TransferSummary> {
    let mut subscription = transfers.subscribe();
    let _ = transfers.cancel(id).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        let cancellation = CancellationToken::new();
        loop {
            if let Some(summary) = transfers.get_settled(id).await.ok()? {
                return Some(summary);
            }
            subscription.recv(cancellation.clone()).await?;
        }
    })
    .await
    .ok()
    .flatten()
}

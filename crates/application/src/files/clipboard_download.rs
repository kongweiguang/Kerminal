//! Download remote files locally and publish them as the system file clipboard.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use kerminal_domain::{
    files::{
        ConflictPolicy, DirectoryListing, FileEndpoint, FileEntryKind, TransferKind,
        TransferRequest, TransferStatus, TransferSummary,
    },
    identity::TransferId,
};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult,
    files::FileService,
    transfers::{TransferQueueSubscription, TransferService},
};

const TRANSFER_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// A copy request carries source and object type; the filesystem endpoint itself does not retain directory entry types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteClipboardSource {
    pub endpoint: FileEndpoint,
    pub kind: TransferKind,
}

/// Isolates local download path allocation, system clipboard, and failure cleanup capabilities for the application layer.
#[async_trait]
pub trait FileClipboardPort: Send + Sync + 'static {
    /// Exclusively reserve a path in the system downloads directory, so concurrent copies never overwrite existing user files.
    async fn reserve_download_target(&self, name: String, kind: TransferKind)
    -> AppResult<PathBuf>;

    /// Publish fully downloaded, existing local paths as the system file list.
    async fn publish_files(&self, paths: Vec<PathBuf>) -> AppResult<()>;

    /// Delete reserved targets or partial results left behind by this failed copy.
    async fn remove_download_target(&self, path: PathBuf, kind: TransferKind) -> AppResult<()>;

    /// Report whether the current platform supports the system file clipboard before starting any remote reads.
    fn ensure_supported(&self) -> AppResult<()>;
}

/// Reuses file directory queries and the unified transfer queue; the system clipboard is updated only after downloads complete.
#[derive(Clone)]
pub struct FileClipboardDownloadService {
    files: FileService,
    transfers: TransferService,
    clipboard: Arc<dyn FileClipboardPort>,
}

impl FileClipboardDownloadService {
    /// Inject the shared file service, transfer queue, and system clipboard ports, avoiding a second SFTP runtime.
    pub fn new(
        files: FileService,
        transfers: TransferService,
        clipboard: Arc<dyn FileClipboardPort>,
    ) -> Self {
        Self {
            files,
            transfers,
            clipboard,
        }
    }

    /// Validate remote directory entries then download them one by one; the system file clipboard is atomically replaced only when all succeed.
    pub async fn copy_remote_files_to_clipboard(
        &self,
        cancellation: CancellationToken,
        sources: Vec<RemoteClipboardSource>,
    ) -> AppResult<()> {
        self.clipboard.ensure_supported()?;
        if sources.is_empty() {
            return Err(AppError::invalid("请先选择可复制的远端文件或目录"));
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("远端文件复制已取消"));
        }

        let names = self
            .resolve_source_names(cancellation.clone(), &sources)
            .await?;
        let mut downloaded = Vec::<(PathBuf, TransferKind)>::new();

        for (source, name) in sources.iter().zip(names) {
            if cancellation.is_cancelled() {
                self.remove_targets_best_effort(&downloaded).await;
                return Err(AppError::cancelled("远端文件复制已取消"));
            }

            let target = match self
                .clipboard
                .reserve_download_target(name, source.kind)
                .await
            {
                Ok(target) => target,
                Err(error) => {
                    self.remove_targets_best_effort(&downloaded).await;
                    return Err(error);
                }
            };
            if cancellation.is_cancelled() {
                self.remove_one_best_effort(&target, source.kind).await;
                self.remove_targets_best_effort(&downloaded).await;
                return Err(AppError::cancelled("远端文件复制已取消"));
            }
            let request = TransferRequest {
                source: source.endpoint.clone(),
                destination: FileEndpoint::Local {
                    path: target.clone(),
                },
                kind: source.kind,
                conflict_policy: ConflictPolicy::Overwrite,
                idle_timeout_seconds: None,
            };
            let mut subscription = self.transfers.subscribe();
            let summary = match self.transfers.enqueue(request).await {
                Ok(summary) => summary,
                Err(error) => {
                    self.remove_one_best_effort(&target, source.kind).await;
                    self.remove_targets_best_effort(&downloaded).await;
                    return Err(error);
                }
            };

            let completion = self
                .wait_for_terminal(&summary.id, &mut subscription, &cancellation)
                .await;
            match completion {
                Ok(summary)
                    if matches!(
                        summary.status,
                        TransferStatus::Succeeded | TransferStatus::Unchanged
                    ) =>
                {
                    downloaded.push((target, source.kind));
                }
                Ok(summary) => {
                    let preserve_target = summary.failure_kind
                        == Some(kerminal_domain::files::TransferFailureKind::CommitUnknown);
                    if preserve_target {
                        self.remove_targets_best_effort(&downloaded).await;
                    } else {
                        self.remove_one_best_effort(&target, source.kind).await;
                        self.remove_targets_best_effort(&downloaded).await;
                    }
                    return Err(transfer_failure(&summary));
                }
                Err(error) => {
                    let terminal = self.cancel_and_drain(&summary.id).await;
                    if terminal.as_ref().is_some_and(|summary| {
                        summary.failure_kind
                            == Some(kerminal_domain::files::TransferFailureKind::CommitUnknown)
                    }) || terminal.is_none()
                    {
                        self.remove_targets_best_effort(&downloaded).await;
                    } else {
                        self.remove_one_best_effort(&target, source.kind).await;
                        self.remove_targets_best_effort(&downloaded).await;
                    }
                    return Err(error);
                }
            }
        }

        if cancellation.is_cancelled() {
            self.remove_targets_best_effort(&downloaded).await;
            return Err(AppError::cancelled("远端文件复制已取消"));
        }

        let paths = downloaded.iter().map(|(path, _)| path.clone()).collect();
        self.clipboard.publish_files(paths).await
    }

    /// Cache directory snapshots per parent directory, confirming the path still exists and its type matches what the caller captured.
    async fn resolve_source_names(
        &self,
        cancellation: CancellationToken,
        sources: &[RemoteClipboardSource],
    ) -> AppResult<Vec<String>> {
        let mut seen = HashSet::new();
        let mut listings = HashMap::<FileEndpoint, DirectoryListing>::new();
        let mut names = Vec::with_capacity(sources.len());

        for source in sources {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("远端文件复制已取消"));
            }
            let FileEndpoint::Remote { host_id, path } = &source.endpoint else {
                return Err(AppError::unsupported("系统文件剪贴板只支持 SFTP 远端来源"));
            };
            if !seen.insert(source.endpoint.clone()) {
                return Err(AppError::invalid("系统文件剪贴板不能重复复制同一远端项目"));
            }
            let parent = path
                .parent()
                .ok_or_else(|| AppError::invalid("不能复制远端根目录"))?;
            let directory = FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: parent,
            };
            if !listings.contains_key(&directory) {
                let listing = self
                    .files
                    .list_directory(cancellation.clone(), directory.clone())
                    .await?;
                listings.insert(directory.clone(), listing);
            }
            let entry = listings
                .get(&directory)
                .and_then(|listing| {
                    listing
                        .entries
                        .iter()
                        .find(|entry| entry.endpoint == source.endpoint)
                })
                .ok_or_else(|| AppError::not_found("远端文件或目录已不存在，请刷新后重试"))?;
            if !entry_matches_transfer_kind(entry.kind, source.kind) {
                return Err(AppError::conflict("远端项目类型已变化，请刷新后重试"));
            }
            names.push(entry.name.clone());
        }
        Ok(names)
    }

    /// The queue snapshot is authoritative; notifications are wake-up signals only and state is re-read after each wake.
    async fn wait_for_terminal(
        &self,
        id: &TransferId,
        subscription: &mut TransferQueueSubscription,
        cancellation: &CancellationToken,
    ) -> AppResult<TransferSummary> {
        loop {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("远端文件复制已取消"));
            }
            let summary = self.transfers.get(id).await?;
            if is_terminal(summary.status) {
                return Ok(summary);
            }
            if subscription.recv(cancellation.clone()).await.is_none() {
                return Err(AppError::cancelled("远端文件复制已取消"));
            }
        }
    }

    /// Cancel the in-flight current item and wait bounded time for the queue terminal state; on timeout the target is preserved rather than deleting a file still being written.
    async fn cancel_and_drain(&self, id: &TransferId) -> Option<TransferSummary> {
        let mut subscription = self.transfers.subscribe();
        let drain_cancellation = CancellationToken::new();
        let _ = self.transfers.cancel(id).await;
        tokio::time::timeout(TRANSFER_DRAIN_TIMEOUT, async {
            loop {
                let summary = self.transfers.get(id).await.ok()?;
                if is_terminal(summary.status) {
                    return Some(summary);
                }
                subscription.recv(drain_cancellation.clone()).await?;
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Best-effort cleanup of local targets of terminally failed items, keeping the primary transfer error and logging only redacted error categories.
    async fn remove_targets_best_effort(&self, targets: &[(PathBuf, TransferKind)]) {
        for (path, kind) in targets {
            self.remove_one_best_effort(path, *kind).await;
        }
    }

    /// Delete individual targets created by this operation through the platform port, keeping the application layer off the local filesystem.
    async fn remove_one_best_effort(&self, path: &Path, kind: TransferKind) {
        if let Err(error) = self
            .clipboard
            .remove_download_target(path.to_path_buf(), kind)
            .await
        {
            tracing::warn!(
                code = error.public_code().as_str(),
                "remote clipboard download cleanup failed"
            );
        }
    }
}

/// Only regular files and directories may enter the filesystem clipboard; links or special items are never treated as downloadable.
fn entry_matches_transfer_kind(entry: FileEntryKind, requested: TransferKind) -> bool {
    matches!(
        (entry, requested),
        (FileEntryKind::File, TransferKind::File)
            | (FileEntryKind::Directory, TransferKind::Directory)
    )
}

/// Aggregate state is decided by domain terminal states, so queue acceptance or in-progress commits are never treated as clipboard-ready complete files.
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

/// Failure copy never concatenates remote paths or adapter details, staying consistent with the transfer queue's redaction rules.
fn transfer_failure(summary: &TransferSummary) -> AppError {
    match summary.status {
        TransferStatus::Cancelled => AppError::cancelled("远端文件复制已取消"),
        TransferStatus::Skipped | TransferStatus::Unchanged => {
            AppError::conflict("远端文件未能完整下载到本机")
        }
        _ => AppError::infrastructure("远端文件下载失败"),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/file_clipboard_download.rs"]
mod tests;

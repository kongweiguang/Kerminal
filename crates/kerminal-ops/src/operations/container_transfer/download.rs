//! Streaming download of files from containers to the local machine, combined with restricted staging and atomic merging processes.
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_core::model::files::{FileEndpoint, TransferFailureKind, TransferKind};
use kerminal_core::{
    AppError, AppResult,
    operations::{CommandStreamEvent, OperationsCommandExecutor},
    transfers::{
        TransferCleanupState, TransferExecutionContext, TransferExecutionError,
        TransferExecutionFailure, TransferExecutionResult, TransferPhase, TransferResourceCleanup,
    },
};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
    time::{Instant, timeout_at},
};

use super::{
    archive::extract_local_archive_into_existing,
    backend::{
        ContainerPostStreamCleanup, ContainerStreamFailure, app_failure, app_failure_with_cleanup,
        close_failed_stream_with_cleanup, open_stream, probe_container, remote_parent_name,
        report_progress, select_local_destination, unknown_commit, validate_remote_source,
        with_cleanup_error,
    },
    local_commit::{LocalCommitError, commit_local_action, plan_local_archive},
    model::{container_endpoint, validate_archive_name},
};

const ARCHIVE_BUFFER_CHUNKS: usize = 8;
const STREAM_SCRIPT: &str = "set -eu; p=$1; parent=$2; name=$3; [ ! -L \"$p\" ] || exit 42; if [ -f \"$p\" ]; then :; elif [ -d \"$p\" ]; then :; else exit 40; fi; tar -c -f - -C \"$parent\" -- \"$name\"";

/// The downloaded trusted sources, private staging environments, and submission targets are all bundled together during the download process, ensuring that there are no parameter mismatches.
struct ArchiveReceiveRequest<'a> {
    endpoint: &'a FileEndpoint,
    source_parent: &'a kerminal_core::model::files::RemotePath,
    source_name: &'a str,
    staging_root: &'a Path,
    kind: TransferKind,
    destination: &'a FileEndpoint,
    total_bytes: Option<u64>,
}

/// The files are streamed to the local private staging environment via the `tar stdout` command.
/// After verification, they are merged into the target directory. The fixed standardized path is
/// used only for actual file operations. The original path used in the previous request is retained
/// to ensure consistency in identity verification.
///
/// @author kongweiguang
pub(super) async fn download(
    commands: &dyn OperationsCommandExecutor,
    context: &TransferExecutionContext,
    requested_path: &Path,
) -> Result<TransferExecutionResult, Box<TransferExecutionError>> {
    let source = match &context.request.source {
        endpoint @ FileEndpoint::Container { .. } => endpoint,
        _ => {
            return Err(app_failure(
                AppError::unsupported("容器下载源类型无效"),
                context.actual_destination.clone(),
                false,
            )
            .into());
        }
    };
    let source_target = container_endpoint(source)
        .map_err(|error| app_failure(error, context.actual_destination.clone(), false))?;
    let (source_parent, source_name) = remote_parent_name(source)
        .map_err(|error| app_failure(error, context.actual_destination.clone(), false))?;
    validate_archive_name(&source_name)
        .map_err(|error| app_failure(error, context.actual_destination.clone(), false))?;
    let source_metadata = probe_container(
        commands,
        source,
        source_target.path.as_str(),
        context.cancellation.clone(),
    )
    .await
    .map_err(|error| app_failure(error, context.actual_destination.clone(), true))?;
    let total_bytes = validate_remote_source(source_metadata, context.request.kind)
        .map_err(|error| app_failure(error, context.actual_destination.clone(), false))?;

    let Some(destination) = select_local_destination(
        requested_path,
        context.request.kind,
        context.request.conflict_policy,
        context.actual_destination.as_ref(),
    )
    .map_err(|error| app_failure(error, context.actual_destination.clone(), true))?
    else {
        let endpoint = context.request.destination.clone();
        context
            .progress
            .begin_transfer(total_bytes)
            .await
            .map_err(|error| app_failure(error, Some(endpoint.clone()), false))?;
        return Ok(TransferExecutionResult {
            actual_destination: endpoint,
            total_bytes: Some(0),
            skipped: true,
            unchanged: false,
        });
    };
    let destination_endpoint = FileEndpoint::Local {
        path: logical_local_destination(
            requested_path,
            context.actual_destination.as_ref(),
            &destination,
        )
        .map_err(|error| app_failure(error, context.actual_destination.clone(), false))?,
    };
    context
        .progress
        .begin_transfer(total_bytes)
        .await
        .map_err(|error| app_failure(error, Some(destination_endpoint.clone()), false))?;
    let owner = safe_owner(context.transfer_id.as_str());
    let staging_root = staging_root_for(&destination, &owner)
        .map_err(|error| app_failure(error, Some(destination_endpoint.clone()), false))?;
    fs::create_dir(&staging_root).map_err(|error| {
        app_failure(
            AppError::infrastructure_with_source("创建本机私有传输 staging 失败", error),
            Some(destination_endpoint.clone()),
            false,
        )
    })?;
    let transferred_bytes = match receive_archive(
        commands,
        context,
        ArchiveReceiveRequest {
            endpoint: source,
            source_parent: &source_parent,
            source_name: &source_name,
            staging_root: &staging_root,
            kind: context.request.kind,
            destination: &destination_endpoint,
            total_bytes,
        },
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(ContainerStreamFailure { error, cleanup, .. }) => {
            tracing::warn!(
                error_code = error.public_code().as_str(),
                reason = error.public_message(),
                "容器归档下载失败"
            );
            if !cleanup.is_released() {
                return Err(app_failure_with_cleanup(
                    error,
                    Some(destination_endpoint),
                    true,
                    cleanup,
                )
                .into());
            }
            return Err(cleanup_staging_failure(
                &staging_root,
                error,
                Some(destination_endpoint),
                true,
            )
            .await
            .into());
        }
    };
    let actions = match plan_local_archive(
        &staging_root,
        &source_name,
        &destination,
        context.request.kind,
        context.request.conflict_policy,
    ) {
        Ok(actions) => actions,
        Err(error) => {
            let failure = map_local_commit_error(error, Some(destination_endpoint.clone()), false);
            return Err(cleanup_staging_transfer_failure(
                &staging_root,
                failure,
                Some(destination_endpoint),
            )
            .await
            .into());
        }
    };
    if actions.is_empty() {
        if context.request.kind != TransferKind::Directory {
            return Err(cleanup_staging_failure(
                &staging_root,
                AppError::infrastructure("文件传输计划没有目标提交项"),
                Some(destination_endpoint),
                false,
            )
            .await
            .into());
        }
        cleanup_staging_before_success(&staging_root, &destination_endpoint).await?;
        context
            .progress
            .finish_no_changes()
            .await
            .map_err(|error| app_failure(error, Some(destination_endpoint.clone()), false))?;
        return Ok(TransferExecutionResult {
            actual_destination: destination_endpoint,
            total_bytes,
            skipped: false,
            unchanged: true,
        });
    }
    for action in &actions {
        if context.cancellation.is_cancelled() {
            return Err(cleanup_staging_failure(
                &staging_root,
                AppError::cancelled("容器文件下载已取消"),
                Some(destination_endpoint),
                false,
            )
            .await
            .into());
        }
        report_progress(
            context,
            transferred_bytes,
            total_bytes,
            &destination_endpoint,
            TransferPhase::Committing,
        );
        if let Err(error) = context
            .progress
            .begin_commit(
                destination_endpoint.clone(),
                transferred_bytes,
                total_bytes,
                None,
            )
            .await
        {
            return Err(cleanup_staging_failure(
                &staging_root,
                error,
                Some(destination_endpoint),
                false,
            )
            .await
            .into());
        }
        let action = action.clone();
        let owner_for_commit = owner.clone();
        let result =
            tokio::task::spawn_blocking(move || commit_local_action(&action, &owner_for_commit))
                .await
                .map_err(|source| {
                    AppError::infrastructure_with_source("本机文件提交 worker 未正常退出", source)
                });
        let committed_bytes = match result {
            Err(_) => return Err(unknown_commit(Some(destination_endpoint)).into()),
            Ok(Err(error @ LocalCommitError::Unknown(_))) => {
                return Err(
                    map_local_commit_error(error, Some(destination_endpoint), false).into(),
                );
            }
            Ok(Err(LocalCommitError::Known(error))) => {
                return Err(cleanup_staging_failure(
                    &staging_root,
                    AppError::infrastructure_with_source("本机传输目标提交失败", error),
                    Some(destination_endpoint),
                    false,
                )
                .await
                .into());
            }
            Ok(Ok(bytes)) => bytes,
        };
        if context
            .progress
            .record_committed_entry(committed_bytes)
            .await
            .is_err()
        {
            return Err(unknown_commit(Some(destination_endpoint)).into());
        }
    }
    cleanup_staging_before_success(&staging_root, &destination_endpoint).await?;
    context
        .progress
        .finish_commit()
        .await
        .map_err(|error| app_failure(error, Some(destination_endpoint.clone()), false))?;
    Ok(TransferExecutionResult {
        actual_destination: destination_endpoint,
        total_bytes,
        skipped: false,
        unchanged: false,
    })
}

/// During restoration, the target identity is restored based on the original request. The “Rename”
/// function only replaces the file name; the fixed retry targets remain unchanged. Files are always
/// written to a separate canonical target. This function cannot bypass checks related to parent
/// directories and conflicts.
///
/// @author kongweiguang
fn logical_local_destination(
    requested: &Path,
    pinned: Option<&FileEndpoint>,
    resolved: &Path,
) -> AppResult<PathBuf> {
    if let Some(endpoint) = pinned {
        return match endpoint {
            FileEndpoint::Local { path } => Ok(path.clone()),
            _ => Err(AppError::invalid("固定的本机传输目标类型无效")),
        };
    }
    let name = resolved
        .file_name()
        .ok_or_else(|| AppError::invalid("本机传输目标缺少文件名"))?;
    if requested.file_name() == Some(name) {
        Ok(requested.to_path_buf())
    } else {
        Ok(requested.with_file_name(name))
    }
}

/// The data is sent to a bounded blocking tar reader through the container’s exec stdout. It
/// ensures that the source, target, and staging areas are properly paired. After the finish
/// acknowledgment is received, the stream lock is released. Then, efforts are made to clean up any
/// failures that may occur, with a possibility of retrying the same operation for the same owner.
///
/// @author kongweiguang
async fn receive_archive(
    commands: &dyn OperationsCommandExecutor,
    context: &TransferExecutionContext,
    request: ArchiveReceiveRequest<'_>,
) -> Result<u64, ContainerStreamFailure> {
    let ArchiveReceiveRequest {
        endpoint,
        source_parent,
        source_name,
        staging_root,
        kind,
        destination,
        total_bytes,
    } = request;
    let stream = open_stream(
        commands,
        endpoint,
        STREAM_SCRIPT,
        vec![
            endpoint
                .remote_path()
                .ok_or_else(|| {
                    ContainerStreamFailure::released(AppError::invalid("容器源缺少远端路径"))
                })?
                .as_str()
                .to_owned(),
            source_parent.as_str().to_owned(),
            source_name.to_owned(),
        ],
        context.cancellation.clone(),
    )
    .await
    .map_err(ContainerStreamFailure::released)?;
    let stream = Arc::new(Mutex::new(stream));
    let (sender, receiver) = mpsc::channel(ARCHIVE_BUFFER_CHUNKS);
    let stage = staging_root.to_path_buf();
    let name = source_name.to_owned();
    let cancellation = context.clone();
    let destination = destination.clone();
    let bytes = Arc::new(AtomicU64::new(0));
    let byte_counter = bytes.clone();
    let extraction = tokio::task::spawn_blocking(move || {
        extract_local_archive_into_existing(
            ChannelReader::new(receiver),
            &stage,
            &name,
            kind,
            move |delta| {
                let confirmed = byte_counter
                    .fetch_add(delta, Ordering::Relaxed)
                    .saturating_add(delta);
                report_progress(
                    &cancellation,
                    confirmed,
                    total_bytes,
                    &destination,
                    TransferPhase::Transferring,
                );
            },
        )
    });
    let mut extraction = Some(extraction);
    let mut extraction_result = None;
    let mut sender = Some(sender);
    let mut output_finished = false;
    loop {
        if output_finished && extraction.is_none() {
            break;
        }
        tokio::select! {
            _ = context.cancellation.cancelled() => {
                drop(sender.take());
                let extract_result = join_extractor_if_running(extraction.take()).await;
                let error = with_cleanup_error(
                    AppError::cancelled("容器文件下载已取消"),
                    extract_result,
                );
                return Err(close_failed_stream_with_cleanup(
                    stream.clone(),
                    error,
                    cleanup_deadline(context),
                    Some(Arc::new(LocalStagingCleanup {
                        path: staging_root.to_path_buf(),
                    })),
                ).await);
            }
            event = async { stream.lock().await.next_event().await }, if !output_finished => match event {
                Ok(Some(CommandStreamEvent::Stdout(bytes))) => {
                    if extraction.is_some() {
                        let send_result = match sender.as_ref() {
                            Some(sender) => send_archive_chunk(
                                sender,
                                &mut extraction,
                                bytes,
                                &context.cancellation,
                            ).await,
                            None => Err(AppError::infrastructure("本机 tar 输入通道不可用")),
                        };
                        match send_result {
                            Ok(Some(path)) => {
                                extraction_result = Some(path);
                                drop(sender.take());
                            }
                            Ok(None) => {}
                            Err(error) => {
                                drop(sender.take());
                                let extract_result = join_extractor_if_running(extraction.take()).await;
                                let error = with_cleanup_error(error, extract_result);
                                return Err(close_failed_stream_with_cleanup(
                                    stream.clone(),
                                    error,
                                    cleanup_deadline(context),
                                    Some(Arc::new(LocalStagingCleanup {
                                        path: staging_root.to_path_buf(),
                                    })),
                                ).await);
                            }
                        }
                    }
                }
                Ok(Some(CommandStreamEvent::Stderr(_))) => {},
                Ok(None) => {
                    output_finished = true;
                    drop(sender.take());
                }
                Err(error) => {
                    drop(sender.take());
                    let extract_result = join_extractor_if_running(extraction.take()).await;
                    let error = with_cleanup_error(error, extract_result);
                    return Err(close_failed_stream_with_cleanup(
                        stream.clone(),
                        error,
                        cleanup_deadline(context),
                        Some(Arc::new(LocalStagingCleanup {
                            path: staging_root.to_path_buf(),
                        })),
                    ).await);
                }
            },
                result = async {
                    match extraction.as_mut() {
                        Some(extractor) => Some(extractor.await),
                        None => None,
                    }
                }, if extraction.is_some() => {
                extraction = None;
                    match result.map(map_extractor_result) {
                        Some(Ok(path)) => extraction_result = Some(path),
                        Some(Err(error)) => {
                            drop(sender.take());
                            return Err(close_failed_stream_with_cleanup(
                                stream.clone(),
                                error,
                                cleanup_deadline(context),
                                Some(Arc::new(LocalStagingCleanup {
                                    path: staging_root.to_path_buf(),
                                })),
                            ).await);
                        }
                        None => return Err(ContainerStreamFailure::released(AppError::infrastructure("本机 tar 解包 worker 缺少完成结果"))),
                    }
            },
        }
    }
    // For the erroneous branch, it is necessary to obtain the same stream again for processing and cleanup. First, release the lock held by “finish” to avoid deadlocking.
    let finish_result = {
        let mut guard = stream.lock().await;
        guard.finish().await
    };
    let exit = match finish_result {
        Ok(exit) => exit,
        Err(error) => {
            return Err(close_failed_stream_with_cleanup(
                stream.clone(),
                error,
                cleanup_deadline(context),
                Some(Arc::new(LocalStagingCleanup {
                    path: staging_root.to_path_buf(),
                })),
            )
            .await);
        }
    };
    if exit.exit_code != Some(0) {
        return Err(ContainerStreamFailure::released(stream_exit_error(
            exit.exit_code,
        )));
    }
    if extraction_result.is_none() {
        extraction_result = match join_extractor(extraction.take()).await {
            Ok(path) => Some(path),
            Err(error) => return Err(ContainerStreamFailure::released(error)),
        };
    }
    extraction_result.ok_or_else(|| {
        ContainerStreamFailure::released(AppError::infrastructure(
            "容器归档未产生本机 staging 对象",
        ))
    })?;
    Ok(bytes.load(Ordering::Relaxed))
}

/// The unpacker may return before the trailing padding after reading the tar end block. When the channel is closed, it is necessary to read its actual receipt to determine the success or failure.
///
/// @author kongweiguang
async fn send_archive_chunk(
    sender: &mpsc::Sender<Vec<u8>>,
    extraction: &mut Option<JoinHandle<io::Result<PathBuf>>>,
    bytes: Vec<u8>,
    cancellation: &tokio_util::sync::CancellationToken,
) -> AppResult<Option<PathBuf>> {
    tokio::select! {
        _ = cancellation.cancelled() => Err(AppError::cancelled("容器文件下载已取消")),
        result = sender.send(bytes) => match result {
            Ok(()) => Ok(None),
            Err(_) => join_extractor(extraction.take()).await.map(Some),
        },
    }
}

/// Allow the transfer queue to temporarily hold the ownership of the staging area until the stream is closed, thereby avoiding the risk of deleting files that are still being written concurrently.
struct LocalStagingCleanup {
    path: PathBuf,
}

#[async_trait]
impl ContainerPostStreamCleanup for LocalStagingCleanup {
    /// The private directory will only be deleted after the stream is confirmed to have been closed. The owner will be retained until the queue can be retried later.
    async fn cleanup_until(&self, deadline: Instant) -> AppResult<()> {
        self.remove_until(deadline).await
    }
}

#[async_trait]
impl TransferResourceCleanup for LocalStagingCleanup {
    /// Save the local private staging environment as the actual cleanup owner, and keep it in the transfer queue until deletion is confirmed.
    async fn cleanup_until(&self, deadline: Instant) -> AppResult<()> {
        self.remove_until(deadline).await
    }
}

impl LocalStagingCleanup {
    /// Delete the private tree using the blocking pool mechanism. At the end of the deadline, keep the same path owner intact.
    async fn remove_until(&self, deadline: Instant) -> AppResult<()> {
        let path = self.path.clone();
        let cleanup = tokio::task::spawn_blocking(move || remove_owned_staging_checked(&path));
        timeout_at(deadline, cleanup)
            .await
            .map_err(|_| AppError::timeout("本机私有 staging 清理"))?
            .map_err(|source| {
                AppError::infrastructure_with_source("本机 staging 清理 worker 失败", source)
            })?
            .map_err(|source| {
                AppError::infrastructure_with_source("本机私有 staging 清理失败", source)
            })
    }
}

/// Cleanup failed. The original errors remain, along with the locally available staging environment that can still be used for reexecution.
async fn cleanup_staging_failure(
    path: &Path,
    error: AppError,
    destination: Option<FileEndpoint>,
    retryable: bool,
) -> TransferExecutionError {
    let owner = Arc::new(LocalStagingCleanup {
        path: path.to_path_buf(),
    });
    match owner
        .remove_until(Instant::now() + Duration::from_secs(5))
        .await
    {
        Ok(()) => app_failure(error, destination, retryable),
        Err(cleanup_error) => app_failure_with_cleanup(
            error.with_source(cleanup_error),
            destination,
            retryable,
            TransferCleanupState::pending(owner),
        ),
    }
}

/// When clearing the staging environment, any failed categories should be retained. If the cleanup fails, the same path’s ownership will be re-assigned to the queue for retrying.
async fn cleanup_staging_transfer_failure(
    path: &Path,
    failure: TransferExecutionError,
    destination: Option<FileEndpoint>,
) -> TransferExecutionError {
    let owner = Arc::new(LocalStagingCleanup {
        path: path.to_path_buf(),
    });
    match owner
        .remove_until(Instant::now() + Duration::from_secs(5))
        .await
    {
        Ok(()) => failure,
        Err(cleanup_error) => match failure {
            TransferExecutionError::Failed(failure) => {
                tracing::warn!(
                    error_code = ?failure.kind(),
                    cleanup_error_code = cleanup_error.public_code().as_str(),
                    "本机传输 staging 清理失败，保留原失败类别和 cleanup owner"
                );
                TransferExecutionError::Failed(TransferExecutionFailure::new(
                    failure.kind(),
                    failure.retryable(),
                    failure.resumable(),
                    failure.checkpoint().cloned(),
                    failure.actual_destination().cloned().or(destination),
                    TransferCleanupState::pending(owner),
                ))
            }
            TransferExecutionError::Cancelled {
                actual_destination, ..
            } => {
                tracing::warn!(
                    cleanup_error_code = cleanup_error.public_code().as_str(),
                    "取消后的本机传输 staging 未清理，保留 cleanup owner"
                );
                TransferExecutionError::Failed(TransferExecutionFailure::new(
                    TransferFailureKind::Internal,
                    false,
                    false,
                    None,
                    actual_destination.or(destination),
                    TransferCleanupState::pending(owner),
                ))
            }
        },
    }
}

/// Before applying the “Success” or “Unchanged” barrier, it is necessary to ensure that the temporary tree has been deleted. The “Boxing” operation only reduces the error return value; it does not affect the status of the cleanup owner.
///
/// @author kongweiguang
async fn cleanup_staging_before_success(
    path: &Path,
    destination: &FileEndpoint,
) -> Result<(), Box<TransferExecutionError>> {
    let owner = Arc::new(LocalStagingCleanup {
        path: path.to_path_buf(),
    });
    owner
        .remove_until(Instant::now() + Duration::from_secs(5))
        .await
        .map_err(|cleanup_error| {
            Box::new(app_failure_with_cleanup(
                AppError::infrastructure_with_source("本机传输 staging 清理未完成", cleanup_error),
                Some(destination.clone()),
                false,
                TransferCleanupState::pending(owner),
            ))
        })
}

/// If the unpacking of the worker has already been completed, no error will be generated for the missing handle. Otherwise, deleting the staging area is only allowed after joining.
async fn join_extractor_if_running(
    extractor: Option<JoinHandle<io::Result<PathBuf>>>,
) -> AppResult<()> {
    match extractor {
        Some(extractor) => map_extractor_result(extractor.await).map(|_| ()),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/container_download_stream.rs"]
mod stream_tests;

/// Implement a blocking Read mechanism so that the tar crate can parse bounded asynchronous data channels within the blocking pool.
struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
}

impl ChannelReader {
    /// Initialize the current buffer of the tar reader, to avoid loading the entire directory into memory.
    fn new(receiver: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            receiver,
            current: Vec::new(),
            offset: 0,
        }
    }
}

impl Read for ChannelReader {
    /// Only one block is removed from the bounded channel when that block is exhausted. After the sender closes, an EOF signal is reported for archiving purposes.
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.offset >= self.current.len() {
            let Some(next) = self.receiver.blocking_recv() else {
                return Ok(0);
            };
            self.current = next;
            self.offset = 0;
        }
        let count = output
            .len()
            .min(self.current.len().saturating_sub(self.offset));
        output[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

/// Convert the panic errors and archive layout issues associated with the JoinHandle object into safer form for processing by the application.
async fn join_extractor(extractor: Option<JoinHandle<io::Result<PathBuf>>>) -> AppResult<PathBuf> {
    let Some(extractor) = extractor else {
        return Err(AppError::infrastructure(
            "本机 tar 解包 worker 缺少完成句柄",
        ));
    };
    map_extractor_result(extractor.await)
}

/// Error occurred while retaining the archive format. The source files remain unchanged, and the user-specific content remains hidden. The staging path is also not accessible.
fn map_extractor_result(
    result: Result<io::Result<PathBuf>, tokio::task::JoinError>,
) -> AppResult<PathBuf> {
    result
        .map_err(|source| {
            AppError::infrastructure_with_source("本机 tar 解包 worker 未正常退出", source)
        })?
        .map_err(|source| {
            AppError::infrastructure_with_source("容器 tar 归档不完整或包含不安全路径", source)
        })
}

/// Only tasks that have been confirmed to be ordinary directories are deleted recursively. This helps prevent the deletion of links that may be replaced during the cleanup process.
fn remove_owned_staging_checked(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staging path no longer names a regular directory",
        )),
        Err(error) => Err(error),
    }
}

/// Select a unique staging name within the same parent directory as the target. The success of create_dir will ensure that this directory is properly owned for this purpose.
fn staging_root_for(destination: &Path, owner: &str) -> AppResult<PathBuf> {
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::invalid("本机目标缺少父目录"))?;
    Ok(parent.join(format!(".kerminal-transfer-{owner}.stage")))
}

/// The unique transfer ID is shortened to a string of characters representing the file name. The path separator cannot be used in the staging directory.
fn safe_owner(value: &str) -> String {
    let safe = value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .take(64)
        .collect::<String>();
    if safe.is_empty() {
        "transfer".to_owned()
    } else {
        safe
    }
}

/// After the normal flow ends, the tar exit status will be verified. If any commands or source paths are missing, it will be treated as a specific error.
fn stream_exit_error(code: Option<i32>) -> AppError {
    match code {
        Some(40) => AppError::not_found("容器传输源不存在"),
        Some(42) => AppError::conflict("容器源不能是符号链接"),
        Some(127) => AppError::unsupported("容器需要 POSIX sh 与 tar"),
        _ => AppError::remote_exit(code),
    }
}

/// Any errors encountered during the atomic submission process are recorded as known failures or unknown return codes. Additionally, the underlying I/O types involved in these unknown return codes are also noted down.
fn map_local_commit_error(
    error: LocalCommitError,
    destination: Option<FileEndpoint>,
    retryable: bool,
) -> TransferExecutionError {
    match error {
        LocalCommitError::Known(error) => app_failure(
            AppError::infrastructure_with_source("本机传输目标预检失败", error),
            destination,
            retryable,
        ),
        LocalCommitError::Unknown(error) => {
            tracing::warn!(
                error_kind = ?error.kind(),
                "本机文件提交回执未知，队列将禁止自动重试"
            );
            unknown_commit(destination)
        }
    }
}

/// For cleaning up, use the same application's shutdown deadline. When there is no total budget for regular transfers, revert to the short task cleaning time.
fn cleanup_deadline(context: &TransferExecutionContext) -> Instant {
    context
        .shutdown_deadline()
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(5))
}

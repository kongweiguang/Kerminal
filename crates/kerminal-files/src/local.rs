//! Local file system adapter; Directory deletions do not affect symbolic links. Editing operations are performed using temporary files for atomic submission.
//!
//! @author kongweiguang

use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    files::{FileAccessProvider, drag_out::DragStaging},
};
use kerminal_domain::files::{
    DeleteTargetKind, DirectoryListing, FileEndpoint, FileEntry, FileEntryKind, FilePreview,
    FileRevision, LineEnding, TextDocument, WriteTextRequest, WriteTextResult, WriteTextStrategy,
};
use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};
use sha2::{Digest, Sha256};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// The real local directory access port; the path is determined by the user's selection, and not derived from the host configuration.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalFileProvider;

/// The temporary directory is released by the last system user who performed the drag-and-drop operation. Unknown submissions will be retained permanently for future use.
struct LocalDragStaging {
    root: PathBuf,
    directory: Mutex<Option<tempfile::TempDir>>,
    preserve: AtomicBool,
    removed: AtomicBool,
}

#[async_trait]
impl DragStaging for LocalDragStaging {
    /// After verifying the single-layer Windows name, the connection is made to the private root directory. This helps prevent issues related to path traversal and device name redirection.
    ///
    /// @author kongweiguang
    fn path_for(&self, name: &str) -> AppResult<PathBuf> {
        if !valid_drag_name(name) {
            return Err(AppError::invalid(
                "文件名不能安全保存到本机，请重命名后重试",
            ));
        }
        Ok(self.root.join(name))
    }

    /// The original owner has returned to their private root directory, preventing any attempts to infer the recovery location based on scans from the temporary directory.
    ///
    /// @author kongweiguang
    fn directory(&self) -> PathBuf {
        self.root.clone()
    }

    /// When the result is unknown, keep the original directory. Do not interpret the timeout as the backend has stopped writing.
    ///
    /// @author kongweiguang
    fn preserve(&self) {
        if !self.removed.load(Ordering::Acquire) {
            self.preserve.store(true, Ordering::Release);
        }
    }

    /// Only those directories that have been explicitly reserved can be displayed to users as potential recovery locations.
    ///
    /// @author kongweiguang
    fn is_preserved(&self) -> bool {
        self.preserve.load(Ordering::Acquire) && !self.removed.load(Ordering::Acquire)
    }

    /// Clean up the blocked resources in the queue and return the actual acknowledgment messages. Any failures will be recorded for manual verification.
    ///
    /// @author kongweiguang
    async fn cleanup(&self) -> AppResult<()> {
        let directory = self
            .directory
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let Some(directory) = directory else {
            return if self.preserve.load(Ordering::Acquire) {
                Err(AppError::outcome_unknown("拖出暂存清理结果未知"))
            } else {
                Ok(())
            };
        };
        tokio::task::spawn_blocking(move || directory.close())
            .await
            .map_err(|error| AppError::infrastructure_with_source("拖出暂存清理任务失败", error))?
            .map_err(|error| AppError::infrastructure_with_source("拖出暂存目录清理失败", error))?;
        self.removed.store(true, Ordering::Release);
        self.preserve.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for LocalDragStaging {
    /// It is executed on a separate thread, so when the COM/GPUI owner is destroyed, the process of traversing large directories does not need to be synchronized.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let directory = self
            .directory
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let Some(directory) = directory else { return };
        let path = directory.keep();
        if self.preserve.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = std::thread::Builder::new()
            .name("kerminal-drag-cleanup".into())
            .spawn(move || {
                if let Err(error) = std::fs::remove_dir_all(&path) {
                    tracing::warn!(kind = ?error.kind(), "drag staging cleanup failed");
                }
            })
        {
            tracing::warn!(kind = ?error.kind(), "drag staging cleanup thread failed");
        }
    }
}

/// Even if the project is built on other platforms, it will still be verified against Windows standards. This ensures that changing the name of the project does not affect its functionality.
///
/// @author kongweiguang
fn valid_drag_name(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with([' ', '.'])
        || name.encode_utf16().count() > 255
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return false;
    }
    if let Some(number) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        && matches!(
            number,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    {
        return false;
    }
    true
}

#[async_trait]
impl FileAccessProvider for LocalFileProvider {
    /// The local adapter only accepts Local paths, to avoid misdirecting remote paths to the host operating system.
    fn supports(&self, endpoint: &FileEndpoint) -> bool {
        matches!(endpoint, FileEndpoint::Local { .. })
    }

    /// The temporary directory is used only once when it is dragged out; both creation and subsequent deletion processes do not affect the GPUI thread.
    ///
    /// @author kongweiguang
    async fn create_drag_staging(&self) -> AppResult<Arc<dyn DragStaging>> {
        let directory = tokio::task::spawn_blocking(|| {
            tempfile::Builder::new().prefix("kerminal-drag-").tempdir()
        })
        .await
        .map_err(|error| AppError::infrastructure_with_source("创建拖出暂存任务失败", error))?
        .map_err(|error| AppError::infrastructure_with_source("创建拖出暂存目录失败", error))?;
        Ok(Arc::new(LocalDragStaging {
            root: directory.path().to_path_buf(),
            directory: Mutex::new(Some(directory)),
            preserve: AtomicBool::new(false),
            removed: AtomicBool::new(false),
        }))
    }

    /// Directory enumeration is read-only and may be slow. When canceling, unfinished queries are discarded and iterators are released, without retaining any background work.
    async fn list_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        cancellable_read(&cancellation, async {
            let directory = local_endpoint(&endpoint)?;
            let metadata = fs::metadata(directory).await.map_err(map_io_error)?;
            if !metadata.is_dir() {
                return Err(AppError::conflict("所选路径不是目录"));
            }
            let mut reader = fs::read_dir(directory).await.map_err(map_io_error)?;
            let mut entries = Vec::new();
            while let Some(entry) = reader.next_entry().await.map_err(map_io_error)? {
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path).await.map_err(map_io_error)?;
                let kind = local_entry_kind(&metadata);
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_hidden = local_entry_is_hidden(&name, &metadata);
                entries.push(FileEntry {
                    endpoint: FileEndpoint::Local { path },
                    name,
                    kind,
                    size: metadata.is_file().then_some(metadata.len()),
                    modified: metadata.modified().ok().map(format_time),
                    permissions: local_permissions(&metadata),
                    is_hidden,
                    raw: None,
                });
            }
            entries.sort_by(|left, right| {
                let left_directory = left.kind == FileEntryKind::Directory;
                let right_directory = right.kind == FileEntryKind::Directory;
                right_directory
                    .cmp(&left_directory)
                    .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            });
            Ok(DirectoryListing {
                directory: endpoint,
                entries,
            })
        })
        .await
    }

    /// Preview is performed in a streaming, bounded manner. Once the user cancels the preview, the reading of the file stops immediately, preventing external tools from delaying the query due to large files.
    async fn preview_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<FilePreview> {
        cancellable_read(&cancellation, async {
            let path = local_endpoint(&endpoint)?;
            let metadata = fs::metadata(path).await.map_err(map_io_error)?;
            if !metadata.is_file() {
                return Err(AppError::conflict("预览目标不是普通文件"));
            }
            let (bytes, truncated) = read_prefix(path, max_bytes, &cancellation).await?;
            let binary = is_binary_preview(&bytes, truncated);
            Ok(FilePreview {
                endpoint,
                bytes,
                total_size: Some(metadata.len()),
                truncated: truncated || metadata.len() > max_bytes as u64,
                binary,
                revision: Some(local_revision(&metadata, None)),
            })
        })
        .await
    }

    /// The reading of the text can be canceled, and it is still subject to size limits. The truncated content is marked as read-only to prevent loss of the tail during saving.
    async fn read_text_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<TextDocument> {
        cancellable_read(&cancellation, async {
            let path = local_endpoint(&endpoint)?;
            let metadata = fs::symlink_metadata(path).await.map_err(map_io_error)?;
            if metadata.file_type().is_symlink() {
                return Err(AppError::unsupported(
                    "符号链接可预览，但文本编辑需打开其真实文件路径",
                ));
            }
            if !metadata.is_file() {
                return Err(AppError::conflict("编辑目标不是普通文件"));
            }
            let (bytes, truncated) = read_prefix(path, max_bytes, &cancellation).await?;
            let content = String::from_utf8(bytes.clone())
                .map_err(|_| AppError::unsupported("文件不是 UTF-8 文本，不能作为文本编辑"))?;
            let line_ending = line_ending(&bytes);
            Ok(TextDocument {
                endpoint,
                content,
                line_ending,
                revision: local_revision(&metadata, Some(&bytes)),
                readonly: truncated || metadata.permissions().readonly(),
                truncated,
            })
        })
        .await
    }

    /// Verify the revision according to the specified strategy. Staging can be canceled, and it is necessary to wait for the confirmation result of the atomic submission after the submission begins.
    async fn write_text_file(
        &self,
        cancellation: CancellationToken,
        request: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        let path = local_endpoint(&request.endpoint)?;
        ensure_not_cancelled(&cancellation)?;
        let current = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("文件写入已取消")),
            result = fs::symlink_metadata(path) => result,
        };
        let expected_revision = match (&request.strategy, current) {
            (WriteTextStrategy::CreateNew, Ok(_)) => {
                return Err(AppError::conflict("新建目标已经存在"));
            }
            (WriteTextStrategy::CreateNew, Err(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                None
            }
            (WriteTextStrategy::CreateNew, Err(error)) => return Err(map_io_error(error)),
            (WriteTextStrategy::CompareRevision(expected), Ok(metadata)) => {
                if metadata.file_type().is_symlink() {
                    return Err(AppError::unsupported(
                        "符号链接可预览，但文本编辑需打开其真实文件路径",
                    ));
                }
                if !metadata.is_file() {
                    return Err(AppError::conflict("编辑目标不是普通文件"));
                }
                let digest = if expected.content_digest.is_some() {
                    Some(read_full_for_revision(path, expected.size, &cancellation).await?)
                } else {
                    None
                };
                if local_revision(&metadata, digest.as_deref()) != *expected {
                    return Err(AppError::conflict("文件在编辑期间已被其它操作修改"));
                }
                Some(expected.clone())
            }
            (WriteTextStrategy::CompareRevision(_), Err(error)) => return Err(map_io_error(error)),
            (WriteTextStrategy::ExplicitOverwrite, Ok(metadata)) => {
                if metadata.file_type().is_symlink() {
                    return Err(AppError::unsupported(
                        "符号链接可预览，但文本编辑需打开其真实文件路径",
                    ));
                }
                if !metadata.is_file() {
                    return Err(AppError::conflict("覆盖目标不是普通文件"));
                }
                None
            }
            (WriteTextStrategy::ExplicitOverwrite, Err(error)) => return Err(map_io_error(error)),
        };

        let temporary = temporary_sibling(path, "edit");
        ensure_not_cancelled(&cancellation)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(map_io_error)?;
        let write_result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
            result = file.write_all(request.content.as_bytes()) => result,
        };
        if let Err(error) = write_result {
            drop(file);
            cleanup_temporary(&temporary).await;
            return Err(if cancellation.is_cancelled() {
                AppError::cancelled("文件写入已取消")
            } else {
                map_io_error(error)
            });
        }
        let sync_result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
            result = file.sync_all() => result,
        };
        if let Err(error) = sync_result {
            drop(file);
            cleanup_temporary(&temporary).await;
            return Err(if cancellation.is_cancelled() {
                AppError::cancelled("文件写入已取消")
            } else {
                map_io_error(error)
            });
        }
        drop(file);
        match request.strategy {
            WriteTextStrategy::CreateNew => {
                ensure_before_commit(&cancellation, &temporary).await?;
                if let Err(error) = commit_file(&temporary, path, CommitMode::CreateNew).await {
                    cleanup_temporary(&temporary).await;
                    return Err(error);
                }
            }
            WriteTextStrategy::CompareRevision(_) => {
                let expected = expected_revision
                    .as_ref()
                    .ok_or_else(|| AppError::invalid("更新文件必须提供打开时 revision"))?;
                if let Err(error) = verify_expected_revision(path, expected, &cancellation).await {
                    cleanup_temporary(&temporary).await;
                    return Err(error);
                }
                ensure_before_commit(&cancellation, &temporary).await?;
                if let Err(error) = commit_file(&temporary, path, CommitMode::ReplaceExisting).await
                {
                    cleanup_temporary(&temporary).await;
                    return Err(error);
                }
            }
            WriteTextStrategy::ExplicitOverwrite => {
                if let Err(error) = verify_regular_edit_target(path).await {
                    cleanup_temporary(&temporary).await;
                    return Err(error);
                }
                ensure_before_commit(&cancellation, &temporary).await?;
                if let Err(error) = commit_file(&temporary, path, CommitMode::ReplaceExisting).await
                {
                    cleanup_temporary(&temporary).await;
                    return Err(error);
                }
            }
        }
        let metadata = fs::metadata(path).await.map_err(|error| {
            AppError::outcome_unknown_with_source("本机文件已提交但 revision 回读失败", error)
        })?;
        let content = request.content.as_bytes();
        Ok(WriteTextResult {
            bytes_written: content.len() as u64,
            revision: local_revision(&metadata, Some(content)),
        })
    }

    /// Created a single-level directory. If the destination path already exists or is not writable, it will be mapped as a security issue due to file system errors.
    async fn create_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        let path = local_endpoint(&endpoint)?;
        ensure_not_cancelled(&cancellation)?;
        fs::create_dir(path).await.map_err(map_io_error)
    }

    /// This machine uses shared storage for renaming operations, thereby avoiding duplicate maintenance efforts by various adapters related to platform FFI.
    async fn rename(
        &self,
        cancellation: CancellationToken,
        source: FileEndpoint,
        destination: FileEndpoint,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        let source_path = local_endpoint(&source)?;
        let destination_path = local_endpoint(&destination)?;
        ensure_not_cancelled(&cancellation)?;
        commit_file(source_path, destination_path, CommitMode::MoveNoReplace).await
    }

    /// Unix permissions can be set precisely; other platforms do not support explicit reporting of permissions. Therefore, it’s not possible to mask read-only permissions using chmod.
    async fn chmod(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        mode: u32,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(local_endpoint(&endpoint)?)
                .await
                .map_err(map_io_error)?
                .permissions();
            permissions.set_mode(mode);
            ensure_not_cancelled(&cancellation)?;
            fs::set_permissions(local_endpoint(&endpoint)?, permissions)
                .await
                .map_err(map_io_error)
        }
        #[cfg(not(unix))]
        {
            let _ = (endpoint, mode);
            Err(AppError::unsupported("当前平台不支持 Unix chmod 权限位"))
        }
    }

    /// Files in this directory are deleted according to their types. Symbolic links are not considered as sub directories and will not be deleted along with the files.
    async fn delete(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        kind: DeleteTargetKind,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        let path = local_endpoint(&endpoint)?;
        let metadata = fs::symlink_metadata(path).await.map_err(map_io_error)?;
        ensure_not_cancelled(&cancellation)?;
        match (kind, local_entry_kind(&metadata)) {
            (DeleteTargetKind::File, FileEntryKind::Directory) => {
                return Err(AppError::conflict("目标是目录，不能按文件删除"));
            }
            (DeleteTargetKind::Directory, FileEntryKind::Directory) => {
                remove_directory_tree(path, &cancellation).await
            }
            (DeleteTargetKind::Directory, _) => Err(AppError::conflict("目标不是目录")),
            (DeleteTargetKind::File, _) => fs::remove_file(path).await.map_err(map_io_error),
        }
    }
}

/// Remove the synchronized OS submission primitives from the Tokio workers. Also, map the “unsent” and “unknown result” states to secure application errors.
///
/// @author kongweiguang
async fn commit_file(source: &Path, destination: &Path, mode: CommitMode) -> AppResult<()> {
    let source = absolute_path(source).map_err(map_io_error)?;
    let destination = absolute_path(destination).map_err(map_io_error)?;
    tokio::task::spawn_blocking(move || commit_staged_file(&source, &destination, mode))
        .await
        .map_err(|error| {
            AppError::outcome_unknown_with_source("本机文件提交任务结果未知，请重新读取确认", error)
        })?
        .map_err(map_atomic_error)
}

/// When resolving relative paths to the local system, the links and endpoints selected by the user are retained. No canonicalization is performed, and no redirection occurs.
///
/// @author kongweiguang
fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// When the atomic commit fails during directory synchronization, it may have already completed the rename operation. A distinguishable unknown result can be retained for later reading by the UI.
///
/// @author kongweiguang
fn map_atomic_error(error: AtomicCommitError) -> AppError {
    match error {
        AtomicCommitError::NotCommitted(source) => {
            AppError::infrastructure_with_source("本机文件尚未提交", source)
        }
        AtomicCommitError::CommitUnknown(source) => {
            AppError::outcome_unknown_with_source("本机文件提交结果未知，请重新读取确认", source)
        }
    }
}

/// Extract the PathBuf from the local endpoint; explicitly reject cross-protocol endpoints to avoid the host path interpreting remote paths.
fn local_endpoint(endpoint: &FileEndpoint) -> AppResult<&Path> {
    match endpoint {
        FileEndpoint::Local { path } if !path.as_os_str().is_empty() => Ok(path),
        FileEndpoint::Local { .. } => Err(AppError::invalid("本机文件路径不能为空")),
        _ => Err(AppError::unsupported("本机文件适配器不处理远程目标")),
    }
}

/// Write to CompareRevision and reread the revision before submission; since the general file system does not have cross-process CAS primitives, this still retains a very short race condition for external writes.
///
/// @author kongweiguang
async fn verify_expected_revision(
    path: &Path,
    expected: &FileRevision,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    ensure_not_cancelled(cancellation)?;
    verify_regular_edit_target(path).await?;
    let metadata = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(AppError::cancelled("文件写入已取消")),
        result = fs::symlink_metadata(path) => result.map_err(map_io_error)?,
    };
    let digest = if expected.content_digest.is_some() {
        Some(read_full_for_revision(path, expected.size, cancellation).await?)
    } else {
        None
    };
    if local_revision(&metadata, digest.as_deref()) != *expected {
        return Err(AppError::conflict("文件在保存提交前已被其它操作修改"));
    }
    Ok(())
}

/// The overwrite operation still refuses to overwrite links and non-normal files, preventing users from being redirected to targets outside the tree after confirming the overwrite operation.
///
/// @author kongweiguang
async fn verify_regular_edit_target(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => Ok(()),
        Ok(_) => Err(AppError::conflict("编辑目标类型在保存期间发生变化")),
        Err(error) => Err(map_io_error(error)),
    }
}

/// Read the restricted prefix, and additionally check one byte to distinguish between cases where the limit is just reached and those where the data is actually truncated.
async fn read_prefix(
    path: &Path,
    max_bytes: usize,
    cancellation: &CancellationToken,
) -> AppResult<(Vec<u8>, bool)> {
    cancellable_read(cancellation, async {
        let file = File::open(path).await.map_err(map_io_error)?;
        let mut limited = file.take(max_bytes.saturating_add(1) as u64);
        let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
        limited
            .read_to_end(&mut bytes)
            .await
            .map_err(map_io_error)?;
        let truncated = bytes.len() > max_bytes;
        bytes.truncate(max_bytes);
        Ok((bytes, truncated))
    })
    .await
}

/// For remote editing of revisions, only the entire open file is read as needed. The summary is calculated only when the file size remains unchanged.
async fn read_full_for_revision(
    path: &Path,
    expected_size: u64,
    cancellation: &CancellationToken,
) -> AppResult<Vec<u8>> {
    if expected_size > kerminal_application::files::MAX_TEXT_FILE_READ_BYTES as u64 {
        return Err(AppError::unsupported(
            "大于编辑上限的文件不能做内容级 revision 比对",
        ));
    }
    cancellable_read(cancellation, async {
        let file = File::open(path).await.map_err(map_io_error)?;
        let mut limited = file.take(expected_size.saturating_add(1));
        let mut bytes = Vec::with_capacity(expected_size as usize);
        limited
            .read_to_end(&mut bytes)
            .await
            .map_err(map_io_error)?;
        if bytes.len() as u64 != expected_size {
            return Err(AppError::conflict("文件在 revision 校验期间已变化"));
        }
        Ok(bytes)
    })
    .await
}

/// File queries can be canceled, freeing up resources occupied by pending OS operations. Cancellations are not used to modify user data.
///
/// @author kongweiguang
async fn cancellable_read<T>(
    cancellation: &CancellationToken,
    operation: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("文件读取已取消")),
        result = operation => result,
    }
}

/// Clean up the staging environment before transferring control to the atomic submission helper. After the submission process begins, it is necessary to wait for the results to be determined.
///
/// @author kongweiguang
async fn ensure_before_commit(cancellation: &CancellationToken, temporary: &Path) -> AppResult<()> {
    if cancellation.is_cancelled() {
        cleanup_temporary(temporary).await;
        Err(AppError::cancelled("文件写入已取消"))
    } else {
        Ok(())
    }
}

/// Cancel the subsequent steps if the previous step is canceled. Try to limit the range of directories that have been deleted during the cancellation process.
///
/// @author kongweiguang
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("文件操作已取消"))
    } else {
        Ok(())
    }
}

/// Generate metadata revisions. When read by the editor, SHA-256 hashes are included in the results. For lists and previews, full file hashing is not performed, saving on computational resources.
fn local_revision(metadata: &std::fs::Metadata, content: Option<&[u8]>) -> FileRevision {
    let modified = metadata.modified().ok().map(format_time);
    FileRevision {
        size: metadata.len(),
        modified,
        permissions: local_permissions(metadata),
        content_digest: content.map(sha256_hex),
    }
}

/// Converts the local metadata to a simplified format suitable for use in the UI. Windows only provides access to the writable portions of the data, without attempting to infer any information related to the Unix mode.
fn local_permissions(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        Some(if metadata.permissions().readonly() {
            0o444
        } else {
            0o666
        })
    }
}

/// Serialize the system time into Unix nanoseconds, thereby reducing discrepancies in time precision across different platforms, and avoiding confusion related to revisions.
fn format_time(value: SystemTime) -> String {
    value
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

/// Based on the type of metadata files, symbolic links are displayed separately and are not marked as directories.
fn local_entry_kind(metadata: &std::fs::Metadata) -> FileEntryKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        FileEntryKind::Symlink
    } else if file_type.is_dir() {
        FileEntryKind::Directory
    } else if file_type.is_file() {
        FileEntryKind::File
    } else {
        FileEntryKind::Other
    }
}

/// Actually hides directory entries based on the platform’s semantic projection rules. Windows attributes and point file conventions are retained, but symbolic links are not considered during the processing step.
///
/// @author kongweiguang
#[cfg(windows)]
fn local_entry_is_hidden(name: &str, metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

    is_dot_hidden_name(name) || metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

/// Unix native hidden items follow a consistent syntax for handling leading dots. The metadata parameter is used solely to ensure consistency with the Windows version of this functionality.
///
/// @author kongweiguang
#[cfg(not(windows))]
fn local_entry_is_hidden(name: &str, _metadata: &std::fs::Metadata) -> bool {
    is_dot_hidden_name(name)
}

/// Hidden items are only considered to be files or directories whose names start with a dot. Directory traversal attempts are thus prevented.
///
/// @author kongweiguang
fn is_dot_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

/// Identify the single or mixed line endings, and save the file in the style used by the editor.
fn line_ending(bytes: &[u8]) -> LineEnding {
    let crlf = bytes.windows(2).filter(|pair| *pair == b"\r\n").count();
    let lf = bytes
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        .saturating_sub(crlf);
    match (crlf > 0, lf > 0) {
        (true, true) => LineEnding::Mixed,
        (true, false) => LineEnding::Crlf,
        _ => LineEnding::Lf,
    }
}

/// Temporary files are placed in the same directory as the official target files. This ensures that any subsequent renaming operations will be performed within the same file system, maintaining atomicity of the operations.
fn temporary_sibling(path: &Path, purpose: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    path.with_file_name(format!(
        ".{file_name}.kerminal-{purpose}-{}.partial",
        Uuid::new_v4()
    ))
}

/// During recursive removal of real directories, the link structure is checked layer by layer to prevent recursive traversal of symbolic links within directories.
fn remove_directory_tree<'a>(
    path: &'a Path,
    cancellation: &'a CancellationToken,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<()>> + Send + 'a>> {
    Box::pin(async move {
        ensure_not_cancelled(cancellation)?;
        let metadata = fs::symlink_metadata(path).await.map_err(map_io_error)?;
        if local_entry_kind(&metadata) != FileEntryKind::Directory {
            return Err(AppError::conflict("递归删除期间目标目录类型已变化"));
        }
        let mut entries = fs::read_dir(path).await.map_err(map_io_error)?;
        while let Some(entry) = entries.next_entry().await.map_err(map_io_error)? {
            ensure_not_cancelled(cancellation)?;
            let child = entry.path();
            let child_metadata = fs::symlink_metadata(&child).await.map_err(map_io_error)?;
            if local_entry_kind(&child_metadata) == FileEntryKind::Directory {
                remove_directory_tree(&child, cancellation).await?;
            } else {
                ensure_not_cancelled(cancellation)?;
                fs::remove_file(&child).await.map_err(map_io_error)?;
            }
        }
        ensure_not_cancelled(cancellation)?;
        fs::remove_dir(path).await.map_err(map_io_error)
    })
}

/// The SHA-256 digest is used solely for verifying revisions/checkpoints, and does not reveal any information about the file content or credentials.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Map system errors to stable categories, and keep the original source information for internal diagnosis purposes. The text will not be displayed in its full form.
fn map_io_error(error: io::Error) -> AppError {
    match error.kind() {
        io::ErrorKind::NotFound => AppError::not_found("本机文件或目录不存在"),
        io::ErrorKind::AlreadyExists => AppError::conflict("本机目标已经存在"),
        io::ErrorKind::PermissionDenied => AppError::conflict("本机文件权限不足"),
        _ => AppError::infrastructure_with_source("本机文件操作失败", error),
    }
}

/// Delete the temporarily created files that failed to be deleted. Only record the types of errors, to prevent the log from revealing users’ paths or causing overwriting of the original cause of the failure.
///
/// @author kongweiguang
async fn cleanup_temporary(path: &Path) {
    if let Err(error) = fs::remove_file(path).await
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(error_kind = ?error.kind(), "本机临时文件清理失败");
    }
}

/// Only incomplete UTF-8 sequences at the boundary can be displayed as text previews, to prevent Chinese characters from being misinterpreted as binary data.
///
/// @author kongweiguang
fn is_binary_preview(bytes: &[u8], truncated: bool) -> bool {
    if bytes.contains(&0) {
        return true;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => false,
        Err(error) => !truncated || error.error_len().is_some(),
    }
}

#[cfg(test)]
#[path = "../tests/files/local_preview.rs"]
mod preview_tests;

//! The path bookmark stores data in a versioned JSON format. It only accepts configurations that specify the root directory; it does not attempt to determine the actual user directory itself.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{AppError, AppResult, files::FileBookmarkRepository};
use kerminal_domain::files::{BookmarkTarget, FileBookmark};
use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
    sync::Mutex,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const BOOKMARK_SCHEMA_VERSION: u32 = 1;
const BOOKMARK_LIMIT_PER_TARGET: usize = 100;
const MAX_BOOKMARK_PATH_BYTES: usize = 4_096;
const MAX_BOOKMARK_LABEL_CHARS: usize = 200;

/// The bookmark mechanism allows for the persistent reuse of old versions of schemas and target tags. The storage handle shares a write lock to avoid data loss during read operations within the process.
#[derive(Clone)]
pub struct JsonFileBookmarkRepository {
    path: Arc<PathBuf>,
    write_lock: Arc<Mutex<()>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BookmarkDocument {
    bookmarks: Vec<FileBookmark>,
    schema_version: u32,
}

impl JsonFileBookmarkRepository {
    /// Convert the workspace configuration root to a fixed data path; the test is conducted through a temporary directory isolation, without affecting real user data.
    pub fn new(config_root: impl Into<PathBuf>) -> Self {
        Self {
            path: Arc::new(config_root.into().join("data").join("sftp-bookmarks.json")),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Read and verify the entire document. Writing new data that contains errors, unknown fields, or is not compatible with future versions will cause an error.
    async fn read_document(&self, cancellation: &CancellationToken) -> AppResult<BookmarkDocument> {
        let raw = match tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("书签读取已取消")),
            result = fs::read_to_string(self.path.as_ref()) => result,
        } {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(empty_document()),
            Err(error) => return Err(map_io_error(error)),
        };
        let document: BookmarkDocument = serde_json::from_str(&raw)
            .map_err(|_| AppError::configuration_corrupt("SFTP 路径书签"))?;
        validate_document(&document)?;
        Ok(document)
    }

    /// First, encode the entire data into a temporary file in the same directory, then write the data to disk. This ensures that the data is completely replaced, avoiding any incomplete JSON files.
    async fn write_document(
        &self,
        document: &BookmarkDocument,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        validate_document(document)?;
        ensure_not_cancelled(cancellation)?;
        let mut encoded = serde_json::to_vec_pretty(document)
            .map_err(|_| AppError::infrastructure("SFTP 路径书签无法编码"))?;
        encoded.push(b'\n');
        let parent = self
            .path
            .parent()
            .ok_or_else(|| AppError::invalid("SFTP 书签文件路径无效"))?;
        fs::create_dir_all(parent).await.map_err(map_io_error)?;
        ensure_not_cancelled(cancellation)?;
        let temporary = temporary_sibling(self.path.as_ref());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(map_io_error)?;
        let write_result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            result = file.write_all(&encoded) => Some(result),
        };
        match write_result {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                drop(file);
                cleanup_temporary(&temporary).await;
                return Err(map_io_error(error));
            }
            None => {
                drop(file);
                cleanup_temporary(&temporary).await;
                return Err(AppError::cancelled("书签更新已取消"));
            }
        }
        let sync_result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            result = file.sync_all() => Some(result),
        };
        match sync_result {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                drop(file);
                cleanup_temporary(&temporary).await;
                return Err(map_io_error(error));
            }
            None => {
                drop(file);
                cleanup_temporary(&temporary).await;
                return Err(AppError::cancelled("书签更新已取消"));
            }
        }
        drop(file);
        ensure_before_commit(cancellation, &temporary).await?;
        let mode = match fs::symlink_metadata(self.path.as_ref()).await {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                cleanup_temporary(&temporary).await;
                return Err(AppError::conflict("SFTP 书签目标不是普通文件"));
            }
            Ok(_) => CommitMode::ReplaceExisting,
            Err(error) if error.kind() == io::ErrorKind::NotFound => CommitMode::CreateNew,
            Err(error) => {
                cleanup_temporary(&temporary).await;
                return Err(map_io_error(error));
            }
        };
        ensure_before_commit(cancellation, &temporary).await?;
        let source = absolute_path(&temporary).map_err(map_io_error)?;
        let destination = absolute_path(self.path.as_ref()).map_err(map_io_error)?;
        let commit =
            tokio::task::spawn_blocking(move || commit_staged_file(&source, &destination, mode))
                .await
                .map_err(|error| {
                    AppError::outcome_unknown_with_source(
                        "SFTP 书签提交任务结果未知，请重新读取确认",
                        error,
                    )
                })?;
        if let Err(error) = commit {
            cleanup_temporary(&temporary).await;
            return Err(map_commit_error(error));
        }
        Ok(())
    }
}

#[async_trait]
impl FileBookmarkRepository for JsonFileBookmarkRepository {
    /// Return to the recent favorites view of the target bookmark. Damaged data will be returned as recovery errors, rather than being represented as empty entries.
    async fn list(
        &self,
        cancellation: CancellationToken,
        target: BookmarkTarget,
    ) -> AppResult<Vec<FileBookmark>> {
        ensure_not_cancelled(&cancellation)?;
        validate_target(&target)?;
        let _guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("书签读取已取消")),
            guard = self.write_lock.lock() => guard,
        };
        let document = self.read_document(&cancellation).await?;
        let mut bookmarks = document
            .bookmarks
            .into_iter()
            .filter(|bookmark| bookmark.target == target)
            .collect::<Vec<_>>();
        sort_bookmarks(&mut bookmarks);
        Ok(bookmarks)
    }

    /// Storing or canceling a favorite is an idempotent operation; each target can have up to one hundred favorites, and the old schema fields are retained.
    async fn set(
        &self,
        cancellation: CancellationToken,
        mut bookmark: FileBookmark,
        bookmarked: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        ensure_not_cancelled(&cancellation)?;
        validate_target(&bookmark.target)?;
        bookmark.path = normalize_bookmark_path(&bookmark.target, &bookmark.path)?;
        bookmark.label = normalize_label(bookmark.label.take())?;
        let _guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("书签更新已取消")),
            guard = self.write_lock.lock() => guard,
        };
        let mut document = self.read_document(&cancellation).await?;
        let existing = document
            .bookmarks
            .iter()
            .position(|item| item.target == bookmark.target && item.path == bookmark.path);
        let changed = if bookmarked {
            if existing.is_some() {
                false
            } else {
                let target_count = document
                    .bookmarks
                    .iter()
                    .filter(|item| item.target == bookmark.target)
                    .count();
                if target_count >= BOOKMARK_LIMIT_PER_TARGET {
                    return Err(AppError::conflict("每个文件目标最多保存 100 条路径书签"));
                }
                bookmark.created_at_unix_ms = current_unix_ms();
                document.bookmarks.push(bookmark.clone());
                true
            }
        } else if let Some(index) = existing {
            document.bookmarks.remove(index);
            true
        } else {
            false
        };
        if changed {
            sort_bookmarks(&mut document.bookmarks);
            self.write_document(&document, &cancellation).await?;
        }
        let mut output = document
            .bookmarks
            .into_iter()
            .filter(|item| item.target == bookmark.target)
            .collect::<Vec<_>>();
        sort_bookmarks(&mut output);
        Ok(output)
    }
}

/// Create an empty schema document with the same root fields as the published configuration file.
fn empty_document() -> BookmarkDocument {
    BookmarkDocument {
        bookmarks: Vec::new(),
        schema_version: BOOKMARK_SCHEMA_VERSION,
    }
}

/// Verifies all versions, standard paths, stable targets, and duplicate avoidance constraints within the entire document. Data that overwrites other data after restoration is rejected.
fn validate_document(document: &BookmarkDocument) -> AppResult<()> {
    if document.schema_version != BOOKMARK_SCHEMA_VERSION {
        return Err(AppError::configuration_corrupt("SFTP 路径书签"));
    }
    let mut unique = HashSet::new();
    let mut counts = std::collections::HashMap::<BookmarkTarget, usize>::new();
    for bookmark in &document.bookmarks {
        validate_target(&bookmark.target)?;
        if bookmark.created_at_unix_ms < 0
            || normalize_bookmark_path(&bookmark.target, &bookmark.path)? != bookmark.path
        {
            return Err(AppError::configuration_corrupt("SFTP 路径书签"));
        }
        let count = counts.entry(bookmark.target.clone()).or_default();
        *count += 1;
        if *count > BOOKMARK_LIMIT_PER_TARGET
            || !unique.insert((bookmark.target.clone(), bookmark.path.clone()))
        {
            return Err(AppError::configuration_corrupt("SFTP 路径书签"));
        }
        if normalize_label(bookmark.label.clone())? != bookmark.label {
            return Err(AppError::configuration_corrupt("SFTP 路径书签"));
        }
    }
    Ok(())
}

/// The target identity should only contain a stable ID and protocol type. Characters that could be used as control characters, as well as empty values that might be misinterpreted as path segments, should be avoided.
fn validate_target(target: &BookmarkTarget) -> AppResult<()> {
    let safe_identifier = |value: &str| {
        !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
    };
    match target {
        BookmarkTarget::Local => Ok(()),
        BookmarkTarget::Remote { host_id } if safe_identifier(host_id.as_str()) => Ok(()),
        BookmarkTarget::Container {
            host_id,
            container_id,
            ..
        } if host_id
            .as_ref()
            .is_none_or(|id| safe_identifier(id.as_str()))
            && safe_identifier(container_id) =>
        {
            Ok(())
        }
        _ => Err(AppError::invalid("文件书签目标无效")),
    }
}

/// SSH and container paths follow the old version of POSIX standardization. Local paths are simply cleared of any whitespace, and any control characters are rejected.
fn normalize_bookmark_path(target: &BookmarkTarget, path: &str) -> AppResult<String> {
    if path.chars().any(char::is_control) {
        return Err(AppError::invalid("文件书签路径不能包含控制字符"));
    }
    let normalized = match target {
        BookmarkTarget::Local => path.trim().to_owned(),
        BookmarkTarget::Remote { .. } | BookmarkTarget::Container { .. } => {
            let mut value = path.trim().replace('\\', "/");
            if value.is_empty() {
                value.push('/');
            } else if !value.starts_with('/') {
                value.insert(0, '/');
            }
            while value.contains("//") {
                value = value.replace("//", "/");
            }
            if value.len() > 1 {
                value = value.trim_end_matches('/').to_owned();
            }
            value
        }
    };
    if normalized.is_empty() || normalized.len() > MAX_BOOKMARK_PATH_BYTES {
        return Err(AppError::invalid("文件书签路径长度无效"));
    }
    Ok(normalized)
}

/// The length of tags is standardized, and empty tags are treated as None. This prevents the UI input data from being saved as meaningless differences.
fn normalize_label(label: Option<String>) -> AppResult<Option<String>> {
    let Some(label) = label else { return Ok(None) };
    let label = label.trim();
    if label.chars().any(char::is_control) || label.chars().count() > MAX_BOOKMARK_LABEL_CHARS {
        return Err(AppError::invalid("文件书签名称无效"));
    }
    Ok((!label.is_empty()).then(|| label.to_owned()))
}

/// Sort the results in order of recent favorites. If two items have the same time, they will be sorted based on the standardized path.
fn sort_bookmarks(bookmarks: &mut [FileBookmark]) {
    bookmarks.sort_by(|left, right| {
        right
            .created_at_unix_ms
            .cmp(&left.created_at_unix_ms)
            .then_with(|| left.path.cmp(&right.path))
    });
}

/// Generate a Unix milliseconds timestamp. When the timestamp is set to zero due to backward adjustment, it will be rejected by the document validation mechanism due to negative values.
fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// The temporary JSON file is placed in the same directory as the target file. This avoids the need for cross-volume replacements, and ensures that renaming operations are performed efficiently.
fn temporary_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("bookmarks");
    path.with_file_name(format!(".{name}-{}.partial", Uuid::new_v4()))
}

/// Fix the relative configuration root to the current directory, ensuring that the shared submission helper receives a stable absolute path.
///
/// @author kongweiguang
fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Keep the unknown results submitted by the atom as infrastructure errors with a `source` parameter. The caller must reread the token file to obtain the correct results.
///
/// @author kongweiguang
fn map_commit_error(error: AtomicCommitError) -> AppError {
    match error {
        AtomicCommitError::NotCommitted(source) => {
            AppError::infrastructure_with_source("SFTP 书签尚未提交", source)
        }
        AtomicCommitError::CommitUnknown(source) => {
            AppError::outcome_unknown_with_source("SFTP 书签提交结果未知，请重新读取确认", source)
        }
    }
}

/// Terminate the request as early as possible during the cancelable phase of the file transaction, to avoid further reading or creation of new temporary content.
///
/// @author kongweiguang
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("书签操作已取消"))
    } else {
        Ok(())
    }
}

/// Responds to cancellations only before the atomic operation is initiated. Once the submission is transferred to the background thread, it must wait for a definite result.
///
/// @author kongweiguang
async fn ensure_before_commit(cancellation: &CancellationToken, temporary: &Path) -> AppResult<()> {
    if cancellation.is_cancelled() {
        cleanup_temporary(temporary).await;
        Err(AppError::cancelled("书签更新已取消"))
    } else {
        Ok(())
    }
}

/// When attempting to clean up temporary files, only the type of error is recorded. The original results that led to this failure remain unchanged.
///
/// @author kongweiguang
async fn cleanup_temporary(path: &Path) {
    if let Err(error) = fs::remove_file(path).await
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(error_kind = ?error.kind(), "书签临时文件清理失败");
    }
}

/// File system errors should be kept as internal issues only. Publicly reported errors should only include information related to stable security issues.
fn map_io_error(error: io::Error) -> AppError {
    match error.kind() {
        io::ErrorKind::PermissionDenied => AppError::conflict("SFTP 书签文件权限不足"),
        _ => AppError::infrastructure_with_source("SFTP 书签存储失败", error),
    }
}

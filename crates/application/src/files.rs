//! File use cases and protocol adapter ports.
//!
//! The business layer only handles saved host references and file metadata; path IO, SFTP channels, and persistence are adapted by infrastructure.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint, FileEntry,
    FilePreview, TextDocument, WriteTextRequest, WriteTextResult, WriteTextStrategy,
};
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};

pub mod clipboard_download;
pub mod drag_manifest;
pub mod drag_out;
pub mod editor;

/// Text reading and editing share domain-layer budgets, preventing multiple entry points from drifting into different limits.
pub const MAX_TEXT_FILE_READ_BYTES: usize = kerminal_domain::files::editor::MAX_EDITOR_BYTES;

/// Previews independently bound memory usage; content exceeding it is marked truncated by the adapter and never enters the editor.
pub const MAX_FILE_PREVIEW_BYTES: usize = 8 * 1024 * 1024;

/// File adapters pick the protocol implementation by target; containers, SFTP, and the local filesystem share the same use-case contract.
#[async_trait]
pub trait FileAccessProvider: Send + Sync + 'static {
    /// Whether an adapter can operate on a target, avoiding protocol-string branches scattered across the service layer.
    fn supports(&self, endpoint: &FileEndpoint) -> bool;

    /// Drag-out staging directories are owned by the local adapter; other protocols refuse by default to avoid mis-providing host paths.
    ///
    /// @author kongweiguang
    async fn create_drag_staging(&self) -> AppResult<Arc<dyn drag_out::DragStaging>> {
        Err(AppError::unsupported("当前文件适配器不支持拖出暂存"))
    }

    /// List one level of directory contents; recursive loading is initiated explicitly by the caller to bound network and UI work.
    async fn list_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing>;

    /// Read a byte-bounded preview, returning binary and truncation information so the UI can decide on read-only display.
    async fn preview_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<FilePreview>;

    /// Read editable text with its open-time revision; implementations must reject over-limit or undecodable edit content.
    async fn read_text_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<TextDocument>;

    /// Write a new version after comparing revisions; overwrite conflicts must be explicitly authorized by user request.
    async fn write_text_file(
        &self,
        cancellation: CancellationToken,
        request: WriteTextRequest,
    ) -> AppResult<WriteTextResult>;

    /// Create a single directory level, returning an explicit conflict when it already exists instead of faking success.
    async fn create_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<()>;

    /// Rename within the same filesystem; cross-connection moves belong to the transfer use case.
    async fn rename(
        &self,
        cancellation: CancellationToken,
        source: FileEndpoint,
        destination: FileEndpoint,
    ) -> AppResult<()>;

    /// Set permission bits; the caller must strip high bits unsupported by the protocol before passing them in.
    async fn chmod(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        mode: u32,
    ) -> AppResult<()>;

    /// Delete one file or directory; directory implementations must not follow symlinks recursively into paths outside the tree.
    async fn delete(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        kind: DeleteTargetKind,
    ) -> AppResult<()>;
}

/// Bookmark storage is isolated separately, so atomic file transactions can save user paths without polluting file operation adapters.
#[async_trait]
pub trait FileBookmarkRepository: Send + Sync + 'static {
    /// Return path bookmarks for the given target; load failures must be visible and must not degrade into an empty list.
    async fn list(
        &self,
        cancellation: CancellationToken,
        target: BookmarkTarget,
    ) -> AppResult<Vec<FileBookmark>>;

    /// Set favorite state; repeated submissions of the same state must be idempotent.
    async fn set(
        &self,
        cancellation: CancellationToken,
        bookmark: FileBookmark,
        bookmarked: bool,
    ) -> AppResult<Vec<FileBookmark>>;
}

/// Cloneable file service handles hold only application ports; UI and MCP never depend on protocol implementations directly.
#[derive(Clone)]
pub struct FileService {
    providers: Arc<[Arc<dyn FileAccessProvider>]>,
    bookmarks: Arc<dyn FileBookmarkRepository>,
}

impl FileService {
    /// Assemble a deterministic set of file adapters; empty sets are rejected so the UI never shows a permanently failing fake capability.
    pub fn new(
        providers: Vec<Arc<dyn FileAccessProvider>>,
        bookmarks: Arc<dyn FileBookmarkRepository>,
    ) -> AppResult<Self> {
        if providers.is_empty() {
            return Err(AppError::unsupported("没有注册文件系统适配器"));
        }
        Ok(Self {
            providers: providers.into(),
            bookmarks,
        })
    }

    /// Execute one file use case through the unique matching adapter; overlapping registrations surface explicitly as assembly errors.
    fn provider_for(&self, endpoint: &FileEndpoint) -> AppResult<Arc<dyn FileAccessProvider>> {
        let mut matched = self
            .providers
            .iter()
            .filter(|provider| provider.supports(endpoint));
        let provider = matched
            .next()
            .cloned()
            .ok_or_else(|| AppError::unsupported("当前文件目标没有可用适配器"))?;
        if matched.next().is_some() {
            return Err(AppError::infrastructure("文件目标匹配到多个适配器"));
        }
        Ok(provider)
    }

    /// Isolated staging is created only by the local adapter; callers never touch disk directly or infer directory ownership.
    ///
    /// @author kongweiguang
    pub async fn create_drag_staging(&self) -> AppResult<Arc<dyn drag_out::DragStaging>> {
        self.provider_for(&FileEndpoint::Local {
            path: PathBuf::from("."),
        })?
        .create_drag_staging()
        .await
    }

    /// Return one level of the given path's directory contents, so the UI never recursively scans large remote directories.
    pub async fn list_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        ensure_not_cancelled(&cancellation)?;
        self.provider_for(&endpoint)?
            .list_directory(cancellation, endpoint)
            .await
    }

    /// Check the upload source type through the same symlink_metadata directory projection the local adapter uses, keeping the UI off the disk.
    ///
    /// @author kongweiguang
    pub async fn inspect_local_transfer_source(
        &self,
        cancellation: CancellationToken,
        path: PathBuf,
    ) -> AppResult<FileEntry> {
        ensure_not_cancelled(&cancellation)?;
        let endpoint = FileEndpoint::Local { path: path.clone() };
        let parent = path
            .parent()
            .ok_or_else(|| AppError::invalid("上传源必须是具体的本机目录项"))?;
        let parent_endpoint = FileEndpoint::Local {
            path: parent.to_path_buf(),
        };
        let provider = self.provider_for(&parent_endpoint)?;
        if !provider.supports(&endpoint) {
            return Err(AppError::unsupported("本机文件适配器不支持该上传源"));
        }
        let listing = provider
            .list_directory(cancellation, parent_endpoint)
            .await?;
        listing
            .entries
            .into_iter()
            .find(|entry| entry.endpoint == endpoint)
            .ok_or_else(|| AppError::not_found("本机上传源已不存在或无法枚举"))
    }

    /// Read length-bounded previews; the caller must clamp the user-configured maximum size within the server-side policy limit.
    pub async fn preview_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<FilePreview> {
        ensure_not_cancelled(&cancellation)?;
        if max_bytes == 0 {
            return Err(AppError::invalid("预览字节上限必须大于零"));
        }
        self.provider_for(&endpoint)?
            .preview_file(
                cancellation,
                endpoint,
                max_bytes.min(MAX_FILE_PREVIEW_BYTES),
            )
            .await
    }

    /// Read text revision for the editor; over-limit content yields a truncated read-only document or a rejection from the adapter.
    pub async fn read_text_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<TextDocument> {
        ensure_not_cancelled(&cancellation)?;
        if max_bytes == 0 {
            return Err(AppError::invalid("文本读取字节上限必须大于零"));
        }
        self.provider_for(&endpoint)?
            .read_text_file(
                cancellation,
                endpoint,
                max_bytes.min(MAX_TEXT_FILE_READ_BYTES),
            )
            .await
    }

    /// Text saving accepts only explicit revision, create-new, or user-authorized overwrite policies, rejecting implicit read-modify-write.
    pub async fn write_text_file(
        &self,
        cancellation: CancellationToken,
        request: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        ensure_not_cancelled(&cancellation)?;
        validate_write_text_request(&request)?;
        self.provider_for(&request.endpoint)?
            .write_text_file(cancellation, request)
            .await
    }

    /// Directory creation distinguishes already-exists, permission errors, and genuine creation results via the adapter.
    pub async fn create_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        self.provider_for(&endpoint)?
            .create_directory(cancellation, endpoint)
            .await
    }

    /// Rename executes only through the single adapter supporting both endpoints; cross-host operations must not degrade into pseudo-moves.
    pub async fn rename(
        &self,
        cancellation: CancellationToken,
        source: FileEndpoint,
        destination: FileEndpoint,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        if !source.same_filesystem(&destination) {
            return Err(AppError::unsupported("重命名源和目标必须位于同一文件系统"));
        }
        let provider = self.provider_for(&source)?;
        if !provider.supports(&destination) {
            return Err(AppError::unsupported("重命名目标必须位于同一文件系统"));
        }
        provider.rename(cancellation, source, destination).await
    }

    /// Permission bits are limited to the Unix file permission range, so UI text is never written as arbitrary attributes.
    pub async fn chmod(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        mode: u32,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        if mode > 0o7777 {
            return Err(AppError::invalid("文件权限超出支持范围"));
        }
        self.provider_for(&endpoint)?
            .chmod(cancellation, endpoint, mode)
            .await
    }

    /// Delete actions must carry the target type; adapters use it to reject dangerous recursive/non-recursive mixing.
    pub async fn delete(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        kind: DeleteTargetKind,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        self.provider_for(&endpoint)?
            .delete(cancellation, endpoint, kind)
            .await
    }

    /// Read bookmarks isolated per target; empty targets must not mix with path favorites of other hosts.
    pub async fn list_bookmarks(
        &self,
        cancellation: CancellationToken,
        target: BookmarkTarget,
    ) -> AppResult<Vec<FileBookmark>> {
        ensure_not_cancelled(&cancellation)?;
        self.bookmarks.list(cancellation, target).await
    }

    /// Bookmark setting is explicit state assignment; repeated favorite/unfavorite operations never create duplicate records.
    pub async fn set_bookmark(
        &self,
        cancellation: CancellationToken,
        bookmark: FileBookmark,
        bookmarked: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        ensure_not_cancelled(&cancellation)?;
        self.bookmarks.set(cancellation, bookmark, bookmarked).await
    }
}

/// Reject revoked requests as early as possible at the application boundary; the adapter then handles safe finalization of its channel and commit phase.
///
/// @author kongweiguang
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("文件操作已取消"))
    } else {
        Ok(())
    }
}

/// Centrally validate text write intents so MCP, UI, and other application entries share the same concurrency semantics.
///
/// @author kongweiguang
fn validate_write_text_request(request: &WriteTextRequest) -> AppResult<()> {
    if request.content.len() > MAX_TEXT_FILE_READ_BYTES {
        return Err(AppError::invalid("文本内容超过 10 MiB 编辑上限"));
    }
    match &request.strategy {
        WriteTextStrategy::CompareRevision(revision)
            if revision.content_digest.as_ref().is_some_and(|digest| {
                digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) =>
        {
            Err(AppError::invalid("文本 revision 摘要无效"))
        }
        _ => Ok(()),
    }
}

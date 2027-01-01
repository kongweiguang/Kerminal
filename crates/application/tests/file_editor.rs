//! Testing the end-to-end contract between the file editing application and existing file ports.
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    files::editor::FileEditorService,
    files::{FileAccessProvider, FileBookmarkRepository, FileService},
};
use kerminal_domain::files::editor::{EditorPhase, EditorTransitionError, SaveResolution};
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint, FilePreview,
    FileRevision, LineEnding, TextDocument, WriteTextRequest, WriteTextResult, WriteTextStrategy,
};
use tokio_util::sync::CancellationToken;

/// It only supports the application of write policies submitted through the memory file port records of local endpoints.
struct MemoryFileProvider {
    endpoint: FileEndpoint,
    state: Mutex<MemoryFileState>,
}

/// The memory file stores the text, revisions, and the most recent write policy for each contract assertion.
struct MemoryFileState {
    content: String,
    revision: FileRevision,
    version: u64,
    read_count: usize,
    write_count: usize,
    unknown_after_next_write: bool,
    last_strategy: Option<WriteTextStrategy>,
}

impl MemoryFileProvider {
    /// Create folders that do not touch the disk. The “revision” parameter can be explicitly adjusted during testing to simulate concurrent modifications.
    fn new(content: &str) -> Self {
        Self {
            endpoint: local_endpoint(),
            state: Mutex::new(MemoryFileState {
                content: content.to_owned(),
                revision: revision(content, 1),
                version: 1,
                read_count: 0,
                write_count: 0,
                unknown_after_next_write: false,
                last_strategy: None,
            }),
        }
    }

    /// Simulate another process updating the same path before saving in the editor. This allows us to keep this change as a reference point for potential conflicts.
    fn external_write(&self, content: &str) {
        let mut state = self.state.lock().expect("memory file mutex is available");
        state.content = content.to_owned();
        state.version += 1;
        state.revision = revision(content, state.version);
    }

    /// Read the final state of the memory port, and verify that the file is actually written rather than just creating commands.
    fn snapshot(&self) -> (String, FileRevision, Option<WriteTextStrategy>) {
        let state = self.state.lock().expect("memory file mutex is available");
        (
            state.content.clone(),
            state.revision.clone(),
            state.last_strategy.clone(),
        )
    }

    /// Return the number of times the actual FileService calls for reading, ensuring that the pre-cancel request does not reach the adapter.
    fn read_count(&self) -> usize {
        self.state
            .lock()
            .expect("memory file mutex is available")
            .read_count
    }

    /// The next write operation will be performed by actually submitting the data first, followed by reporting any unknown results. This simulates a situation where the remote confirmation response is lost.
    fn mark_next_write_unknown(&self) {
        self.state
            .lock()
            .expect("memory file mutex is available")
            .unknown_after_next_write = true;
    }

    /// Return the number of write calls. Ensure that unknown results do not trigger implicit retries at the application level.
    fn write_count(&self) -> usize {
        self.state
            .lock()
            .expect("memory file mutex is available")
            .write_count
    }
}

#[async_trait]
impl FileAccessProvider for MemoryFileProvider {
    /// Only accepts requests from stable local endpoints within this test domain. This prevents incorrect processing of requests from other protocol types.
    fn supports(&self, endpoint: &FileEndpoint) -> bool {
        endpoint == &self.endpoint
    }

    /// Directory operations do not belong to contract editing. Explicit returns are not supported to avoid constructing irrelevant directory data.
    async fn list_directory(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        Err(AppError::unsupported("测试文件端口不支持目录列表"))
    }

    /// The preview operation does not belong to contract editing. Explicit returns are not supported to maintain the simplicity of the fixture responsibilities.
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("测试文件端口不支持预览"))
    }

    /// Return the text document with the current revision, for the real FileEditorService to establish domain sessions.
    async fn read_text_file(
        &self,
        _: CancellationToken,
        endpoint: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        let mut state = self.state.lock().expect("memory file mutex is available");
        state.read_count += 1;
        Ok(TextDocument {
            endpoint,
            content: state.content.clone(),
            line_ending: detected_line_ending(&state.content),
            revision: state.revision.clone(),
            readonly: false,
            truncated: false,
        })
    }

    /// Execute the revision comparison or clearly overwrite the existing version, and return a new revision for further integration into the domain baseline.
    async fn write_text_file(
        &self,
        _: CancellationToken,
        request: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        let mut state = self.state.lock().expect("memory file mutex is available");
        match &request.strategy {
            WriteTextStrategy::CompareRevision(expected) if expected != &state.revision => {
                return Err(AppError::conflict("文本 revision 已变化"));
            }
            WriteTextStrategy::CreateNew => {
                return Err(AppError::unsupported("测试文件已存在"));
            }
            _ => {}
        }

        state.content = request.content;
        state.version += 1;
        state.revision = revision(&state.content, state.version);
        state.write_count += 1;
        state.last_strategy = Some(request.strategy);
        let result = WriteTextResult {
            bytes_written: state.content.len() as u64,
            revision: state.revision.clone(),
        };
        if std::mem::take(&mut state.unknown_after_next_write) {
            return Err(AppError::outcome_unknown(
                "保存结果暂时无法确认，请重新读取文件",
            ));
        }
        Ok(result)
    }

    /// Creating directories is not within the capabilities of the text editing interface.
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("测试文件端口不支持创建目录"))
    }

    /// Rename is not a feature available within the text editing interface.
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("测试文件端口不支持重命名"))
    }

    /// Permission modification is not within the capabilities of the text editing interface.
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("测试文件端口不支持权限修改"))
    }

    /// Deleting items that do not belong to the text editing category is not supported.
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("测试文件端口不支持删除"))
    }
}

/// The bookmark ports are not used in the testing of these files. Returning an empty collection only satisfies the requirements of the FileService contract.
struct EmptyBookmarkRepository;

#[async_trait]
impl FileBookmarkRepository for EmptyBookmarkRepository {
    /// Returning an empty bookmark ensures that the editing process does not implicitly rely on path-based favorites.
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }

    /// If no bookmark data is created, the use case should not call this port during editing.
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }
}

/// Assemble the existing FileService and editing use cases, ensuring that the integration path does not bypass the official ports.
fn editor_service(provider: Arc<MemoryFileProvider>) -> FileEditorService {
    let provider_port: Arc<dyn FileAccessProvider> = provider;
    let files = FileService::new(vec![provider_port], Arc::new(EmptyBookmarkRepository))
        .expect("memory provider is registered");
    FileEditorService::new(files)
}

/// Return to the fixed local file identity. It is recommended to avoid accessing this path through the test port.
fn local_endpoint() -> FileEndpoint {
    FileEndpoint::Local {
        path: PathBuf::from("editor-flow-contract.txt"),
    }
}

/// Generate a revision digest that can be accepted by FileService for each simulated file.
fn revision(content: &str, version: u64) -> FileRevision {
    FileRevision {
        size: content.len() as u64,
        modified: Some(format!("revision-{version}")),
        permissions: Some(0o644),
        content_digest: Some(format!("{version:064x}")),
    }
}

/// Derive the lines at the end of the fixture text from the main text, so that the application contract testing can simulate real file adapters.
fn detected_line_ending(content: &str) -> LineEnding {
    let crlf_count = content.matches("\r\n").count();
    let newline_count = content.matches('\n').count();
    let lf_count = newline_count.saturating_sub(crlf_count);
    match (crlf_count > 0, lf_count > 0) {
        (true, true) => LineEnding::Mixed,
        (true, false) => LineEnding::Crlf,
        _ => LineEnding::Lf,
    }
}

/// It has been successfully tested for editing, saving revisions, and concurrent modifications from external sources through FileService. However, such operations require explicit overwriting of existing data.
#[tokio::test]
async fn open_save_conflict_and_explicit_overwrite_use_file_service() {
    let provider = Arc::new(MemoryFileProvider::new("before"));
    let service = editor_service(Arc::clone(&provider));
    let endpoint = local_endpoint();
    let mut session = service
        .open(endpoint, CancellationToken::new())
        .await
        .expect("file should open");

    let save = session
        .begin_save("mine", SaveResolution::CompareRevision)
        .expect("dirty content should create a compare-revision write");
    let result = service
        .save(save, CancellationToken::new())
        .await
        .expect("first save should succeed");
    session
        .save_succeeded(result)
        .expect("successful adapter result should advance the session");
    assert_eq!(session.phase(), EditorPhase::Ready);
    assert!(!session.is_dirty("mine"));
    assert_eq!(provider.snapshot().0, "mine");
    assert_eq!(
        provider.snapshot().2,
        Some(WriteTextStrategy::CompareRevision(revision("before", 1)))
    );

    let mut conflicted = service
        .open(local_endpoint(), CancellationToken::new())
        .await
        .expect("updated file should reopen");
    provider.external_write("theirs");
    let save = conflicted
        .begin_save("mine again", SaveResolution::CompareRevision)
        .expect("local edits should begin a guarded save");
    let error = service
        .save(save, CancellationToken::new())
        .await
        .expect_err("stale revision must not overwrite the external change");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    conflicted
        .save_failed(true)
        .expect("conflict should be reflected in the aggregate");
    assert_eq!(conflicted.phase(), EditorPhase::Conflict);
    assert_eq!(provider.snapshot().0, "theirs");
    assert_eq!(
        conflicted.begin_save("mine again", SaveResolution::CompareRevision),
        Err(EditorTransitionError::ConflictResolutionRequired)
    );

    let overwrite = conflicted
        .begin_save("mine again", SaveResolution::OverwriteAfterConflict)
        .expect("explicit conflict resolution should produce overwrite intent");
    let result = service
        .save(overwrite, CancellationToken::new())
        .await
        .expect("explicit overwrite should succeed");
    conflicted
        .save_succeeded(result)
        .expect("overwrite result should advance the baseline");
    assert_eq!(provider.snapshot().0, "mine again");
    assert_eq!(
        provider.snapshot().2,
        Some(WriteTextStrategy::ExplicitOverwrite)
    );
}

/// Pass through the transformed text of the application service, ensuring that CRLF and UTF-8 BOM are properly written to the actual output port.
#[tokio::test]
async fn file_editor_service_preserves_crlf_and_bom_when_saving() {
    let initial = "\u{feff}first\r\nsecond";
    let edited = "\u{feff}first\r\nsecond\nthird";
    let provider = Arc::new(MemoryFileProvider::new(initial));
    let service = editor_service(Arc::clone(&provider));
    let mut session = service
        .open(local_endpoint(), CancellationToken::new())
        .await
        .expect("UTF-8 with a BOM should open as a valid text document");
    let command = session
        .begin_save(edited, SaveResolution::CompareRevision)
        .expect("edited text should produce a revision-checked command");

    assert_eq!(command.content, "\u{feff}first\r\nsecond\r\nthird");
    let result = service
        .save(command, CancellationToken::new())
        .await
        .expect("the file service should receive the fully serialized text");
    session
        .save_succeeded(result)
        .expect("confirmed write should rebase the editor snapshot");

    assert_eq!(provider.snapshot().0, "\u{feff}first\r\nsecond\r\nthird");
    assert_eq!(
        detected_line_ending(&provider.snapshot().0),
        LineEnding::Crlf
    );
    assert!(!session.is_dirty(edited));
}

/// Canceled reads will not trigger the adapter, allowing for safe cleanup of asynchronously opened tasks when the application is closed.
#[tokio::test]
async fn cancelled_open_returns_cancelled_error() {
    let provider = Arc::new(MemoryFileProvider::new("content"));
    let service = editor_service(Arc::clone(&provider));
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let result = service.open(local_endpoint(), cancellation).await;

    assert_eq!(
        result
            .expect_err("cancelled read should not open a document")
            .public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    assert_eq!(provider.read_count(), 0);
}

/// The results of unknown submissions must be retrieved explicitly. Editing services should not attempt to retry the operation, as this could lead to duplicate writes.
#[tokio::test]
async fn unknown_save_result_requires_readback_and_is_not_retried() {
    let provider = Arc::new(MemoryFileProvider::new("before"));
    let service = editor_service(Arc::clone(&provider));
    provider.mark_next_write_unknown();
    let mut session = service
        .open(local_endpoint(), CancellationToken::new())
        .await
        .expect("file should open");
    let command = session
        .begin_save("committed but unconfirmed", SaveResolution::CompareRevision)
        .expect("dirty content should begin a guarded save");

    let error = service
        .save(command, CancellationToken::new())
        .await
        .expect_err("the simulated lost confirmation must remain unknown");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    assert_eq!(provider.write_count(), 1);
    assert_eq!(provider.snapshot().0, "committed but unconfirmed");

    let readback = service
        .open(local_endpoint(), CancellationToken::new())
        .await
        .expect("the user-requested readback should reveal the committed text");
    assert_eq!(readback.saved_content(), "committed but unconfirmed");
    assert_eq!(provider.write_count(), 1);
}

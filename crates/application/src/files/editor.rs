//! File editing use cases reuse the generic FileService; domain sessions uniformly constrain read budgets, revisions, and line-ending serialization.
//!
//! @author kongweiguang

use kerminal_domain::files::editor::{EditorSaveCommand, FileEditorSession};
use kerminal_domain::files::{FileEndpoint, WriteTextResult};
use tokio_util::sync::CancellationToken;

use super::{FileService, MAX_TEXT_FILE_READ_BYTES};
use crate::AppResult;

/// The file editing workflow only orchestrates existing file ports; it does not reimplement local, SFTP, or container I/O.
#[derive(Clone)]
pub struct FileEditorService {
    files: FileService,
}

impl FileEditorService {
    /// Inject the single file use-case service so the desktop UI does not depend on infrastructure adapters.
    pub fn new(files: FileService) -> Self {
        Self { files }
    }

    /// Read text with the frozen 10 MiB editing limit, passing the task cancellation token to the single file port.
    pub async fn open(
        &self,
        endpoint: FileEndpoint,
        cancellation: CancellationToken,
    ) -> AppResult<FileEditorSession> {
        let document = self
            .files
            .read_text_file(cancellation, endpoint, MAX_TEXT_FILE_READ_BYTES)
            .await?;
        Ok(FileEditorSession::open(document))
    }

    /// Pass through the domain-encoded body and cancellation token; BOM or line endings are not rewritten again in the application layer.
    pub async fn save(
        &self,
        command: EditorSaveCommand,
        cancellation: CancellationToken,
    ) -> AppResult<WriteTextResult> {
        self.files
            .write_text_file(
                cancellation,
                kerminal_domain::files::WriteTextRequest {
                    endpoint: command.endpoint,
                    content: command.content,
                    strategy: command.strategy,
                },
            )
            .await
    }
}

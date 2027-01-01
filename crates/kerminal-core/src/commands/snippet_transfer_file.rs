//! Limited access to user-specific JSON files, along with the ability to export data in atomic units.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::{AppError, AppResult, MAX_SNIPPET_TRANSFER_BYTES};

/// The export process is done in a persistent manner, so that the UI can accurately determine whether there is any confirmation required after the data is submitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnippetTransferFileConfirmation {
    AtomicCommit,
    ReadBackConfirmed,
}

/// Only the security digest is returned. The actual content of the fragment is not copied into any files or logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnippetTransferFileWriteReceipt {
    pub bytes_written: usize,
    pub confirmation: SnippetTransferFileConfirmation,
}

/// The file port only supports those import/export paths that have been explicitly selected by the user through the system selector.
#[async_trait]
pub trait SnippetTransferFilePort: Send + Sync + 'static {
    /// Bound read UTF-8 text; structural verification is still the responsibility of the existing segment import use cases.
    async fn read_import_file(
        &self,
        path: PathBuf,
        max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<String>;

    /// Atomic writes are directed to the export document. Unknown submissions must be read back for confirmation before they can be replayed in the adapter.
    async fn write_export_file(
        &self,
        path: PathBuf,
        source: String,
        max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<SnippetTransferFileWriteReceipt>;
}

/// The path returned by the system file selector is passed to the application use case. The UI does not read from or write to the files directly.
#[derive(Clone)]
pub struct SnippetTransferFileService {
    port: Arc<dyn SnippetTransferFilePort>,
}

impl SnippetTransferFileService {
    /// Inject the file ports created by the desktop combination root, ensuring that the UI shares the same size and acknowledgment contract with the application.
    pub fn new(port: Arc<dyn SnippetTransferFilePort>) -> Self {
        Self { port }
    }

    /// Read a file selected through the system dialog box, and perform operations within the 32 MiB limit again at the application boundary.
    pub async fn read_import_file(
        &self,
        path: PathBuf,
        cancellation: CancellationToken,
    ) -> AppResult<String> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("片段导入文件读取已取消"));
        }
        if path.as_os_str().is_empty() {
            return Err(AppError::invalid("片段导入文件路径无效"));
        }

        let source = self
            .port
            .read_import_file(path, MAX_SNIPPET_TRANSFER_BYTES, cancellation)
            .await?;
        if source.len() > MAX_SNIPPET_TRANSFER_BYTES {
            return Err(AppError::invalid("片段导入文件超过 32 MiB 限制"));
        }
        Ok(source)
    }

    /// The atomic export method generates bounded JSON data. When the submission result is unknown, only the unknown status is returned. No automatic overwriting or retrying occurs.
    pub async fn write_export_file(
        &self,
        path: PathBuf,
        source: String,
        cancellation: CancellationToken,
    ) -> AppResult<SnippetTransferFileWriteReceipt> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("片段导出文件写入已取消"));
        }
        if path.as_os_str().is_empty() {
            return Err(AppError::invalid("片段导出文件路径无效"));
        }
        if source.len() > MAX_SNIPPET_TRANSFER_BYTES {
            return Err(AppError::invalid("片段导出文件超过 32 MiB 限制"));
        }

        self.port
            .write_export_file(path, source, MAX_SNIPPET_TRANSFER_BYTES, cancellation)
            .await
    }
}

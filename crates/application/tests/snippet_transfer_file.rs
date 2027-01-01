//! Test the size of use cases for fragment transmission files, as well as the cancel and receipt contracts.
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    commands::{
        SnippetTransferFileConfirmation, SnippetTransferFilePort, SnippetTransferFileService,
        SnippetTransferFileWriteReceipt,
    },
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct FakeTransferFilePort {
    read_source: Mutex<String>,
    read_calls: Mutex<usize>,
    write_calls: Mutex<usize>,
}

#[async_trait]
impl SnippetTransferFilePort for FakeTransferFilePort {
    /// Simulate controlled UTF-8 file reading, and record whether the service’s cancel gate is crossed.
    async fn read_import_file(
        &self,
        _path: PathBuf,
        _max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<String> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("测试导入已取消"));
        }
        *self.read_calls.lock().expect("read calls mutex") += 1;
        Ok(self.read_source.lock().expect("source mutex").clone())
    }

    /// Simulated export of confirmation receipts is performed to verify that the application layer returns the underlying confirmation types as expected.
    async fn write_export_file(
        &self,
        _path: PathBuf,
        source: String,
        _max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<SnippetTransferFileWriteReceipt> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("测试导出已取消"));
        }
        *self.write_calls.lock().expect("write calls mutex") += 1;
        Ok(SnippetTransferFileWriteReceipt {
            bytes_written: source.len(),
            confirmation: SnippetTransferFileConfirmation::ReadBackConfirmed,
        })
    }
}

/// The text returned by the service detection port indicates excessive thresholds. It’s important to avoid relying solely on protections provided by a single infrastructure.
#[tokio::test]
async fn rejects_oversized_import_after_port_read() {
    let port = Arc::new(FakeTransferFilePort::default());
    *port.read_source.lock().expect("source mutex") =
        "x".repeat(kerminal_application::commands::MAX_SNIPPET_TRANSFER_BYTES + 1);
    let service = SnippetTransferFileService::new(port.clone());

    let result = service
        .read_import_file(PathBuf::from("selected.json"), CancellationToken::new())
        .await;

    assert!(result.is_err());
    assert_eq!(*port.read_calls.lock().expect("read calls mutex"), 1);
}

/// The attempt to export data beyond the allowed limit failed before the file was called. This prevents the UI or alternative adapters from exceeding the overall budget.
#[tokio::test]
async fn rejects_oversized_export_before_port_call() {
    let port = Arc::new(FakeTransferFilePort::default());
    let service = SnippetTransferFileService::new(port.clone());

    let result = service
        .write_export_file(
            PathBuf::from("selected.json"),
            "x".repeat(kerminal_application::commands::MAX_SNIPPET_TRANSFER_BYTES + 1),
            CancellationToken::new(),
        )
        .await;

    assert!(result.is_err());
    assert_eq!(*port.write_calls.lock().expect("write calls mutex"), 0);
}

/// The canceled read and write operations will not be sent to the file port. The application executor can safely retain the background tasks for cleanup.
#[tokio::test]
async fn cancellation_is_checked_before_file_io() {
    let port = Arc::new(FakeTransferFilePort::default());
    let service = SnippetTransferFileService::new(port.clone());
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    assert!(
        service
            .read_import_file(PathBuf::from("selected.json"), cancellation.clone())
            .await
            .is_err()
    );
    assert!(
        service
            .write_export_file(
                PathBuf::from("selected.json"),
                "{}".to_owned(),
                cancellation,
            )
            .await
            .is_err()
    );
    assert_eq!(*port.read_calls.lock().expect("read calls mutex"), 0);
    assert_eq!(*port.write_calls.lock().expect("write calls mutex"), 0);
}

/// The “read-back confirmation type” is returned as is via the file port, allowing the interface to distinguish between normal submissions and cases where an unknown result occurs.
#[tokio::test]
async fn preserves_readback_confirmation_receipt() {
    let port = Arc::new(FakeTransferFilePort::default());
    let service = SnippetTransferFileService::new(port);

    let result = service
        .write_export_file(
            PathBuf::from("selected.json"),
            "{}".to_owned(),
            CancellationToken::new(),
        )
        .await
        .expect("export receipt");

    assert_eq!(result.bytes_written, 2);
    assert_eq!(
        result.confirmation,
        SnippetTransferFileConfirmation::ReadBackConfirmed
    );
}

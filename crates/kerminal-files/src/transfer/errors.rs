//! SFTP transmission error classification, cleanup status packaging, endpoint metadata mapping, and general asynchronous cancellation support.
//!
//! @author kongweiguang

use std::{future::Future, io, sync::Arc};

use kerminal_application::{
    AppError, PublicErrorCode,
    transfers::{
        TransferCheckpoint, TransferCleanupState, TransferExecutionError, TransferExecutionFailure,
        TransferExecutionResult,
    },
};
use kerminal_domain::files::{FileEndpoint, FileEntryKind, TransferFailureKind};
use kerminal_storage::storage::AtomicCommitError;
use russh_sftp::{client::error::Error as SftpError, protocol::FileType};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{
    endpoint_session::{CommitFailure, EndpointSession},
    staging::{SftpTransferCleanup, StagingCleanupTracker},
};

/// Compare with blocking I/O performance and prioritize observing cancellations; returning None indicates that the underlying operation’s future has been immediately discarded.
///
/// @author kongweiguang
pub(super) async fn await_unless_cancelled<T>(
    cancellation: &CancellationToken,
    operation: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        result = operation => Some(result),
    }
}

/// A truly retryable cleanup operation is only initiated when the failed endpoint still holds the remote route.
pub(super) fn pending_cleanup_for_sessions(
    sessions: &[&EndpointSession],
) -> Option<TransferCleanupState> {
    let retained = sessions
        .iter()
        .filter(|session| session.has_remote_resources())
        .map(|session| (*session).clone())
        .collect::<Vec<_>>();
    (!retained.is_empty()).then(|| {
        TransferCleanupState::pending(Arc::new(SftpTransferCleanup {
            sessions: retained,
            staging: StagingCleanupTracker::default(),
        }))
    })
}

/// Only valid breakpoints will be retained. Any incomplete or unknown data entries will be ignored. Normal failures will still be handled by the owner for safe cleanup.
pub(super) fn preserve_staging_for_outcome(
    staging: &StagingCleanupTracker,
    outcome: &Result<TransferExecutionResult, TransferExecutionError>,
) {
    match outcome {
        Ok(_) => {}
        Err(TransferExecutionError::Cancelled {
            checkpoint: Some(checkpoint),
            ..
        }) => staging.preserve_checkpoint(checkpoint),
        Err(TransferExecutionError::Cancelled {
            checkpoint: None, ..
        }) => {}
        Err(TransferExecutionError::Failed(failure))
            if failure.kind() == TransferFailureKind::CommitUnknown =>
        {
            staging.preserve_all();
        }
        Err(TransferExecutionError::Failed(failure)) if failure.resumable() => {
            if let Some(checkpoint) = failure.checkpoint() {
                staging.preserve_checkpoint(checkpoint);
            }
        }
        Err(TransferExecutionError::Failed(_)) => {}
    }
}

/// Retain the original reasons for failure and recovery strategies; cancel the retention of the owner and original trusted breakpoints when cleanup is not completed.
///
/// @author kongweiguang
pub(super) fn with_pending_cleanup(
    error: TransferExecutionError,
    cleanup: TransferCleanupState,
) -> TransferExecutionError {
    let failure = match error {
        TransferExecutionError::Failed(failure) => TransferExecutionFailure::new(
            failure.kind(),
            failure.retryable(),
            failure.resumable(),
            failure.checkpoint().cloned(),
            failure.actual_destination().cloned(),
            cleanup,
        )
        .with_safe_message(failure.safe_message()),
        TransferExecutionError::Cancelled {
            checkpoint,
            actual_destination,
        } => {
            let resumable = checkpoint.is_some();
            TransferExecutionFailure::new(
                TransferFailureKind::Internal,
                true,
                resumable,
                checkpoint,
                actual_destination,
                cleanup,
            )
            .with_safe_message("传输已取消")
        }
    };
    TransferExecutionError::Failed(failure)
}

/// File conflicts are handled using a stable and portable classification system. When network failures occur and reliable breakpoints can be established, the operation can be retried. However, when unknown issues arise, no retries are allowed.
pub(super) fn transfer_error(
    error: AppError,
    checkpoint: Option<TransferCheckpoint>,
    actual_destination: Option<FileEndpoint>,
) -> TransferExecutionError {
    if error.public_code() == PublicErrorCode::Cancelled {
        return cancelled(checkpoint, actual_destination);
    }
    let safe_message = error.public_message();
    let kind = match error.public_code() {
        PublicErrorCode::Conflict => TransferFailureKind::Conflict,
        PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
            TransferFailureKind::Unsupported
        }
        PublicErrorCode::Invalid | PublicErrorCode::NotFound => TransferFailureKind::InvalidSource,
        PublicErrorCode::Timeout => TransferFailureKind::IdleTimeout,
        PublicErrorCode::Infrastructure | PublicErrorCode::AuthenticationFailed => {
            TransferFailureKind::Connection
        }
        _ => TransferFailureKind::Internal,
    };
    let retryable = matches!(
        kind,
        TransferFailureKind::Connection | TransferFailureKind::IdleTimeout
    ) || checkpoint.is_some();
    TransferExecutionError::Failed(
        TransferExecutionFailure::new(
            kind,
            retryable,
            checkpoint.is_some(),
            checkpoint,
            actual_destination,
            TransferCleanupState::Released,
        )
        .with_safe_message(safe_message),
    )
}

/// Keep the categories of commit receipts for the local atomic helper objects. If the sync-after-rename operation fails, the result should be marked as “CommitUnknown”.
pub(super) fn map_atomic_commit(error: AtomicCommitError) -> CommitFailure {
    match error {
        AtomicCommitError::NotCommitted(error) => CommitFailure::Known(map_io_error(error)),
        AtomicCommitError::CommitUnknown(error) => CommitFailure::Unknown(
            AppError::outcome_unknown_with_source("本机文件提交结果未知", error),
        ),
    }
}

/// The remote directory rename operation can only be considered successful if the SFTP status is confirmed to be “uncommitted”. If the connection is interrupted, the outcome remains unknown.
pub(super) fn map_directory_rename_error(error: SftpError) -> CommitFailure {
    match error {
        SftpError::Status(status) => {
            CommitFailure::Known(crate::sftp::map_sftp_error(SftpError::Status(status)))
        }
        error => CommitFailure::Unknown(AppError::outcome_unknown_with_source(
            "SFTP 目录提交结果未知",
            error,
        )),
    }
}

/// CommitUnknown disables retry and discards the checkpoint; the caller retains the staging for manual read-back of the target.
pub(super) fn unknown_commit(
    error: AppError,
    actual_destination: Option<FileEndpoint>,
) -> TransferExecutionError {
    let failure = TransferExecutionFailure::new(
        TransferFailureKind::CommitUnknown,
        false,
        false,
        None,
        actual_destination,
        TransferCleanupState::Released,
    );
    tracing::warn!(
        error_code = error.public_code().as_str(),
        "传输提交结果未知"
    );
    TransferExecutionError::Failed(failure)
}

/// Cancel will only retain the checkpoint that was previously published and whose prefix has been confirmed. The queue will release the worker before allowing restoration.
pub(super) fn cancelled(
    checkpoint: Option<TransferCheckpoint>,
    actual_destination: Option<FileEndpoint>,
) -> TransferExecutionError {
    TransferExecutionError::Cancelled {
        checkpoint,
        actual_destination,
    }
}

/// Returns domain file entry types based on the source and target type.
pub(super) fn local_kind(metadata: &std::fs::Metadata) -> FileEntryKind {
    let kind = metadata.file_type();
    if kind.is_symlink() {
        FileEntryKind::Symlink
    } else if kind.is_dir() {
        FileEntryKind::Directory
    } else if kind.is_file() {
        FileEntryKind::File
    } else {
        FileEntryKind::Other
    }
}

/// Map the SFTP entry type to a unified security mechanism for transmission.
pub(super) fn remote_kind(kind: FileType) -> FileEntryKind {
    match kind {
        FileType::File => FileEntryKind::File,
        FileType::Dir => FileEntryKind::Directory,
        FileType::Symlink => FileEntryKind::Symlink,
        FileType::Other => FileEntryKind::Other,
    }
}

/// Unix preserves the original mode of the directory; Windows, on the other hand, uses conservative portable permissions, ensuring that directories always retain their traversal capabilities.
///
/// @author kongweiguang
pub(super) fn local_permissions(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let readonly = metadata.permissions().readonly();
        Some(if metadata.is_dir() {
            if readonly { 0o555 } else { 0o755 }
        } else if readonly {
            0o444
        } else {
            0o644
        })
    }
}

/// The operating system I/O errors are converted into masked application errors. The paths remain intact within the internal source chain.
pub(super) fn map_io_error(error: io::Error) -> AppError {
    match error.kind() {
        io::ErrorKind::NotFound => AppError::not_found("本机文件或目录不存在"),
        io::ErrorKind::AlreadyExists => AppError::conflict("本机传输目标已经存在"),
        io::ErrorKind::PermissionDenied => AppError::conflict("本机文件权限不足"),
        _ => AppError::infrastructure_with_source("本机文件传输失败", error),
    }
}

/// The determination of which endpoint is responsible for any errors is based on the actual endpoint involved. This helps prevent false reports of failures occurring at remote endpoints being misattributed to local devices.
///
/// @author kongweiguang
pub(super) fn map_endpoint_io_error(endpoint: &FileEndpoint, error: io::Error) -> AppError {
    match endpoint {
        FileEndpoint::Local { .. } => map_io_error(error),
        FileEndpoint::Remote { .. } => map_remote_stream_error(error),
        FileEndpoint::Container { .. } => {
            AppError::infrastructure_with_source("容器文件数据流失败", error)
        }
    }
}

/// The SFTP stream interface may have lost the protocol status code. Please retain any error messages and only display fixed-text messages that do not contain any remote-related information.
///
/// @author kongweiguang
pub(super) fn map_remote_stream_error(error: io::Error) -> AppError {
    AppError::infrastructure_with_source("远端 SFTP 数据流失败", error)
}

/// SHA-256 only stores the hexadecimal digest in a trusted checkpoint, without revealing the actual content of the file.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

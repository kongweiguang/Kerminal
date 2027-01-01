//! SFTP 传输错误分类、清理状态包装、端点元数据映射与通用异步取消辅助。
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
use russh_sftp::{client::error::Error as SftpError, protocol::FileType};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{
    endpoint_session::{CommitFailure, EndpointSession},
    staging::{SftpTransferCleanup, StagingCleanupTracker},
};
use crate::storage::AtomicCommitError;

/// 与阻塞 I/O 竞速并优先观察取消；返回 None 表示底层操作 future 已被立即丢弃。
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

/// 仅当关闭失败的 endpoint 仍持有远端 route 时，才生成真实可重试的 cleanup owner。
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

/// 仅保留可信断点或提交未知关联的 partial，普通失败仍由 owner 安全清理。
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

/// 保留原失败的脱敏原因和恢复策略；取消未完成清理时保留 owner 与原可信断点。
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

/// 对文件冲突采用稳定可移植分类，网络故障有可信断点时可重试，提交未知永不可重试。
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

/// 把本机原子 helper 的提交回执分类保留下来，sync-after-rename 失败必须成为 CommitUnknown。
pub(super) fn map_atomic_commit(error: AtomicCommitError) -> CommitFailure {
    match error {
        AtomicCommitError::NotCommitted(error) => CommitFailure::Known(map_io_error(error)),
        AtomicCommitError::CommitUnknown(error) => CommitFailure::Unknown(
            AppError::outcome_unknown_with_source("本机文件提交结果未知", error),
        ),
    }
}

/// 远端目录 rename 返回明确 SFTP status 才能判定未提交；transport 断开意味着结果未知。
pub(super) fn map_directory_rename_error(error: SftpError) -> CommitFailure {
    match error {
        SftpError::Status(status) => CommitFailure::Known(crate::files::sftp::map_sftp_error(
            SftpError::Status(status),
        )),
        error => CommitFailure::Unknown(AppError::outcome_unknown_with_source(
            "SFTP 目录提交结果未知",
            error,
        )),
    }
}

/// commitUnknown 禁止 retry 并丢弃 checkpoint；调用方保留 staging 供人工回读目标时核查。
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

/// 取消只保留上次已发布且前缀已确认的 checkpoint，队列释放 worker 后才允许恢复。
pub(super) fn cancelled(
    checkpoint: Option<TransferCheckpoint>,
    actual_destination: Option<FileEndpoint>,
) -> TransferExecutionError {
    TransferExecutionError::Cancelled {
        checkpoint,
        actual_destination,
    }
}

/// 按来源目标类型返回领域文件条目类型。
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

/// 将 SFTP entry 类型映射到统一传输安全判断。
pub(super) fn remote_kind(kind: FileType) -> FileEntryKind {
    match kind {
        FileType::File => FileEntryKind::File,
        FileType::Dir => FileEntryKind::Directory,
        FileType::Symlink => FileEntryKind::Symlink,
        FileType::Other => FileEntryKind::Other,
    }
}

/// Unix 保留源 mode；Windows 映射为保守可移植权限，目录始终保有 traversal 位。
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

/// 将操作系统 I/O 错误转换成脱敏的应用错误，路径仍保留在内部 source 链。
pub(super) fn map_io_error(error: io::Error) -> AppError {
    match error.kind() {
        io::ErrorKind::NotFound => AppError::not_found("本机文件或目录不存在"),
        io::ErrorKind::AlreadyExists => AppError::conflict("本机传输目标已经存在"),
        io::ErrorKind::PermissionDenied => AppError::conflict("本机文件权限不足"),
        _ => AppError::infrastructure_with_source("本机文件传输失败", error),
    }
}

/// 流的错误归属由实际端点决定，避免上传和下载将远端故障误报为本机故障。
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

/// SFTP 流接口可能已丢失协议状态码；保留错误链并只公开不含远端内容的固定文案。
///
/// @author kongweiguang
pub(super) fn map_remote_stream_error(error: io::Error) -> AppError {
    AppError::infrastructure_with_source("远端 SFTP 数据流失败", error)
}

/// SHA-256 仅保存十六进制摘要到可信 checkpoint，不暴露文件内容。
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

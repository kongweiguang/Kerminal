//! 传输源/目标校验、断点续传核验、冲突选名与只读恢复证据检查。
//!
//! @author kongweiguang

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    transfers::{
        TransferCheckpoint, TransferCleanupState, TransferExecutionContext, TransferExecutionError,
        TransferExecutionFailure, TransferRecoveryInspection, TransferRecoveryRecord,
    },
};
use kerminal_domain::files::{
    ConflictPolicy, FileEndpoint, FileEntryKind, TransferFailureKind, TransferKind,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::{
    CompactTransferResult,
    endpoint_session::{EndpointSession, ObjectMetadata},
    errors::transfer_error,
    paths::{
        checkpoint_owner_matches, endpoint_name, endpoint_parent, same_parent_directory,
        sibling_child, split_extension, valid_staging_token,
    },
    staging::{StagingArtifact, StagingKind},
};

pub(super) const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// 只有冻结策略明确允许源端跟随时才把链接交给后续规范化；解析后的类型与范围仍需再次验证。
///
/// @author kongweiguang
pub(super) fn validate_transfer_source(
    kind: TransferKind,
    source: &ObjectMetadata,
    follow_source_symlinks: bool,
) -> AppResult<()> {
    match (kind, source.kind) {
        (TransferKind::File, FileEntryKind::File)
        | (TransferKind::Directory, FileEntryKind::Directory) => Ok(()),
        (_, FileEntryKind::Symlink) if follow_source_symlinks => Ok(()),
        (_, FileEntryKind::Symlink) => Err(AppError::unsupported("传输不跟随符号链接")),
        _ => Err(AppError::conflict("传输源类型与请求不匹配")),
    }
}

/// 冲突策略只作用于顶层目标，更新目录时拒绝把文件和目录互相覆盖。
/// 显式匹配允许的目标类型，保持 Skip 与 Overwrite 对文件和目录的校验相同。
///
/// @author kongweiguang
pub(super) fn validate_destination(
    kind: TransferKind,
    destination: Option<&ObjectMetadata>,
    policy: ConflictPolicy,
) -> AppResult<()> {
    let Some(destination) = destination else {
        return Ok(());
    };
    if policy != ConflictPolicy::Overwrite && policy != ConflictPolicy::Skip {
        return Ok(());
    }
    let valid = matches!(
        (kind, destination.kind),
        (TransferKind::File, FileEntryKind::File)
            | (TransferKind::Directory, FileEntryKind::Directory)
    );
    if valid {
        Ok(())
    } else {
        Err(AppError::conflict("传输目标类型与源类型不匹配"))
    }
}

/// 依据稳定目标和显式冲突策略选名；Rename 候选必须与请求目标并列，不能把文件端点当作父目录。
/// 目标名只选择一次，后继重试沿用队列保存的端点；最终发布仍依赖 no-clobber 原子提交处理竞态。
///
/// @author kongweiguang
pub(super) async fn choose_destination(
    session: &EndpointSession,
    requested: &FileEndpoint,
    policy: ConflictPolicy,
) -> AppResult<FileEndpoint> {
    let Some(_) = session.metadata(requested).await? else {
        return Ok(requested.clone());
    };
    match policy {
        ConflictPolicy::Skip | ConflictPolicy::Overwrite => Ok(requested.clone()),
        ConflictPolicy::Rename => {
            let name = endpoint_name(requested)?;
            let parent = endpoint_parent(requested)?;
            let (stem, extension) = split_extension(&name);
            for index in 1..=10_000_u32 {
                let suffix = if extension.is_empty() {
                    format!("{stem} ({index})")
                } else {
                    format!("{stem} ({index}).{extension}")
                };
                let candidate = sibling_child(&parent, &suffix)?;
                if session.metadata(&candidate).await?.is_none() {
                    return Ok(candidate);
                }
            }
            Err(AppError::conflict("无法为传输目标选择稳定的新名称"))
        }
    }
}

/// 只检查断点目标、owner、marker、类型与长度，不重读已传内容；写入前仍须命中进程内哈希状态。
/// 校验不修改暂存文件，缓存失效时由调用方登记原 owner 后安全回收。
///
/// @author kongweiguang
pub(super) async fn validate_staging_checkpoint(
    session: &EndpointSession,
    checkpoint: &TransferCheckpoint,
    destination: &FileEndpoint,
    context: &TransferExecutionContext,
) -> CompactTransferResult<ObjectMetadata> {
    let staging = &checkpoint.staging_destination;
    if !staging.same_filesystem(destination)
        || !same_parent_directory(staging, destination)
        || staging.same_object(destination)
        || checkpoint.actual_destination != *destination
        || checkpoint.staging_owner.as_str()
            != context
                .resume_from
                .as_ref()
                .map(|item| item.staging_owner.as_str())
                .unwrap_or("")
        || !checkpoint_owner_matches(staging, &checkpoint.staging_owner)
        || !valid_staging_token(&checkpoint.staging_token)
    {
        return Err(Box::new(transfer_error(
            AppError::conflict("传输断点未绑定当前目标"),
            None,
            Some(destination.clone()),
        )));
    }
    let artifact = StagingArtifact::new(
        staging.clone(),
        checkpoint.staging_owner.clone(),
        checkpoint.staging_token.clone(),
        StagingKind::File,
    )
    .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
    session
        .verify_staging_marker(&artifact)
        .await
        .map_err(|error| {
            Box::new(verification_error(
                error,
                context.resume_from.clone(),
                destination,
            ))
        })?;
    let metadata = session
        .metadata(staging)
        .await
        .map_err(|error| {
            Box::new(verification_error(
                error,
                context.resume_from.clone(),
                destination,
            ))
        })?
        .ok_or_else(|| {
            transfer_error(
                AppError::conflict("可信传输暂存文件已不存在"),
                None,
                Some(destination.clone()),
            )
        })?;
    if metadata.kind != FileEntryKind::File || metadata.size < checkpoint.confirmed_bytes {
        return Err(Box::new(transfer_error(
            AppError::conflict("可信传输暂存文件类型或长度无效"),
            None,
            Some(destination.clone()),
        )));
    }
    Ok(metadata)
}

/// 只在 checkpoint owner、marker 与缓存状态均验证后恢复最小 owner 读写位，避免放宽未知暂存对象权限。
/// 续传写入需要 owner-write；提交前保留源 mtime 会在 Unix 以只读句柄打开同一暂存，因此同时要求 owner-read。
/// POSIX owner 类优先于 group/other 类，缺失位统一按 0o600 补齐；权限未知时不猜，最终提交仍重新应用目标 mode。
///
/// @author kongweiguang
pub(super) async fn make_checkpoint_staging_accessible(
    session: &EndpointSession,
    staging: &FileEndpoint,
    permissions: Option<u32>,
) -> AppResult<()> {
    if let Some(mode) = permissions
        && mode & 0o600 != 0o600
    {
        session.set_permissions(staging, Some(mode | 0o600)).await?;
    }
    Ok(())
}

/// 目标存在时使用它明确提供的 mode；缺失权限不能用源权限猜测，否则原子替换会改变目标访问语义。
/// 新建目标没有既有 mode，才沿用源文件权限；源权限未知时继续保留暂存的默认权限。
///
/// @author kongweiguang
pub(super) fn file_staging_permissions(
    source_permissions: Option<u32>,
    existing_destination: Option<&ObjectMetadata>,
) -> AppResult<Option<u32>> {
    match existing_destination {
        Some(metadata) if metadata.kind != FileEntryKind::File => {
            Err(AppError::conflict("覆盖目标不再是普通文件"))
        }
        Some(metadata) => metadata
            .permissions
            .map(Some)
            .ok_or_else(|| AppError::unsupported("现有目标未提供权限，无法安全保留后覆盖")),
        None => Ok(source_permissions),
    }
}

/// 临时链路错误不证明原断点失效；源属性、暂存身份或长度冲突必须禁止沿用。
/// 保留断点只允许重试轻量检查与缓存匹配，不触发前缀扫描。
///
/// @author kongweiguang
pub(super) fn verification_error(
    error: AppError,
    checkpoint: Option<TransferCheckpoint>,
    destination: &FileEndpoint,
) -> TransferExecutionError {
    let checkpoint = match error.public_code() {
        PublicErrorCode::Cancelled | PublicErrorCode::Timeout | PublicErrorCode::Infrastructure => {
            checkpoint
        }
        _ => None,
    };
    transfer_error(error, checkpoint, Some(destination.clone()))
}

/// 缓存丢失后立即结束本轮并提供既有“重试”，不扫描前缀，也不把失效断点交回继续按钮。
///
/// @author kongweiguang
pub(super) fn expired_checkpoint(destination: FileEndpoint) -> TransferExecutionError {
    TransferExecutionError::Failed(
        TransferExecutionFailure::new(
            TransferFailureKind::Internal,
            true,
            false,
            None,
            Some(destination),
            TransferCleanupState::Released,
        )
        .with_safe_message("续传状态已失效，请重试传输"),
    )
}

/// 提交前以有界属性读取检查源版本；内容摘要由同一复制流形成，不额外重读整个远端文件。
///
/// @author kongweiguang
pub(super) async fn confirm_source_revision(
    session: &EndpointSession,
    source: &FileEndpoint,
    initial: &ObjectMetadata,
) -> AppResult<()> {
    let current = session
        .metadata(source)
        .await?
        .ok_or_else(|| AppError::not_found("传输源在提交前消失"))?;
    if current.kind != FileEntryKind::File || current.revision() != initial.revision() {
        return Err(AppError::conflict("传输源属性在提交前发生变化"));
    }
    Ok(())
}

/// 只读核对沿用原暂存的 owner 身份，继任任务 ID 不会重写既有路径归属。
/// 仍须同时证明原 owner 命名、token、同目录实际目标和完整摘要，不能把继任 ID 当作可信证据。
///
/// @author kongweiguang
pub(super) fn recovery_file_evidence(
    record: &TransferRecoveryRecord,
) -> Option<(&FileEndpoint, &str, u64)> {
    if record.archived || !record.commit_unknown || record.request.kind != TransferKind::File {
        return None;
    }
    let checkpoint = record.checkpoint.as_ref()?;
    let expected_sha256 = checkpoint.source_revision.content_digest.as_deref()?;
    if !checkpoint_owner_matches(&checkpoint.staging_destination, &checkpoint.staging_owner)
        || !valid_staging_token(&checkpoint.staging_token)
        || checkpoint.confirmed_bytes != checkpoint.source_revision.size
        || expected_sha256.len() != 64
        || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !checkpoint
            .confirmed_prefix_sha256
            .eq_ignore_ascii_case(expected_sha256)
    {
        return None;
    }
    let destination = record.actual_destination.as_ref()?;
    let same_staging_parent = match (
        endpoint_parent(&checkpoint.staging_destination),
        endpoint_parent(destination),
    ) {
        (Ok(staging_parent), Ok(destination_parent)) => staging_parent == destination_parent,
        _ => false,
    };
    let same_requested_parent = match (
        endpoint_parent(&record.request.destination),
        endpoint_parent(destination),
    ) {
        (Ok(requested_parent), Ok(actual_parent)) => requested_parent == actual_parent,
        _ => false,
    };
    if &checkpoint.actual_destination != destination
        || !checkpoint.staging_destination.same_filesystem(destination)
        || checkpoint.staging_destination.same_object(destination)
        || !record.request.destination.same_filesystem(destination)
        || !same_staging_parent
        || !same_requested_parent
        || !matches!(
            destination,
            FileEndpoint::Local { .. } | FileEndpoint::Remote { .. }
        )
    {
        return None;
    }
    Some((
        destination,
        expected_sha256,
        checkpoint.source_revision.size,
    ))
}

/// 仅以 lstat、真实目标字节哈希和读后 revision 组成只读恢复证据，不把匹配改写为成功状态。
/// 链接目标和变动中的对象均不能证明原提交结果；哈希按固定缓冲区流式读取以限制内存。
/// 读取完成后确认关闭远端句柄，取消及读取失败时仍交由 endpoint owner 回收。
///
/// @author kongweiguang
pub(super) async fn inspect_recovery_destination(
    session: &EndpointSession,
    destination: &FileEndpoint,
    expected_size: u64,
    expected_sha256: &str,
    cancellation: &CancellationToken,
) -> AppResult<TransferRecoveryInspection> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("传输恢复核对已取消"));
    }
    let Some(before) = session.metadata(destination).await? else {
        return Ok(TransferRecoveryInspection::DestinationMissing);
    };
    if before.kind != FileEntryKind::File || before.size != expected_size {
        return Ok(TransferRecoveryInspection::DestinationDiffers);
    }
    let mut reader = match session.open_reader(destination).await {
        Ok(reader) => reader,
        Err(error) => {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("传输恢复核对已取消"));
            }
            return if session.metadata(destination).await?.is_none() {
                Ok(TransferRecoveryInspection::DestinationMissing)
            } else {
                Err(error)
            };
        }
    };
    let Some(opened) = session.metadata(destination).await? else {
        return Ok(TransferRecoveryInspection::DestinationMissing);
    };
    if opened.kind != FileEntryKind::File || opened.revision() != before.revision() {
        return Ok(TransferRecoveryInspection::DestinationDiffers);
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    loop {
        let read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("传输恢复核对已取消"));
            }
            read = reader.read(&mut buffer) => read.map_err(|error| super::errors::map_endpoint_io_error(destination, error))?,
        };
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            return Err(AppError::cancelled("传输恢复核对已取消"));
        }
        result = reader.shutdown() => result.map_err(|error| super::errors::map_endpoint_io_error(destination, error))?,
    }
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("传输恢复核对已取消"));
    }
    let Some(after) = session.metadata(destination).await? else {
        return Ok(TransferRecoveryInspection::DestinationMissing);
    };
    if after.kind != FileEntryKind::File || after.revision() != before.revision() {
        return Ok(TransferRecoveryInspection::DestinationDiffers);
    }
    let observed_sha256 = super::errors::sha256_hex(hasher.finalize().as_slice());
    if observed_sha256.eq_ignore_ascii_case(expected_sha256) {
        Ok(TransferRecoveryInspection::DestinationMatches)
    } else {
        Ok(TransferRecoveryInspection::DestinationDiffers)
    }
}

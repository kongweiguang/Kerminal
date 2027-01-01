//! Source/target verification, resume functionality for interrupted transfers, conflict resolution via name selection, and inspection of evidence related to read-only restores.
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

/// Only the freezing policy explicitly allows the source to follow the link before handing it over to subsequent normalization processes. The type and scope of the resolved data still need to be verified again.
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

/// The conflict resolution strategy only applies to top-level targets. When updating directories,
/// it prevents files and directories from being overwritten by each other. Explicitly matching the
/// allowed target types ensures that both “Skip” and “Overwrite” options use the same validation
/// rules for files and directories.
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

/// The name is selected based on stable goals and explicit conflict policies. The candidate for
/// renaming must be listed alongside the requested target; file endpoints cannot be used as parent
/// directories. The target name can only be selected once, and subsequent retries use the endpoints
/// stored in the queue. Ultimately, the release process still relies on the no-clobber atomic
/// commit mechanism to handle race conditions.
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

/// Only the breakpoint target, owner, marker, type, and length are checked. The already passed
/// content is not reread. Before writing, it is still necessary to match the hash state within the
/// process. The verification does not modify the temporary file. When the cache becomes invalid,
/// the original owner is registered by the caller, and then the file is safely reclaimed.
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

/// Only after verifying the checkpoint owner, marker, and cache status, can the minimum owner
/// read/write bit be restored. This prevents relaxing permissions on unknown temporary objects. For
/// resending writes, owner-write is required; retaining the source mtime before submission allows
/// the same temporary object to be opened in read-only mode on Unix, thus requiring owner-read as
/// well. The POSIX owner class takes precedence over the group/other class. Missing bits are
/// uniformly filled with 0o600; if permissions are unknown, no guesses are made, and the final
/// submission still applies the target mode again.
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

/// When the target exists, use the explicitly defined mode for access. If the target lacks certain
/// permissions, source-based guessing cannot be used, as atomic replacement would alter the access
/// semantics of the target. When creating a new target, if there is no existing mode, the
/// permissions from the source file will be used instead. If the source permissions are unknown,
/// keep the default permissions from the source file.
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

/// A temporary link error does not mean that the original breakpoint is ineffective. Conflicts
/// regarding source attributes, temporary identities, or length values must be resolved before
/// proceeding. Retaining the breakpoint only allows for retried lightweight checks and caching
/// mechanisms; no prefix scanning will be performed.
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

/// After the cache is lost, this round of processing will be terminated immediately. There will be no further attempts to retry the operation. Neither prefixes will be scanned, nor will any invalidation points be returned for continued processing.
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

/// Before submission, the source version is checked using bounded attribute reading mechanisms. The content summary is generated from the same copy stream, thereby avoiding the need to re-read the entire remote file.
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

/// The read-only check continues to use the originally stored owner identity. The successor task ID
/// will not overwrite the existing path assignments. It is still necessary to provide evidence
/// regarding the original owner’s name, token, actual targets within the same directory, and
/// complete summary information. The successor ID cannot be used as credible evidence.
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

/// Only the lstat result, the actual target byte hash, and the revision after reading are used to
/// create a read-only recovery evidence. The matching is not marked as successful. Neither the
/// linked target nor the changed objects can prove the original submission result. The hash is read
/// in a streaming manner using a fixed buffer to limit memory usage. After the reading is
/// completed, the remote handle is closed. If the cancel operation fails or reading does not
/// proceed successfully, the handle will be reclaimed by the endpoint owner.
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

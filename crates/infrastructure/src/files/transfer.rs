//! The bounded transmission backend between the local machine and SFTP, as well as queues, idempotent retries, and lifecycle management, are still managed by the application.
//!
//! @author kongweiguang

#[cfg(test)]
use std::path::Path;
use std::{collections::HashMap, sync::Arc, time::Duration};

use kerminal_application::{
    AppError, AppResult,
    connections::{RemoteConnectionService, management::HostSftpOptions},
    transfers::{
        SftpTransferPolicySnapshot, TransferBackend, TransferCheckpoint, TransferCleanupState,
        TransferExecutionContext, TransferExecutionError, TransferExecutionFailure,
        TransferExecutionResult, TransferPhase, TransferProgressUpdate, TransferRecoveryInspection,
        TransferRecoveryRecord, TransferResourceCleanup,
    },
};
#[cfg(test)]
use kerminal_application::{PublicErrorCode, transfers::TransferStagingOwnership};
use kerminal_domain::files::{
    ConflictPolicy, FileEndpoint, FileEntryKind, FileRevision, TransferFailureKind, TransferKind,
    TransferRequest,
};
#[cfg(test)]
use kerminal_domain::identity::TransferId;
use russh_sftp::client::Config as SftpClientConfig;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom},
    time::Instant,
};
#[cfg(test)]
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::sftp::SftpFileProvider;

mod directory;
mod endpoint_session;
mod errors;
mod paths;
mod recovery;
mod resume_hash;
mod staging;
#[cfg(test)]
use self::endpoint_session::ObjectMetadata;
use self::endpoint_session::{CommitFailure, EndpointSession, FileCommitMode};
use self::errors::{
    await_unless_cancelled, cancelled, map_endpoint_io_error, pending_cleanup_for_sessions,
    preserve_staging_for_outcome, sha256_hex, transfer_error, unknown_commit, with_pending_cleanup,
};
#[cfg(test)]
use self::errors::{local_permissions, map_io_error};
#[cfg(all(test, unix))]
use self::paths::{
    MAX_SOURCE_DIRECTORY_DEPTH, ensure_directory_destination_outside_source,
    register_source_directory,
};
use self::paths::{
    apply_source_modified_time, checkpoint_owner_matches, create_staging_sibling,
    is_same_or_descendant, local_destination_resolves_within_source, resolve_source_object,
    source_file_scope,
};
#[cfg(test)]
use self::paths::{
    endpoint_name, endpoint_path_is_within, same_parent_directory, temporary_sibling,
};
use self::recovery::{
    COPY_BUFFER_BYTES, choose_destination, confirm_source_revision, expired_checkpoint,
    file_staging_permissions, inspect_recovery_destination, make_checkpoint_staging_accessible,
    recovery_file_evidence, validate_destination, validate_staging_checkpoint,
    validate_transfer_source, verification_error,
};
use self::resume_hash::ResumeHashCache;
#[cfg(test)]
use self::staging::STAGING_MARKER_MAX_BYTES;
use self::staging::{SftpTransferCleanup, StagingArtifact, StagingCleanupTracker, StagingKind};

const CHECKPOINT_INTERVAL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EffectiveSftpOptions {
    preserve_mtime: bool,
    follow_source_symlinks: bool,
}

/// Selecting actions based on the frozen endpoint policies at this round: The mtime is determined
/// by the target host, while the follow behavior is determined solely by the source host’s
/// semantics. When moving from the local host to the remote host, the remote host’s configuration
/// still controls whether to follow the local source for this round. Containers do not participate
/// in this SFTP backend process.
///
/// @author kongweiguang
fn effective_sftp_options(
    source: &FileEndpoint,
    destination: &FileEndpoint,
    source_sftp: Option<&HostSftpOptions>,
    destination_sftp: Option<&HostSftpOptions>,
) -> EffectiveSftpOptions {
    let follow_options = match (source, destination) {
        (FileEndpoint::Local { .. }, FileEndpoint::Remote { .. }) => destination_sftp,
        (FileEndpoint::Remote { .. }, FileEndpoint::Local { .. })
        | (FileEndpoint::Remote { .. }, FileEndpoint::Remote { .. }) => source_sftp,
        _ => None,
    };
    let mtime_options = match destination {
        FileEndpoint::Remote { .. } => destination_sftp,
        FileEndpoint::Local { .. } => source_sftp,
        FileEndpoint::Container { .. } => None,
    };
    EffectiveSftpOptions {
        preserve_mtime: mtime_options.is_none_or(|options| options.preserve_mtime),
        follow_source_symlinks: follow_options
            .is_some_and(|options| options.follow_source_symlinks),
    }
}

/// Map the snapshot into the write pipeline of the SFTP client, determine the single packet size,
/// and set the request timeout. This does not affect any already running tasks. The three fields
/// related to locking the library are set explicitly to avoid the default configuration overriding
/// the snapshot strategy. In case of a request timeout, the current override values will still be
/// used as a priority.
///
/// @author kongweiguang
fn sftp_client_config(
    policy: SftpTransferPolicySnapshot,
    request_idle_timeout_seconds: Option<u16>,
) -> SftpClientConfig {
    SftpClientConfig {
        max_packet_len: policy.packet_bytes(),
        max_concurrent_writes: policy.pipeline_depth(),
        request_timeout_secs: request_idle_timeout_seconds
            .map(u64::from)
            .unwrap_or_else(|| policy.idle_timeout().as_secs()),
    }
}

trait AsyncReadSeek: AsyncRead + AsyncWrite + AsyncSeek + Send + Unpin {}
impl<T> AsyncReadSeek for T where T: AsyncRead + AsyncWrite + AsyncSeek + Send + Unpin {}

trait AsyncWriteSeek: AsyncWrite + AsyncSeek + Send + Unpin {}
impl<T> AsyncWriteSeek for T where T: AsyncWrite + AsyncSeek + Send + Unpin {}

type BoxReader = Box<dyn AsyncReadSeek>;
type BoxWriter = Box<dyn AsyncWriteSeek>;

/// Internal transmission errors are only reported at the failed path level. This helps to avoid issues related to asynchronous state machines during checkpointing and cleanup processes. The backend traits’ boundaries will be restored to their original state after processing these errors.
type CompactTransferResult<T> = Result<T, Box<TransferExecutionError>>;

/// It uses named contexts for single-stream replication, ensuring that location parameters are not misplaced during subsequent transmissions, directory copying, and final submission processes.
pub(super) struct StreamTransferPlan<'a> {
    context: &'a TransferExecutionContext,
    source_session: &'a EndpointSession,
    destination_session: &'a EndpointSession,
    source: &'a FileEndpoint,
    checkpoint_source: Option<&'a FileEndpoint>,
    destination_stage: &'a FileEndpoint,
    staging_token: String,
    staging_tracker: &'a StagingCleanupTracker,
    public_destination: &'a FileEndpoint,
    /// Sub-items within the tree are covered by the registered root; independent files must be submitted to the same directory as the actual directory, and cannot borrow the UI progress directory.
    recovery_destination: Option<&'a FileEndpoint>,
    offset: u64,
    hasher: Sha256,
    base_confirmed: u64,
    source_revision: Option<&'a FileRevision>,
    resume_existing: bool,
    report_progress: bool,
    allow_checkpoint: bool,
}

/// The directory subfile replication shares the same tree-level progress with the staging owner. The parameters must be passed together as a single operation snapshot.
///
/// @author kongweiguang
struct CopyFileIntoTreePlan<'a> {
    context: &'a TransferExecutionContext,
    source_session: &'a EndpointSession,
    destination_session: &'a EndpointSession,
    source: &'a FileEndpoint,
    destination_in_tree: &'a FileEndpoint,
    public_destination: &'a FileEndpoint,
    total_bytes: &'a mut u64,
    staging_tracker: &'a StagingCleanupTracker,
    preserve_mtime: bool,
}

/// The parameters for a single directory merge include the source permissions, progress, goals, and
/// cleanup tracking involved in the directory merging process. Directory items are still submitted
/// individually, and the planning structure does not change with partial submission semantics.
///
/// @author kongweiguang
struct MergeStagedDirectoryPlan<'a> {
    context: &'a TransferExecutionContext,
    destination_session: &'a EndpointSession,
    staging: &'a FileEndpoint,
    destination: &'a FileEndpoint,
    total_bytes: u64,
    staging_tracker: &'a StagingCleanupTracker,
    source_directory_modes: &'a HashMap<FileEndpoint, Option<u32>>,
    source_directory_mtimes: &'a HashMap<FileEndpoint, Option<u64>>,
    preserve_mtime: bool,
}

/// It involves using a combination of local SSH connections and SFTP transfers for remote access. Container endpoints are independently connected to the same queue through the operations backend.
#[derive(Clone)]
pub struct SftpTransferBackend {
    files: SftpFileProvider,
    resume_hashes: Arc<ResumeHashCache>,
}

impl SftpTransferBackend {
    /// Reuse connection services and breakpoints within processes, enabling clones of the same backend to continue working with already synchronized replication streams.
    ///
    /// @author kongweiguang
    pub fn new(connections: Arc<dyn RemoteConnectionService>) -> Self {
        Self {
            files: SftpFileProvider::new(connections),
            resume_hashes: Arc::new(ResumeHashCache::default()),
        }
    }

    /// Perform front-end validation, ensure stable target selection, and maintain reliable
    /// transmission/submission boundaries. Source links are pre-verified according to the policy of
    /// freezing them during the enrollment process. Only after each round is completed should the
    /// SFTP channel be closed; links still need to undergo subsequent validation processes related
    /// to standardization, scope, and target type verification. Temporary failures in endpoint
    /// reading do not indicate that the breakpoint becomes invalid. Whether a link can be reused is
    /// determined by subsequent full validation procedures. Internal errors within the box
    /// structure are intended to reduce the size of potential failure branches in the future,
    /// without changing the nature of the failure or any associated recovery or cleanup states.
    ///
    /// @author kongweiguang
    async fn execute_with_sessions(
        &self,
        context: &TransferExecutionContext,
        source_session: &EndpointSession,
        destination_session: &EndpointSession,
        staging: &StagingCleanupTracker,
    ) -> CompactTransferResult<TransferExecutionResult> {
        let request = &context.request;
        if context.cancellation.is_cancelled() {
            return Err(Box::new(cancelled(
                context.resume_from.clone(),
                context.actual_destination.clone(),
            )));
        }
        let source_policy = effective_sftp_options(
            &request.source,
            &request.destination,
            context.source_sftp.as_ref(),
            context.destination_sftp.as_ref(),
        );
        let source_metadata = source_session
            .metadata(&request.source)
            .await
            .map_err(|error| {
                verification_error(
                    error,
                    context.resume_from.clone(),
                    context
                        .actual_destination
                        .as_ref()
                        .unwrap_or(&request.destination),
                )
            })?
            .ok_or_else(|| transfer_error(AppError::not_found("传输源不存在"), None, None))?;
        validate_transfer_source(
            request.kind,
            &source_metadata,
            source_policy.follow_source_symlinks,
        )
        .map_err(|error| transfer_error(error, None, context.actual_destination.clone()))?;

        let destination = match context.actual_destination.clone() {
            Some(destination) => destination,
            None => choose_destination(
                destination_session,
                &request.destination,
                request.conflict_policy,
            )
            .await
            .map_err(|error| transfer_error(error, None, None))?,
        };
        let destination_metadata =
            destination_session
                .metadata(&destination)
                .await
                .map_err(|error| {
                    verification_error(error, context.resume_from.clone(), &destination)
                })?;
        validate_destination(
            request.kind,
            destination_metadata.as_ref(),
            request.conflict_policy,
        )
        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;

        let directory_copy_enters_source = if request.kind == TransferKind::Directory
            && request.source.same_filesystem(&destination)
        {
            if is_same_or_descendant(&request.source, &destination) {
                true
            } else {
                match (&request.source, &destination) {
                    (
                        FileEndpoint::Local { path: source },
                        FileEndpoint::Local { path: target },
                    ) => local_destination_resolves_within_source(
                        source,
                        target,
                        &context.cancellation,
                    )
                    .await
                    .map_err(|error| transfer_error(error, None, Some(destination.clone())))?,
                    _ => false,
                }
            }
        } else {
            false
        };
        if directory_copy_enters_source {
            return Err(Box::new(transfer_error(
                AppError::invalid("目录不能复制到自身或其子目录"),
                None,
                Some(destination),
            )));
        }

        let initial_bytes = context
            .resume_from
            .as_ref()
            .map(|checkpoint| checkpoint.confirmed_bytes)
            .unwrap_or(0);
        let total = (request.kind == TransferKind::File).then_some(source_metadata.size);
        context
            .progress
            .begin_transfer(total)
            .await
            .map_err(|error| {
                transfer_error(
                    error,
                    context.resume_from.clone(),
                    Some(destination.clone()),
                )
            })?;
        context.progress.report(TransferProgressUpdate {
            confirmed_bytes: initial_bytes,
            total_bytes: total,
            phase: TransferPhase::Preparing,
            actual_destination: Some(destination.clone()),
            checkpoint: context.resume_from.clone(),
            ..TransferProgressUpdate::default()
        });

        if destination_metadata.is_some() && request.conflict_policy == ConflictPolicy::Skip {
            if context.resume_from.is_some() || initial_bytes != 0 {
                return Err(Box::new(transfer_error(
                    AppError::conflict("续传目标已出现冲突，未覆盖现有文件"),
                    None,
                    Some(destination),
                )));
            }
            return Ok(TransferExecutionResult {
                actual_destination: destination,
                total_bytes: None,
                skipped: true,
                unchanged: false,
            });
        }

        match request.kind {
            TransferKind::File => {
                self.transfer_file(
                    context,
                    source_session,
                    destination_session,
                    destination,
                    staging,
                )
                .await
            }
            TransferKind::Directory => {
                self.transfer_directory(
                    context,
                    source_session,
                    destination_session,
                    destination,
                    destination_metadata.is_some(),
                    staging,
                )
                .await
            }
        }
    }

    /// During the initial transfer, only the source attributes are read. The complete summary is
    /// generated during the replication process, thereby avoiding the need for the remote file to
    /// be downloaded again before its first byte is received. Subsequent transfers utilize the
    /// already synchronized hash state, along with verified source attributes, temporary storage of
    /// the owner information, marker, and length. If the cache becomes invalid, a retry can be
    /// performed from scratch, without re-reading the prefix to reconstruct the hash state. For
    /// single-file transfers, temporary storage is first registered before being written to the
    /// final file. Only in case of failure is the entire state saved, thereby reducing the size of
    /// the future result. For standardized paths and temporary failures during property retrieval
    /// before submission, reliable checkpoints are maintained. If there are conflicts between the
    /// source content and attributes, the ability to continue the transfer must be revoked.
    ///
    /// @author kongweiguang
    async fn transfer_file(
        &self,
        context: &TransferExecutionContext,
        source_session: &EndpointSession,
        destination_session: &EndpointSession,
        destination: FileEndpoint,
        staging_tracker: &StagingCleanupTracker,
    ) -> CompactTransferResult<TransferExecutionResult> {
        let request = &context.request;
        let options = effective_sftp_options(
            &request.source,
            &request.destination,
            context.source_sftp.as_ref(),
            context.destination_sftp.as_ref(),
        );
        let source_scope = source_file_scope(
            source_session,
            &request.source,
            options.follow_source_symlinks,
        )
        .await
        .map_err(|error| verification_error(error, context.resume_from.clone(), &destination))?;
        let (source, source_before) = resolve_source_object(
            source_session,
            &request.source,
            options.follow_source_symlinks,
            source_scope.as_ref(),
        )
        .await
        .map_err(|error| verification_error(error, context.resume_from.clone(), &destination))?;
        if source_before.kind != FileEntryKind::File {
            return Err(Box::new(transfer_error(
                AppError::conflict("文件传输源不是普通文件"),
                None,
                Some(destination),
            )));
        }

        let Some(source_identity) = await_unless_cancelled(
            &context.cancellation,
            source_session.canonicalize_source(&source),
        )
        .await
        else {
            return Err(Box::new(cancelled(
                context.resume_from.clone(),
                Some(destination),
            )));
        };
        let source_identity = source_identity.map_err(|error| {
            verification_error(error, context.resume_from.clone(), &destination)
        })?;

        let resume = context.resume_from.as_ref();
        let staging_token = resume
            .map(|checkpoint| checkpoint.staging_token.clone())
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        let resume_offset = resume
            .map(|checkpoint| checkpoint.confirmed_bytes)
            .unwrap_or(0);
        let source_revision = if let Some(checkpoint) = resume {
            let mut revision = source_before.revision();
            revision.content_digest = checkpoint.source_revision.content_digest.clone();
            let valid_digest = revision.content_digest.as_ref().is_none_or(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
            if !valid_digest
                || revision != checkpoint.source_revision
                || resume_offset > revision.size
            {
                return Err(Box::new(transfer_error(
                    AppError::conflict("传输源或可信断点已变化，不能继续续传"),
                    None,
                    Some(destination),
                )));
            }
            revision
        } else {
            source_before.revision()
        };
        if let Some(checkpoint) = resume
            && (checkpoint.source_revision != source_revision
                || checkpoint.actual_destination != destination
                || !checkpoint_owner_matches(
                    &checkpoint.staging_destination,
                    &checkpoint.staging_owner,
                )
                || checkpoint.confirmed_bytes > source_revision.size)
        {
            return Err(Box::new(transfer_error(
                AppError::conflict("传输源或可信断点已变化，不能继续续传"),
                None,
                Some(destination),
            )));
        }

        let (staging, source_hash) = if let Some(checkpoint) = resume {
            let metadata =
                validate_staging_checkpoint(destination_session, checkpoint, &destination, context)
                    .await?;
            let mut artifact = StagingArtifact::new(
                checkpoint.staging_destination.clone(),
                checkpoint.staging_owner.clone(),
                checkpoint.staging_token.clone(),
                StagingKind::File,
            )
            .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
            artifact.stage_owned = true;
            artifact
                .register_recovery(context, &destination)
                .await
                .map_err(|error| {
                    verification_error(error, context.resume_from.clone(), &destination)
                })?;
            staging_tracker.register(artifact);
            let Some(hasher) = self.resume_hashes.get(&source_identity, checkpoint) else {
                return Err(Box::new(expired_checkpoint(destination)));
            };
            make_checkpoint_staging_accessible(
                destination_session,
                &checkpoint.staging_destination,
                metadata.permissions,
            )
            .await
            .map_err(|error| verification_error(error, resume.cloned(), &destination))?;
            destination_session
                .truncate_file(&checkpoint.staging_destination, checkpoint.confirmed_bytes)
                .await
                .map_err(|error| verification_error(error, resume.cloned(), &destination))?;
            (checkpoint.staging_destination.clone(), hasher)
        } else {
            (
                create_staging_sibling(&destination, &context.transfer_id)
                    .map_err(|error| transfer_error(error, None, Some(destination.clone())))?,
                Sha256::new(),
            )
        };

        let (copied_bytes, final_checkpoint) = match self
            .stream_file(StreamTransferPlan {
                context,
                source_session,
                destination_session,
                source: &source,
                checkpoint_source: Some(&source_identity),
                destination_stage: &staging,
                staging_token,
                staging_tracker,
                public_destination: &destination,
                recovery_destination: Some(&destination),
                offset: resume_offset,
                hasher: source_hash,
                base_confirmed: resume_offset,
                source_revision: Some(&source_revision),
                resume_existing: resume.is_some(),
                report_progress: true,
                allow_checkpoint: true,
            })
            .await
        {
            Ok(result) => result,
            Err(error) => return Err(error),
        };
        if copied_bytes.saturating_add(resume_offset) != source_revision.size
            || final_checkpoint.as_ref().is_none_or(|checkpoint| {
                checkpoint.confirmed_bytes != source_revision.size
                    || checkpoint
                        .source_revision
                        .content_digest
                        .as_ref()
                        .is_none_or(|digest| {
                            source_revision
                                .content_digest
                                .as_ref()
                                .is_some_and(|expected| expected != digest)
                        })
            })
        {
            return Err(Box::new(transfer_error(
                AppError::conflict("传输字节或完整摘要与源文件不一致"),
                None,
                Some(destination),
            )));
        }
        let Some(final_checkpoint) = final_checkpoint else {
            return Err(Box::new(transfer_error(
                AppError::infrastructure("传输完成但未形成可信提交状态"),
                None,
                Some(destination),
            )));
        };
        if let Err(error) = apply_source_modified_time(
            destination_session,
            &staging,
            &source_before,
            options.preserve_mtime,
        )
        .await
        {
            return Err(Box::new(transfer_error(
                error,
                Some(final_checkpoint),
                Some(destination),
            )));
        }
        if let Err(error) = confirm_source_revision(source_session, &source, &source_before).await {
            return Err(Box::new(verification_error(
                error,
                Some(final_checkpoint),
                &destination,
            )));
        }
        if context.cancellation.is_cancelled() {
            return Err(Box::new(cancelled(
                Some(final_checkpoint),
                Some(destination),
            )));
        }
        let existing_destination =
            match request.conflict_policy {
                ConflictPolicy::Overwrite => destination_session
                    .metadata(&destination)
                    .await
                    .map_err(|error| {
                        transfer_error(
                            error,
                            Some(final_checkpoint.clone()),
                            Some(destination.clone()),
                        )
                    })?,
                ConflictPolicy::Rename | ConflictPolicy::Skip => None,
            };
        let mode = match existing_destination.as_ref() {
            Some(metadata) if metadata.kind == FileEntryKind::File => {
                FileCommitMode::ReplaceExisting
            }
            Some(_) => {
                return Err(Box::new(transfer_error(
                    AppError::conflict("覆盖目标不再是普通文件"),
                    None,
                    Some(destination),
                )));
            }
            None => FileCommitMode::CreateNew,
        };
        let permissions =
            file_staging_permissions(source_before.permissions, existing_destination.as_ref())
                .map_err(|error| {
                    transfer_error(
                        error,
                        Some(final_checkpoint.clone()),
                        Some(destination.clone()),
                    )
                })?;
        if let Err(error) = destination_session
            .set_permissions(&staging, permissions)
            .await
        {
            return Err(Box::new(transfer_error(
                error,
                Some(final_checkpoint),
                Some(destination),
            )));
        }
        context
            .progress
            .begin_commit(
                destination.clone(),
                source_revision.size,
                Some(source_revision.size),
                Some(final_checkpoint.clone()),
            )
            .await
            .map_err(|error| {
                transfer_error(
                    error,
                    Some(final_checkpoint.clone()),
                    Some(destination.clone()),
                )
            })?;
        match destination_session
            .commit_file(
                &self.files,
                &staging,
                &destination,
                mode,
                context.cancellation.clone(),
            )
            .await
        {
            Ok(()) => {
                staging_tracker.mark_committed(&staging);
                context
                    .progress
                    .record_committed_entry(source_revision.size)
                    .await
                    .map_err(|error| unknown_commit(error, Some(destination.clone())))?;
                context
                    .progress
                    .finish_commit()
                    .await
                    .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
                Ok(TransferExecutionResult {
                    actual_destination: destination,
                    total_bytes: Some(source_revision.size),
                    skipped: false,
                    unchanged: false,
                })
            }
            Err(CommitFailure::Unknown(error)) => {
                Err(Box::new(unknown_commit(error, Some(destination))))
            }
            Err(CommitFailure::Known(error)) => {
                context
                    .progress
                    .confirm_no_change()
                    .await
                    .map_err(|acknowledgment| {
                        transfer_error(
                            acknowledgment,
                            Some(final_checkpoint.clone()),
                            Some(destination.clone()),
                        )
                    })?;
                Err(Box::new(transfer_error(
                    error,
                    Some(final_checkpoint),
                    Some(destination),
                )))
            }
        }
    }

    /// After cancellation, persistent ownership checkbacks are obtained for temporary storage
    /// purposes. Sub-items within the tree continue to use the registered root, without relying on
    /// the directory used for display to determine the submission target. Errors are only handled
    /// within the internal result box; the canceled checkpoints and staging status are returned to
    /// the outer cleanup state machine as is. New tasks calculate summaries while performing
    /// replication; subsequent uploads reuse the synchronized state, with the complete summary only
    /// being completed after reaching EOF. After cancellation, attempts to synchronize confirmed
    /// prefixes are made within a bounded time limit. If successful, the previous reliable
    /// checkpoint is retained. Any conflicts in final length or summary will disqualify further
    /// uploads, preventing the preservation of changed source content as seemingly credible new
    /// checkpoints. The opening, positioning, and reading of both source and temporary handles
    /// respond to the cancel operation. Temporary errors that occur before the stream is written
    /// still carry the original reliable checkpoint. After successful reading and writing, the
    /// respective handles are closed. Exceptions and cancel operations are still managed by the
    /// endpoint owner for reclaiming resources.
    ///
    /// @author kongweiguang
    pub(super) async fn stream_file(
        &self,
        plan: StreamTransferPlan<'_>,
    ) -> CompactTransferResult<(u64, Option<TransferCheckpoint>)> {
        let StreamTransferPlan {
            context,
            source_session,
            destination_session,
            source,
            checkpoint_source,
            destination_stage,
            staging_token,
            staging_tracker,
            public_destination,
            recovery_destination,
            offset,
            mut hasher,
            base_confirmed,
            source_revision,
            resume_existing,
            report_progress,
            allow_checkpoint,
        } = plan;
        if report_progress {
            context.progress.report(TransferProgressUpdate {
                confirmed_bytes: base_confirmed,
                total_bytes: (context.request.kind == TransferKind::File)
                    .then(|| source_revision.map(|revision| revision.size))
                    .flatten(),
                phase: TransferPhase::Preparing,
                actual_destination: Some(public_destination.clone()),
                checkpoint: context.resume_from.clone(),
                ..TransferProgressUpdate::default()
            });
        }
        let staging_owner = context
            .resume_from
            .as_ref()
            .map(|checkpoint| checkpoint.staging_owner.clone())
            .unwrap_or_else(|| context.transfer_id.clone());
        let mut staging_artifact = StagingArtifact::new(
            destination_stage.clone(),
            staging_owner.clone(),
            staging_token.clone(),
            StagingKind::File,
        )
        .map_err(|error| {
            transfer_error(
                error,
                context.resume_from.clone(),
                Some(public_destination.clone()),
            )
        })?;
        if let Some(actual_destination) = recovery_destination {
            staging_artifact
                .register_recovery(context, actual_destination)
                .await
                .map_err(|error| {
                    transfer_error(
                        error,
                        context.resume_from.clone(),
                        Some(public_destination.clone()),
                    )
                })?;
        }
        if resume_existing {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    return Err(Box::new(cancelled(context.resume_from.clone(), Some(public_destination.clone()))));
                }
                result = destination_session.verify_staging_marker(&staging_artifact) => {
                    result.map_err(|error| Box::new(verification_error(
                        error,
                        context.resume_from.clone(),
                        public_destination,
                    )))?;
                }
            }
            if !staging_tracker.contains(destination_stage) {
                let mut staging_artifact = staging_artifact;
                staging_artifact.stage_owned = true;
                staging_tracker.register(staging_artifact);
            }
        } else {
            if !staging_tracker.contains(destination_stage) {
                staging_tracker.register(staging_artifact.clone());
                if context.cancellation.is_cancelled() {
                    return Err(Box::new(cancelled(
                        context.resume_from.clone(),
                        Some(public_destination.clone()),
                    )));
                }
                destination_session
                    .create_staging_marker(&staging_artifact, &context.cancellation)
                    .await
                    .map_err(|error| {
                        transfer_error(error, None, Some(public_destination.clone()))
                    })?;
            }
        }
        if context.cancellation.is_cancelled() {
            return Err(Box::new(cancelled(
                context.resume_from.clone(),
                Some(public_destination.clone()),
            )));
        }
        let Some(opened_reader) =
            await_unless_cancelled(&context.cancellation, source_session.open_reader(source)).await
        else {
            return Err(Box::new(cancelled(
                context.resume_from.clone(),
                Some(public_destination.clone()),
            )));
        };
        let mut reader = opened_reader.map_err(|error| {
            Box::new(verification_error(
                error,
                context.resume_from.clone(),
                public_destination,
            ))
        })?;
        if offset > 0 {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    return Err(Box::new(cancelled(
                        context.resume_from.clone(),
                        Some(public_destination.clone()),
                    )));
                }
                result = reader.seek(SeekFrom::Start(offset)) => {
                    result.map_err(|error| verification_error(
                        map_endpoint_io_error(source, error), context.resume_from.clone(), public_destination,
                    ))?;
                }
            }
        }
        let mut writer = tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => {
                return Err(Box::new(cancelled(
                    context.resume_from.clone(),
                    Some(public_destination.clone()),
                )));
            }
            result = destination_session.open_writer(destination_stage, !resume_existing) => {
                result.map_err(|error| verification_error(
                    error, context.resume_from.clone(), public_destination,
                ))?
            }
        };
        if !resume_existing {
            staging_tracker.mark_stage_created(destination_stage);
        }
        if !resume_existing
            && let Err(error) = destination_session
                .set_permissions(destination_stage, Some(0o600))
                .await
        {
            drop(writer);
            return Err(Box::new(transfer_error(
                error,
                None,
                Some(public_destination.clone()),
            )));
        }
        if offset > 0 {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    return Err(Box::new(cancelled(
                        context.resume_from.clone(),
                        Some(public_destination.clone()),
                    )));
                }
                result = writer.seek(SeekFrom::Start(offset)) => {
                    result.map_err(|error| verification_error(
                        map_endpoint_io_error(destination_stage, error), context.resume_from.clone(), public_destination,
                    ))?;
                }
            }
        }

        let packet_bytes = context
            .sftp_policy
            .map(|policy| policy.packet_bytes() as usize)
            .unwrap_or(COPY_BUFFER_BYTES);
        let mut buffer = vec![0_u8; packet_bytes];
        let mut copied = 0_u64;
        let mut confirmed = offset;
        let mut last_checkpoint_at = offset;
        let mut checkpoint = context.resume_from.clone();
        let mut interrupted = false;
        loop {
            if context.cancellation.is_cancelled() {
                interrupted = true;
                break;
            }
            let read = tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    interrupted = true;
                    break;
                }
                result = reader.read(&mut buffer) => result.map_err(|error| {
                    transfer_error(
                        map_endpoint_io_error(source, error),
                        checkpoint.clone(),
                        Some(public_destination.clone()),
                    )
                })?,
            };
            if read == 0 {
                break;
            }
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    interrupted = true;
                    break;
                }
                result = writer.write_all(&buffer[..read]) => result.map_err(|error| {
                    transfer_error(
                        map_endpoint_io_error(destination_stage, error),
                        checkpoint.clone(),
                        Some(public_destination.clone()),
                    )
                })?,
            }
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    interrupted = true;
                    break;
                }
                result = writer.flush() => result.map_err(|error| {
                    transfer_error(
                        map_endpoint_io_error(destination_stage, error),
                        checkpoint.clone(),
                        Some(public_destination.clone()),
                    )
                })?,
            }
            hasher.update(&buffer[..read]);
            copied = copied.saturating_add(read as u64);
            confirmed = confirmed.saturating_add(read as u64);

            let checkpoint_due = allow_checkpoint
                && source_revision.is_some_and(|revision| {
                    confirmed.saturating_sub(last_checkpoint_at) >= CHECKPOINT_INTERVAL_BYTES
                        || confirmed == revision.size
                });
            if checkpoint_due && let Some(revision) = source_revision {
                tokio::select! {
                    biased;
                    _ = context.cancellation.cancelled() => {
                        interrupted = true;
                        break;
                    }
                    result = destination_session.sync_file(destination_stage) => result.map_err(|error| {
                        transfer_error(
                            error,
                            checkpoint.clone(),
                            Some(public_destination.clone()),
                        )
                    })?,
                }
                checkpoint = Some(TransferCheckpoint {
                    source_revision: revision.clone(),
                    confirmed_bytes: confirmed,
                    confirmed_prefix_sha256: sha256_hex(hasher.clone().finalize().as_slice()),
                    staging_owner: staging_owner.clone(),
                    staging_destination: destination_stage.clone(),
                    staging_token: staging_token.clone(),
                    actual_destination: public_destination.clone(),
                });
                if let (Some(source), Some(checkpoint)) = (checkpoint_source, checkpoint.as_ref()) {
                    self.resume_hashes.insert(source, checkpoint, &hasher);
                }
                last_checkpoint_at = confirmed;
            }
            if report_progress {
                context.progress.report(TransferProgressUpdate {
                    confirmed_bytes: base_confirmed.saturating_add(copied),
                    total_bytes: if context.request.kind == TransferKind::File {
                        source_revision.map(|revision| revision.size)
                    } else {
                        None
                    },
                    phase: TransferPhase::Transferring,
                    actual_destination: Some(public_destination.clone()),
                    checkpoint: checkpoint.clone(),
                    ..TransferProgressUpdate::default()
                });
            }
        }
        if !interrupted {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => interrupted = true,
                result = reader.shutdown() => result.map_err(|error| {
                    transfer_error(
                        map_endpoint_io_error(source, error),
                        checkpoint.clone(),
                        Some(public_destination.clone()),
                    )
                })?,
            }
        }
        drop(reader);
        if !interrupted {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => interrupted = true,
                result = writer.flush() => result.map_err(|error| {
                    transfer_error(
                        map_endpoint_io_error(destination_stage, error),
                        checkpoint.clone(),
                        Some(public_destination.clone()),
                    )
                })?,
            }
        }
        if !interrupted {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => interrupted = true,
                result = writer.shutdown() => result.map_err(|error| {
                    transfer_error(
                        map_endpoint_io_error(destination_stage, error),
                        checkpoint.clone(),
                        Some(public_destination.clone()),
                    )
                })?,
            }
        }
        drop(writer);
        if !interrupted {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => interrupted = true,
                result = destination_session.sync_file(destination_stage) => result.map_err(|error| {
                    transfer_error(error, checkpoint.clone(), Some(public_destination.clone()))
                })?,
            }
        }
        if interrupted {
            if allow_checkpoint
                && confirmed > last_checkpoint_at
                && let Some(revision) = source_revision
            {
                let deadline = Instant::now() + Duration::from_secs(2);
                let deadline = context
                    .shutdown_deadline()
                    .map_or(deadline, |limit| limit.min(deadline));
                match tokio::time::timeout_at(
                    deadline,
                    destination_session.sync_file(destination_stage),
                )
                .await
                {
                    Ok(Ok(())) => {
                        checkpoint = Some(TransferCheckpoint {
                            source_revision: revision.clone(),
                            confirmed_bytes: confirmed,
                            confirmed_prefix_sha256: sha256_hex(
                                hasher.clone().finalize().as_slice(),
                            ),
                            staging_owner,
                            staging_destination: destination_stage.clone(),
                            staging_token,
                            actual_destination: public_destination.clone(),
                        });
                        if let (Some(source), Some(checkpoint)) =
                            (checkpoint_source, checkpoint.as_ref())
                        {
                            self.resume_hashes.insert(source, checkpoint, &hasher);
                        }
                    }
                    Ok(Err(error)) => tracing::warn!(
                        error_code = error.public_code().as_str(),
                        "暂停时无法同步最新确认前缀，保留上一个检查点"
                    ),
                    Err(_) => tracing::warn!("暂停时同步最新确认前缀超时，保留上一个检查点"),
                }
            }
            return Err(Box::new(cancelled(
                checkpoint,
                Some(public_destination.clone()),
            )));
        }
        if let Some(revision) = source_revision.filter(|_| allow_checkpoint)
            && confirmed == revision.size
        {
            let mut completed_revision = revision.clone();
            completed_revision.content_digest =
                Some(sha256_hex(hasher.clone().finalize().as_slice()));
            checkpoint = Some(TransferCheckpoint {
                source_revision: completed_revision,
                confirmed_bytes: confirmed,
                confirmed_prefix_sha256: sha256_hex(hasher.clone().finalize().as_slice()),
                staging_owner,
                staging_destination: destination_stage.clone(),
                staging_token,
                actual_destination: public_destination.clone(),
            });
            if let (Some(source), Some(checkpoint)) = (checkpoint_source, checkpoint.as_ref()) {
                self.resume_hashes.insert(source, checkpoint, &hasher);
            }
        }
        if let Some(revision) = source_revision
            && (confirmed != revision.size
                || revision.content_digest.as_ref().is_some_and(|expected| {
                    sha256_hex(hasher.clone().finalize().as_slice()) != expected.as_str()
                }))
        {
            return Err(Box::new(transfer_error(
                AppError::conflict("传输流长度或内容与源文件版本不一致"),
                None,
                Some(public_destination.clone()),
            )));
        }
        Ok((copied, checkpoint))
    }
}

#[async_trait::async_trait]
impl TransferBackend for SftpTransferBackend {
    /// Reuse the same limited streaming backend to handle local connections along with SSH/SFTP communications. Containers are still connected to the queue through a separate backend.
    ///
    /// @author kongweiguang
    fn supports(&self, request: &TransferRequest) -> bool {
        let local_or_remote = |endpoint: &FileEndpoint| {
            matches!(
                endpoint,
                FileEndpoint::Local { .. } | FileEndpoint::Remote { .. }
            )
        };
        local_or_remote(&request.source) && local_or_remote(&request.destination)
    }

    /// Requests that involve only remote endpoints will require an SFTP policy quota. Local replication will only occupy resources within the normal queue concurrency limit.
    ///
    /// @author kongweiguang
    fn uses_sftp_policy(&self, request: &TransferRequest) -> bool {
        self.supports(request)
            && (matches!(request.source, FileEndpoint::Remote { .. })
                || matches!(request.destination, FileEndpoint::Remote { .. }))
    }

    /// Only those unknown files that were submitted are checked. If there is no complete source
    /// summary, the unknown files will be retained, and no further transmission, replay, or cleanup
    /// will be performed. The directory merge may have been carried out individually; the current
    /// file summary is insufficient to fully represent the entire tree structure. Therefore, an
    /// “Insufficient” result is returned. Retrying the task can use the same temporary owner used
    /// in the original submission. The trusted identity comes from the original checkpoints and
    /// naming conventions, not from the current queue ID.
    ///
    /// @author kongweiguang
    async fn inspect_recovery(
        &self,
        record: &TransferRecoveryRecord,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> AppResult<TransferRecoveryInspection> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输恢复核对已取消"));
        }
        let Some((destination, expected_sha256, expected_size)) = recovery_file_evidence(record)
        else {
            return Ok(TransferRecoveryInspection::Insufficient);
        };
        if !self.supports(&record.request) {
            return Ok(TransferRecoveryInspection::Insufficient);
        }

        let mut config = SftpClientConfig::default();
        if let Some(timeout) = record.request.idle_timeout_seconds {
            config.request_timeout_secs = u64::from(timeout);
        }
        let session =
            EndpointSession::open(&self.files, destination, &cancellation, config).await?;
        let inspection = inspect_recovery_destination(
            &session,
            destination,
            expected_size,
            expected_sha256,
            &cancellation,
        )
        .await;
        let cleanup = session
            .close_until(Instant::now() + Duration::from_secs(5))
            .await;
        match (inspection, cleanup) {
            (Ok(inspection), Ok(())) => Ok(inspection),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(cleanup_error)) => {
                tracing::warn!(
                    inspection_error_code = error.public_code().as_str(),
                    error_code = cleanup_error.public_code().as_str(),
                    "恢复核对失败后 SFTP endpoint 关闭仍待连接服务处理"
                );
                Err(cleanup_error)
            }
        }
    }

    /// Each queue attempts to establish endpoint connections independently, releasing the SFTP
    /// channel and its exclusive SSH lease before returning. For local replication, the default
    /// client parameters are used, and no SSH routes are opened for placeholder configurations. The
    /// internal transmission helper's boxed errors are resolved here, ensuring that the application
    /// traits and the cleanup/unknown submission classification contract remain unchanged. The
    /// temporary storage of physical cleanup and the release of journal receipts are separated;
    /// only the hash state is retained for the resumable results at the end.
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        context: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        let requires_sftp_policy = matches!(context.request.source, FileEndpoint::Remote { .. })
            || matches!(context.request.destination, FileEndpoint::Remote { .. });
        let policy = context.sftp_policy;
        if requires_sftp_policy && policy.is_none() {
            return Err(transfer_error(
                AppError::infrastructure("SFTP 传输缺少入队时策略快照"),
                context.resume_from.clone(),
                context.actual_destination.clone(),
            ));
        }
        let request_idle_timeout = context.request.idle_timeout_seconds;
        let source_config = policy
            .map(|snapshot| sftp_client_config(snapshot, request_idle_timeout))
            .unwrap_or_default();
        let source_session = EndpointSession::open(
            &self.files,
            &context.request.source,
            &context.cancellation,
            source_config,
        )
        .await
        .map_err(|error| {
            transfer_error(
                error,
                context.resume_from.clone(),
                context.actual_destination.clone(),
            )
        })?;
        let destination_config = policy
            .map(|snapshot| sftp_client_config(snapshot, request_idle_timeout))
            .unwrap_or_default();
        let destination_session = match EndpointSession::open(
            &self.files,
            &context.request.destination,
            &context.cancellation,
            destination_config,
        )
        .await
        {
            Ok(session) => session,
            Err(error) => {
                let deadline = context
                    .shutdown_deadline()
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
                let source_close = source_session.close_until(deadline).await;
                let failure = transfer_error(
                    error,
                    context.resume_from.clone(),
                    context.actual_destination.clone(),
                );
                if let Err(close_error) = source_close {
                    tracing::error!(
                        error_code = close_error.public_code().as_str(),
                        "打开目标端点失败后仍未确认源连接关闭"
                    );
                    let cleanup = pending_cleanup_for_sessions(&[&source_session])
                        // The local endpoint does not have a route/sub-channel owner. Therefore, closing the path itself is stateless and successful.
                        .unwrap_or(TransferCleanupState::Released);
                    return Err(with_pending_cleanup(failure, cleanup));
                }
                return Err(failure);
            }
        };
        let staging = StagingCleanupTracker::default();
        let outcome = self
            .execute_with_sessions(&context, &source_session, &destination_session, &staging)
            .await
            .map_err(|error| *error);
        preserve_staging_for_outcome(&staging, &outcome);
        let artifacts = staging
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let deadline = context
            .shutdown_deadline()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
        let cleanup_owner = Arc::new(SftpTransferCleanup {
            sessions: vec![source_session.clone(), destination_session.clone()],
            staging: staging.clone(),
        });
        let recovery_ownerships = staging.recovery_ownerships();
        let cleanup_result = cleanup_owner.cleanup_until(deadline).await;
        staging
            .release_cleaned_recovery_ownerships(&context.progress, &recovery_ownerships, deadline)
            .await;
        let outcome = if cleanup_result.is_ok() {
            outcome
        } else {
            let cleanup = TransferCleanupState::pending(cleanup_owner.clone());
            match outcome {
                Ok(result) => match context
                    .progress
                    .retain_cleanup_owner(cleanup_owner.clone())
                    .await
                {
                    Ok(()) => Ok(result),
                    Err(_) => Err(TransferExecutionError::Failed(
                        TransferExecutionFailure::new(
                            TransferFailureKind::Internal,
                            false,
                            false,
                            None,
                            Some(result.actual_destination),
                            cleanup,
                        ),
                    )),
                },
                Err(outcome) => Err(with_pending_cleanup(outcome, cleanup)),
            }
        };
        let retained = match &outcome {
            Err(TransferExecutionError::Cancelled { checkpoint, .. }) => checkpoint.as_ref(),
            Err(TransferExecutionError::Failed(failure)) if failure.resumable() => {
                failure.checkpoint()
            }
            _ => None,
        };
        self.resume_hashes
            .finish_attempt(&artifacts, context.resume_from.as_ref(), retained);
        outcome
    }
}

#[cfg(test)]
#[path = "../../tests/unit/private_transfer.rs"]
mod private_tests;

#[cfg(test)]
#[path = "../../tests/unit/transfer_verification.rs"]
mod verification_tests;

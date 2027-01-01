//! Directory transfer, item-by-item merging, and publication of the tree structure.
//!
//! Ensure that the check for compliance with source standards occurs before temporary storage and
//! publication. Verify and decommission the orphan files before release. If the process fails,
//! restore permissions and hand over the items to `StagingCleanupTracker` for reclaiming.
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use kerminal_application::{
    AppError,
    transfers::{
        TransferExecutionContext, TransferExecutionError, TransferExecutionResult, TransferPhase,
        TransferProgressUpdate,
    },
};
use kerminal_domain::files::{FileEndpoint, FileEntryKind};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    CompactTransferResult, CopyFileIntoTreePlan, MergeStagedDirectoryPlan, SftpTransferBackend,
    StreamTransferPlan, effective_sftp_options,
    endpoint_session::{CommitFailure, EndpointSession, FileCommitMode},
    errors::{cancelled, transfer_error, unknown_commit},
    paths::{
        apply_source_modified_time, create_staging_sibling,
        ensure_directory_destination_outside_source, register_source_directory,
        resolve_source_object, sibling_child, temporary_sibling,
    },
    recovery::confirm_source_revision,
    staging::{
        DirectoryMergeFrame, StagingArtifact, StagingCleanupTracker, StagingKind,
        apply_staging_directory_modes, restore_staging_directory_modes,
    },
};

impl SftpTransferBackend {
    /// The directory should be copied completely to the staging folder at the same level, with no
    /// conflicts. Existing directories should be merged based on file atomicity. Before proceeding,
    /// it is necessary to perform a containment check between the source root and the target’s
    /// actual parent directory. If the target leaf node is not standardized, and the gate ownership
    /// was registered earlier than the stage ownership, the root ownership should be permanently
    /// registered before creation. Sub-items within the directory should use this root record,
    /// while merges outside the tree should still be registered independently. Renaming the root
    /// directory will involve releasing files from the staging folder as well. Therefore, it is
    /// necessary to verify and decommission any submitted sub-file markers before publishing. The
    /// root marker should be retained until the final submission result is finalized. After the
    /// sub-items are copied, the process remains in the preparation phase for submission. Do not
    /// use the source verification phase to mislead users into thinking that the entire tree is
    /// being pre-scanned. Any internal failures should be reported in a boxed format. Do not skip
    /// any directory items, receipts, permission applications, or atomic release steps.
    ///
    /// @author kongweiguang
    pub(super) async fn transfer_directory(
        &self,
        context: &TransferExecutionContext,
        source_session: &EndpointSession,
        destination_session: &EndpointSession,
        destination: FileEndpoint,
        merge_existing: bool,
        staging_tracker: &StagingCleanupTracker,
    ) -> CompactTransferResult<TransferExecutionResult> {
        if context.resume_from.is_some() {
            return Err(Box::new(transfer_error(
                AppError::unsupported("目录传输尚无可信的多文件恢复清单"),
                None,
                Some(destination),
            )));
        }
        let options = effective_sftp_options(
            &context.request.source,
            &context.request.destination,
            context.source_sftp.as_ref(),
            context.destination_sftp.as_ref(),
        );
        let (source_root, source_root_metadata) = resolve_source_object(
            source_session,
            &context.request.source,
            options.follow_source_symlinks,
            None,
        )
        .await
        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
        if source_root_metadata.kind != FileEntryKind::Directory {
            return Err(Box::new(transfer_error(
                AppError::conflict("目录传输源不是普通目录"),
                None,
                Some(destination),
            )));
        }
        ensure_directory_destination_outside_source(
            source_session,
            destination_session,
            &source_root,
            &destination,
        )
        .await
        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
        let source_scope = options.follow_source_symlinks.then(|| source_root.clone());
        let staging = create_staging_sibling(&destination, &context.transfer_id)
            .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
        let staging_token = Uuid::new_v4().simple().to_string();
        let mut root_artifact = StagingArtifact::new(
            staging.clone(),
            context.transfer_id.clone(),
            staging_token,
            StagingKind::Tree,
        )
        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
        root_artifact
            .register_recovery(context, &destination)
            .await
            .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
        staging_tracker.register(root_artifact.clone());
        if context.cancellation.is_cancelled() {
            return Err(Box::new(cancelled(None, Some(destination))));
        }
        let mut total_bytes = 0_u64;
        let mut source_directory_modes = HashMap::new();
        let mut source_directory_mtimes = HashMap::new();
        let mut staging_directories_postorder = Vec::new();
        let stage_result = async {
            destination_session
                .create_staging_marker(&root_artifact, &context.cancellation)
                .await
                .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
            destination_session
                .create_directory(&staging)
                .await
                .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
            staging_tracker.mark_stage_created(&staging);
            destination_session
                .set_permissions(&staging, Some(0o700))
                .await
                .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
            let mut pending = vec![(source_root.clone(), staging.clone(), false, 0_usize)];
            let mut visited_source_directories = HashSet::new();
            while let Some((source_directory, staging_directory, visited, depth)) = pending.pop() {
                if context.cancellation.is_cancelled() {
                    return Err(Box::new(cancelled(None, Some(destination.clone()))));
                }
                if visited {
                    let source_metadata = source_session
                        .metadata(&source_directory)
                        .await
                        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?
                        .ok_or_else(|| {
                            transfer_error(
                                AppError::not_found("目录传输源在读取期间消失"),
                                None,
                                Some(destination.clone()),
                            )
                        })?;
                    if source_metadata.kind != FileEntryKind::Directory {
                        return Err(Box::new(transfer_error(
                            AppError::conflict("目录传输源在遍历期间改变了类型"),
                            None,
                            Some(destination.clone()),
                        )));
                    }
                    source_directory_modes
                        .insert(staging_directory.clone(), source_metadata.permissions);
                    source_directory_mtimes
                        .insert(staging_directory.clone(), source_metadata.modified_seconds);
                    staging_directories_postorder.push(staging_directory.clone());
                    continue;
                }
                register_source_directory(
                    &mut visited_source_directories,
                    &source_directory,
                    depth,
                )
                .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
                pending.push((
                    source_directory.clone(),
                    staging_directory.clone(),
                    true,
                    depth,
                ));
                let entries = source_session
                    .list_children(&source_directory)
                    .await
                    .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
                for (listed_child, name, listed_kind, size) in entries {
                    let (source_child, kind) = if listed_kind == FileEntryKind::Symlink {
                        if !options.follow_source_symlinks {
                            return Err(Box::new(transfer_error(
                                AppError::unsupported("目录传输的源符号链接跟随未启用"),
                                None,
                                Some(destination.clone()),
                            )));
                        }
                        let (resolved, metadata) = resolve_source_object(
                            source_session,
                            &listed_child,
                            true,
                            source_scope.as_ref(),
                        )
                        .await
                        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
                        (resolved, metadata.kind)
                    } else {
                        (listed_child, listed_kind)
                    };
                    let staging_child = sibling_child(&staging_directory, &name)
                        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
                    match kind {
                        FileEntryKind::Directory => {
                            destination_session
                                .create_directory(&staging_child)
                                .await
                                .map_err(|error| {
                                    transfer_error(error, None, Some(destination.clone()))
                                })?;
                            destination_session
                                .set_permissions(&staging_child, Some(0o700))
                                .await
                                .map_err(|error| {
                                    transfer_error(error, None, Some(destination.clone()))
                                })?;
                            pending.push((source_child, staging_child, false, depth + 1));
                        }
                        FileEntryKind::File => {
                            self.copy_file_into_tree(CopyFileIntoTreePlan {
                                context,
                                source_session,
                                destination_session,
                                source: &source_child,
                                destination_in_tree: &staging_child,
                                public_destination: &destination,
                                total_bytes: &mut total_bytes,
                                staging_tracker,
                                preserve_mtime: options.preserve_mtime,
                            })
                            .await?;
                            let _ = size;
                        }
                        FileEntryKind::Symlink => {
                            return Err(Box::new(transfer_error(
                                AppError::conflict("规范化后的源目录项仍是符号链接"),
                                None,
                                Some(destination.clone()),
                            )));
                        }
                        FileEntryKind::Other => {
                            return Err(Box::new(transfer_error(
                                AppError::unsupported("目录包含当前不支持的特殊文件"),
                                None,
                                Some(destination.clone()),
                            )));
                        }
                    }
                }
            }
            Ok::<(), Box<TransferExecutionError>>(())
        }
        .await;

        stage_result?;
        if context.cancellation.is_cancelled() {
            return Err(Box::new(cancelled(None, Some(destination))));
        }
        context.progress.report(TransferProgressUpdate {
            confirmed_bytes: total_bytes,
            total_bytes: Some(total_bytes),
            phase: TransferPhase::Preparing,
            actual_destination: Some(destination.clone()),
            ..TransferProgressUpdate::default()
        });
        if merge_existing {
            let merge_result = self
                .merge_staged_directory(MergeStagedDirectoryPlan {
                    context,
                    destination_session,
                    staging: &staging,
                    destination: &destination,
                    total_bytes,
                    staging_tracker,
                    source_directory_modes: &source_directory_modes,
                    source_directory_mtimes: &source_directory_mtimes,
                    preserve_mtime: options.preserve_mtime,
                })
                .await;
            let changed = match merge_result {
                Ok(changed) => changed,
                Err(CommitFailure::Unknown(error)) => {
                    return Err(Box::new(unknown_commit(error, Some(destination))));
                }
                Err(CommitFailure::Known(error)) => {
                    return Err(Box::new(transfer_error(error, None, Some(destination))));
                }
            };
            let barrier = if changed {
                context.progress.finish_commit().await
            } else {
                context.progress.finish_no_changes().await
            };
            if let Err(error) = barrier {
                return Err(Box::new(transfer_error(error, None, Some(destination))));
            }
            Ok(TransferExecutionResult {
                actual_destination: destination,
                total_bytes: Some(total_bytes),
                skipped: false,
                unchanged: !changed,
            })
        } else {
            staging_tracker
                .retire_committed_file_markers_before_tree_publish(
                    destination_session,
                    &staging,
                    &context.cancellation,
                )
                .await
                .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
            if context.cancellation.is_cancelled() {
                return Err(Box::new(cancelled(None, Some(destination.clone()))));
            }
            context
                .progress
                .begin_commit(destination.clone(), total_bytes, Some(total_bytes), None)
                .await
                .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
            let deferred_root_mode = match apply_staging_directory_modes(
                destination_session,
                &staging_directories_postorder,
                &staging,
                &source_directory_modes,
                &source_directory_mtimes,
                options.preserve_mtime,
            )
            .await
            {
                Ok(mode) => mode,
                Err(error) => {
                    if let Err(restore_error) = restore_staging_directory_modes(
                        destination_session,
                        &staging_directories_postorder,
                    )
                    .await
                    {
                        tracing::warn!(
                            error_code = restore_error.public_code().as_str(),
                            "目录权限应用失败后，暂存权限恢复仍待清理 owner 重试"
                        );
                    }
                    context
                        .progress
                        .confirm_no_change()
                        .await
                        .map_err(|acknowledgment| {
                            transfer_error(acknowledgment, None, Some(destination.clone()))
                        })?;
                    return Err(Box::new(transfer_error(error, None, Some(destination))));
                }
            };
            match destination_session
                .commit_directory(&staging, &destination)
                .await
            {
                Ok(()) => {
                    staging_tracker.mark_committed(&staging);
                    // In macOS, renaming directories without write permissions is prohibited. Root
                    // directory permissions can only be applied to the official target after atomic
                    // release. If permission application fails due to already published data, the
                    // result must be reported as unknown. It is not possible to achieve a
                    // pseudo-success or roll back the published content.
                    if let Err(error) = destination_session
                        .set_permissions(&destination, deferred_root_mode)
                        .await
                    {
                        return Err(Box::new(unknown_commit(error, Some(destination))));
                    }
                    context
                        .progress
                        .record_committed_entry(total_bytes)
                        .await
                        .map_err(|error| unknown_commit(error, Some(destination.clone())))?;
                    context
                        .progress
                        .finish_commit()
                        .await
                        .map_err(|error| transfer_error(error, None, Some(destination.clone())))?;
                    Ok(TransferExecutionResult {
                        actual_destination: destination,
                        total_bytes: Some(total_bytes),
                        skipped: false,
                        unchanged: false,
                    })
                }
                Err(CommitFailure::Unknown(error)) => {
                    Err(Box::new(unknown_commit(error, Some(destination))))
                }
                Err(CommitFailure::Known(error)) => {
                    if let Err(restore_error) = restore_staging_directory_modes(
                        destination_session,
                        &staging_directories_postorder,
                    )
                    .await
                    {
                        tracing::warn!(
                            error_code = restore_error.public_code().as_str(),
                            "目录原子发布确认未发生后，暂存权限恢复仍待清理 owner 重试"
                        );
                    }
                    context
                        .progress
                        .confirm_no_change()
                        .await
                        .map_err(|acknowledgment| {
                            transfer_error(acknowledgment, None, Some(destination.clone()))
                        })?;
                    Err(Box::new(transfer_error(error, None, Some(destination))))
                }
            }
        }
    }

    /// The files in the directory are directly streamed into the private staging area. Only
    /// property checks are performed before and after copying, thereby avoiding the need to read
    /// the entire content of each file individually. Using the same tree-level operation plan
    /// ensures that progress references and cleanup operations do not conflict with each other
    /// during multi-parameter calls.
    ///
    /// @author kongweiguang
    async fn copy_file_into_tree(
        &self,
        plan: CopyFileIntoTreePlan<'_>,
    ) -> CompactTransferResult<()> {
        let CopyFileIntoTreePlan {
            context,
            source_session,
            destination_session,
            source,
            destination_in_tree,
            public_destination,
            total_bytes,
            staging_tracker,
            preserve_mtime,
        } = plan;
        let metadata = source_session
            .metadata(source)
            .await
            .map_err(|error| transfer_error(error, None, Some(public_destination.clone())))?
            .ok_or_else(|| {
                transfer_error(
                    AppError::not_found("目录中的源文件不存在"),
                    None,
                    Some(public_destination.clone()),
                )
            })?;
        if metadata.kind != FileEntryKind::File {
            return Err(Box::new(transfer_error(
                AppError::conflict("目录项在传输期间改变了类型"),
                None,
                Some(public_destination.clone()),
            )));
        }
        let source_revision = metadata.revision();
        let temporary = temporary_sibling(destination_in_tree)
            .map_err(|error| transfer_error(error, None, Some(public_destination.clone())))?;
        let copied = self
            .stream_file(StreamTransferPlan {
                context,
                source_session,
                destination_session,
                source,
                checkpoint_source: None,
                destination_stage: &temporary,
                staging_token: Uuid::new_v4().simple().to_string(),
                staging_tracker,
                public_destination,
                recovery_destination: None,
                offset: 0,
                hasher: Sha256::new(),
                base_confirmed: *total_bytes,
                source_revision: Some(&source_revision),
                resume_existing: false,
                report_progress: true,
                allow_checkpoint: false,
            })
            .await;
        match copied {
            Ok((bytes, _)) => {
                confirm_source_revision(source_session, source, &metadata)
                    .await
                    .map_err(|error| {
                        transfer_error(error, None, Some(public_destination.clone()))
                    })?;
                *total_bytes = total_bytes.saturating_add(bytes);
                if let Err(error) = apply_source_modified_time(
                    destination_session,
                    &temporary,
                    &metadata,
                    preserve_mtime,
                )
                .await
                {
                    return Err(Box::new(transfer_error(
                        error,
                        None,
                        Some(public_destination.clone()),
                    )));
                }
                if let Err(error) = destination_session
                    .set_permissions(&temporary, metadata.permissions)
                    .await
                {
                    return Err(Box::new(transfer_error(
                        error,
                        None,
                        Some(public_destination.clone()),
                    )));
                }
                match destination_session
                    .commit_file(
                        &self.files,
                        &temporary,
                        destination_in_tree,
                        FileCommitMode::CreateNew,
                        context.cancellation.clone(),
                    )
                    .await
                {
                    Ok(()) => {
                        staging_tracker.mark_committed(&temporary);
                        Ok(())
                    }
                    Err(CommitFailure::Known(error)) => Err(Box::new(transfer_error(
                        error,
                        None,
                        Some(public_destination.clone()),
                    ))),
                    Err(CommitFailure::Unknown(error)) => Err(Box::new(unknown_commit(
                        error,
                        Some(public_destination.clone()),
                    ))),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Merge the staging tree by items, and record server receipts for each item. Only the mtime
    /// and permissions of new directories will be restored; metadata of existing directories will
    /// not be overwritten. The parameter plan only includes input snapshots from single directory
    /// merges. Directory items are submitted one by one, and if a failure occurs, the existing
    /// submissions remain intact.
    ///
    /// @author kongweiguang
    async fn merge_staged_directory(
        &self,
        plan: MergeStagedDirectoryPlan<'_>,
    ) -> Result<bool, CommitFailure> {
        let MergeStagedDirectoryPlan {
            context,
            destination_session,
            staging,
            destination,
            total_bytes,
            staging_tracker,
            source_directory_modes,
            source_directory_mtimes,
            preserve_mtime,
        } = plan;
        let mut pending = vec![DirectoryMergeFrame {
            source: staging.clone(),
            destination: destination.clone(),
            created_permissions: None,
            created_modified_seconds: None,
            postorder: false,
        }];
        let mut changed = false;
        while let Some(frame) = pending.pop() {
            if frame.postorder {
                if let Some(seconds) = frame.created_modified_seconds {
                    destination_session
                        .set_modified_time(&frame.destination, seconds)
                        .await
                        .map_err(CommitFailure::Known)?;
                }
                if let Some(mode) = frame.created_permissions {
                    destination_session
                        .set_permissions(&frame.destination, Some(mode))
                        .await
                        .map_err(CommitFailure::Known)?;
                }
                continue;
            }
            if context.cancellation.is_cancelled() {
                return Err(CommitFailure::Known(AppError::cancelled("目录合并已取消")));
            }
            let entries = destination_session
                .list_children(&frame.source)
                .await
                .map_err(CommitFailure::Known)?;
            if context.cancellation.is_cancelled() {
                return Err(CommitFailure::Known(AppError::cancelled("目录合并已取消")));
            }
            pending.push(DirectoryMergeFrame {
                source: frame.source.clone(),
                destination: frame.destination.clone(),
                created_permissions: frame.created_permissions,
                created_modified_seconds: frame.created_modified_seconds,
                postorder: true,
            });
            for (source_child, name, kind, size) in entries {
                if context.cancellation.is_cancelled() {
                    return Err(CommitFailure::Known(AppError::cancelled("目录合并已取消")));
                }
                if staging_tracker.is_marker_endpoint(&source_child) {
                    continue;
                }
                let destination_child =
                    sibling_child(&frame.destination, &name).map_err(CommitFailure::Known)?;
                match kind {
                    FileEntryKind::Directory => {
                        let source_metadata = destination_session
                            .metadata(&source_child)
                            .await
                            .map_err(CommitFailure::Known)?
                            .ok_or_else(|| {
                                CommitFailure::Known(AppError::not_found(
                                    "目录暂存项在合并期间消失",
                                ))
                            })?;
                        if source_metadata.kind != FileEntryKind::Directory {
                            return Err(CommitFailure::Known(AppError::conflict(
                                "目录暂存项在合并期间改变了类型",
                            )));
                        }
                        match destination_session.metadata(&destination_child).await {
                            Ok(Some(metadata)) if metadata.kind == FileEntryKind::Directory => {
                                pending.push(DirectoryMergeFrame {
                                    source: source_child,
                                    destination: destination_child,
                                    created_permissions: None,
                                    created_modified_seconds: None,
                                    postorder: false,
                                });
                                continue;
                            }
                            Ok(Some(_)) => {
                                return Err(CommitFailure::Known(AppError::conflict(
                                    "目录合并目标类型不匹配",
                                )));
                            }
                            Ok(None) => {}
                            Err(error) => return Err(CommitFailure::Known(error)),
                        }
                        let created_permissions = source_directory_modes
                            .get(&source_child)
                            .copied()
                            .ok_or_else(|| {
                                CommitFailure::Known(AppError::conflict(
                                    "目录权限快照缺少已遍历的暂存目录",
                                ))
                            })?;
                        let created_modified_seconds = if preserve_mtime {
                            Some(
                                source_directory_mtimes
                                    .get(&source_child)
                                    .copied()
                                    .flatten()
                                    .ok_or_else(|| {
                                        CommitFailure::Known(AppError::unsupported(
                                            "源目录未提供可保留的修改时间",
                                        ))
                                    })?,
                            )
                        } else {
                            None
                        };
                        context
                            .progress
                            .begin_commit(destination.clone(), total_bytes, Some(total_bytes), None)
                            .await
                            .map_err(CommitFailure::Known)?;
                        match destination_session
                            .create_directory_for_commit(&destination_child)
                            .await
                        {
                            Ok(()) => {
                                context.progress.record_committed_entry(0).await.map_err(
                                    |error| {
                                        CommitFailure::Unknown(
                                            AppError::outcome_unknown_with_source(
                                                "目录项已创建但提交回执未被队列确认",
                                                error,
                                            ),
                                        )
                                    },
                                )?;
                                changed = true;
                            }
                            Err(CommitFailure::Known(error)) => {
                                context
                                    .progress
                                    .confirm_no_change()
                                    .await
                                    .map_err(CommitFailure::Known)?;
                                return Err(CommitFailure::Known(error));
                            }
                            Err(CommitFailure::Unknown(error)) => {
                                return Err(CommitFailure::Unknown(error));
                            }
                        }
                        pending.push(DirectoryMergeFrame {
                            source: source_child,
                            destination: destination_child,
                            created_permissions,
                            created_modified_seconds,
                            postorder: false,
                        });
                    }
                    FileEntryKind::File => {
                        let metadata = destination_session
                            .metadata(&source_child)
                            .await
                            .map_err(CommitFailure::Known)?
                            .ok_or_else(|| {
                                CommitFailure::Known(AppError::not_found("目录暂存文件不存在"))
                            })?;
                        let exists = destination_session
                            .metadata(&destination_child)
                            .await
                            .map_err(CommitFailure::Known)?;
                        if exists
                            .as_ref()
                            .is_some_and(|item| item.kind != FileEntryKind::File)
                        {
                            return Err(CommitFailure::Known(AppError::conflict(
                                "目录合并文件目标类型不匹配",
                            )));
                        }
                        let temporary =
                            temporary_sibling(&destination_child).map_err(CommitFailure::Known)?;
                        let copied = match self
                            .stream_file(StreamTransferPlan {
                                context,
                                source_session: destination_session,
                                destination_session,
                                source: &source_child,
                                checkpoint_source: None,
                                destination_stage: &temporary,
                                staging_token: Uuid::new_v4().simple().to_string(),
                                staging_tracker,
                                public_destination: destination,
                                recovery_destination: Some(&destination_child),
                                offset: 0,
                                hasher: Sha256::new(),
                                base_confirmed: 0,
                                source_revision: None,
                                resume_existing: false,
                                report_progress: false,
                                allow_checkpoint: false,
                            })
                            .await
                        {
                            Ok(copied) => copied,
                            Err(error) => match *error {
                                TransferExecutionError::Failed(_) => {
                                    return Err(CommitFailure::Known(AppError::infrastructure(
                                        "目录暂存文件复制失败",
                                    )));
                                }
                                TransferExecutionError::Cancelled { .. } => {
                                    return Err(CommitFailure::Known(AppError::cancelled(
                                        "目录合并已取消",
                                    )));
                                }
                            },
                        };
                        if copied.0 != metadata.size || copied.0 != size {
                            return Err(CommitFailure::Known(AppError::conflict(
                                "目录暂存文件在合并期间发生变化",
                            )));
                        }
                        if preserve_mtime {
                            let modified_seconds = metadata.modified_seconds.ok_or_else(|| {
                                CommitFailure::Known(AppError::unsupported(
                                    "目录暂存文件缺少可保留的修改时间",
                                ))
                            })?;
                            destination_session
                                .set_modified_time(&temporary, modified_seconds)
                                .await
                                .map_err(CommitFailure::Known)?;
                        }
                        let replacement_permissions = match exists.as_ref() {
                            Some(existing) => Some(existing.permissions.ok_or_else(|| {
                                CommitFailure::Known(AppError::unsupported(
                                    "现有远端文件未提供权限，无法安全保留后覆盖",
                                ))
                            })?),
                            None => metadata.permissions,
                        };
                        if let Err(error) = destination_session
                            .set_permissions(&temporary, replacement_permissions)
                            .await
                        {
                            return Err(CommitFailure::Known(error));
                        }
                        if context.cancellation.is_cancelled() {
                            return Err(CommitFailure::Known(AppError::cancelled(
                                "目录合并已取消",
                            )));
                        }
                        if let Err(error) = context
                            .progress
                            .begin_commit(destination.clone(), total_bytes, Some(total_bytes), None)
                            .await
                        {
                            return Err(CommitFailure::Known(error));
                        }
                        let mode = if exists.is_some() {
                            FileCommitMode::ReplaceExisting
                        } else {
                            FileCommitMode::CreateNew
                        };
                        match destination_session
                            .commit_file(
                                &self.files,
                                &temporary,
                                &destination_child,
                                mode,
                                context.cancellation.clone(),
                            )
                            .await
                        {
                            Ok(()) => {
                                staging_tracker.mark_committed(&temporary);
                                context
                                    .progress
                                    .record_committed_entry(metadata.size)
                                    .await
                                    .map_err(|error| {
                                        CommitFailure::Unknown(
                                            AppError::outcome_unknown_with_source(
                                                "目录文件已提交但回执未被队列确认",
                                                error,
                                            ),
                                        )
                                    })?;
                                if let Err(error) = staging_tracker
                                    .retire_committed_file_marker(
                                        destination_session,
                                        &temporary,
                                        &context.cancellation,
                                    )
                                    .await
                                {
                                    tracing::warn!(
                                        error_code = error.public_code().as_str(),
                                        "已提交目录文件 marker 清理失败，保留 owner 供关闭重试"
                                    );
                                }
                                changed = true;
                            }
                            Err(CommitFailure::Known(error)) => {
                                context
                                    .progress
                                    .confirm_no_change()
                                    .await
                                    .map_err(CommitFailure::Known)?;
                                return Err(CommitFailure::Known(error));
                            }
                            Err(CommitFailure::Unknown(error)) => {
                                return Err(CommitFailure::Unknown(error));
                            }
                        }
                    }
                    FileEntryKind::Symlink | FileEntryKind::Other => {
                        return Err(CommitFailure::Known(AppError::unsupported(
                            "目录合并遇到不支持的特殊文件",
                        )));
                    }
                }
            }
        }
        Ok(changed)
    }
}

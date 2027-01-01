//! File upload/download planning, conflict pre-checking, batch enqueueing, and queue monitoring/cancellation/reuse of use cases.
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{Context, PathPromptOptions};
use kerminal_core::model::files::{
    ConflictPolicy, FileEndpoint, FileEntryKind, TransferKind, TransferRequest, TransferSummary,
};
use kerminal_core::{
    AppError, AppResult,
    files::FileService,
    platform::external_launch::ExternalTargetLease,
    transfers::{
        TransferOrigin, TransferQueryScope, TransferQueueEvent, TransferRecoveryRecord,
        TransferService,
    },
};
use tokio_util::sync::CancellationToken;

use crate::locale;

use super::{
    FilesPane, UploadSelectionKind, can_transfer_to_other_side, child_endpoint, drag_drop,
    endpoint_name, localized_error, parent_endpoint, render, temporary_host_for_request,
    transfer_refresh::{
        TransferRefreshScope, completed_transfer_refresh_directories, panel_needs_transfer_refresh,
    },
    view_mode,
};

type TransferSnapshot = (
    Vec<TransferSummary>,
    Vec<TransferSummary>,
    AppResult<Vec<TransferRecoveryRecord>>,
);

/// Parallelly read the entire queue of authoritative data, filter views by range, and recover materials. Ensure that manual refreshes and event monitoring use the same snapshot contract.
///
/// @author kongweiguang
async fn fetch_transfer_snapshot(
    service: TransferService,
    scope: TransferQueryScope,
    cancellation: CancellationToken,
) -> AppResult<TransferSnapshot> {
    let rows = service.list().await;
    let visible = if matches!(&scope, TransferQueryScope::All) {
        rows.clone()
    } else {
        service.list_for_scope(&scope).await
    };
    let recovery = service.list_recovery_for_scope(&scope, cancellation).await;
    Ok((rows, visible, recovery))
}

/// Each batch of files always retains the original request lease, preventing the need to switch to the current active host during asynchronous processing.
pub(super) struct TransferEnqueueItem {
    pub(super) name: String,
    pub(super) request: TransferRequest,
    pub(super) external_target_lease: Option<ExternalTargetLease>,
}

/// The batch list is frozen after asynchronous path selection is completed, ensuring that upload and download operations are performed together, thereby avoiding the need to handle individual packets separately.
///
/// @author kongweiguang
pub(super) struct PreparedTransferBatch {
    items: Vec<TransferEnqueueItem>,
    total: usize,
    issues: Vec<String>,
}

/// Pre-checking and pop-up confirmation should ensure that the same snapshot of the browsing panel is used. After any changes occur, the unsubmitted requests must not be directed to a new directory.
#[derive(Clone)]
pub(super) struct TransferTargetSnapshot {
    pub(super) side: usize,
    pub(super) endpoint: FileEndpoint,
    pub(super) generation: u64,
}

/// A batch that has been created but not yet entered the queue; the conflict policy is only changed within this snapshot, and the default values of the queue are not modified.
pub(super) struct TransferBatchPlan {
    pub(super) items: Vec<TransferEnqueueItem>,
    pub(super) total: usize,
    pub(super) included_by_selected_directories: usize,
    pub(super) issues: Vec<String>,
    pub(super) labels: BatchEnqueueLabels,
    pub(super) target: TransferTargetSnapshot,
}

/// It can be revoked before submission. Once added to the queue, you must wait for each acknowledgment message to ensure that the actual results are not lost during the view’s lifecycle.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TransferSubmissionPhase {
    Preparing,
    Enqueuing,
}

/// Only one submission per generation is allowed. Generation isolation applies to late cancellation notifications. The scope of cancellations for changes in the side directory is limited.
pub(super) struct TransferSubmission {
    pub(super) generation: u64,
    pub(super) origin: TransferOrigin,
    pub(super) cancellation: CancellationToken,
    pub(super) related_sides: [bool; 2],
    pub(super) phase: TransferSubmissionPhase,
}

/// Only those batches with confirmed conflicts are retained across frames, and these batches are used for decision-making at the main window level.
pub(super) struct PendingTransferConflict {
    pub(super) plan: TransferBatchPlan,
    pub(super) conflicts: Vec<TransferConflict>,
}

/// It is necessary to distinguish between existing targets and duplicate targets within a batch. This helps prevent the situation where files that have not yet been created are mistakenly reported as existing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferConflictKind {
    Existing,
    Repeated,
}

/// The index only references the same frozen plan, ensuring that the original request and lease remain uniquely identified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TransferConflict {
    pub(super) item_index: usize,
    pub(super) kind: TransferConflictKind,
}

impl PendingTransferConflict {
    /// The prefetch index is generated together with the freezing plan. During projection, the original request is used, and there is no need to re-read any potentially changing directories.
    ///
    /// @author kongweiguang
    pub(super) fn conflict_items(
        &self,
    ) -> impl Iterator<Item = (&TransferRequest, TransferConflictKind)> {
        self.conflicts
            .iter()
            .map(|conflict| (&self.plan.items[conflict.item_index].request, conflict.kind))
    }
}

/// Save the verified source before the download dialog box is closed. The target path will be determined only after the user confirms the local directory selection.
pub(super) struct DownloadSourceItem {
    pub(super) name: String,
    source: FileEndpoint,
    kind: TransferKind,
    pub(super) external_target_lease: Option<ExternalTargetLease>,
}

/// The queue will return the processing results item by item; items that have been processed will not be falsely reported as unprocessed due to subsequent cancellations or failures.
#[derive(Default)]
pub(super) struct BatchEnqueueOutcome {
    pub(super) total: usize,
    pub(super) planned_tasks: usize,
    pub(super) queued: usize,
    pub(super) included_by_selected_directories: usize,
    pub(super) issues: Vec<String>,
    pub(super) cancelled_remaining: usize,
}

/// The Chinese and English tags are stored together in the team feedback data, ensuring that asynchronous notification messages are not mixed with incorrect user operations.
///
/// @author kongweiguang
pub(super) struct BatchEnqueueLabels {
    pub(super) action_zh: &'static str,
    pub(super) action_en: &'static str,
}

pub(super) async fn enqueue_transfer_items(
    transfers: TransferService,
    origin: TransferOrigin,
    cancellation: CancellationToken,
    items: Vec<TransferEnqueueItem>,
    total: usize,
    included_by_selected_directories: usize,
    issues: Vec<String>,
) -> BatchEnqueueOutcome {
    let items_count = items.len();
    let mut outcome = BatchEnqueueOutcome {
        total,
        planned_tasks: items_count,
        queued: 0,
        included_by_selected_directories,
        issues,
        cancelled_remaining: 0,
    };
    for (index, item) in items.into_iter().enumerate() {
        if cancellation.is_cancelled() {
            outcome.cancelled_remaining = items_count.saturating_sub(index);
            break;
        }
        let result = transfers
            .enqueue_for_origin(
                item.request,
                origin.clone(),
                item.external_target_lease.as_ref(),
            )
            .await;
        match result {
            Ok(_) => outcome.queued += 1,
            Err(error) => {
                outcome
                    .issues
                    .push(format!("{}: {}", item.name, localized_error(&error)))
            }
        }
    }
    outcome
}

/// Verify the target based on the parent directory, and retain the original batch index. If any directory reading fails, the entire batch will be blocked. Unknown targets will not be falsely reported as non-conflicting entries.
///
/// @author kongweiguang
pub(super) async fn find_transfer_conflicts(
    files: &FileService,
    cancellation: &CancellationToken,
    items: &[TransferEnqueueItem],
) -> AppResult<Vec<TransferConflict>> {
    let mut directories: Vec<(FileEndpoint, Vec<(usize, FileEndpoint)>)> = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        let destination = item.request.destination.clone();
        let parent = parent_endpoint(&destination)
            .ok_or_else(|| AppError::invalid("传输目标没有可检查的父目录"))?;
        if let Some((_, targets)) = directories.iter_mut().find(|(path, _)| *path == parent) {
            targets.push((item_index, destination));
        } else {
            directories.push((parent, vec![(item_index, destination)]));
        }
    }

    let mut conflicts = Vec::new();
    for (parent, targets) in directories {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输冲突预检已取消"));
        }
        let listing = files
            .list_directory(cancellation.child_token(), parent.clone())
            .await?;
        if listing.directory != parent {
            return Err(AppError::conflict("冲突预检返回的目录与目标不一致"));
        }
        let existing = listing
            .entries
            .into_iter()
            .map(|entry| entry.endpoint)
            .collect::<HashSet<_>>();
        conflicts.extend(existing_transfer_conflicts(&targets, &existing));
    }
    conflicts.sort_by_key(|conflict| conflict.item_index);
    Ok(conflicts)
}

/// All targets have been marked accordingly. For targets that do not exist yet, only the subsequent requests will be marked as such. The actual reasons for any conflicts are retained for clarification in the interface.
///
/// @author kongweiguang
pub(super) fn existing_transfer_conflicts(
    targets: &[(usize, FileEndpoint)],
    existing: &HashSet<FileEndpoint>,
) -> Vec<TransferConflict> {
    let mut planned = HashSet::with_capacity(targets.len());
    targets
        .iter()
        .filter_map(|(item_index, target)| {
            let kind = if existing.contains(target) {
                TransferConflictKind::Existing
            } else if !planned.insert(target.clone()) {
                TransferConflictKind::Repeated
            } else {
                return None;
            };
            Some(TransferConflict {
                item_index: *item_index,
                kind,
            })
        })
        .collect()
}

/// All the results that have been accepted are visible in the transmission list. Only those cases that have not been accepted, have partially failed, or have been canceled will be shown, to avoid overcrowding the success bar in the list.
///
/// @author kongweiguang
pub(super) fn batch_enqueue_message(
    action_zh: &str,
    action_en: &str,
    outcome: BatchEnqueueOutcome,
) -> Option<String> {
    if outcome.issues.is_empty()
        && outcome.cancelled_remaining == 0
        && outcome.queued == outcome.planned_tasks
    {
        return None;
    }
    let mut message = if outcome.included_by_selected_directories == 0 {
        format!(
            "{} {}/{}.",
            locale::text(action_zh, action_en),
            outcome.queued,
            outcome.total
        )
    } else {
        format!(
            "{} {}/{} {}.",
            locale::text(action_zh, action_en),
            outcome.queued,
            outcome.planned_tasks,
            locale::text("个传输任务已受理", "transfer tasks accepted")
        )
    };
    if outcome.cancelled_remaining > 0 {
        message.push_str(&format!(
            " {} {} {}.",
            locale::text("已取消后续处理，剩余", "Cancelled remaining"),
            outcome.cancelled_remaining,
            locale::text("项未入队", "items were not queued")
        ));
    }
    if outcome.included_by_selected_directories > 0 {
        message.push_str(&format!(
            " {}",
            locale::text(
                format!(
                    "{} 个已选后代不单独入队，其处理取决于所选目录任务是否受理。",
                    outcome.included_by_selected_directories
                ),
                format!(
                    "{} selected descendants are not queued separately; their handling depends on whether the selected directory task is accepted.",
                    outcome.included_by_selected_directories
                )
            )
        ));
    }
    if !outcome.issues.is_empty() {
        message.push_str(&format!(
            " {}: {}",
            locale::text("未入队", "Not queued"),
            outcome.issues.join(&locale::text("；", "; "))
        ));
    }
    Some(message)
}

impl FilesPane {
    /// The file upload toolbar only displays the file selector; the actual processing and deduplication is still carried out by the shared queue.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_files(&mut self, cx: &mut Context<Self>) {
        self.prompt_upload_kind(UploadSelectionKind::Files, cx);
    }

    /// In the toolbar, only directories can be selected for uploading. This helps prevent mistakes in selecting files through the system dialog box.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_directories(&mut self, cx: &mut Context<Self>) {
        self.prompt_upload_kind(UploadSelectionKind::Directories, cx);
    }

    /// All entries share the same submission mechanism and supervised upload process. The range of options available depends on the menu commands used.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_kind(
        &mut self,
        selection_kind: UploadSelectionKind,
        cx: &mut Context<Self>,
    ) {
        let destination_directory = self.panels[self.active_side].endpoint.clone();
        self.prompt_upload_kind_to(destination_directory, selection_kind, cx);
    }

    /// Right-click to upload the fixed menu capture directory, and combine the source check during
    /// the selector with the target snapshot into a pending plan. The selector waits for an
    /// existing cancel token to be reused, while the UI does not wait for additional dependencies
    /// during the racing process.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_kind_to(
        &mut self,
        destination_directory: FileEndpoint,
        selection_kind: UploadSelectionKind,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.capture_transfer_target_for_directory(&destination_directory)
        else {
            self.status = Some(
                locale::text(
                    "目标目录尚未读取完成，请刷新后重试。",
                    "The destination folder is not ready. Refresh it and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let mut related_sides = [false; 2];
        related_sides[target.side] = true;
        let Some((generation, cancellation)) = self.begin_transfer_preparation(related_sides, cx)
        else {
            return;
        };
        let conflict_policy = self.queue.conflict_policy;
        let external_target_lease = self.external_target_lease_for_endpoint(&destination_directory);
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: !matches!(selection_kind, UploadSelectionKind::Directories),
            directories: !matches!(selection_kind, UploadSelectionKind::Files),
            multiple: true,
            prompt: Some(locale::text(
                match selection_kind {
                    UploadSelectionKind::Files => "选择要传入当前目录的文件",
                    UploadSelectionKind::Directories => "选择要传入当前目录的文件夹",
                },
                match selection_kind {
                    UploadSelectionKind::Files => "Choose files to upload here",
                    UploadSelectionKind::Directories => "Choose folders to upload here",
                },
            )),
        });
        let files = self.files.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    let selected = cancel
                        .run_until_cancelled(selected)
                        .await
                        .ok_or_else(|| AppError::cancelled("上传计划已取消"))?
                        .map_err(|_| AppError::cancelled("文件选择已取消"))?
                        .map_err(|_| AppError::infrastructure("系统文件选择器无法打开"))?;
                    let Some(paths) = selected else {
                        return Ok(None);
                    };
                    let total = paths.len();
                    let mut items = Vec::with_capacity(total);
                    let mut issues = Vec::new();
                    for (index, path) in paths.into_iter().enumerate() {
                        if cancel.is_cancelled() {
                            issues.push(format!(
                                "{} {remaining} {}",
                                locale::text("已取消，", "Cancelled;"),
                                locale::text("项未处理。", "items were not processed."),
                                remaining = total - index
                            ));
                            break;
                        }
                        let Some(name) = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map(str::to_owned)
                        else {
                            issues.push(format!(
                                "{} {} {}",
                                locale::text("第", "Item"),
                                index + 1,
                                locale::text("项的本机文件名不能安全表示。", "has a local name that cannot be represented safely.")
                            ));
                            continue;
                        };
                        let source = match files
                            .inspect_local_transfer_source(cancel.child_token(), path)
                            .await
                        {
                            Ok(entry) => entry,
                            Err(error) if cancel.is_cancelled() => {
                                issues.push(format!(
                                    "{} {remaining} {} {}",
                                    locale::text("已取消，", "Cancelled;"),
                                    locale::text("项未处理：", "items were not processed:"),
                                    localized_error(&error),
                                    remaining = total - index
                                ));
                                break;
                            }
                            Err(error) => {
                                issues.push(format!("{name}: {}", localized_error(&error)));
                                continue;
                            }
                        };
                        let kind = if source.kind == FileEntryKind::Directory {
                            TransferKind::Directory
                        } else if source.kind == FileEntryKind::File {
                            TransferKind::File
                        } else if source.kind == FileEntryKind::Symlink {
                            issues.push(locale::text(
                                format!("{name}: 上传不跟随符号链接。"),
                                format!("{name}: uploads do not follow symbolic links."),
                            ).to_string());
                            continue;
                        } else {
                            issues.push(locale::text(
                                format!("{name}: 仅支持普通文件和目录上传。"),
                                format!("{name}: only regular files and directories can be uploaded."),
                            ).to_string());
                            continue;
                        };
                        let Some(destination) = child_endpoint(&destination_directory, &name)
                        else {
                            issues.push(locale::text(
                                format!("{name}: 目标文件系统不支持该名称。"),
                                format!("{name}: the destination file system does not support this name."),
                            ).to_string());
                            continue;
                        };
                        let request = TransferRequest {
                            source: source.endpoint,
                            destination,
                            kind,
                            conflict_policy,
                            idle_timeout_seconds: None,
                        };
                        items.push(TransferEnqueueItem {
                            name,
                            request,
                            external_target_lease: external_target_lease.clone(),
                        });
                    }
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("上传计划已取消"));
                    }
                    Ok(Some(PreparedTransferBatch {
                        items,
                        total,
                        issues,
                    }))
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.finish_transfer_preparation(
                        generation,
                        result,
                        0,
                        BatchEnqueueLabels {
                            action_zh: "已加入上传任务",
                            action_en: "Upload tasks queued",
                        },
                        target,
                        cx,
                    );
                });
            });
        })
        .detach();
    }

    /// The “Upload Files” command in the menu retains the specified directory target, without changing the path of the current file panel.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_files_to(
        &mut self,
        destination_directory: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.prompt_upload_kind_to(destination_directory, UploadSelectionKind::Files, cx);
    }

    /// The "Upload Folders" command in the menu utilizes the batch queue mechanism, while still maintaining the explicit directory structure.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_directories_to(
        &mut self,
        destination_directory: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.prompt_upload_kind_to(destination_directory, UploadSelectionKind::Directories, cx);
    }

    /// The name of the local machine is verified based on the host platform. The remote POSIX
    /// identity cannot be interpreted by Windows as a subdirectory or data stream. It is
    /// recommended to keep the option to save files individually and select directories in batches.
    /// Confirm the path before constructing the target and checking for any potential overwriting
    /// risks.
    ///
    /// @author kongweiguang
    pub(super) fn prompt_download(&mut self, cx: &mut Context<Self>) {
        let side = self.active_side;
        let (selected, included_by_selected_directories) =
            if self.view_mode == view_mode::FilesViewMode::Tree {
                let plan = self.panels[side]
                    .tree
                    .transfer_selection_plan(self.show_hidden_files);
                (plan.roots, plan.included_descendants)
            } else {
                (self.selected_entries(side), 0)
            };
        if selected.is_empty() {
            self.status = Some(
                locale::text(
                    "请先选择要下载的文件或目录。",
                    "Select files or folders to download.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(target) = self.capture_transfer_target_snapshot(side) else {
            self.status = Some(
                locale::text(
                    "来源目录尚未读取完成，请刷新后重试。",
                    "The source folder is not ready. Refresh it and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };

        let total = selected.len() + included_by_selected_directories;
        let conflict_policy = self.queue.conflict_policy;
        let mut sources = Vec::new();
        let mut issues = Vec::new();
        for entry in selected {
            let Some(name) = endpoint_name(&entry.endpoint).filter(|name| {
                FileEndpoint::Local {
                    path: PathBuf::new(),
                }
                .join_name(name)
                .is_ok()
            }) else {
                issues.push(
                    locale::text(
                        format!("{}: 文件名无法安全保存到本机，请先重命名。", entry.name),
                        format!(
                            "{}: rename this item before saving it to this device.",
                            entry.name
                        ),
                    )
                    .to_string(),
                );
                continue;
            };
            let kind = match entry.kind {
                FileEntryKind::File => TransferKind::File,
                FileEntryKind::Directory => TransferKind::Directory,
                FileEntryKind::Symlink | FileEntryKind::Other => {
                    issues.push(
                        locale::text(
                            format!("{}: 不跟随符号链接或传输特殊文件。", entry.name),
                            format!(
                                "{}: symbolic links and special files are not downloaded.",
                                entry.name
                            ),
                        )
                        .to_string(),
                    );
                    continue;
                }
            };
            if matches!(&entry.endpoint, FileEndpoint::Local { .. }) {
                issues.push(
                    locale::text(
                        format!("{}: 本机项目不需要下载。", entry.name),
                        format!("{}: this item is already local.", entry.name),
                    )
                    .to_string(),
                );
                continue;
            }
            sources.push(DownloadSourceItem {
                name,
                external_target_lease: self.external_target_lease_for_endpoint(&entry.endpoint),
                source: entry.endpoint,
                kind,
            });
        }
        if sources.is_empty() {
            self.status = batch_enqueue_message(
                "下载任务已入队",
                "Download tasks queued",
                BatchEnqueueOutcome {
                    total,
                    planned_tasks: 0,
                    queued: 0,
                    included_by_selected_directories,
                    issues,
                    cancelled_remaining: 0,
                },
            );
            cx.notify();
            return;
        }

        let mut related_sides = [false; 2];
        related_sides[side] = true;
        let Some((generation, cancellation)) = self.begin_transfer_preparation(related_sides, cx)
        else {
            return;
        };
        let target_directory = match &self.panels[0].endpoint {
            FileEndpoint::Local { path } => path.clone(),
            _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let executor = self.executor.clone();
        if sources.len() == 1 && sources[0].kind == TransferKind::File && total == 1 {
            let Some(source) = sources.pop() else {
                self.finish_unsubmitted_transfer(
                    locale::text(
                        "所选下载项已失效，请刷新目录后重试。",
                        "The selected download item is no longer available. Refresh and try again.",
                    )
                    .to_string(),
                    cx,
                );
                return;
            };
            let selected_path = cx.prompt_for_new_path(&target_directory, Some(&source.name));
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run_cancellable(cancellation, move |cancel| async move {
                        let path = cancel
                            .run_until_cancelled(selected_path)
                            .await
                            .ok_or_else(|| AppError::cancelled("下载计划已取消"))?
                            .map_err(|_| AppError::cancelled("保存位置选择已取消"))?
                            .map_err(|_| AppError::infrastructure("系统保存对话框无法打开"))?;
                        if cancel.is_cancelled() {
                            return Err(AppError::cancelled("下载计划已取消"));
                        }
                        let Some(path) = path else { return Ok(None) };
                        let item = TransferEnqueueItem {
                            name: source.name,
                            external_target_lease: source.external_target_lease,
                            request: TransferRequest {
                                source: source.source,
                                destination: FileEndpoint::Local { path },
                                kind: source.kind,
                                conflict_policy,
                                idle_timeout_seconds: None,
                            },
                        };
                        Ok(Some(PreparedTransferBatch {
                            items: vec![item],
                            total: 1,
                            issues,
                        }))
                    })
                    .await;
                cx.update(|app| {
                    let _ = this.update(app, |pane, cx| {
                        pane.finish_transfer_preparation(
                            generation,
                            result,
                            0,
                            BatchEnqueueLabels {
                                action_zh: "下载任务已入队",
                                action_en: "Download tasks queued",
                            },
                            target,
                            cx,
                        );
                    });
                });
            })
            .detach();
            return;
        }

        let selected_path = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(locale::text(
                "选择批量下载项目的本机父目录",
                "Choose the local parent folder for the selected downloads",
            )),
        });
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    let paths = cancel
                        .run_until_cancelled(selected_path)
                        .await
                        .ok_or_else(|| AppError::cancelled("下载计划已取消"))?
                        .map_err(|_| AppError::cancelled("下载目录选择已取消"))?
                        .map_err(|_| AppError::infrastructure("系统目录选择器无法打开"))?;
                    let Some(mut paths) = paths else {
                        return Ok(None);
                    };
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("下载计划已取消"));
                    }
                    let Some(parent) = paths.pop() else {
                        return Ok(None);
                    };
                    let parent_endpoint = FileEndpoint::Local { path: parent };
                    let mut items = Vec::new();
                    for source in sources {
                        let Some(destination) = child_endpoint(&parent_endpoint, &source.name)
                        else {
                            issues.push(
                                locale::text(
                                    format!("{}: 本机目标名称无效。", source.name),
                                    format!(
                                        "{}: the local destination name is invalid.",
                                        source.name
                                    ),
                                )
                                .to_string(),
                            );
                            continue;
                        };
                        items.push(TransferEnqueueItem {
                            name: source.name,
                            request: TransferRequest {
                                source: source.source,
                                destination,
                                kind: source.kind,
                                conflict_policy,
                                idle_timeout_seconds: None,
                            },
                            external_target_lease: source.external_target_lease,
                        });
                    }
                    Ok(Some(PreparedTransferBatch {
                        items,
                        total,
                        issues,
                    }))
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.finish_transfer_preparation(
                        generation,
                        result,
                        included_by_selected_directories,
                        BatchEnqueueLabels {
                            action_zh: "下载任务已入队",
                            action_en: "Download tasks queued",
                        },
                        target,
                        cx,
                    );
                });
            });
        })
        .detach();
    }

    /// The preparation for unified upload, single-file download, and batch downloads is complete. Ensure that the generation verification and cancel/error handling are handled through a single path.
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_preparation(
        &mut self,
        generation: u64,
        result: AppResult<Option<PreparedTransferBatch>>,
        included_by_selected_directories: usize,
        labels: BatchEnqueueLabels,
        target: TransferTargetSnapshot,
        cx: &mut Context<Self>,
    ) {
        if !self.transfer_preparation_is_current(generation) {
            return;
        }
        match result {
            Ok(Some(batch)) => self.enqueue_transfer_batch_started(
                TransferBatchPlan {
                    items: batch.items,
                    total: batch.total,
                    included_by_selected_directories,
                    issues: batch.issues,
                    labels,
                    target,
                },
                cx,
            ),
            Ok(None) => self.finish_cancelled_transfer(cx),
            Err(error) => self.finish_unsubmitted_transfer(localized_error(&error), cx),
        }
    }

    /// Copy the currently selected tasks to another panel. Each task will retain its temporary connection lease, while any conflicting policies will be frozen.
    ///
    /// @author kongweiguang
    pub(super) fn transfer_selected(&mut self, cx: &mut Context<Self>) {
        if self.transfer_submission_busy {
            return;
        }
        let source_side = self.active_side;
        let destination_side = 1 - source_side;
        if !self.can_transfer_selected_to_other_side(source_side) {
            self.status = Some(
                locale::text(
                    "请选择两侧主机并等待目录加载完成。",
                    "Choose both hosts and wait for their directories to load.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(target) = self.capture_transfer_target_snapshot(destination_side) else {
            self.status = Some(
                locale::text(
                    "目标目录尚未读取完成，请刷新后重试。",
                    "The destination folder is not ready. Refresh it and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let source_directory = self.panels[source_side].endpoint.clone();
        let destination_directory = self.panels[destination_side].endpoint.clone();
        let selected = self.selected_entries(source_side);
        let (selected, included_by_selected_directories) =
            if self.view_mode == view_mode::FilesViewMode::Tree {
                drag_drop::copy_selection_roots(selected, &source_directory, &destination_directory)
            } else {
                (selected, 0)
            };
        if selected.is_empty() {
            self.status = Some(
                locale::text("请先选择文件或目录。", "Select files or folders first.").to_string(),
            );
            cx.notify();
            return;
        }

        let total = selected.len() + included_by_selected_directories;
        let (items, issues) = drag_drop::plan_copy_entries(
            &selected,
            &source_directory,
            &destination_directory,
            self.queue.conflict_policy,
        );
        let items = items
            .into_iter()
            .map(|(name, request)| TransferEnqueueItem {
                name,
                external_target_lease: self.external_target_lease_for_request(&request),
                request,
            })
            .collect::<Vec<_>>();
        if items.is_empty() {
            self.status = batch_enqueue_message(
                "复制任务已入队",
                "Copy tasks queued",
                BatchEnqueueOutcome {
                    total,
                    included_by_selected_directories,
                    issues,
                    ..BatchEnqueueOutcome::default()
                },
            );
            cx.notify();
            return;
        }
        self.enqueue_transfer_batch(
            TransferBatchPlan {
                items,
                total,
                included_by_selected_directories,
                issues,
                labels: BatchEnqueueLabels {
                    action_zh: "复制任务已入队",
                    action_en: "Copy tasks queued",
                },
                target,
            },
            cx,
        );
    }

    /// Start a freeze batch with conflict pre-checking; only open decision-making or submission queues when the read operation is successful and the target snapshot remains valid.
    ///
    /// @author kongweiguang
    pub(super) fn enqueue_transfer_batch(
        &mut self,
        plan: TransferBatchPlan,
        cx: &mut Context<Self>,
    ) {
        if !self.begin_transfer_submission(cx) {
            return;
        }
        self.enqueue_transfer_batch_started(plan, cx);
    }

    /// An asynchronous task that already holds a submitted lock is being accepted. The conflicting index and the frozen task are returned together, thereby preventing the interface from switching to a later target.
    ///
    /// @author kongweiguang
    pub(super) fn enqueue_transfer_batch_started(
        &mut self,
        plan: TransferBatchPlan,
        cx: &mut Context<Self>,
    ) {
        let Some((generation, cancellation)) =
            self.transfer_submission.as_ref().and_then(|submission| {
                (submission.phase == TransferSubmissionPhase::Preparing)
                    .then(|| (submission.generation, submission.cancellation.clone()))
            })
        else {
            return;
        };
        if !self.transfer_target_is_current(&plan.target) {
            self.finish_unsubmitted_transfer(
                locale::text(
                    "目标目录已变化，传输任务未提交。",
                    "The destination changed. No transfer tasks were submitted.",
                )
                .to_string(),
                cx,
            );
            return;
        }

        let files = self.files.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancellation| async move {
                    let conflicts =
                        find_transfer_conflicts(&files, &cancellation, &plan.items).await?;
                    Ok((plan, conflicts))
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    if !pane.transfer_preparation_is_current(generation) {
                        return;
                    }
                    match result {
                        Ok((plan, conflicts)) if pane.transfer_target_is_current(&plan.target) => {
                            if conflicts.is_empty() {
                                pane.submit_transfer_batch(plan, cx);
                            } else {
                                pane.status = None;
                                pane.pending_transfer_conflict =
                                    Some(PendingTransferConflict { plan, conflicts });
                                cx.notify();
                            }
                        }
                        Ok(_) => pane.finish_unsubmitted_transfer(
                            locale::text(
                                "目标目录已变化，传输任务未提交。",
                                "The destination changed. No transfer tasks were submitted.",
                            )
                            .to_string(),
                            cx,
                        ),
                        Err(error) => pane.finish_unsubmitted_transfer(localized_error(&error), cx),
                    }
                });
            });
        })
        .detach();
    }

    /// The frozen requests will be submitted all at once after being pre-checked for conflicts. This is the boundary point after the target has been verified.
    ///
    /// @author kongweiguang
    pub(super) fn submit_transfer_batch(
        &mut self,
        plan: TransferBatchPlan,
        cx: &mut Context<Self>,
    ) {
        if !self.transfer_target_is_current(&plan.target) {
            self.finish_unsubmitted_transfer(
                locale::text(
                    "目标目录已变化，传输任务未提交。",
                    "The destination changed. No transfer tasks were submitted.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        let Some(submission) = self.transfer_submission.as_mut() else {
            return;
        };
        if submission.phase != TransferSubmissionPhase::Preparing {
            return;
        }
        submission.phase = TransferSubmissionPhase::Enqueuing;
        let generation = submission.generation;
        let origin = submission.origin.clone();
        let result_origin = origin.clone();
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        let labels = plan.labels;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    Ok(enqueue_transfer_items(
                        transfers,
                        origin,
                        cancel,
                        plan.items,
                        plan.total,
                        plan.included_by_selected_directories,
                        plan.issues,
                    )
                    .await)
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    if !pane.transfer_submission.as_ref().is_some_and(|submission| {
                        submission.generation == generation
                            && submission.phase == TransferSubmissionPhase::Enqueuing
                    }) {
                        return;
                    }
                    pane.end_transfer_submission();
                    pane.pending_transfer_conflict = None;
                    if pane.transfer_origin.as_ref() != Some(&result_origin) {
                        pane.reload_transfers(cx);
                        return;
                    }
                    match result {
                        Ok(outcome) => {
                            pane.status =
                                batch_enqueue_message(labels.action_zh, labels.action_en, outcome);
                            pane.reload_transfers(cx);
                        }
                        Err(error) => pane.status = Some(localized_error(&error)),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// By selecting this option, the conflict resolution strategy defined in main will be applied. When the target expires, the pop-up window will be closed, and any frozen batches that have not yet been processed will be discarded.
    ///
    /// @author kongweiguang
    pub(super) fn resolve_transfer_conflict(
        &mut self,
        policy: ConflictPolicy,
        cx: &mut Context<Self>,
    ) {
        let Some(mut pending) = self.pending_transfer_conflict.take() else {
            return;
        };
        if !self.transfer_target_is_current(&pending.plan.target) {
            self.finish_unsubmitted_transfer(
                locale::text(
                    "目标目录已变化，传输任务未提交。",
                    "The destination changed. No transfer tasks were submitted.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        for item in &mut pending.plan.items {
            item.request.conflict_policy = policy;
        }
        self.submit_transfer_batch(pending.plan, cx);
    }

    /// The pause function is only effective for batches that have not yet been confirmed. It remains valid only if the target endpoint and the generated content are retained as is.
    ///
    /// @author kongweiguang
    pub(super) fn capture_transfer_target_snapshot(
        &self,
        side: usize,
    ) -> Option<TransferTargetSnapshot> {
        let panel = self.panels.get(side)?;
        if self.host_picker.enabled
            && (self.host_picker.target_unselected[side] || self.host_picker.target_pending[side])
        {
            return None;
        }
        (!panel.loading
            && panel.requested_endpoint.is_none()
            && panel
                .listing
                .as_ref()
                .is_some_and(|listing| listing.directory == panel.endpoint))
        .then(|| TransferTargetSnapshot {
            side,
            endpoint: panel.endpoint.clone(),
            generation: panel.generation,
        })
    }

    /// The menu only checks the availability of directories on both sides before allowing the action to proceed. However, the actual verification is performed during the execution of the action.
    ///
    /// @author kongweiguang
    pub(super) fn can_transfer_selected_to_other_side(&self, side: usize) -> bool {
        can_transfer_to_other_side(
            self.host_picker.enabled,
            self.host_picker.target_unselected,
            side,
        ) && !self.transfer_submission_busy
            && self.capture_transfer_target_snapshot(side).is_some()
            && self.capture_transfer_target_snapshot(1 - side).is_some()
    }

    /// When the same directory appears on both sides, the original active side will be prioritized. Only the current directory or the still visible real directory row is accepted.
    ///
    /// @author kongweiguang
    pub(super) fn capture_transfer_target_for_directory(
        &self,
        directory: &FileEndpoint,
    ) -> Option<TransferTargetSnapshot> {
        for side in [self.active_side, 1 - self.active_side] {
            let panel = &self.panels[side];
            let is_directory_row = panel.listing.as_ref().is_some_and(|listing| {
                listing.entries.iter().any(|entry| {
                    entry.endpoint == *directory
                        && entry.kind == FileEntryKind::Directory
                        && (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                })
            }) || (self.view_mode == view_mode::FilesViewMode::Tree
                && panel
                    .tree
                    .visible_endpoints(self.show_hidden_files)
                    .contains(directory)
                && panel
                    .tree
                    .entry(directory)
                    .is_some_and(|entry| entry.kind == FileEntryKind::Directory));
            if panel.endpoint == *directory || is_directory_row {
                return self.capture_transfer_target_snapshot(side);
            }
        }
        None
    }

    /// Just browse the target snapshot to determine whether it can still be submitted. Do not reroute the original request to the current active panel.
    ///
    /// @author kongweiguang
    pub(super) fn transfer_target_is_current(&self, target: &TransferTargetSnapshot) -> bool {
        self.capture_transfer_target_snapshot(target.side)
            .is_some_and(|current| {
                current.endpoint == target.endpoint && current.generation == target.generation
            })
    }

    /// Errors, cancellations, and changes in navigation all release a unique commit lock, ensuring that subsequent batches can be retried explicitly.
    ///
    /// @author kongweiguang
    pub(super) fn finish_unsubmitted_transfer(&mut self, message: String, cx: &mut Context<Self>) {
        self.pending_transfer_conflict = None;
        self.end_transfer_submission();
        self.status = Some(message);
        cx.notify();
    }

    /// If the user actively cancels the selector, only the batch will be released, and no prompt bar will be inserted. If there are still individual errors, they can still be viewed or disabled.
    ///
    /// @author kongweiguang
    pub(super) fn finish_cancelled_transfer(&mut self, cx: &mut Context<Self>) {
        self.pending_transfer_conflict = None;
        self.end_transfer_submission();
        cx.notify();
    }

    /// Only the unsubmitted preparations on the relevant side will be canceled if the directory or host changes. Batches that have already started processing must wait for the receipt confirmation.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_transfer_preparation_for_side(
        &mut self,
        side: usize,
        cx: &mut Context<Self>,
    ) {
        let affected = self.transfer_submission.as_ref().is_some_and(|submission| {
            submission.phase == TransferSubmissionPhase::Preparing
                && submission.related_sides.get(side).copied().unwrap_or(false)
        });
        if affected {
            self.finish_unsubmitted_transfer(
                locale::text(
                    "文件目标或选择已变化，未提交的传输已取消。",
                    "A file target or selection changed. The unsubmitted transfer was canceled.",
                )
                .to_string(),
                cx,
            );
        }
    }

    /// When leaving the view, only those intentions that have not yet been processed will be canceled. The items that have already been added to the queue will continue to be retained, along with their corresponding confirmation emails.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_transfer_preparation(&mut self, cx: &mut Context<Self>) {
        if self
            .transfer_submission
            .as_ref()
            .is_some_and(|submission| submission.phase == TransferSubmissionPhase::Preparing)
        {
            self.finish_cancelled_transfer(cx);
        }
    }

    /// Before closing the panel, it is necessary to wait for all requests to be processed individually. This prevents confusion between those projects that have been processed and those that have not.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_enqueue_in_progress(&self) -> bool {
        self.transfer_submission
            .as_ref()
            .is_some_and(|submission| submission.phase == TransferSubmissionPhase::Enqueuing)
    }

    /// Even after the panel is switched to another source, the original batch’s acceptance barrier must still be retained. The current source cannot be disabled before registration in the queue.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_enqueue_in_progress_for_origin(&self, origin: &TransferOrigin) -> bool {
        self.transfer_submission.as_ref().is_some_and(|submission| {
            submission.phase == TransferSubmissionPhase::Enqueuing && &submission.origin == origin
        })
    }

    /// Closing the conflict dialog box will only discard those tasks that have not been submitted yet. Tasks that are already in the queue will not be affected by this action.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_transfer_conflict(&mut self, cx: &mut Context<Self>) {
        if self.pending_transfer_conflict.take().is_some() {
            self.finish_cancelled_transfer(cx);
        }
    }

    /// The number of conflicts is derived from the frozen individual results, ensuring that both the quantity and the corresponding objects in the pop-up window remain consistent.
    ///
    /// @author kongweiguang
    pub(super) fn pending_transfer_conflict_count(&self) -> Option<usize> {
        self.pending_transfer_conflict
            .as_ref()
            .map(|pending| pending.conflicts.len())
    }

    /// Only one transmission batch is allowed per file panel. The original operation buttons remain active; repeated submissions will not result in the insertion of additional status bars or overwriting of existing errors.
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_submission(&mut self, cx: &mut Context<Self>) -> bool {
        self.begin_transfer_preparation([true, true], cx).is_some()
    }

    /// Save the actual associated side and assign monotonic generations; the old selector or pre-check receipts cannot be released for subsequent submissions.
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_preparation(
        &mut self,
        related_sides: [bool; 2],
        cx: &mut Context<Self>,
    ) -> Option<(u64, CancellationToken)> {
        if self.transfer_submission_busy {
            return None;
        }
        let origin = self.transfer_origin.clone()?;
        self.transfer_submission_generation = self.transfer_submission_generation.wrapping_add(1);
        let generation = self.transfer_submission_generation;
        let cancellation = CancellationToken::new();
        self.transfer_submission = Some(TransferSubmission {
            generation,
            origin,
            cancellation: cancellation.clone(),
            related_sides,
            phase: TransferSubmissionPhase::Preparing,
        });
        self.transfer_submission_busy = true;
        cx.notify();
        Some((generation, cancellation))
    }

    /// Only those receipts still held by the same unsubmitted batch will be accepted. Late submissions will not be allowed to overwrite the current state of these receipts.
    ///
    /// @author kongweiguang
    pub(super) fn transfer_preparation_is_current(&self, generation: u64) -> bool {
        self.transfer_submission.as_ref().is_some_and(|submission| {
            submission.generation == generation
                && submission.phase == TransferSubmissionPhase::Preparing
                && !submission.cancellation.is_cancelled()
        })
    }

    /// Whether it is a cancel in the dialog box, queue acceptance failure, or execution failure, the panel locks should be released to allow the user to retry explicitly.
    ///
    /// @author kongweiguang
    pub(super) fn end_transfer_submission(&mut self) {
        if let Some(submission) = self.transfer_submission.take() {
            submission.cancellation.cancel();
        }
        self.transfer_submission_busy = false;
    }

    /// The authoritative snapshot occurs before the directory read-back. Deletion compensation is
    /// combined with new final states of the same batch to avoid duplicate reads and missing late
    /// submissions. The reading still goes through the panel generation gate. Old paths or late
    /// receipts cannot overwrite the new directory.
    ///
    /// @author kongweiguang
    pub(super) fn apply_transfer_rows(
        &mut self,
        rows: Vec<TransferSummary>,
        visible_rows: Vec<TransferSummary>,
        cx: &mut Context<Self>,
    ) {
        let refresh_directories = if self.queue.take_uncertain_transfer_change() {
            vec![TransferRefreshScope::All]
        } else {
            completed_transfer_refresh_directories(&self.all_transfer_rows, &rows)
        };
        self.all_transfer_rows = rows;
        self.transfer_rows = visible_rows;
        self.transfer_rows_stale_for_scope = false;
        self.invalidate_inactive_transfer_directories(&refresh_directories);
        for side in 0..self.panels.len() {
            let should_refresh = {
                let panel = &self.panels[side];
                panel_needs_transfer_refresh(
                    &panel.endpoint,
                    panel.requested_endpoint.as_ref(),
                    panel.loading,
                    panel.listing.is_some(),
                    &refresh_directories,
                )
            };
            if should_refresh {
                self.refresh_panel(side, cx);
            }
        }
    }

    /// The active queue and recovery materials share the same read generation. Only the latest
    /// snapshot from the current source is accepted. The global view reuses the authoritative
    /// snapshot and its markers once, and progress broadcasts do not scan cold archives that have
    /// no interface entry.
    ///
    /// @author kongweiguang
    pub(super) fn reload_transfers(&mut self, cx: &mut Context<Self>) {
        let generation = self.queue.begin_transfer_refresh();
        cx.notify();
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        let scope = self.transfer_query_scope.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| fetch_transfer_snapshot(transfers, scope, cancellation))
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.finish_transfer_refresh(generation, result, cx);
                });
            });
        })
        .detach();
    }

    /// The queue signal allows for merging; the snapshot of active tasks is used to identify
    /// successful one-time submissions and refresh the precise target directory. Deletion events
    /// immediately invalidate the cache, and compensation is retained across generations. Only
    /// after accepting an authoritative snapshot can the directory read-back be merged. Event
    /// reading shares the same generation with button operations, while maintaining serial reading
    /// to prevent progress broadcasts from accumulating in disk tasks. The global view uses the
    /// same authoritative snapshot, and notifications are sent immediately after background reading
    /// begins, without relying on input events from other windows.
    ///
    /// @author kongweiguang
    pub(super) fn watch_transfer_queue(&mut self, cx: &mut Context<Self>) {
        if self.queue_watch_started {
            return;
        }
        self.queue_watch_started = true;
        let mut events = self.transfers.subscribe();
        let executor = self.executor.clone();
        let transfers = self.transfers.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let mut waiting_events = events;
                let wake = executor
                    .run(move |cancel| async move {
                        let wake = waiting_events.recv_event(cancel).await;
                        Ok((wake, waiting_events))
                    })
                    .await;
                let (wake, next_events) = match wake {
                    Ok(result) => result,
                    Err(_) => break,
                };
                events = next_events;
                let Some(wake) = wake else { break };
                let generation = cx.update(|app| {
                    this.update(app, |pane, cx| {
                        if matches!(
                            wake,
                            TransferQueueEvent::Cleared | TransferQueueEvent::Resync
                        ) {
                            pane.queue.mark_uncertain_transfer_change();
                            pane.invalidate_inactive_transfer_directories(&[
                                TransferRefreshScope::All,
                            ]);
                        }
                        let generation = pane.queue.begin_transfer_refresh();
                        cx.notify();
                        (generation, pane.transfer_query_scope.clone())
                    })
                });
                let Ok((generation, scope)) = generation else {
                    break;
                };
                let service = transfers.clone();
                let result = executor
                    .run(move |cancellation| fetch_transfer_snapshot(service, scope, cancellation))
                    .await;
                cx.update(|app| {
                    let _ = this.update(app, |pane, cx| {
                        pane.finish_transfer_refresh(generation, result, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// It ensures that both manual refresh operations and queue event notifications are processed in a consistent manner, thereby preventing conflicts or forks in the process of recovering from errors or compensating for deletions.
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_refresh(
        &mut self,
        generation: u64,
        result: AppResult<TransferSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if !self.queue.accepts_transfer_refresh(generation) {
            return;
        }
        match result {
            Ok((rows, visible, recovery)) => {
                self.apply_transfer_rows(rows, visible, cx);
                match recovery {
                    Ok(recovery) => {
                        self.transfer_recovery_rows = recovery;
                        self.queue.finish_recovery_refresh(generation, Ok(()));
                    }
                    Err(error) => {
                        self.queue.finish_recovery_refresh(generation, Err(error));
                    }
                }
            }
            Err(error) => {
                if self.queue.take_uncertain_transfer_change() {
                    self.refresh_after_uncertain_transfer_change(cx);
                }
                self.queue.finish_recovery_refresh(generation, Err(error));
            }
        }
        cx.notify();
    }

    /// After fixing the display range, cancel it, and record the reentrancy guard locally before the receipt is returned; for all views, only the original ID being clicked is operated on. The receipt barrier for the target item is still handled by the global queue.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_transfer(
        &mut self,
        id: kerminal_core::model::identity::TransferId,
        cx: &mut Context<Self>,
    ) {
        if !self.queue.begin_transfer_cancel(id.clone()) {
            return;
        }
        let cancel_id = id.clone();
        let scope = self.transfer_query_scope.clone();
        let result_scope = scope.clone();
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    transfers.get_for_scope(&id, &scope).await?;
                    let _ = cancellation;
                    transfers.cancel(&id).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.queue.finish_transfer_cancel(&cancel_id);
                    if pane.transfer_query_scope != result_scope {
                        cx.notify();
                        return;
                    }
                    if let Err(error) = result {
                        pane.status = Some(localized_error(&error));
                    }
                    pane.reload_transfers(cx);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Continue the task as it is, and retry to create a successor. The owner who needs to be
    /// cleared must confirm the release before proceeding. The same busy state will cover both
    /// clearing and retrying operations. Canceling or switching the source cannot result in the
    /// original results being projected onto a new page.
    ///
    /// @author kongweiguang
    pub(super) fn retry_transfer(
        &mut self,
        id: kerminal_core::model::identity::TransferId,
        resume: bool,
        cx: &mut Context<Self>,
    ) {
        let scope = self.transfer_query_scope.clone();
        if !self.queue.begin_transfer_retry(id.clone()) {
            return;
        }
        let retry_id = id.clone();
        let result_scope = scope.clone();
        let result_origin = self.transfer_origin.clone();
        let result_generation = self.transfer_query_generation;
        let external_target_lease = self.external_target_lease.clone();
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let summary = transfers.get_for_scope(&id, &scope).await?;
                    if summary.cleanup_pending
                        && summary.failure_kind
                            != Some(kerminal_core::model::files::TransferFailureKind::CommitUnknown)
                    {
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                        cancellation
                            .run_until_cancelled(transfers.retry_cleanup_until(&id, deadline.into()))
                            .await
                            .ok_or_else(|| AppError::cancelled("传输重试已取消，请回读清理状态"))??;
                    }
                    match temporary_host_for_request(&summary.request)? {
                        Some(required_host) => {
                            let Some(lease) = external_target_lease
                                .as_ref()
                                .filter(|lease| lease.host_id() == &required_host)
                            else {
                                return Ok(None);
                            };
                            if resume {
                                transfers.resume_with_external_target(&id, lease).await.map(Some)
                            } else {
                                transfers.retry_with_external_target(&id, lease).await.map(Some)
                            }
                        }
                        None if resume => transfers.resume(&id).await.map(Some),
                        None => transfers.retry(&id).await.map(Some),
                    }
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.queue.finish_transfer_retry(&retry_id);
                    if pane.transfer_query_scope != result_scope
                        || pane.transfer_origin != result_origin
                        || pane.transfer_query_generation != result_generation
                    {
                        cx.notify();
                        return;
                    }
                    match result {
                        Ok(Some(_)) => pane.status = None,
                        Ok(None) => {
                            pane.status = Some(locale::text(
                                "原临时目标连接已失效；请重新连接同一目标后再试。此任务不会切换到新目标。",
                                "The temporary target lease expired. Reconnect to the same target and try again; this task will not switch targets."
                            ).to_string())
                        }
                        Err(error) => pane.status = Some(localized_error(&error)),
                    }
                    pane.reload_transfers(cx);
                });
            });
        })
        .detach();
        cx.notify();
    }
}

//! The operating system’s file manager allows for the dragging of files into the path, as well as the processing of these files in the upload queue.
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::Context;
use kerminal_domain::files::{FileEndpoint, FileEntryKind, TransferKind, TransferRequest};

use super::super::{
    BatchEnqueueLabels, FilesPane, TransferBatchPlan, TransferEnqueueItem, child_endpoint,
    localized_error, valid_item_name,
};
use crate::locale;

impl FilesPane {
    /// The operating system path is only allowed to access the visible remote or container directories. After verification through FileService, a upload task will be created and executed.
    ///
    /// @author kongweiguang
    pub(in crate::features::files) fn handle_external_paths_drop(
        &mut self,
        destination_side: usize,
        destination_directory: FileEndpoint,
        destination_generation: u64,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.transfer_submission_busy {
            let _ = self.begin_transfer_submission(cx);
            return;
        }
        if destination_side >= self.panels.len()
            || !matches!(
                &destination_directory,
                FileEndpoint::Remote { .. } | FileEndpoint::Container { .. }
            )
            || paths.is_empty()
        {
            self.status = Some(
                locale::text(
                    "这里只能将本机文件拖到已读取的远端或容器目录。",
                    "Drop local files onto a loaded remote or container directory.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let panel = &self.panels[destination_side];
        if panel.endpoint != destination_directory
            || panel.generation != destination_generation
            || panel.loading
            || !panel
                .listing
                .as_ref()
                .is_some_and(|listing| listing.directory == panel.endpoint)
        {
            self.status = Some(
                locale::text(
                    "目标目录已变化或尚未读取完成，请刷新后重新拖放。",
                    "The target directory changed or is still loading. Refresh it and drop again.",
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
        let mut related_sides = [false; 2];
        related_sides[destination_side] = true;
        let Some((generation, cancellation)) = self.begin_transfer_preparation(related_sides, cx)
        else {
            return;
        };

        let files = self.files.clone();
        let executor = self.executor.clone();
        let conflict_policy = self.queue.conflict_policy;
        let external_target_lease = self.external_target_lease_for_endpoint(&destination_directory);
        let total = paths.len();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancellation| async move {
                    let mut seen = HashSet::with_capacity(total);
                    let mut items = Vec::with_capacity(total);
                    let mut issues = Vec::new();
                    for (index, path) in paths.into_iter().enumerate() {
                        if cancellation.is_cancelled() {
                            issues.push(format!(
                                "{} {} {}",
                                locale::text("已取消，", "Cancelled;"),
                                total.saturating_sub(index),
                                locale::text("项未处理。", "items were not processed.")
                            ));
                            break;
                        }
                        if !seen.insert(path.clone()) {
                            issues.push(format!(
                                "{}: {}",
                                path.display(),
                                locale::text("拖放中重复出现，已忽略。", "appeared more than once and was ignored.")
                            ));
                            continue;
                        }
                        let Some(name) = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .filter(|name| valid_item_name(name))
                            .map(str::to_owned)
                        else {
                            issues.push(format!(
                                "{}: {}",
                                path.display(),
                                locale::text(
                                    "文件名为空或无法安全表示。",
                                    "the name is empty or cannot be represented safely."
                                )
                            ));
                            continue;
                        };
                        let source = match files
                            .inspect_local_transfer_source(cancellation.child_token(), path.clone())
                            .await
                        {
                            Ok(source) => source,
                            Err(error) if cancellation.is_cancelled() => {
                                issues.push(format!("{}: {}", name, localized_error(&error)));
                                let remaining = total.saturating_sub(index + 1);
                                if remaining > 0 {
                                    issues.push(format!(
                                        "{} {} {}",
                                        locale::text("已取消，", "Cancelled;"),
                                        remaining,
                                        locale::text("项未检查。", "items were not inspected.")
                                    ));
                                }
                                break;
                            }
                            Err(error) => {
                                issues.push(format!(
                                    "{}: {}",
                                    name,
                                    localized_error(&error)
                                ));
                                continue;
                            }
                        };
                        let kind = match source.kind {
                            FileEntryKind::File => TransferKind::File,
                            FileEntryKind::Directory => TransferKind::Directory,
                            FileEntryKind::Symlink | FileEntryKind::Other => {
                                issues.push(format!(
                                    "{}: {}",
                                    name,
                                    locale::text(
                                        "只支持普通文件和目录，不跟随链接或特殊文件。",
                                        "only regular files and directories are accepted; links and special files are not followed."
                                    )
                                ));
                                continue;
                            }
                        };
                        let Some(destination) = child_endpoint(&destination_directory, &name) else {
                            issues.push(format!(
                                "{}: {}",
                                name,
                                locale::text(
                                    "目标文件系统不支持该名称。",
                                    "the destination does not support this name."
                                )
                            ));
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
                            external_target_lease: external_target_lease
                                .as_ref()
                                .filter(|lease| request.destination.host_id() == Some(lease.host_id()))
                                .cloned(),
                            request,
                        });
                    }
                    if cancellation.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled(
                            "外部拖放计划已取消",
                        ));
                    }
                    Ok((items, issues))
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    if !pane.transfer_preparation_is_current(generation) {
                        return;
                    }
                    match result {
                        Ok((items, issues)) => pane.enqueue_transfer_batch_started(
                            TransferBatchPlan {
                                items,
                                total,
                                included_by_selected_directories: 0,
                                issues,
                                labels: BatchEnqueueLabels {
                                action_zh: "拖入上传任务已入队",
                                action_en: "Dropped upload tasks queued",
                            },
                                target,
                            },
                            cx,
                        ),
                        Err(error) => {
                            pane.finish_unsubmitted_transfer(localized_error(&error), cx)
                        }
                    };
                });
            });
        })
        .detach();
    }
}

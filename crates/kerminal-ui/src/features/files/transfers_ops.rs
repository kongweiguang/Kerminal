//! 文件上传/下载规划、冲突预检、批量入队与队列监听/取消/重试用例。
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{Context, PathPromptOptions};
use kerminal_application::{
    AppError, AppResult,
    files::FileService,
    platform::external_launch::ExternalTargetLease,
    transfers::{
        TransferOrigin, TransferQueryScope, TransferQueueEvent, TransferRecoveryRecord,
        TransferService,
    },
};
use kerminal_domain::files::{
    ConflictPolicy, FileEndpoint, FileEntryKind, TransferKind, TransferRequest, TransferSummary,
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

/// 并行读取权威全量队列、范围过滤视图和恢复材料，确保手动刷新与事件监听使用同一快照契约。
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

/// 一个批次的文件目标始终携带原请求租约，避免异步入队时改用当前活动主机。
pub(super) struct TransferEnqueueItem {
    pub(super) name: String,
    pub(super) request: TransferRequest,
    pub(super) external_target_lease: Option<ExternalTargetLease>,
}

/// 异步路径选择完成后冻结的批次清单，避免上传与下载分别传递散落元组。
///
/// @author kongweiguang
pub(super) struct PreparedTransferBatch {
    items: Vec<TransferEnqueueItem>,
    total: usize,
    issues: Vec<String>,
}

/// 预检和弹框确认固定同一个浏览面板快照，目标变化后不得把未提交请求投向新目录。
#[derive(Clone)]
pub(super) struct TransferTargetSnapshot {
    pub(super) side: usize,
    pub(super) endpoint: FileEndpoint,
    pub(super) generation: u64,
}

/// 一个已构造但尚未入队的批次；冲突策略只在此快照内变更，不修改队列默认值。
pub(super) struct TransferBatchPlan {
    pub(super) items: Vec<TransferEnqueueItem>,
    pub(super) total: usize,
    pub(super) included_by_selected_directories: usize,
    pub(super) issues: Vec<String>,
    pub(super) labels: BatchEnqueueLabels,
    pub(super) target: TransferTargetSnapshot,
}

/// 提交前可撤销，入队后必须等待逐项回执，避免视图生命周期丢失真实结果。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TransferSubmissionPhase {
    Preparing,
    Enqueuing,
}

/// 同一面板至多一个提交，代次隔离迟到回执，侧别限定目录变化的取消范围。
pub(super) struct TransferSubmission {
    pub(super) generation: u64,
    pub(super) origin: TransferOrigin,
    pub(super) cancellation: CancellationToken,
    pub(super) related_sides: [bool; 2],
    pub(super) phase: TransferSubmissionPhase,
}

/// 只有已确认存在冲突的批次才跨帧保留，用于主窗口级决策弹框。
pub(super) struct PendingTransferConflict {
    pub(super) plan: TransferBatchPlan,
    pub(super) conflicts: Vec<TransferConflict>,
}

/// 区分已有目标与批次内重复目标，避免将尚未创建的文件描述为已经存在。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferConflictKind {
    Existing,
    Repeated,
}

/// 索引只引用同一冻结计划，保留原请求及租约的唯一所有权。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TransferConflict {
    pub(super) item_index: usize,
    pub(super) kind: TransferConflictKind,
}

impl PendingTransferConflict {
    /// 预检索引与冻结计划一起生成，投影时沿用原请求，不重新读取可能变化的目录。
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

/// 下载对话框完成前保存已验证的来源，目标路径只在用户确认本机目录后构造。
pub(super) struct DownloadSourceItem {
    pub(super) name: String,
    source: FileEndpoint,
    kind: TransferKind,
    pub(super) external_target_lease: Option<ExternalTargetLease>,
}

/// 队列逐项返回受理结果；已受理项目不会因后续取消或失败被误报为未处理。
#[derive(Default)]
pub(super) struct BatchEnqueueOutcome {
    pub(super) total: usize,
    pub(super) planned_tasks: usize,
    pub(super) queued: usize,
    pub(super) included_by_selected_directories: usize,
    pub(super) issues: Vec<String>,
    pub(super) cancelled_remaining: usize,
}

/// 入队反馈的中英文标签成对保存，避免异步回执错配用户操作文案。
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

/// 按父目录核验目标并保留原批次索引；任一目录读取失败时整批阻断，不把未知目标误报为无冲突。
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

/// 已有目标逐项标记；尚不存在的重复目标只标记后续请求，并保留真实冲突原因供界面说明。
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

/// 全部受理的结果已在传输列表可见，只对未受理、部分失败或取消保留反馈，避免成功底栏挤动列表。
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
    /// 工具栏文件上传只打开文件选择器，业务仍由共用队列受理与去重。
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_files(&mut self, cx: &mut Context<Self>) {
        self.prompt_upload_kind(UploadSelectionKind::Files, cx);
    }

    /// 工具栏目录上传只允许选择目录，避免系统对话框中误选文件。
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_directories(&mut self, cx: &mut Context<Self>) {
        self.prompt_upload_kind(UploadSelectionKind::Directories, cx);
    }

    /// 所有入口共享同一提交闩锁和受监督上传流程，仅选择器范围因菜单命令而异。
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

    /// 右键上传固定菜单捕获目录，并把选择器期间的来源检查与目标快照串成一个未提交计划。
    /// 选择器等待复用现有取消令牌，UI 不为竞速等待额外依赖运行时实现。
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

    /// 菜单中的上传文件命令保留其显式目录目标，不改变当前文件栏路径。
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_files_to(
        &mut self,
        destination_directory: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.prompt_upload_kind_to(destination_directory, UploadSelectionKind::Files, cx);
    }

    /// 菜单中的上传文件夹命令复用批量队列，并保留其显式目录目标。
    ///
    /// @author kongweiguang
    pub(super) fn prompt_upload_directories_to(
        &mut self,
        destination_directory: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.prompt_upload_kind_to(destination_directory, UploadSelectionKind::Directories, cx);
    }

    /// 本机名称按宿主平台校验，远端 POSIX 身份不能被 Windows 解释为子目录或数据流。
    /// 保留单文件保存框与批量目录选择，确认路径后才构造目标并检查覆盖风险。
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

    /// 统一上传、单文件下载与批量下载的准备完成回执，保证代次校验和取消/错误收敛只有一条路径。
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

    /// 将当前选择批量复制到另一面板；每个任务冻结冲突策略并保留自身临时连接租约。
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

    /// 开始一次冻结批次的冲突预检；只有读取成功且目标快照仍有效时才打开决策或提交队列。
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

    /// 接收已持有提交闩锁的异步计划；冲突索引与冻结计划一同回传，避免界面改用后来的目标。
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

    /// 冻结请求经冲突预检后一次性提交；此处是目标验证后的提交边界。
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

    /// 选择即提交 main 定义的冲突策略；目标过期时关闭弹框并丢弃尚未入队的冻结批次。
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

    /// 暂停在确认前的批次只在目标端点及 generation 原样保留时有效。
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

    /// 菜单捕获行前只检查两侧目录可用性；实际选择在动作提交时另行校验。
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

    /// 相同目录同时出现在两侧时优先原活动侧；只接受当前目录或仍可见的真实目录行。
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

    /// 只用浏览目标快照判断是否仍可提交，不把原请求改投到当前活动面板。
    ///
    /// @author kongweiguang
    pub(super) fn transfer_target_is_current(&self, target: &TransferTargetSnapshot) -> bool {
        self.capture_transfer_target_snapshot(target.side)
            .is_some_and(|current| {
                current.endpoint == target.endpoint && current.generation == target.generation
            })
    }

    /// 错误、取消和导航变化都释放唯一提交闩锁，保证后续批次可明确重试。
    ///
    /// @author kongweiguang
    pub(super) fn finish_unsubmitted_transfer(&mut self, message: String, cx: &mut Context<Self>) {
        self.pending_transfer_conflict = None;
        self.end_transfer_submission();
        self.status = Some(message);
        cx.notify();
    }

    /// 用户主动取消选择器只释放批次，不插入提示条；已有独立错误仍可查看或关闭。
    ///
    /// @author kongweiguang
    pub(super) fn finish_cancelled_transfer(&mut self, cx: &mut Context<Self>) {
        self.pending_transfer_conflict = None;
        self.end_transfer_submission();
        cx.notify();
    }

    /// 只有相关侧的未提交准备会随目录或主机变化取消；已开始受理的批次必须等回执。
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

    /// 离开视图只撤销尚未受理的意图，已经入队的项目与其真实回执继续保留。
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

    /// 关闭面板前必须等待正在逐项受理的结果，避免已受理与未受理项目混淆。
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_enqueue_in_progress(&self) -> bool {
        self.transfer_submission
            .as_ref()
            .is_some_and(|submission| submission.phase == TransferSubmissionPhase::Enqueuing)
    }

    /// 面板切到其它来源后仍须保留原批次的受理屏障，队列登记前不能按当前展示来源放行关闭。
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_enqueue_in_progress_for_origin(&self, origin: &TransferOrigin) -> bool {
        self.transfer_submission.as_ref().is_some_and(|submission| {
            submission.phase == TransferSubmissionPhase::Enqueuing && &submission.origin == origin
        })
    }

    /// 关闭冲突弹框只丢弃未提交计划；已排队的任务不受关闭动作影响。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_transfer_conflict(&mut self, cx: &mut Context<Self>) {
        if self.pending_transfer_conflict.take().is_some() {
            self.finish_cancelled_transfer(cx);
        }
    }

    /// 冲突数量从冻结的逐项结果推导，避免数量与弹框对象各自漂移。
    ///
    /// @author kongweiguang
    pub(super) fn pending_transfer_conflict_count(&self) -> Option<usize> {
        self.pending_transfer_conflict
            .as_ref()
            .map(|pending| pending.conflicts.len())
    }

    /// 同一文件面板只允许一个传输批次；原操作按钮表达忙态，重复提交不再插入状态条或覆盖已有错误。
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_submission(&mut self, cx: &mut Context<Self>) -> bool {
        self.begin_transfer_preparation([true, true], cx).is_some()
    }

    /// 保存实际关联侧并分配单调代次；旧选择器或预检回执不能释放后续提交。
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

    /// 只接受仍由同一未提交批次持有的回执，不让迟到错误覆盖当前状态。
    ///
    /// @author kongweiguang
    pub(super) fn transfer_preparation_is_current(&self, generation: u64) -> bool {
        self.transfer_submission.as_ref().is_some_and(|submission| {
            submission.generation == generation
                && submission.phase == TransferSubmissionPhase::Preparing
                && !submission.cancellation.is_cancelled()
        })
    }

    /// 对话框取消、队列受理或执行失败都要释放面板闩锁，允许用户明确重试。
    ///
    /// @author kongweiguang
    pub(super) fn end_transfer_submission(&mut self) {
        if let Some(submission) = self.transfer_submission.take() {
            submission.cancellation.cancel();
        }
        self.transfer_submission_busy = false;
    }

    /// 权威快照先于目录回读；删除补偿与同批新终态合并，避免重复读取及漏掉迟到提交。
    /// 读取仍经过 panel generation 门禁，旧路径或迟到回执不能覆盖新目录。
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

    /// 活队列与恢复材料共用读取代次，只接纳当前来源的最新快照。
    /// 全局视图复用一次权威快照及其标记清理，进度广播不扫描没有界面入口的冷档。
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

    /// 队列信号允许合并；活任务状态快照用于识别一次性的提交成功并刷新精确目标目录。
    /// 删除事件立即使缓存失效，并跨代次保留补偿；接受权威快照后才合并目录回读。
    /// 事件读取与按钮共用代次，同时保持串行读取以免进度广播堆积磁盘任务。
    /// 全局视图复用同一权威快照，后台读取开始后立即通知，不依赖其它窗口输入事件。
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

    /// 统一手动刷新与队列事件推送的回执收敛，防止两条路径对恢复错误或删除补偿分叉。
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

    /// 固定显示范围后再取消，并在回执返回前记录本地取消防重入状态；全部视图也只操作点击的原 ID，目标项回执屏障仍由全局队列负责。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_transfer(
        &mut self,
        id: kerminal_domain::identity::TransferId,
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

    /// 续传保留原任务，普通重试创建后继；待清理 owner 必须先确认释放才可继续。
    /// 同一忙态覆盖清理与重试，取消或来源切换不得把原结果投影到新页面。
    ///
    /// @author kongweiguang
    pub(super) fn retry_transfer(
        &mut self,
        id: kerminal_domain::identity::TransferId,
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
                            != Some(kerminal_domain::files::TransferFailureKind::CommitUnknown)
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

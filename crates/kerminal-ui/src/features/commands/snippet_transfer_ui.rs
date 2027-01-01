//! The UI for JSON fragment exchange and directory management is well integrated with the rest of the application. File I/O and batch processing operations remain within the application framework.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use crate::primitives::RequestTicket;
use gpui_kit::{Context, PathPromptOptions, Window};
use kerminal_application::{
    AppError, PublicErrorCode,
    commands::{SnippetImportBatchRequest, SnippetImportBatchState, SnippetImportPreview},
    configuration_directory::ConfigurationDirectoryKind,
    preferences::ConfigurationValidationScope,
};
use kerminal_domain::commands::CommandHistoryListRequest;

use super::CommandsView;

const SNIPPET_HISTORY_LIMIT: usize = 20;

/// The imported candidates only reveal the security summaries that the user has selected. The original definitions and default values of the variables are not passed to the renderer.
#[derive(Clone, Eq, PartialEq)]
pub(super) struct SnippetImportCandidateRow {
    pub(super) source_index: usize,
    pub(super) title: String,
    pub(super) command: String,
    pub(super) title_conflicts: bool,
    pub(super) selected: bool,
}

/// During the import confirmation phase, it is necessary to clearly distinguish between editable previews, unfinished tasks, results that are yet to be determined, and tasks that have already been completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SnippetImportPhase {
    Reviewing,
    Committing,
    NotCommitted,
    OutcomeUnknown,
    Committed,
}

/// The renderer reads the security digest and phase information; all valid candidates and retryable requests are stored only in this leaf memory.
pub(super) struct SnippetImportReview {
    #[cfg(feature = "right-rail-acceptance")]
    pub(super) file_name: String,
    pub(super) candidates: Vec<SnippetImportCandidateRow>,
    pub(super) issues: Vec<String>,
    pub(super) phase: SnippetImportPhase,
    pub(super) status: Option<String>,
    preview: SnippetImportPreview,
    selected_source_indices: BTreeSet<usize>,
    batch_request: Option<SnippetImportBatchRequest>,
    batch_id: Option<String>,
}

impl SnippetImportReview {
    /// The number of selections is determined based on the summary rows. This prevents the UI from accessing or copying complete definitions that contain sensitive default values.
    pub(super) fn selected_count(&self) -> usize {
        self.candidates
            .iter()
            .filter(|candidate| candidate.selected)
            .count()
    }

    /// The write operation is being processed, or the results are unknown. In such cases, the selection should be locked until the operation is completed. Ensure that the retry attempts still target the same set of definitions.
    ///
    /// @author kongweiguang
    fn can_change_selection(&self) -> bool {
        matches!(
            self.phase,
            SnippetImportPhase::Reviewing | SnippetImportPhase::NotCommitted
        )
    }
}

impl CommandsView {
    /// After the system file selector is opened, the files are read and parsed by the application. The selection results are independent of transfer generation processes.
    ///
    /// @author kongweiguang
    pub fn preview_snippet_import(&mut self, cx: &mut Context<Self>) {
        if self.snippet_transfer_busy {
            return;
        }
        if self.snippet_import_review.as_ref().is_some_and(|review| {
            matches!(
                review.phase,
                SnippetImportPhase::Committing | SnippetImportPhase::OutcomeUnknown
            )
        }) {
            self.status = Some(transfer_message(
                "请先查询并确认当前导入批次状态，再开始新的预览。",
                "Reconcile the current import batch before previewing another file.",
            ));
            cx.notify();
            return;
        }
        if self.snippet_transfer_files.is_none() {
            self.status = Some(transfer_message(
                "片段文件服务尚未装配。",
                "The snippet file service is unavailable.",
            ));
            cx.notify();
            return;
        }

        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::locale::text(
                "选择要预览的 JSON v1 片段文件",
                "Choose a JSON v1 snippet file to preview",
            )),
        });
        let ticket = self.begin_snippet_transfer();
        self.status = Some(transfer_message(
            "请选择片段文件…",
            "Choose a snippet file…",
        ));
        cx.spawn(async move |this, cx| {
            let selected = selected.await;
            let _ = this.update(cx, |view, cx| {
                if !view.snippet_transfer_request.gate().accepts(&ticket) {
                    return;
                }
                match selected {
                    Ok(Ok(Some(mut paths))) => {
                        if let Some(path) = paths.pop() {
                            view.read_snippet_import(path, ticket, cx);
                        } else {
                            view.finish_snippet_transfer(&ticket);
                            view.status = Some(transfer_message(
                                "文件选择器未返回文件路径。",
                                "The file picker returned no file path.",
                            ));
                            cx.notify();
                        }
                    }
                    Ok(Ok(None)) => {
                        view.finish_snippet_transfer(&ticket);
                        view.status = None;
                        cx.notify();
                    }
                    Ok(Err(_)) | Err(_) => {
                        view.finish_snippet_transfer(&ticket);
                        view.status = Some(transfer_message(
                            "无法读取所选文件路径，请重试。",
                            "Could not read the selected file path. Try again.",
                        ));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// The acceptance process involves directly sending the same files for previewing and application testing, thereby avoiding the need to open the system picker or triggering repeated requests during the processing phase.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn preview_snippet_import_path_for_acceptance(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self.snippet_transfer_busy {
            return Ok(false);
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("snippets.json");
        if let Some(review) = self.snippet_import_review.as_ref() {
            if matches!(
                review.phase,
                SnippetImportPhase::Committing | SnippetImportPhase::OutcomeUnknown
            ) {
                return Err(review.status.clone().unwrap_or_else(|| {
                    transfer_message(
                        "请先查询并确认当前导入批次状态，再开始新的预览。",
                        "Reconcile the current import batch before previewing another file.",
                    )
                }));
            }
            if review.file_name == file_name && review.phase == SnippetImportPhase::Reviewing {
                return Ok(false);
            }
        }
        if self.snippet_transfer_files.is_none() {
            return Err(transfer_message(
                "片段文件服务尚未装配。",
                "The snippet file service is unavailable.",
            ));
        }

        let ticket = self.begin_snippet_transfer();
        self.read_snippet_import(path, ticket, cx);
        cx.notify();
        Ok(true)
    }

    /// Only accepts single candidate security previews for specified files. If the reading process fails, false is returned, allowing for further waiting before proceeding with the native acceptance process.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn snippet_import_review_ready_for_acceptance(
        &self,
        expected_file_name: &str,
    ) -> Result<bool, String> {
        if self.snippet_transfer_busy {
            return Ok(false);
        }
        let Some(review) = self.snippet_import_review.as_ref() else {
            return self
                .status
                .as_ref()
                .map_or(Ok(false), |status| Err(status.clone()));
        };
        if review.file_name != expected_file_name {
            return Err(transfer_message(
                "导入文件与预期样本不一致。",
                "The import file does not match the expected sample.",
            ));
        }
        if review.phase != SnippetImportPhase::Reviewing {
            return Err(review.status.clone().unwrap_or_else(|| {
                transfer_message(
                    "导入预览尚未进入可确认状态。",
                    "The import preview is not ready for review.",
                )
            }));
        }
        if review.candidates.len() != 1 || !review.issues.is_empty() {
            return Err(review.status.clone().unwrap_or_else(|| {
                transfer_message(
                    "导入预览未通过单候选验收条件。",
                    "The import preview does not match the single-candidate acceptance case.",
                )
            }));
        }
        Ok(true)
    }

    /// After the user makes changes and selects a new batch of requests, the old batch will no longer be reused. During the “Unknown” phase, only the submission status can be checked.
    ///
    /// @author kongweiguang
    pub fn set_snippet_import_candidate_selected(
        &mut self,
        source_index: usize,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(review) = self.snippet_import_review.as_mut() else {
            return;
        };
        if !review.can_change_selection() {
            return;
        }
        let Some(row) = review
            .candidates
            .iter_mut()
            .find(|candidate| candidate.source_index == source_index)
        else {
            return;
        };
        if row.selected == selected {
            return;
        }
        row.selected = selected;
        if selected {
            review.selected_source_indices.insert(source_index);
        } else {
            review.selected_source_indices.remove(&source_index);
        }
        review.batch_request = None;
        review.batch_id = None;
        review.phase = SnippetImportPhase::Reviewing;
        review.status = None;
        cx.notify();
    }

    /// A complete batch of requests is submitted for user confirmation. Only when the status is set to “NotCommitted” can the same batch of requests be reused.
    ///
    /// @author kongweiguang
    pub fn confirm_snippet_import(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.snippet_import_review.as_ref() else {
            return;
        };
        if self.snippet_transfer_busy
            || !matches!(
                review.phase,
                SnippetImportPhase::Reviewing | SnippetImportPhase::NotCommitted
            )
        {
            return;
        }

        let request = match review.batch_request.clone() {
            Some(request) if review.phase == SnippetImportPhase::NotCommitted => request,
            _ => {
                let definitions = review
                    .preview
                    .candidates
                    .iter()
                    .filter(|candidate| {
                        review
                            .selected_source_indices
                            .contains(&candidate.source_index)
                    })
                    .map(|candidate| candidate.definition.clone())
                    .collect::<Vec<_>>();
                if definitions.is_empty() {
                    self.status = Some(transfer_message(
                        "请至少选择一个有效片段。",
                        "Select at least one valid snippet.",
                    ));
                    cx.notify();
                    return;
                }
                SnippetImportBatchRequest {
                    batch_id: self.commands.new_definition_id(),
                    definitions,
                }
            }
        };
        let batch_id = request.batch_id.clone();
        if let Some(review) = self.snippet_import_review.as_mut() {
            review.batch_id = Some(batch_id);
            review.batch_request = Some(request.clone());
            review.phase = SnippetImportPhase::Committing;
            review.status = Some(transfer_message(
                "正在提交所选片段…",
                "Importing selected snippets…",
            ));
        }

        let ticket = self.begin_snippet_transfer();
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |_| async move {
                    commands.import_snippet_batch(request).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.finish_snippet_transfer(&ticket) {
                    return;
                }
                view.apply_snippet_import_result(result, ticket.generation(), cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// For unknown results, only the journal data is checked. If this query fails, the “Unknown” result will be retained, and duplicate submissions will be prevented.
    ///
    /// @author kongweiguang
    pub fn reconcile_snippet_import(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.snippet_import_review.as_ref() else {
            return;
        };
        if self.snippet_transfer_busy || review.phase != SnippetImportPhase::OutcomeUnknown {
            return;
        }
        let Some(batch_id) = review.batch_id.clone() else {
            return;
        };
        let ticket = self.begin_snippet_transfer();
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        if let Some(review) = self.snippet_import_review.as_mut() {
            review.status = Some(transfer_message(
                "正在查询导入批次状态…",
                "Checking the import batch status…",
            ));
        }
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |_| async move {
                    commands.snippet_import_batch_status(batch_id).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.finish_snippet_transfer(&ticket) {
                    return;
                }
                view.apply_snippet_import_result(result, ticket.generation(), cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Disabling preview will only discard those selections that have not been submitted yet. Those in the process of submission or with unknown results will retain their batch identities for future reference.
    ///
    /// @author kongweiguang
    pub fn cancel_snippet_import_review(&mut self, cx: &mut Context<Self>) {
        if self.snippet_transfer_busy
            || self.snippet_import_review.as_ref().is_some_and(|review| {
                matches!(
                    review.phase,
                    SnippetImportPhase::Committing | SnippetImportPhase::OutcomeUnknown
                )
            })
        {
            return;
        }
        self.snippet_import_review = None;
        self.status = None;
        cx.emit(super::SnippetEditorVisibilityChanged {
            open: self.snippet_overlay_open(),
            focus_command_draft: false,
        });
        cx.notify();
    }

    /// The export process always retrieves the entire User directory from the application, and this does not depend on current sorting criteria, search results, or pagination options.
    ///
    /// @author kongweiguang
    pub fn export_snippets(&mut self, cx: &mut Context<Self>) {
        if self.snippet_transfer_busy {
            return;
        }
        if self.snippet_transfer_files.is_none() {
            self.status = Some(transfer_message(
                "片段文件服务尚未装配。",
                "The snippet file service is unavailable.",
            ));
            cx.notify();
            return;
        }
        let selected = cx.prompt_for_new_path(Path::new("."), Some("kerminal-snippets.json"));
        let ticket = self.begin_snippet_transfer();
        let executor = self.executor.clone();
        let commands = self.commands.clone();
        let Some(files) = self.snippet_transfer_files.clone() else {
            self.finish_snippet_transfer(&ticket);
            self.status = Some(transfer_message(
                "片段文件服务尚未装配。",
                "The snippet file service is unavailable.",
            ));
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let selected = selected.await;
            let path = match selected {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = this.update(cx, |view, cx| {
                        if view.finish_snippet_transfer(&ticket) {
                            cx.notify();
                        }
                    });
                    return;
                }
                Ok(Err(_)) | Err(_) => {
                    let _ = this.update(cx, |view, cx| {
                        if view.finish_snippet_transfer(&ticket) {
                            view.status = Some(transfer_message(
                                "无法读取导出文件路径，请重试。",
                                "Could not read the export path. Try again.",
                            ));
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            if ticket.is_cancelled() {
                return;
            }
            let result = executor
                .run_cancellable(ticket.clone_token(), move |operation_cancel| async move {
                    let source = commands.export_user_snippets().await?;
                    if operation_cancel.is_cancelled() {
                        return Err(AppError::cancelled("片段导出已取消"));
                    }
                    files.write_export_file(path, source, operation_cancel).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.finish_snippet_transfer(&ticket) {
                    return;
                }
                match result {
                    Ok(_) => {}
                    Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                        view.status = Some(transfer_message(
                            "导出结果未知；未自动重试，请检查目标文件后再操作。",
                            "The export result is unknown. It was not retried; check the target file before trying again.",
                        ));
                    }
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// In this combined state, Root maintains a single modal layer. The editor, manager, and import review processes share the same lifecycle.
    ///
    /// @author kongweiguang
    pub(crate) fn snippet_overlay_open(&self) -> bool {
        self.snippet_editor_open()
            || self.snippet_library_manager_open
            || self.snippet_import_review.is_some()
    }

    /// “Escape” and “mask” are both distributed to the topmost popover layer. The status during import and submission remains unknown, and continues to be protected by batch gate controls.
    ///
    /// @author kongweiguang
    pub(crate) fn close_snippet_overlay(&mut self, cx: &mut Context<Self>) {
        if self.snippet_import_review.is_some() {
            self.cancel_snippet_import_review(cx);
        } else if self.snippet_library_manager_open {
            self.close_snippet_library_manager(cx);
        } else {
            self.handle_snippet_editor_escape(cx);
        }
    }

    /// Transfer the initial focus to the form that is actually visible in the shared modal. Use the same focus handling mechanism as before, to avoid creating new “owner” states.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_snippet_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_editor_open() {
            self.focus_snippet_editor(window, cx);
        } else if self.snippet_import_review.is_some() || self.snippet_library_manager_open {
            window.focus(&self.snippet_manager_focus, cx);
        }
    }

    /// When the manager is opened, any unfinished creation intentions are canceled, and temporary queries are reset. The directory structure and validator texts still originate from the Root projection.
    ///
    /// @author kongweiguang
    pub fn open_snippet_library_manager(&mut self, cx: &mut Context<Self>) {
        if self.snippet_editor_open() || self.snippet_library_manager_open {
            return;
        }
        self.cancel_pending_snippet_command_request(cx);
        self.snippet_library_manager_open = true;
        self.snippet_usage_clear_confirm = false;
        self.snippet_history_entries.clear();
        self.snippet_history_loaded = false;
        self.snippet_manager_status = None;
        cx.emit(super::SnippetEditorVisibilityChanged {
            open: self.snippet_overlay_open(),
            focus_command_draft: false,
        });
        cx.notify();
    }

    /// When a pane is available, it retrieves the latest commands associated with that pane. Otherwise, the global history stored in the main pane is used instead. Targets that are “frozen” can be left empty to prevent delayed responses from being processed.
    ///
    /// @author kongweiguang
    pub(super) fn load_snippet_history(&mut self, cx: &mut Context<Self>) {
        if self.snippet_history_loading {
            return;
        }
        let target = self.snippet_history_target.clone();

        let ticket = self.snippet_history_request.begin();
        let request = target.as_ref().map_or_else(
            || CommandHistoryListRequest {
                limit: Some(SNIPPET_HISTORY_LIMIT),
                ..Default::default()
            },
            |target| target.snippet_history_request(SNIPPET_HISTORY_LIMIT),
        );
        let service = self.commands.clone();
        let executor = self.executor.clone();
        self.snippet_history_entries.clear();
        self.snippet_history_loaded = false;
        self.snippet_history_loading = true;
        self.snippet_manager_status = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |_| async move {
                    service.list_history(request).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.snippet_history_request.gate().accepts(&ticket)
                    || view.snippet_history_target != target
                {
                    return;
                }
                view.snippet_history_request.finish_ok(&ticket, ());
                view.snippet_history_loading = false;
                match result {
                    Ok(entries) => {
                        view.snippet_history_entries = entries
                            .into_iter()
                            .filter(|entry| !entry.command.trim().is_empty())
                            .collect();
                        view.snippet_history_loaded = true;
                        view.snippet_manager_status = None;
                    }
                    Err(_) => {
                        view.snippet_history_entries.clear();
                        view.snippet_history_loaded = false;
                        view.snippet_manager_status = Some(transfer_message(
                            "命令历史暂时无法读取，请稍后重试。",
                            "Command history could not be loaded. Try again later.",
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Only historical records that still belong to the currently frozen, nullable targets are accepted. Then, proceed to create an editable copy of the unified dirty draft gate.
    ///
    /// @author kongweiguang
    pub(super) fn select_snippet_history_entry(
        &mut self,
        entry_id: &str,
        target: Option<&super::LogsTarget>,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_history_loading
            || !self.snippet_history_loaded
            || self.snippet_history_target.as_ref() != target
        {
            self.snippet_manager_status = Some(transfer_message(
                "终端分屏已变化，请重新读取命令历史。",
                "The terminal pane changed. Reload command history.",
            ));
            cx.notify();
            return;
        }
        let Some(command) = self
            .snippet_history_entries
            .iter()
            .find(|entry| entry.id == entry_id)
            .map(|entry| entry.command.clone())
        else {
            self.snippet_manager_status = Some(transfer_message(
                "这条命令历史已过期，请重新读取。",
                "This command history entry is stale. Reload the list.",
            ));
            cx.notify();
            return;
        };
        if !self.close_snippet_library_manager_for_editor(cx) {
            return;
        }
        self.request_new_snippet(Some(command), window, cx);
    }

    /// Before cleaning up, it is necessary to display the affected area; the atomic contracts maintained by the application repository should be preserved.
    ///
    /// @author kongweiguang
    pub(super) fn request_clear_snippet_usage_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.snippet_usage_clear_running {
            return;
        }
        self.snippet_usage_clear_confirm = true;
        self.snippet_manager_status = None;
        cx.notify();
    }

    /// Canceling does not actually exit the decision-making state; it simply removes the item from favorites or usage records.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_clear_snippet_usage(&mut self, cx: &mut Context<Self>) {
        if self.snippet_usage_clear_running {
            return;
        }
        self.snippet_usage_clear_confirm = false;
        self.snippet_manager_status = None;
        cx.notify();
    }

    /// Only after a second confirmation, should the atomic cleanup of the application be called. The process involves locking and closing/republishing until the results converge.
    ///
    /// @author kongweiguang
    pub(super) fn clear_snippet_usage(&mut self, cx: &mut Context<Self>) {
        if !self.snippet_usage_clear_confirm || self.snippet_usage_clear_running {
            return;
        }
        self.snippet_usage_clear_generation =
            self.snippet_usage_clear_generation.wrapping_add(1).max(1);
        let generation = self.snippet_usage_clear_generation;
        let service = self.commands.clone();
        let executor = self.executor.clone();
        self.snippet_usage_clear_running = true;
        self.snippet_manager_status = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.clear_snippet_usage().await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.snippet_usage_clear_generation != generation {
                    return;
                }
                view.snippet_usage_clear_running = false;
                match result {
                    Ok(_) => {
                        view.snippet_usage_clear_confirm = false;
                        view.refresh_snippet_page(cx);
                        view.snippet_manager_status = Some(transfer_message(
                            "最近使用和次数已清除，收藏保持不变。",
                            "Recent usage and counts were cleared. Favorites were kept.",
                        ));
                    }
                    Err(error) => {
                        view.snippet_manager_status = Some(error.public_message().to_owned())
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// X, Mask and Escape keep the popover active during operations, preventing a normal close from being interpreted as a cancel.
    ///
    /// @author kongweiguang
    pub fn close_snippet_library_manager(&mut self, cx: &mut Context<Self>) {
        if !self.close_snippet_library_manager_state(false) {
            return;
        }
        cx.emit(super::SnippetEditorVisibilityChanged {
            open: self.snippet_overlay_open(),
            focus_command_draft: false,
        });
        cx.notify();
    }

    /// The "Complete" button for the main section allows users to exit the manager. Submitted data is stored in the reserved generation and receipt files, and only read operations are reversible.
    ///
    /// @author kongweiguang
    pub(super) fn finish_snippet_library_manager(&mut self, cx: &mut Context<Self>) {
        if self.close_snippet_library_manager_state(true) {
            cx.emit(super::SnippetEditorVisibilityChanged {
                open: self.snippet_overlay_open(),
                focus_command_draft: false,
            });
            cx.notify();
        }
    }

    /// We have unified the criteria for determining whether buttons are “busy” or not, thereby preventing situations where elements that can be clicked still cannot be closed.
    ///
    /// @author kongweiguang
    pub(super) fn snippet_library_manager_busy(&self) -> bool {
        self.snippet_validation_running
            || self.snippet_directory_request_pending
            || self.snippet_history_loading
            || self.snippet_usage_clear_running
    }

    /// When the editor opens from the management history, it only clears the management status. The shared modal window is not temporarily closed, ensuring that the original focus remains intact.
    ///
    /// @author kongweiguang
    fn close_snippet_library_manager_for_editor(&mut self, _cx: &mut Context<Self>) -> bool {
        self.close_snippet_library_manager_state(false)
    }

    /// When the gate is closed, only the reading and temporary views are canceled. The completion button allows skipping the busy gate, and the already submitted writes continue to be processed.
    ///
    /// @author kongweiguang
    fn close_snippet_library_manager_state(&mut self, allow_busy: bool) -> bool {
        if !self.snippet_library_manager_open {
            return false;
        }
        if !allow_busy && self.snippet_library_manager_busy() {
            return false;
        }
        self.snippet_manager_request.cancel();
        self.snippet_history_request.cancel();
        self.snippet_history_loading = false;
        self.snippet_history_loaded = false;
        self.snippet_history_entries.clear();
        self.snippet_usage_clear_confirm = false;
        self.snippet_validation_running = false;
        self.snippet_directory_request_pending = false;
        self.snippet_library_manager_open = false;
        self.snippet_manager_status = None;
        true
    }

    /// The reuse application validator reports are related to configuration paths and security diagnostics. TOML rules are not copied to the UI.
    ///
    /// @author kongweiguang
    pub fn validate_snippet_configuration(&mut self, cx: &mut Context<Self>) {
        let Some(validation) = self.configuration_validation.clone() else {
            self.snippet_manager_status = Some(transfer_message(
                "片段配置校验服务尚未装配。",
                "Snippet configuration validation is unavailable.",
            ));
            cx.notify();
            return;
        };
        let ticket = self.begin_snippet_manager_operation();
        self.snippet_validation_running = true;
        self.snippet_manager_status = None;
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |_| async move {
                    validation
                        .validate(ConfigurationValidationScope::Snippets)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.finish_snippet_manager_operation(&ticket) {
                    return;
                }
                view.snippet_validation_running = false;
                match result {
                    Ok(report) => {
                        let count = report.checked.len();
                        view.snippet_manager_status = Some(transfer_message(
                            format!(
                                "校验完成：检查 {count} 项，{} 个错误，{} 个警告。",
                                report.error_count, report.warning_count
                            ),
                            format!(
                                "Validation complete: {count} checked, {} errors, {} warnings.",
                                report.error_count, report.warning_count
                            ),
                        ));
                    }
                    Err(error) => {
                        view.snippet_manager_status = Some(error.public_message().to_owned())
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The Directory button only uses predefined Snippets to determine the application port. It does not accept or combine user-defined paths.
    ///
    /// @author kongweiguang
    pub fn open_snippet_configuration_directory(&mut self, cx: &mut Context<Self>) {
        let Some(directory) = self.configuration_directory.clone() else {
            self.snippet_manager_status = Some(transfer_message(
                "配置目录打开服务尚未装配。",
                "The configuration directory service is unavailable.",
            ));
            cx.notify();
            return;
        };
        let ticket = self.begin_snippet_manager_operation();
        self.snippet_directory_request_pending = true;
        self.snippet_manager_status = None;
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |operation_cancel| async move {
                    directory
                        .open(ConfigurationDirectoryKind::Snippets, operation_cancel)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.finish_snippet_manager_operation(&ticket) {
                    return;
                }
                view.snippet_directory_request_pending = false;
                view.snippet_manager_status = match result {
                    Ok(_) => Some(transfer_message(
                        "系统已接受打开目录的请求；这不代表文件管理器已显示。",
                        "The OS accepted the directory request; this does not confirm a file manager window is visible.",
                    )),
                    Err(error) => Some(error.public_message().to_owned()),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The secure preview is generated by reading from the port specified in the restricted application file, without any processing being done on the UI thread.
    ///
    /// @author kongweiguang
    fn read_snippet_import(
        &mut self,
        path: PathBuf,
        ticket: RequestTicket,
        cx: &mut Context<Self>,
    ) {
        let Some(files) = self.snippet_transfer_files.clone() else {
            self.finish_snippet_transfer(&ticket);
            self.status = Some(transfer_message(
                "片段文件服务尚未装配。",
                "The snippet file service is unavailable.",
            ));
            cx.notify();
            return;
        };
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        #[cfg(feature = "right-rail-acceptance")]
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("snippets.json")
            .to_owned();
        self.status = Some(transfer_message(
            "正在读取并检查片段文件…",
            "Reading and checking the snippet file…",
        ));
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |operation_cancel| async move {
                    let source = files
                        .read_import_file(path, operation_cancel.clone())
                        .await?;
                    if operation_cancel.is_cancelled() {
                        return Err(AppError::cancelled("片段预览已取消"));
                    }
                    let preview = commands.preview_snippet_import(&source).await?;
                    Ok(preview)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.finish_snippet_transfer(&ticket) {
                    return;
                }
                if ticket.is_cancelled() {
                    view.status = None;
                    cx.notify();
                    return;
                }
                match result {
                    Ok(preview) => {
                        let candidates = preview
                            .candidates
                            .iter()
                            .map(|candidate| SnippetImportCandidateRow {
                                source_index: candidate.source_index,
                                title: candidate.definition.title.clone(),
                                command: candidate.definition.command.clone(),
                                title_conflicts: candidate.title_conflicts,
                                selected: true,
                            })
                            .collect::<Vec<_>>();
                        let selected_source_indices = candidates
                            .iter()
                            .filter(|candidate| candidate.selected)
                            .map(|candidate| candidate.source_index)
                            .collect();
                        let issues = preview
                            .issues
                            .iter()
                            .map(|issue| issue.message.clone())
                            .collect();
                        view.snippet_import_review = Some(SnippetImportReview {
                            #[cfg(feature = "right-rail-acceptance")]
                            file_name,
                            candidates,
                            issues,
                            phase: SnippetImportPhase::Reviewing,
                            status: None,
                            preview,
                            selected_source_indices,
                            batch_request: None,
                            batch_id: None,
                        });
                        view.status = None;
                        cx.emit(super::SnippetEditorVisibilityChanged {
                            open: view.snippet_overlay_open(),
                            focus_command_draft: false,
                        });
                    }
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// After success, close the preview mode and switch to the “My Clips” section. If the result is unknown, keep the batch identity intact, and avoid submitting the same request again.
    ///
    /// @author kongweiguang
    fn apply_snippet_import_result(
        &mut self,
        result: Result<SnippetImportBatchState, AppError>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_transfer_request.generation() != generation {
            return;
        }
        let mut imported_count = None;
        {
            let Some(review) = self.snippet_import_review.as_mut() else {
                return;
            };
            match result {
                Ok(SnippetImportBatchState::Committed(receipt)) => {
                    review.phase = SnippetImportPhase::Committed;
                    review.batch_request = None;
                    review.batch_id = None;
                    review.preview = SnippetImportPreview::default();
                    review.selected_source_indices.clear();
                    for row in &mut review.candidates {
                        row.selected = false;
                    }
                    review.status = Some(transfer_message(
                        format!("已导入 {} 个片段。", receipt.imported_ids.len()),
                        format!("Imported {} snippets.", receipt.imported_ids.len()),
                    ));
                    imported_count = Some(receipt.imported_ids.len());
                }
                Ok(SnippetImportBatchState::NotCommitted) => {
                    review.phase = SnippetImportPhase::NotCommitted;
                    review.status = Some(transfer_message(
                        "尚未提交；可显式重试同一批次，或调整选择后建立新批次。",
                        "The batch was not committed. You can explicitly retry it or change the selection to create a new batch.",
                    ));
                }
                Ok(SnippetImportBatchState::OutcomeUnknown) => {
                    mark_import_outcome_unknown(review);
                }
                Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                    mark_import_outcome_unknown(review);
                }
                Err(error) => {
                    review.phase = SnippetImportPhase::NotCommitted;
                    review.status = Some(error.public_message().to_owned());
                }
            }
        }
        if imported_count.is_some() {
            self.snippet_import_review = None;
            self.snippet_catalog_section =
                kerminal_application::commands::SnippetCatalogSection::Mine;
            self.refresh_snippet_page(cx);
            cx.emit(super::SnippetEditorVisibilityChanged {
                open: self.snippet_overlay_open(),
                focus_command_draft: false,
            });
        }
        cx.notify();
    }

    /// The new file operation replaces the old UI requests and advances the generation. The submitted application tasks are still tracked by the executor.
    ///
    /// @author kongweiguang
    fn begin_snippet_transfer(&mut self) -> RequestTicket {
        self.snippet_transfer_busy = true;
        self.snippet_transfer_request.begin()
    }

    /// Only the current generation is released, to prevent late pickers/futures from clearing the busy status of new operations.
    ///
    /// @author kongweiguang
    fn finish_snippet_transfer(&mut self, ticket: &RequestTicket) -> bool {
        if !self.snippet_transfer_request.finish_ok(ticket, ()) {
            return false;
        }
        self.snippet_transfer_busy = false;
        true
    }

    /// The validator shares the same generation as the directory startup, allowing the shutdown layer to cancel and isolate late results.
    ///
    /// @author kongweiguang
    fn begin_snippet_manager_operation(&mut self) -> RequestTicket {
        self.snippet_manager_request.begin()
    }

    /// Only the current manager can release their own token slot.
    ///
    /// @author kongweiguang
    fn finish_snippet_manager_operation(&mut self, ticket: &RequestTicket) -> bool {
        self.snippet_manager_request.finish_ok(ticket, ())
    }
}

/// The result of the batch submission is unknown. Re-submission is prohibited. The original batch information must be retained for further investigation purposes.
///
/// @author kongweiguang
fn mark_import_outcome_unknown(review: &mut SnippetImportReview) {
    review.phase = SnippetImportPhase::OutcomeUnknown;
    review.status = Some(transfer_message(
        "提交结果未知；只能查询批次状态，不能重新提交。",
        "The commit result is unknown. Query this batch; do not resubmit it.",
    ));
}

/// Reuse the command workspace to unify the locale message helpers, thereby avoiding the need to maintain two identical packages across different sub-modules.
///
/// @author kongweiguang
fn transfer_message(
    zh_cn: impl Into<gpui_kit::SharedString>,
    en_us: impl Into<gpui_kit::SharedString>,
) -> String {
    super::command_message(zh_cn, en_us)
}

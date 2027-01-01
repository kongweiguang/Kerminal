//! The tag tool shares the same shutdown budget with the original content. Before submission to the workspace, the ownership of each instance should be retained.
//!
//! @author kongweiguang

use super::workspace_close::{CloseSurvivorFocusIntent, CloseTabFocusIntent};
use super::*;
use crate::features::workspace_controller::WorkspaceResourceOperation;
use crate::plugins::tools::{ToolContext, ToolPhase};
use std::{cell::RefCell, rc::Rc};

/// Each tool should be cleaned up separately, and the receipts should be recorded accordingly. This helps to prevent the previous task from blocking subsequent tasks, allowing resources to be released.
struct TabToolCloseBatch {
    remaining: usize,
    first_error: Option<String>,
}

impl RootView {
    /// A strict deadline is set for the first resource closure; budgets cannot be reset at each level—whether it’s the tool, content, or terminal layer.
    ///
    /// @author kongweiguang
    pub(super) fn plugin_tab_close_deadline(&mut self, tab_id: &TabId) -> std::time::Instant {
        *self
            .plugin_tab_close_deadlines
            .entry(tab_id.clone())
            .or_insert_with(|| {
                std::time::Instant::now()
                    + kerminal_application::sessions::DEFAULT_SESSION_CLOSE_BUDGET
            })
    }

    /// First, reclaim the tools associated with that tag, then continue with the closure of the
    /// existing resources. Completed tasks will be skipped during retrying. Even if another tool
    /// refuses to start the closure process, wait for the task queuing that has already begun to
    /// complete, to avoid leaving any tasks unresolved.
    ///
    /// @author kongweiguang
    pub(super) fn defer_plugin_tool_tab_close(
        &mut self,
        operation: &WorkspaceResourceOperation,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
        cx: &mut Context<Self>,
    ) -> bool {
        let WorkspaceResourceOperation::CloseTab {
            operation_id,
            tab_id,
            ..
        } = operation
        else {
            return false;
        };
        let context = ToolContext::new(Some(tab_id.clone()), None);
        let tools = self.plugin_tools.tools_for_tab(tab_id);
        let deadline = self.plugin_tab_close_deadline(tab_id);
        let mut jobs = Vec::new();
        let mut first_error = None;
        for tool in tools {
            match self.plugin_tools.phase(tool, &context) {
                Some(ToolPhase::Closed) | None => continue,
                Some(ToolPhase::Closing) => {
                    first_error
                        .get_or_insert_with(|| "工具仍在关闭，请等待原操作完成。".to_owned());
                }
                Some(ToolPhase::Open | ToolPhase::CloseFailed) => {
                    match self.plugin_tools.begin_close(tool, &context, deadline, cx) {
                        Ok(job) => jobs.push(job),
                        Err(error) => {
                            first_error.get_or_insert_with(|| error.public_message().to_owned());
                        }
                    }
                }
            }
        }
        if jobs.is_empty() {
            if let Some(message) = first_error {
                self.complete_workspace_resource_failure(operation_id, message.into(), cx);
                return true;
            }
            return false;
        }
        let operation = operation.clone();
        let batch = Rc::new(RefCell::new(TabToolCloseBatch {
            remaining: jobs.len(),
            first_error,
        }));
        for (token, future) in jobs {
            let batch = Rc::clone(&batch);
            let operation = operation.clone();
            let close_focus = close_focus.clone();
            let close_tab_focus = close_tab_focus.clone();
            let executor = self.services.executor.clone();
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run(move |_| {
                        kerminal_application::executor::await_until(
                            deadline,
                            "关闭标签工具",
                            future,
                        )
                    })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    let finished = {
                        let mut batch = batch.borrow_mut();
                        if let Err(error) = root.plugin_tools.complete_close(token, result) {
                            batch
                                .first_error
                                .get_or_insert_with(|| error.public_message().to_owned());
                        }
                        batch.remaining -= 1;
                        (batch.remaining == 0).then(|| batch.first_error.take())
                    };
                    let Some(first_error) = finished else {
                        return;
                    };
                    let current = root
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| controller.pending_resource_operation())
                        .is_some_and(|current| current.operation_id() == operation.operation_id());
                    if !current {
                        return;
                    }
                    if let Some(message) = first_error {
                        root.complete_workspace_resource_failure(
                            operation.operation_id(),
                            message.into(),
                            cx,
                        );
                    } else if let WorkspaceResourceOperation::CloseTab {
                        operation_id, tab, ..
                    } = &operation
                        && !matches!(
                            tab.as_ref(),
                            WorkspaceSessionTab::Terminal { .. }
                                | WorkspaceSessionTab::Extension { .. }
                        )
                    {
                        // The file editing group only retains the main content in the preparation state. The workspace is only entered after all tools have been successfully completed.
                        let prepared_group =
                            root.file_editor_workspace.as_ref().is_some_and(|editor| {
                                editor
                                    .read(cx)
                                    .has_prepared_workspace_group_close(operation_id)
                            });
                        if prepared_group {
                            root.finish_prepared_file_workspace_group_close(
                                operation_id.clone(),
                                tab.id().clone(),
                                cx,
                            );
                        } else {
                            // The file draft has passed the gate check; it cannot be reentranced through the general path to issue another cancelable query.
                            root.complete_nonterminal_workspace_tab_close(
                                operation_id.clone(),
                                tab.id().clone(),
                                cx,
                            );
                        }
                    } else {
                        root.apply_workspace_resource_operation_with_focus(
                            operation,
                            close_focus,
                            close_tab_focus,
                            cx,
                        );
                    }
                });
            })
            .detach();
        }
        true
    }

    /// The file editor has confirmed that the plugin tool will only be reclaimed after it is
    /// closed. Canceling the draft request will not affect the tool’s owner. The original
    /// controller identity must still be matched, and late editor receipts cannot be closed under
    /// another tag.
    ///
    /// @author kongweiguang
    pub(super) fn close_guarded_nonterminal_tab(
        &mut self,
        operation_id: String,
        tab_id: TabId,
        cx: &mut Context<Self>,
    ) {
        let operation = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .filter(|operation| {
                matches!(operation, WorkspaceResourceOperation::CloseTab {
                operation_id: current, tab_id: current_tab, ..
            } if current == &operation_id && current_tab == &tab_id)
            })
            .cloned();
        let Some(operation) = operation else {
            return;
        };
        if !self.defer_plugin_tool_tab_close(&operation, None, None, cx) {
            self.complete_nonterminal_workspace_tab_close(operation_id, tab_id, cx);
        }
    }

    /// The editor group has only completed the authorization preparations. First, release the tool, then during the same synchronization round, verify the text, submit it to the workspace, and release the buffer.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_file_group_prepared(
        &mut self,
        operation_id: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let operation = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .filter(|operation| {
                matches!(
                    operation,
                    WorkspaceResourceOperation::CloseTab {
                        operation_id: current,
                        tab,
                        ..
                    } if current == &operation_id
                        && matches!(tab.as_ref(), WorkspaceSessionTab::FileWorkspace { .. })
                )
            })
            .cloned();
        let Some(operation) = operation else {
            return;
        };
        if !self.defer_plugin_tool_tab_close(&operation, None, None, cx)
            && let WorkspaceResourceOperation::CloseTab {
                operation_id,
                tab_id,
                ..
            } = operation
        {
            self.finish_prepared_file_workspace_group_close(operation_id, tab_id, cx);
        }
    }

    /// After the tool is closed, prepare the documents for linear review: any changes in the text will be undone. If the work area has not been submitted, all buffers will remain as they were before.
    ///
    /// @author kongweiguang
    pub(super) fn finish_prepared_file_workspace_group_close(
        &mut self,
        operation_id: String,
        tab_id: TabId,
        cx: &mut Context<Self>,
    ) {
        let editor = self.file_editor_workspace.clone();
        if let Some(editor) = &editor
            && !editor
                .read(cx)
                .revalidate_workspace_group_close(&operation_id, cx)
        {
            editor.update(cx, |editor, cx| {
                editor.abort_prepared_workspace_group_close(&operation_id, cx);
            });
            self.complete_workspace_resource_failure(
                &operation_id,
                crate::locale::text(
                    "文件内容在关闭核对后已变化，关闭未执行。",
                    "A document changed after the close check; nothing was closed.",
                ),
                cx,
            );
            return;
        }
        self.complete_nonterminal_workspace_tab_close(operation_id.clone(), tab_id, cx);
        let still_pending = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .is_some_and(|current| current.operation_id() == operation_id);
        if still_pending {
            // The workspace has not been successfully submitted. The ticket and body content will be left for the user to explicitly retry.
            return;
        }
        if let Some(editor) = editor {
            editor.update(cx, |editor, cx| {
                editor.release_workspace_group_close(&operation_id, cx);
            });
        }
    }

    /// After the workspace confirms the removal, the tool entity is released. If it fails, the owner remains intact, and the timeout cannot be considered as a reclaim.
    ///
    /// @author kongweiguang
    pub(super) fn finalize_plugin_tab_tools(&mut self, tab_id: &TabId) {
        let context = ToolContext::new(Some(tab_id.clone()), None);
        for tool in self.plugin_tools.tools_for_tab(tab_id) {
            if let Err(error) = self.plugin_tools.finalize_close(tool, &context) {
                self.status = Some(error.public_message().to_owned().into());
            }
        }
        self.plugin_tab_close_deadlines.remove(tab_id);
    }
}

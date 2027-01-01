//! The file editor features asynchronous reading, revision-based saving, and coordinated operation with other services.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Window,
    component::input::{EditorState, InputEvent},
};
use kerminal_core::model::files::FileEndpoint;
use kerminal_core::model::files::editor::FileEditorSession;
use kerminal_core::model::files::editor::SaveResolution;
use kerminal_core::{AppError, PublicErrorCode};
use tokio_util::sync::CancellationToken;

use super::language::language_for_file_name;
use super::workspace::{EditorStatus, FileEditorWorkspace, PendingEditorSave, transition_message};
use super::{
    EditorSaveFailureAction, EditorSaveSuccessAction, editor_save_failure_action,
    editor_save_success_action,
};

/// After the save operation fails, the UI interface display and the intention to stop reading data remain within the same boundaries of the notification message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SaveFailureDecision {
    action: EditorSaveFailureAction,
    arm_close_after_readback: bool,
    cancel_followup_intents: bool,
}

/// The save is successful, but if the user has requested cancellation, the tag should be retained to avoid late success notifications causing the system to close.
fn save_success_action(
    cancel_requested: bool,
    close_after_success: bool,
    quit_after_success: bool,
    quit_flow: bool,
    dirty_after_success: bool,
) -> EditorSaveSuccessAction {
    if cancel_requested {
        EditorSaveSuccessAction::KeepOpen
    } else {
        editor_save_success_action(
            close_after_success,
            quit_after_success,
            quit_flow,
            dirty_after_success,
        )
    }
}

/// Cancel requests take precedence over canceling subsequent actions. For unknown submissions, only those explicitly canceled without cancellation are bound for read-back.
fn save_failure_decision(
    cancel_requested: bool,
    conflict: bool,
    outcome_unknown: bool,
    close_after_success: bool,
    quit_after_success: bool,
    quit_flow: bool,
) -> SaveFailureDecision {
    SaveFailureDecision {
        action: if cancel_requested {
            EditorSaveFailureAction::PreserveWorkspace
        } else {
            editor_save_failure_action(conflict, close_after_success, quit_after_success, quit_flow)
        },
        arm_close_after_readback: outcome_unknown && close_after_success && !cancel_requested,
        cancel_followup_intents: cancel_requested,
    }
}

impl FileEditorWorkspace {
    /// Retry the initial read operation or execute the read operation that requires user confirmation. The loaded and valid read-only states are sent to Files. The intention remains bound to that specific generation.
    ///
    /// @author kongweiguang
    pub(super) fn start_load(
        &mut self,
        endpoint: FileEndpoint,
        bind_close_after_readback: bool,
        cx: &mut Context<Self>,
    ) {
        let generation = self.reserve_load_generation();
        if self.active_endpoint.as_ref() == Some(&endpoint) {
            self.clear_search_projection(cx);
        }
        let mut close_intent_bound = false;
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.endpoint == endpoint) {
            tab.loading = true;
            tab.load_generation = generation;
            tab.error = None;
            if bind_close_after_readback {
                close_intent_bound = tab.close_after_readback.bind_to_load(generation);
            }
            if let Some(editor) = tab.editor.clone() {
                editor.update(cx, |state, cx| state.set_readonly(true, cx));
            }
        } else {
            return;
        }
        if close_intent_bound
            && let Some(pending) = self
                .pending_workspace_close
                .as_mut()
                .filter(|pending| pending.endpoint == endpoint)
        {
            pending.load_generation = Some(generation);
        }
        if close_intent_bound {
            self.bind_workspace_group_readback(&endpoint, generation);
        }
        self.spawn_load(endpoint, generation, cx);
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
    }

    /// A monotonically increasing local token is allocated for each load operation. Late results cannot overwrite the updated text buffer.
    pub(super) fn reserve_load_generation(&mut self) -> u64 {
        let generation = self.next_load_generation;
        self.next_load_generation = self.next_load_generation.wrapping_add(1).max(1);
        generation
    }

    /// Network and disk operations are handled by the application runtime. The results are then returned to the window where the application was created. If the tab or window is closed, any delayed results will be ignored safely.
    ///
    /// @author kongweiguang
    pub(super) fn spawn_load(
        &mut self,
        endpoint: FileEndpoint,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let service = self.service.clone();
        let executor = self.executor.clone();
        let window_handle = self.window_handle;
        let task_endpoint = endpoint.clone();
        let request_endpoint = endpoint.clone();
        let task = cx.spawn(async move |this, cx| {
            let result =
                executor
                    .run(|cancellation| async move {
                        service.open(request_endpoint, cancellation).await
                    })
                    .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |workspace, cx| {
                    workspace.finish_load(task_endpoint, generation, result, window, cx);
                });
            });
        });
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.endpoint == endpoint && tab.load_generation == generation)
        {
            tab.load_task = Some(task);
        }
    }

    /// Only messages from the current generation are received. Any failed read operations will result in an abort message, and false results will be returned for the original Root node.
    ///
    /// @author kongweiguang
    pub(super) fn finish_load(
        &mut self,
        endpoint: FileEndpoint,
        generation: u64,
        result: Result<FileEditorSession, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.endpoint == endpoint && tab.load_generation == generation)
        else {
            return;
        };

        let close_after_readback = match result {
            Ok(session) => {
                let initial_content = session.saved_content().to_owned();
                let readonly = super::workspace::effective_readonly(
                    session.is_readonly(),
                    self.tabs[index].workspace_readonly,
                );
                let editor = match self.tabs[index].editor.clone() {
                    Some(editor) => {
                        let language = language_for_file_name(&self.tabs[index].title);
                        let mut decorations = self.tabs[index].search_decorations.clone();
                        editor.update(cx, |state, cx| {
                            state.set_value(initial_content, window, cx);
                            state.set_readonly(readonly, cx);
                            if let Some(language) = language {
                                state.set_highlighter(language, cx);
                            }
                            if decorations.is_none() {
                                decorations =
                                    Some(state.create_decorations_collection(Vec::new(), cx));
                            }
                        });
                        self.tabs[index].search_decorations = decorations;
                        editor
                    }
                    None => {
                        let language =
                            language_for_file_name(&self.tabs[index].title).map(str::to_owned);
                        let mut decorations = None;
                        let editor = cx.new(|cx| {
                            let mut state = EditorState::new(window, cx)
                                .default_value(initial_content)
                                .searchable(false)
                                // The framework’s native menu uses NativeMenu for its implementation. Right-click menus, on the other hand, are styled using the GPUI Kit’s PopupMenu component.
                                .context_menu(false);
                            if let Some(language) = language {
                                state = state.language(language);
                            }
                            decorations = Some(state.create_decorations_collection(Vec::new(), cx));
                            state
                        });
                        editor.update(cx, |state, cx| state.set_readonly(readonly, cx));
                        let subscribed_endpoint = endpoint.clone();
                        let subscription =
                            cx.subscribe(&editor, move |workspace, state, event, cx| {
                                if matches!(event, InputEvent::Change) {
                                    let content = state.read(cx).text().to_string();
                                    workspace.update_dirty(&subscribed_endpoint, content, cx);
                                    workspace.refresh_search_document(&subscribed_endpoint, cx);
                                    cx.notify();
                                }
                            });
                        self.tabs[index].editor_subscription = Some(subscription);
                        self.tabs[index].search_decorations = decorations;
                        editor
                    }
                };

                let tab = &mut self.tabs[index];
                tab.session = Some(session);
                tab.editor = Some(editor);
                tab.loading = false;
                tab.document_generation = tab.document_generation.wrapping_add(1).max(1);
                tab.dirty = false;
                tab.error = None;
                let close_after_readback = tab.close_after_readback.finish_load(generation, true);
                self.status = None;
                let query = self.current_search_query(cx);
                self.sync_search_query(query, cx);
                close_after_readback
            }
            Err(error) => {
                let message = public_error_message(&error);
                let tab = &mut self.tabs[index];
                tab.loading = false;
                tab.error = Some(message.clone());
                tab.close_after_readback.finish_load(generation, false);
                if let (Some(editor), Some(session)) = (&tab.editor, &tab.session) {
                    let readonly = super::workspace::effective_readonly(
                        session.is_readonly(),
                        tab.workspace_readonly,
                    );
                    editor.update(cx, |state, cx| state.set_readonly(readonly, cx));
                }
                self.status = Some(EditorStatus::Message(message));
                if self.active_endpoint.as_ref() == Some(&endpoint) && self.search_visible() {
                    let query = self.current_search_query(cx);
                    self.sync_search_query(query, cx);
                }
                false
            }
        };

        if close_after_readback {
            self.remove_tab(&endpoint, cx);
        } else {
            self.resolve_workspace_close(&endpoint, Some(generation), false, cx);
        }

        self.publish_workspace_projection_if_changed(cx);

        if self.quit_flow {
            self.advance_quit(cx);
        }
        cx.notify();
    }

    /// The changes made by the editor only require recalculating the dirty projections for the corresponding tabs. These changes are only broadcast when the boolean dirty status changes, and no text is copied during this process.
    ///
    /// @author kongweiguang
    pub(super) fn update_dirty(
        &mut self,
        endpoint: &FileEndpoint,
        content: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.endpoint == endpoint) {
            tab.dirty = tab
                .session
                .as_ref()
                .is_some_and(|session| session.is_dirty(&content));
        }
        self.publish_workspace_projection_if_changed(cx);
    }

    /// When saving the current file, only the snapshot of the editing components is submitted. The domain aggregation is responsible for managing revisions and dirty baselines.
    pub(super) fn save_active(
        &mut self,
        resolution: SaveResolution,
        close_after_success: bool,
        quit_after_success: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(endpoint) = self.active_endpoint.clone() else {
            return;
        };
        self.save_endpoint(
            endpoint,
            resolution,
            close_after_success,
            quit_after_success,
            cx,
        );
    }

    /// The snapshot is saved using the revision CAS; the generation of groups ensures that only the writes of the snapshots that are preempted are settled, without physically closing the main text.
    ///
    /// @author kongweiguang
    pub(super) fn save_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        resolution: SaveResolution,
        close_after_success: bool,
        quit_after_success: bool,
        cx: &mut Context<Self>,
    ) {
        let save_generation = self.reserve_save_generation();
        let workspace_group_generation = self.workspace_group_save_generation(&endpoint);
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.endpoint == endpoint && !tab.loading)
        else {
            if workspace_group_generation.is_some() {
                self.cancel_workspace_group_close(cx);
            }
            return;
        };
        let Some(editor) = tab.editor.as_ref() else {
            if workspace_group_generation.is_some() {
                self.cancel_workspace_group_close(cx);
            }
            return;
        };
        let content = editor.update(cx, |state, _| state.text().to_string());
        let Some(session) = tab.session.as_mut() else {
            if workspace_group_generation.is_some() {
                self.cancel_workspace_group_close(cx);
            }
            return;
        };
        let command = match session.begin_save(&content, resolution) {
            Ok(command) => command,
            Err(error) => {
                self.status = Some(EditorStatus::Message(transition_message(error)));
                let load_generation = tab.load_generation;
                self.resolve_workspace_close(&endpoint, Some(load_generation), false, cx);
                cx.notify();
                return;
            }
        };
        tab.error = None;
        let cancellation = CancellationToken::new();
        let mut operation =
            PendingEditorSave::new(endpoint.clone(), save_generation, cancellation.clone());
        operation.workspace_group_generation = workspace_group_generation;
        tab.save_operation = Some(operation);
        self.status = Some(EditorStatus::Message(
            crate::locale::text("正在保存…", "Saving…").to_string(),
        ));

        let service = self.service.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, |operation_cancellation| async move {
                    service.save(command, operation_cancellation).await
                })
                .await;
            let _ = this.update(cx, |workspace, cx| {
                workspace.finish_save(
                    endpoint,
                    save_generation,
                    result,
                    close_after_success,
                    quit_after_success,
                    cx,
                );
            });
        })
        .detach();
        cx.notify();
    }

    /// The cancel operation only affects the business tokens of the current file. The saving state will remain active during the period when the actual write receipt is processed.
    ///
    /// @author kongweiguang
    pub(super) fn request_save_cancellation(
        &mut self,
        endpoint: &FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let requested = {
            let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.endpoint == endpoint) else {
                return;
            };
            if !tab.session.as_ref().is_some_and(|session| {
                session.phase() == kerminal_core::model::files::editor::EditorPhase::Saving
            }) {
                return;
            }
            tab.save_operation
                .as_mut()
                .is_some_and(PendingEditorSave::request_cancel)
        };
        if requested {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "已请求取消保存；正在等待文件操作返回真实结果。",
                    "Save cancellation was requested; waiting for the file operation's actual result.",
                )
                .to_string(),
            ));
            cx.notify();
        }
    }

    /// Only the actual receipts of the same files and saved generations are consumed; the results after cancellation must also be processed through unified follow-up actions.
    ///
    /// @author kongweiguang
    pub(super) fn finish_save(
        &mut self,
        endpoint: FileEndpoint,
        save_generation: u64,
        result: Result<kerminal_core::model::files::WriteTextResult, AppError>,
        close_after_success: bool,
        quit_after_success: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tabs.iter().position(|tab| tab.endpoint == endpoint) else {
            return;
        };
        if !self.tabs[index]
            .save_operation
            .as_ref()
            .is_some_and(|operation| operation.matches(&endpoint, save_generation))
        {
            return;
        }
        let cancel_requested = self.tabs[index]
            .save_operation
            .as_ref()
            .is_some_and(PendingEditorSave::cancel_requested);
        let group_generation = self.tabs[index]
            .save_operation
            .as_ref()
            .and_then(|operation| operation.workspace_group_generation);
        let close_after_success = close_after_success
            && group_generation.is_none_or(|generation| {
                self.workspace_group_save_generation(&endpoint) == Some(generation)
            });
        let load_generation = self.tabs[index].load_generation;
        self.tabs[index].save_operation = None;

        match result {
            Ok(write_result) => {
                let dirty_after_success = {
                    let tab = &mut self.tabs[index];
                    let Some(session) = tab.session.as_mut() else {
                        return;
                    };
                    if session.save_succeeded(write_result).is_err() {
                        tab.error = Some(
                            crate::locale::text(
                                "保存状态异常，请重新加载后继续",
                                "The save state is inconsistent. Reload the file before continuing.",
                            )
                            .to_string(),
                        );
                        tab.dirty = true;
                        self.status = tab.error.clone().map(EditorStatus::Message);
                        let failure = save_failure_decision(
                            cancel_requested,
                            false,
                            false,
                            close_after_success,
                            quit_after_success,
                            self.quit_flow,
                        );
                        if failure.cancel_followup_intents {
                            self.cancel_save_followup_intents(
                                &endpoint,
                                load_generation,
                                quit_after_success,
                                cx,
                            );
                        } else {
                            if failure.action == EditorSaveFailureAction::CancelQuitIntent {
                                self.quit_flow = false;
                                self.confirmation = None;
                                cx.emit(super::workspace::FileEditorWorkspaceEvent::QuitCancelled);
                            }
                            self.resolve_workspace_close(
                                &endpoint,
                                Some(load_generation),
                                false,
                                cx,
                            );
                        }
                        self.publish_workspace_projection_if_changed(cx);
                        cx.notify();
                        return;
                    }
                    let content = tab
                        .editor
                        .as_ref()
                        .map(|editor| editor.update(cx, |state, _| state.text().to_string()))
                        .unwrap_or_default();
                    tab.dirty = session.is_dirty(&content);
                    tab.error = None;
                    tab.dirty
                };
                self.status = Some(if cancel_requested {
                    EditorStatus::Message(crate::locale::text(
                        "保存已完成；取消请求未能撤回已完成的写入，文件保持打开。",
                        "The save completed before cancellation could take effect; the file remains open.",
                    )
                    .to_string())
                } else {
                    EditorStatus::SaveCompleted
                });
                if cancel_requested {
                    self.cancel_save_followup_intents(
                        &endpoint,
                        load_generation,
                        quit_after_success,
                        cx,
                    );
                }
                match save_success_action(
                    cancel_requested,
                    close_after_success,
                    quit_after_success,
                    self.quit_flow,
                    dirty_after_success,
                ) {
                    EditorSaveSuccessAction::KeepOpen => {}
                    EditorSaveSuccessAction::ConfirmClose => {
                        self.confirmation = Some(super::workspace::EditorConfirmation::Close(
                            endpoint.clone(),
                        ));
                        self.status = Some(EditorStatus::Message(
                            crate::locale::text(
                                "保存的版本已写入；保存期间的新修改仍未保存。",
                                "The saved version was written. Edits made while saving are still unsaved.",
                            )
                            .to_string(),
                        ));
                    }
                    EditorSaveSuccessAction::ConfirmQuit => {
                        self.quit_flow = true;
                        self.advance_quit(cx);
                    }
                    EditorSaveSuccessAction::Close => self.remove_tab(&endpoint, cx),
                    EditorSaveSuccessAction::CloseAndQuit => {
                        self.remove_tab(&endpoint, cx);
                        self.advance_quit(cx);
                    }
                    EditorSaveSuccessAction::ContinueQuit => self.advance_quit(cx),
                }
            }
            Err(error) => {
                let conflict = error.public_code() == PublicErrorCode::Conflict;
                let outcome_unknown = error.public_code() == PublicErrorCode::OutcomeUnknown;
                let failure = save_failure_decision(
                    cancel_requested,
                    conflict,
                    outcome_unknown,
                    close_after_success,
                    quit_after_success,
                    self.quit_flow,
                );
                let failure_action = failure.action;
                let message =
                    if cancel_requested && error.public_code() == PublicErrorCode::Cancelled {
                        crate::locale::text(
                            "保存已安全取消；编辑内容仍未保存。",
                            "The save was safely cancelled. Your editor contents remain unsaved.",
                        )
                        .to_string()
                    } else {
                        public_error_message(&error)
                    };
                let tab = &mut self.tabs[index];
                if let Some(session) = tab.session.as_mut() {
                    if outcome_unknown {
                        let _ = session.save_outcome_unknown();
                    } else {
                        let _ = session.save_failed(conflict);
                    }
                    let content = tab
                        .editor
                        .as_ref()
                        .map(|editor| editor.update(cx, |state, _| state.text().to_string()))
                        .unwrap_or_default();
                    tab.dirty = session.is_dirty(&content);
                }
                if failure.arm_close_after_readback {
                    tab.close_after_readback.arm();
                }
                tab.error = Some(message);
                self.status = tab.error.clone().map(EditorStatus::Message);
                match failure_action {
                    EditorSaveFailureAction::ConfirmOverwrite => {
                        self.confirmation = Some(super::workspace::EditorConfirmation::Overwrite {
                            endpoint: endpoint.clone(),
                            close_after_success,
                            quit_after_success: quit_after_success || self.quit_flow,
                        });
                    }
                    EditorSaveFailureAction::CancelQuitIntent => {
                        self.confirmation = None;
                        self.quit_flow = false;
                        cx.emit(super::workspace::FileEditorWorkspaceEvent::QuitCancelled);
                    }
                    EditorSaveFailureAction::PreserveWorkspace => {}
                }
                if failure.cancel_followup_intents {
                    self.cancel_save_followup_intents(
                        &endpoint,
                        load_generation,
                        quit_after_success,
                        cx,
                    );
                } else if failure_action == EditorSaveFailureAction::PreserveWorkspace
                    && !outcome_unknown
                {
                    self.resolve_workspace_close(&endpoint, Some(load_generation), false, cx);
                }
            }
        }
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
    }

    /// Cancel the saved operation after receiving the actual final state. This will prevent any subsequent actions such as closing or exiting the process. The file that was just saved will not be automatically closed.
    fn cancel_save_followup_intents(
        &mut self,
        endpoint: &FileEndpoint,
        load_generation: u64,
        quit_after_success: bool,
        cx: &mut Context<Self>,
    ) {
        if quit_after_success || self.quit_flow {
            self.quit_flow = false;
            self.confirmation = None;
            cx.emit(super::workspace::FileEditorWorkspaceEvent::QuitCancelled);
        }
        self.resolve_workspace_close(endpoint, Some(load_generation), false, cx);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_save_receipt.rs"]
mod save_receipt_tests;

/// The stable error categories have been mapped to appropriate bilingual user interfaces. At the same time, the Chinese summaries used at the application level have also been masked accordingly.
fn public_error_message(error: &AppError) -> String {
    let english = match error.public_code() {
        PublicErrorCode::Invalid => "The file request is invalid.",
        PublicErrorCode::NotFound => "The file is unavailable or no longer exists.",
        PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
            "This file operation is not supported."
        }
        PublicErrorCode::Conflict => {
            "The file changed. Reload it or explicitly confirm an overwrite."
        }
        PublicErrorCode::Cancelled => "The file operation was cancelled.",
        PublicErrorCode::Infrastructure => {
            "The file operation failed. Your editor contents were kept; you can retry."
        }
        PublicErrorCode::OutcomeUnknown => {
            "The save result is unknown. Reload the file before continuing; the save will not be retried automatically."
        }
        PublicErrorCode::AuthenticationFailed => "File access authentication failed.",
        PublicErrorCode::Timeout => "The file operation timed out.",
        PublicErrorCode::RemoteExit => "The remote file operation exited unexpectedly.",
        PublicErrorCode::ConfigurationCorrupt => {
            "Configuration data is damaged and needs recovery."
        }
    };
    crate::locale::text(error.public_message(), english).to_string()
}

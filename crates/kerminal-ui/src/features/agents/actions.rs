//! The session lifecycle, explicit target binding, and historical session management are coordinated with the use cases.
//!
//! @author kongweiguang

use gpui_kit::component::WindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Focusable as _, Window};
use kerminal_application::{
    AppError, ApplicationTaskExecutor,
    agents::{
        AgentHistoryMode, AgentHistoryRequest, AgentResumeRecoveryStatus, AgentSessionView,
        CreateAgentSessionRequest, RenameAgentSessionTitleRequest,
    },
};
use kerminal_domain::{
    agents::{AgentLauncherKey, AgentSessionScope, AgentTargetBinding},
    identity::{AgentSessionId, SessionId},
};
use tokio_util::sync::CancellationToken;

use super::{
    AgentArchiveConfirmationOwner, AgentLifecycleOperation, AgentPanelEvent, AgentRenameTarget,
    AgentsPanel,
};

/// In the new mode, only the selection of the right rail is canceled. The Root hides the original canvas accordingly, without closing the terminal owner of the Agent.
///
/// @author kongweiguang
pub(super) fn new_chat_selection_event() -> AgentPanelEvent {
    AgentPanelEvent::Selected {
        agent_session_id: None,
        terminal_session_id: None,
    }
}

impl AgentsPanel {
    /// When the session list is refreshed, the preview of the changed target becomes invalid.
    /// Interpretable operation rejections only occur when the same agent confirms Exited. Fault
    /// information is stored separately in the list and cleared with successful acknowledgments,
    /// preventing overwriting of business operation feedback or leaving any expired errors behind.
    ///
    /// @author kongweiguang
    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1).max(1);
        let generation = self.generation;
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        let request = AgentHistoryRequest {
            scope: self.scope.clone(),
            target_candidate: self
                .candidate
                .as_ref()
                .map(|candidate| candidate.binding.clone()),
            mode: self.history_mode,
        };
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move { agents.history(request, cancel).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.generation != generation {
                    return;
                }
                panel.loading = false;
                match result {
                    Ok(projection) => {
                        panel.sessions_verified = true;
                        panel.history_load_error = None;
                        if panel.selected_agent.as_ref().is_some_and(|id| {
                            !projection
                                .sessions
                                .iter()
                                .any(|view| &view.session.agent_session_id == id)
                        }) {
                            panel.selected_agent = None;
                        }
                        panel.sessions = projection.sessions;
                        panel.visible_session_ids = projection.visible_session_ids;
                        panel.current_target_count = projection.current_target_count;
                        panel.all_count = projection.all_count;
                        panel.archived_count = projection.archived_count;
                        let confirmed_exit_feedback_id = panel
                            .terminal_feedback
                            .iter()
                            .find(|feedback| {
                                should_clear_terminal_feedback_after_reload(
                                    feedback,
                                    panel.selected_agent.as_ref(),
                                    &panel.sessions,
                                )
                            })
                            .map(|feedback| feedback.agent_session_id.clone());
                        if let Some(agent_id) = confirmed_exit_feedback_id {
                            panel.terminal_feedback.retain(|feedback| {
                                feedback.agent_session_id != agent_id
                                    || !feedback.source.clears_after_confirmed_exit()
                            });
                        }
                        panel.publish_selection(cx);
                    }
                    Err(error) => {
                        panel.sessions_verified = false;
                        panel.history_load_error = Some(localized_error(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The Launcher directory is updated independently. If the list generation fails or configuration reading encounters issues, both cases will not result in an empty output.
    ///
    /// @author kongweiguang
    pub(super) fn reload_launcher_catalog(&mut self, cx: &mut Context<Self>) {
        if self.launcher_selection_busy {
            return;
        }
        self.launcher_generation = self.launcher_generation.wrapping_add(1).max(1);
        let generation = self.launcher_generation;
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.launcher_catalog_loading = true;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move { agents.launcher_catalog(cancel).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.launcher_generation != generation {
                    return;
                }
                panel.launcher_catalog_loading = false;
                match result {
                    Ok(catalog) => {
                        panel.launcher_load_error = None;
                        if panel.launcher_selection_error.is_none() {
                            panel.launcher_key = Some(catalog.selected_key.clone());
                        }
                        panel.launcher_catalog = Some(catalog);
                    }
                    Err(error) => {
                        panel.launcher_load_error = Some(localized_error(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Save the key explicitly selected by the user. In case of failure, retain the local state so that the same operation can be retried explicitly.
    ///
    /// @author kongweiguang
    pub(super) fn select_launcher(&mut self, key: AgentLauncherKey, cx: &mut Context<Self>) {
        if self.busy || self.launcher_selection_busy || self.launcher_catalog_loading {
            return;
        }
        self.launcher_key = Some(key.clone());
        self.launcher_selection_error = None;
        self.launcher_setup_prompt = false;
        self.launcher_selection_busy = true;
        self.launcher_generation = self.launcher_generation.wrapping_add(1).max(1);
        let generation = self.launcher_generation;
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.status = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move { agents.select_launcher(key, cancel).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.launcher_generation != generation {
                    return;
                }
                panel.launcher_selection_busy = false;
                match result {
                    Ok(catalog) => {
                        panel.launcher_key = Some(catalog.selected_key.clone());
                        panel.launcher_catalog = Some(catalog);
                        panel.launcher_selection_error = None;
                        panel.status = None;
                    }
                    Err(error) => {
                        let message = localized_error(&error);
                        panel.launcher_selection_error = Some(message);
                        panel.status = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The attempt to retry will still use the key that the user last selected. The current saved value will not be used to overwrite any uncommitted interface intentions.
    ///
    /// @author kongweiguang
    pub(super) fn retry_launcher_selection(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.launcher_key.clone() else {
            return;
        };
        self.select_launcher(key, cx);
    }

    /// When the top bar is refreshed, both the session and launcher settings are reread. However, both independent error/loading states are retained.
    ///
    /// @author kongweiguang
    pub(super) fn reload_all(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
        self.reload_launcher_catalog(cx);
    }

    /// When the user switches to the history view, the selected running sessions are retained. Only the list projection is changed, and the CLI is not recreated.
    ///
    /// @author kongweiguang
    pub(super) fn set_history_mode(&mut self, mode: AgentHistoryMode, cx: &mut Context<Self>) {
        if self.history_mode == mode || self.busy {
            return;
        }
        self.history_mode = mode;
        self.rename_target = None;
        self.reload(cx);
    }

    /// Before processing asynchronous historical operations, it is necessary to verify the identity of the user, filter out irrelevant data, and select the appropriate target candidate.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_history_action(
        &mut self,
        expected_id: &AgentSessionId,
        expected_title: &str,
        expected_mode: AgentHistoryMode,
        expected_scope: &AgentSessionScope,
        expected_candidate: Option<&AgentTargetBinding>,
        cx: &mut Context<Self>,
    ) -> bool {
        let candidate_is_current =
            self.candidate.as_ref().map(|candidate| &candidate.binding) == expected_candidate;
        let failure = if self.busy {
            Some((
                "另一个 Agent 操作正在进行。",
                "Another Agent operation is in progress.",
            ))
        } else if self.loading || !self.sessions_verified {
            Some((
                "Agent 历史尚未完成核验，请刷新后重试。",
                "Agent history is not verified. Refresh and try again.",
            ))
        } else if self.history_mode != expected_mode
            || &self.scope != expected_scope
            || !candidate_is_current
        {
            Some((
                "历史筛选或目标已变化，请重新选择该会话后重试。",
                "The history filter or target changed. Select the session again.",
            ))
        } else if !self.sessions.iter().any(|view| {
            &view.session.agent_session_id == expected_id && view.session.title == expected_title
        }) {
            Some((
                "该历史记录已变化或不存在，请刷新后重试。",
                "This history entry changed or no longer exists. Refresh and try again.",
            ))
        } else {
            None
        };
        if let Some((zh, en)) = failure {
            self.show_action_notice(zh, en, cx);
            false
        } else {
            true
        }
    }

    /// It only ensures that the current candidate is persisted when the session continues to run.
    /// Changes in the tab/candidates themselves do not require re-binding. It needs to be confirmed
    /// that the session only returns to the original prompt, while other states are attempted to be
    /// restored under control.
    ///
    /// @author kongweiguang
    pub(super) fn continue_agent_from_history(
        &mut self,
        id: AgentSessionId,
        expected_title: String,
        mode: AgentHistoryMode,
        scope: AgentSessionScope,
        candidate: Option<AgentTargetBinding>,
        cx: &mut Context<Self>,
    ) {
        if !self.ensure_history_action(&id, &expected_title, mode, &scope, candidate.as_ref(), cx) {
            return;
        }
        let Some(view) = self
            .sessions
            .iter()
            .find(|view| view.session.agent_session_id == id)
        else {
            return;
        };
        let running = super::render::has_running_agent_terminal(view);
        let can_reconcile = super::render::agent_can_reconcile(view);
        let preferred_target = running.then(|| {
            preferred_target_binding_for_explicit_continue(view, &self.scope, candidate.as_ref())
        });
        if running {
            if let Some(Some(binding)) = preferred_target {
                self.persist_preferred_target(
                    id,
                    binding,
                    true,
                    ("正在更新首选终端…", "Updating the preferred terminal…"),
                    cx,
                );
            } else {
                self.select_agent(id, cx);
            }
        } else if can_reconcile {
            self.select_agent(id, cx);
        } else {
            self.resume_agent(id, cx);
        }
    }

    /// The quick switch initiated from the top bar in the running state only switches the currently displayed session projection. It does not implicitly rewrite the preferred terminal binding of other sessions.
    ///
    /// @author kongweiguang
    pub(super) fn switch_to_agent_from_header(
        &mut self,
        id: AgentSessionId,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.loading || !self.sessions_verified {
            return;
        }
        if self.selected_agent.as_ref() == Some(&id) {
            return;
        }
        let Some(view) = self
            .sessions
            .iter()
            .find(|view| view.session.agent_session_id == id)
        else {
            return;
        };
        if super::render::has_agent_terminal_surface(view)
            || super::render::agent_can_reconcile(view)
        {
            self.select_agent(id, cx);
        } else if super::render::agent_can_resume(view) {
            self.resume_agent(id, cx);
        } else {
            self.select_agent(id, cx);
        }
    }

    /// In the running state, the top bar explicitly triggers the "Bind to Current Terminal" option. First, it checks whether the assigned range matches any active candidates, and then the new generation is persisted.
    ///
    /// @author kongweiguang
    pub(super) fn rebind_selected_to_candidate(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.loading || !self.sessions_verified {
            return;
        }
        let Some(view) = self.selected_view() else {
            return;
        };
        let Some(next_binding) =
            super::header::rebind_target_for_selected(view, &self.scope, self.candidate.as_ref())
        else {
            return;
        };
        let id = view.session.agent_session_id.clone();
        self.persist_preferred_target(
            id,
            next_binding,
            false,
            ("正在更新首选终端…", "Updating the preferred terminal…"),
            cx,
        );
    }

    /// In the running state, the “Rename…” button is displayed at the top of the interface. It uses the same title as the CAS draft and input field. The current terminal canvas remains open during this process.
    ///
    /// @author kongweiguang
    pub(super) fn begin_rename_selected_agent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.loading || !self.sessions_verified {
            return;
        }
        let Some(view) = self.selected_view() else {
            return;
        };
        if view.session.status == kerminal_domain::agents::AgentSessionStatus::Archived
            || view.resume_recovery.is_some()
        {
            return;
        }
        let id = view.session.agent_session_id.clone();
        let expected_title = view.session.title.clone();
        self.rename_title.update(cx, |input, cx| {
            input.set_value(expected_title.clone(), window, cx)
        });
        let focus_handle = self.rename_title.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        self.rename_target = Some((id, expected_title));
        cx.notify();
    }

    /// Open the renamed draft using the same entry and title baseline. Keep the original historical verification mechanisms in place; if there are any failures, the draft will not be replaced.
    ///
    /// @author kongweiguang
    pub(super) fn begin_rename_agent(
        &mut self,
        target: AgentRenameTarget,
        mode: AgentHistoryMode,
        scope: AgentSessionScope,
        candidate: Option<AgentTargetBinding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let AgentRenameTarget { id, expected_title } = target;
        if !self.ensure_history_action(&id, &expected_title, mode, &scope, candidate.as_ref(), cx) {
            return;
        }
        self.rename_title.update(cx, |input, cx| {
            input.set_value(expected_title.clone(), window, cx)
        });
        let focus_handle = self.rename_title.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        self.rename_target = Some((id, expected_title));
        cx.notify();
    }

    /// Submit the title as CAS; any conflicts should be retained in their original form. Do not attempt to disguise the server-side new titles as local successes.
    ///
    /// @author kongweiguang
    pub(super) fn save_agent_title(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some((id, expected_title)) = self.rename_target.clone() else {
            return;
        };
        let title = self
            .rename_title
            .update(cx, |input, _| input.value().to_string());
        if !super::can_save_agent_session_title(&title) {
            self.status = Some(
                crate::locale::text(
                    "标题不能为空，最多 120 个字符。",
                    "Enter a title with no more than 120 characters.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let request = RenameAgentSessionTitleRequest {
            agent_session_id: id.clone(),
            expected_title: expected_title.clone(),
            title,
        };
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.busy = true;
        self.status = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move { agents.rename_title(request, cancel).await })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.busy = false;
                match result {
                    Ok(view) => {
                        panel.replace_session_view(view);
                        if panel.rename_target.as_ref()
                            == Some(&(id.clone(), expected_title.clone()))
                        {
                            panel.rename_target = None;
                        }
                        panel.status = None;
                    }
                    Err(error) => {
                        panel.show_operation_error("保存标题失败", "Could not save title", error)
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Canceling the renaming only discards the UI draft, without modifying any historical files or title revisions.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_agent_rename(&mut self, cx: &mut Context<Self>) {
        self.rename_target = None;
        cx.notify();
    }

    /// When returning, re-read the history to ensure that sessions that were created or changed during the process are visible. Do not close the CLI or change the binding.
    ///
    /// @author kongweiguang
    pub(super) fn show_new_chat(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.launcher_selection_busy || self.selected_agent.is_none() {
            return;
        }
        self.selected_agent = None;
        self.rename_target = None;
        self.status = None;
        self.launcher_setup_prompt = false;
        cx.emit(new_chat_selection_event());
        self.reload(cx);
        cx.notify();
    }

    /// When selecting an agent for projection, the preview function is disabled. All settings related to the failed creation process are cleared. No reconfiguration or restart of the terminal is required.
    ///
    /// @author kongweiguang
    pub(super) fn select_agent(&mut self, id: AgentSessionId, cx: &mut Context<Self>) {
        if !self
            .sessions
            .iter()
            .any(|view| view.session.agent_session_id == id)
        {
            self.status = Some(
                crate::locale::text(
                    "Agent 会话已不在当前列表，请刷新后重试。",
                    "This Agent session is no longer in the list. Refresh and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.launcher_setup_prompt = false;
        self.status = None;
        self.selected_agent = Some(id);
        self.publish_selection(cx);
        cx.notify();
    }

    /// Publish the selected aggregation and the running session ID. The Root only needs to display the current snapshot of the shared terminal runtime.
    fn publish_selection(&self, cx: &mut Context<Self>) {
        let selected = self.selected_view();
        cx.emit(AgentPanelEvent::Selected {
            agent_session_id: selected.map(|view| view.session.agent_session_id.clone()),
            terminal_session_id: selected.and_then(|view| {
                view.terminal
                    .as_ref()
                    .map(|terminal| terminal.session_id.clone())
            }),
        });
    }

    /// The "entry" function is only responsible for creating new sessions. Existing sessions must
    /// be explicitly continued from the historical list below, to prevent the system from
    /// implicitly choosing between ongoing sessions and new ones. When creating a gate, it is still
    /// necessary to verify the startup items and historical verifications to avoid bypassing the
    /// baseline.
    ///
    /// @author kongweiguang
    pub(super) fn create_agent(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.launcher_selection_busy || self.launcher_catalog_loading {
            return;
        }
        let Some(launcher_key) = self.selected_launcher_for_launch(cx) else {
            return;
        };
        self.launch_new_session(launcher_key, cx);
    }

    /// For new entries, the current startup item is used for verification. If it fails, an interpretable state is retained, and the system does not silently revert to another Agent.
    ///
    /// @author kongweiguang
    fn selected_launcher_for_launch(&mut self, cx: &mut Context<Self>) -> Option<AgentLauncherKey> {
        let Some(launcher_key) = self.launcher_key.clone() else {
            self.status = Some(self.launcher_load_error.clone().unwrap_or_else(|| {
                crate::locale::text(
                    "Agent 选项尚未读取成功，请刷新后重试。",
                    "Agent options are unavailable. Refresh and try again.",
                )
                .to_string()
            }));
            cx.notify();
            return None;
        };
        let Some(catalog) = self.launcher_catalog.as_ref() else {
            self.status = Some(
                crate::locale::text(
                    "Agent 选项尚未读取成功，请刷新后重试。",
                    "Agent options are unavailable. Refresh and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return None;
        };
        if !catalog
            .options
            .iter()
            .any(|option| option.key == launcher_key)
        {
            self.status = Some(
                crate::locale::text(
                    "所选 Agent 已不在当前配置中；请选择有效选项或刷新。",
                    "The selected Agent is no longer configured. Choose a valid option or refresh.",
                )
                .to_string(),
            );
            cx.notify();
            return None;
        }
        if self.loading || !self.sessions_verified {
            self.status = Some(
                crate::locale::text(
                    "Agent 历史尚未核验，请刷新后再进入。",
                    "Agent history is not verified yet. Refresh before opening a session.",
                )
                .to_string(),
            );
            cx.notify();
            return None;
        }
        Some(launcher_key)
    }

    /// When entering, create a new PTY; retain the historical verification and selected baseline gateways, without reusing or restoring previous sessions.
    ///
    /// @author kongweiguang
    fn launch_new_session(&mut self, launcher_key: AgentLauncherKey, cx: &mut Context<Self>) {
        let target = self.candidate.as_ref().map_or_else(
            || AgentTargetBinding::unbound(0),
            |candidate| candidate.binding.clone(),
        );
        let request = CreateAgentSessionRequest {
            title: None,
            scope: self.scope.clone(),
            target,
            launcher_key: Some(launcher_key),
            initial_palette: self.terminal_palette,
        };
        let selection_guard = (
            self.selected_agent.clone(),
            self.scope.clone(),
            self.candidate
                .as_ref()
                .map(|candidate| candidate.binding.clone()),
        );
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.start_creation_operation(
            ("正在启动 Agent CLI…", "Starting Agent CLI…"),
            ("Agent CLI 已启动。", "Agent CLI started."),
            Some(selection_guard),
            cx,
            move |cancel| async move { agents.create(request, cancel).await },
            executor,
        );
    }

    /// Only requests can be sent to the currently cancelable use cases; the busy status remains until the business acknowledgment confirms the actual result.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_agent_operation(&mut self, cx: &mut Context<Self>) {
        let requested = self
            .operation_cancellation
            .as_ref()
            .is_some_and(|cancellation| {
                if cancellation.is_cancelled() {
                    false
                } else {
                    cancellation.cancel();
                    true
                }
            });
        if requested {
            self.cancel_active_creation_focus_intent(cx);
            self.status = Some(
                crate::locale::text(
                    "已请求取消，正在等待实际结果…",
                    "Cancellation requested; waiting for the actual result…",
                )
                .to_string(),
            );
        }
        cx.notify();
    }

    /// Continue specifying the historical identities. The historical row callbacks will not reread the information of the selected agents that have been modified later.
    ///
    /// @author kongweiguang
    pub(super) fn resume_agent(&mut self, id: AgentSessionId, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let can_resume = self
            .sessions
            .iter()
            .find(|view| view.session.agent_session_id == id)
            .is_some_and(super::render::agent_can_resume);
        if !can_resume {
            self.status = Some(
                crate::locale::text(
                    "启动器尚未确认支持继续，或 Agent 仍在运行/恢复结果待核对。",
                    "Resume is not confirmed by the launcher, or the Agent is active or recovery is unresolved.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let previous_terminal_session_id = self
            .sessions
            .iter()
            .find(|view| view.session.agent_session_id == id)
            .and_then(|view| {
                view.terminal
                    .as_ref()
                    .map(|terminal| terminal.session_id.clone())
            });
        let selected_before = self.selected_agent.clone();
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        let initial_palette = self.terminal_palette;
        self.start_lifecycle_operation(
            AgentLifecycleOperation {
                target_id: id.clone(),
                selected_before,
                select_after_success: true,
                terminal_feedback_reset: super::AgentTerminalFeedbackReset::OnNewRunningTerminal {
                    previous_terminal_session_id,
                },
                pending: ("正在继续 Agent…", "Resuming Agent…"),
                success: None,
                cancellable: true,
            },
            cx,
            move |cancel| async move {
                agents
                    .resume_with_palette(id, initial_palette, cancel)
                    .await
            },
            executor,
        );
    }

    /// Only the original recovery transactions are re-executed, and the projections are updated accordingly. Availability is determined by the view; no further progress is made in this process.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_agent(&mut self, id: AgentSessionId, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let has_recovery = self.sessions.iter().any(|view| {
            view.session.agent_session_id == id && super::render::agent_can_reconcile(view)
        });
        if !has_recovery {
            self.show_action_notice(
                "该 Agent 没有待核对的恢复事务，请刷新状态后重试。",
                "This Agent has no pending recovery to reconcile. Refresh and try again.",
                cx,
            );
            return;
        }
        let selected_before = self.selected_agent.clone();
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.start_lifecycle_operation(
            AgentLifecycleOperation {
                target_id: id.clone(),
                selected_before,
                select_after_success: false,
                terminal_feedback_reset: super::AgentTerminalFeedbackReset::Never,
                pending: ("正在核对原恢复事务…", "Reconciling the original recovery…"),
                success: Some((
                    "恢复状态已核对，可查看结果后再决定是否继续。",
                    "Recovery was checked. Review the result before deciding whether to resume.",
                )),
                cancellable: true,
            },
            cx,
            move |cancel| async move { agents.reconcile_resume(id, cancel).await },
            executor,
        );
    }

    /// The owner identified in the current gate confirmation box should be submitted for archiving. Sharing the busy gate prevents duplicate requests.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_archive_confirmation(
        &mut self,
        owner: &AgentArchiveConfirmationOwner,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> bool {
        if !archive_confirmation_can_submit(
            self.archive_confirmation_owner.as_ref(),
            owner,
            self.busy,
        ) {
            return false;
        }
        if !self.ensure_history_action(
            &owner.id,
            &owner.expected_title,
            owner.mode,
            &owner.scope,
            owner.candidate.as_ref(),
            cx,
        ) {
            self.archive_confirmation_error = self.status.clone();
            return false;
        }
        self.archive_confirmation_error = None;
        let started = self.start_archive_operation(
            owner.id.clone(),
            Some((window, owner.clone())),
            ("正在删除会话记录…", "Deleting chat record…"),
            cx,
        );
        if !started
            && self
                .archive_confirmation_owner
                .as_ref()
                .is_some_and(|current| current.matches(owner))
        {
            self.archive_confirmation_error = self.status.clone();
            cx.notify();
        }
        started
    }

    /// Pass the current owner, busy status, and error information to the separate Render entity responsible for displaying the alerts.
    ///
    /// @author kongweiguang
    pub(super) fn archive_confirmation_feedback(
        &self,
        owner: &AgentArchiveConfirmationOwner,
    ) -> (bool, bool, Option<String>) {
        let owner_is_current = self
            .archive_confirmation_owner
            .as_ref()
            .is_some_and(|current| current.matches(owner));
        let error = owner_is_current
            .then(|| self.archive_confirmation_error.clone())
            .flatten();
        (self.busy, owner_is_current, error)
    }

    /// Cancel only removes the confirmed owners who still match, without affecting the selected sessions or the ownership of the terminals.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_archive_confirmation(
        &mut self,
        owner: &AgentArchiveConfirmationOwner,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy {
            return false;
        }
        if self
            .archive_confirmation_owner
            .as_ref()
            .is_some_and(|current| current.matches(owner))
        {
            self.archive_confirmation_owner = None;
            self.archive_confirmation_error = None;
            cx.notify();
        }
        true
    }

    /// After submitting the deletion confirmation dialog, start the archiving use case; the pop-up will only be closed when the successful receipt is still valid for the same confirmation owner.
    ///
    /// @author kongweiguang
    fn start_archive_operation(
        &mut self,
        id: AgentSessionId,
        confirmation: Option<(AnyWindowHandle, AgentArchiveConfirmationOwner)>,
        pending: (&'static str, &'static str),
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy {
            return false;
        }
        let Some(view) = self
            .sessions
            .iter()
            .find(|view| view.session.agent_session_id == id)
        else {
            self.show_action_notice(
                "该 Agent 会话已不存在，请刷新后重试。",
                "This Agent session no longer exists. Refresh and try again.",
                cx,
            );
            return false;
        };
        if view.session.status == kerminal_domain::agents::AgentSessionStatus::Archived {
            self.show_action_notice(
                "该会话记录已删除。",
                "This chat record is already deleted.",
                cx,
            );
            return false;
        }
        let selected_before = self.selected_agent.clone();
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.start_lifecycle_operation_with_confirmation(
            AgentLifecycleOperation {
                target_id: id.clone(),
                selected_before,
                select_after_success: false,
                terminal_feedback_reset: super::AgentTerminalFeedbackReset::Never,
                pending,
                success: None,
                cancellable: false,
            },
            cx,
            move |cancel| async move { agents.archive(id, cancel).await },
            executor,
            confirmation,
        );
        true
    }

    /// Use shared persistent binding transactions. When the binding changes, the history is refreshed. The selection continues to be applied only if the original choice remains unchanged.
    ///
    /// @author kongweiguang
    fn persist_preferred_target(
        &mut self,
        id: AgentSessionId,
        binding: AgentTargetBinding,
        select_after: bool,
        pending: (&'static str, &'static str),
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let selected_before = self.selected_agent.clone();
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.busy = true;
        self.status = Some(crate::locale::text(pending.0, pending.1).to_string());
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    agents.bind_preferred_target(id, binding, cancel).await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.busy = false;
                match result {
                    Ok(view) => {
                        let persisted_id = view.session.agent_session_id.clone();
                        panel.replace_session_view(view);
                        cx.emit(AgentPanelEvent::TargetBindingChanged);
                        if select_after && panel.selected_agent == selected_before {
                            panel.select_agent(persisted_id, cx);
                        }
                        panel.status = None;
                        panel.reload(cx);
                    }
                    Err(error) => {
                        panel.show_operation_error("目标绑定失败", "Could not bind target", error)
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Both regular new sessions and historical new sessions share the same cancel and receipt mechanisms. The focus intention is captured first, and only those selected new sessions with a Running PTY are sent to the Root.
    ///
    /// @author kongweiguang
    fn start_creation_operation<Build, Fut>(
        &mut self,
        pending: (&'static str, &'static str),
        success: (&'static str, &'static str),
        selection_guard: Option<(
            Option<AgentSessionId>,
            AgentSessionScope,
            Option<AgentTargetBinding>,
        )>,
        cx: &mut Context<Self>,
        build: Build,
        executor: ApplicationTaskExecutor,
    ) where
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<AgentSessionView, AppError>> + Send + 'static,
    {
        let request_generation = self.next_creation_focus_generation();
        self.active_creation_focus_generation = Some(request_generation);
        cx.emit(AgentPanelEvent::NewTerminalFocusStarted { request_generation });
        let cancellation = CancellationToken::new();
        self.operation_cancellation = Some(cancellation.clone());
        self.busy = true;
        self.launcher_setup_prompt = false;
        self.status = Some(crate::locale::text(pending.0, pending.1).to_string());
        cx.spawn(async move |this, cx| {
            let result = executor.run_cancellable(cancellation.clone(), build).await;
            let cancel_requested = cancellation.is_cancelled();
            let _ = this.update(cx, |panel, cx| {
                panel.operation_cancellation = None;
                panel.busy = false;
                match result {
                    Ok(view) => {
                        panel.launcher_setup_prompt = false;
                        let new_id = view.session.agent_session_id.clone();
                        let focus_target = super::new_terminal_focus_target(&view);
                        panel.replace_session_view(view);
                        let may_select = selection_guard.as_ref().is_none_or(
                            |(selected, scope, candidate)| {
                                panel.selected_agent.as_ref() == selected.as_ref()
                                    && &panel.scope == scope
                                    && panel
                                        .candidate
                                        .as_ref()
                                        .map(|value| &value.binding)
                                        == candidate.as_ref()
                            },
                        );
                        if may_select {
                            panel.selected_agent = Some(new_id);
                            if !cancel_requested
                                && let Some((agent_session_id, terminal_session_id)) = focus_target
                            {
                                panel.publish_creation_focus_ready(
                                    request_generation,
                                    agent_session_id,
                                    terminal_session_id,
                                    cx,
                                );
                            } else {
                                panel.cancel_creation_focus_intent(request_generation, cx);
                            }
                            panel.publish_selection(cx);
                        } else {
                            panel.cancel_creation_focus_intent(request_generation, cx);
                        }
                        panel.status = if cancel_requested {
                            Some(if may_select {
                                crate::locale::text(
                                    "Agent 已完成启动；取消请求到达前，新会话已经打开。",
                                    "The Agent finished starting before cancellation completed; its new chat is open.",
                                )
                                .to_string()
                            } else {
                                crate::locale::text(
                                    "Agent 已完成启动；取消请求到达前，新会话已创建，当前选择已保留。",
                                    "The Agent finished starting before cancellation completed; the new chat was created and the current selection was kept.",
                                )
                                .to_string()
                            })
                        } else if may_select {
                            None
                        } else {
                            Some(crate::locale::text(success.0, success.1).to_string())
                        };
                        panel.reload(cx);
                    }
                    Err(error)
                        if cancel_requested
                            && error.public_code()
                                == kerminal_application::PublicErrorCode::Cancelled =>
                    {
                        panel.cancel_creation_focus_intent(request_generation, cx);
                        panel.launcher_setup_prompt = false;
                        panel.status = Some(
                            crate::locale::text(
                                "已确认取消，本次没有创建 Agent 会话。",
                                "Cancellation was confirmed; no Agent chat was created.",
                            )
                            .to_string(),
                        );
                    }
                    Err(error) => {
                        panel.cancel_creation_focus_intent(request_generation, cx);
                        let needs_readback = error.public_code()
                            == kerminal_application::PublicErrorCode::OutcomeUnknown;
                        panel.launcher_setup_prompt =
                            should_offer_launcher_setup_help(error.public_code());
                        panel.show_operation_error(
                            "Agent 创建失败",
                            "Could not create Agent",
                            error,
                        );
                        if needs_readback {
                            panel.reload(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// To allocate unique generation numbers for this new creation, to prevent confusion between old asynchronous receipts and subsequent new focus intentions.
    ///
    /// @author kongweiguang
    fn next_creation_focus_generation(&mut self) -> u64 {
        self.creation_focus_generation = self.creation_focus_generation.wrapping_add(1).max(1);
        self.creation_focus_generation
    }

    /// Only the exact Running PTY information related to the current new request is sent to the Root. Historical data selection and updating do not involve this endpoint.
    ///
    /// @author kongweiguang
    fn publish_creation_focus_ready(
        &mut self,
        request_generation: u64,
        agent_session_id: AgentSessionId,
        terminal_session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.active_creation_focus_generation != Some(request_generation) {
            return;
        }
        self.active_creation_focus_generation = None;
        cx.emit(AgentPanelEvent::NewTerminalFocusReady {
            request_generation,
            agent_session_id,
            terminal_session_id,
        });
    }

    /// Cancel only removes the newly created request. Late results cannot be revoked or overwritten by subsequent operations.
    ///
    /// @author kongweiguang
    fn cancel_creation_focus_intent(&mut self, request_generation: u64, cx: &mut Context<Self>) {
        if self.active_creation_focus_generation != Some(request_generation) {
            return;
        }
        self.active_creation_focus_generation = None;
        cx.emit(AgentPanelEvent::NewTerminalFocusCancelled { request_generation });
    }

    /// When a user actively cancels the creation, their automatic focus qualification is immediately revoked. Even if the backend confirms later that the CLI has been created, the focus will not be taken away.
    ///
    /// @author kongweiguang
    fn cancel_active_creation_focus_intent(&mut self, cx: &mut Context<Self>) {
        if let Some(request_generation) = self.active_creation_focus_generation {
            self.cancel_creation_focus_intent(request_generation, cx);
        }
    }

    /// Lifecycle operations only cancel old feedback after a Resume is explicitly returned to the same Agent with a new Running PTY. No need to check, cancel, or handle failed cases.
    ///
    /// @author kongweiguang
    fn start_lifecycle_operation<Build, Fut>(
        &mut self,
        operation: AgentLifecycleOperation,
        cx: &mut Context<Self>,
        build: Build,
        executor: ApplicationTaskExecutor,
    ) where
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<AgentSessionView, AppError>> + Send + 'static,
    {
        self.start_lifecycle_operation_with_confirmation(operation, cx, build, executor, None);
    }

    /// Asynchronous lifecycle receipts only close the confirmation dialogs that are still under the current owner’s control. This prevents older results from closing existing windows after they are no longer needed.
    ///
    /// @author kongweiguang
    fn start_lifecycle_operation_with_confirmation<Build, Fut>(
        &mut self,
        operation: AgentLifecycleOperation,
        cx: &mut Context<Self>,
        build: Build,
        executor: ApplicationTaskExecutor,
        confirmation: Option<(AnyWindowHandle, AgentArchiveConfirmationOwner)>,
    ) where
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<AgentSessionView, AppError>> + Send + 'static,
    {
        let AgentLifecycleOperation {
            target_id,
            selected_before,
            select_after_success,
            terminal_feedback_reset,
            pending,
            success,
            cancellable,
        } = operation;
        let cancellation = cancellable.then(CancellationToken::new);
        self.operation_cancellation = cancellation.clone();
        self.busy = true;
        self.status = cancellable.then(|| crate::locale::text(pending.0, pending.1).to_string());
        let confirmation_window = confirmation.as_ref().map(|(window, _)| *window);
        cx.spawn(async move |this, cx| {
            let result = match cancellation.clone() {
                Some(cancellation) => executor.run_cancellable(cancellation, build).await,
                None => executor.run(build).await,
            };
            let cancel_requested = cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled);
            let mut close_confirmation = false;
            let update_result = this.update(cx, |panel, cx| {
                panel.operation_cancellation = None;
                panel.busy = false;
                if let Some((_, submitted_owner)) = confirmation.as_ref() {
                    let archive_receipt = result.as_ref().ok().map(|view| {
                        (
                            &view.session.agent_session_id,
                            view.session.status
                                == kerminal_domain::agents::AgentSessionStatus::Archived,
                        )
                    });
                    close_confirmation = archive_confirmation_should_close(
                        panel.archive_confirmation_owner.as_ref(),
                        submitted_owner,
                        archive_receipt,
                    );
                    if close_confirmation {
                        panel.archive_confirmation_owner = None;
                        panel.archive_confirmation_error = None;
                    } else if panel
                        .archive_confirmation_owner
                        .as_ref()
                        .is_some_and(|current| current.matches(submitted_owner))
                    {
                        panel.archive_confirmation_error = Some(match &result {
                            Err(error) => localized_error(error),
                            Ok(_) => crate::locale::text(
                                "会话状态已变化，未确认删除完成。请刷新列表后再操作。",
                                "The chat state changed and deletion was not confirmed. Refresh the list before continuing.",
                            )
                            .to_string(),
                        });
                    }
                }
                match result {
                    Ok(view) => {
                        if should_clear_terminal_feedback_after_lifecycle_success(
                            &terminal_feedback_reset,
                            &target_id,
                            &view,
                        ) {
                            panel
                                .terminal_feedback
                                .retain(|feedback| feedback.agent_session_id != target_id);
                        }
                        let archived = view.session.status
                            == kerminal_domain::agents::AgentSessionStatus::Archived;
                        let recovery = view.resume_recovery.clone();
                        panel.apply_lifecycle_success_selection(
                            &target_id,
                            &selected_before,
                            &view,
                            select_after_success,
                        );
                        panel.replace_session_view(view);
                        panel.status = if archived {
                            None
                        } else if confirmation.is_some() {
                            Some(
                                crate::locale::text(
                                    "删除未得到确认，请刷新会话列表后重试。",
                                    "Deletion was not confirmed. Refresh the chat list before retrying.",
                                )
                                .to_string(),
                            )
                        } else if let Some(recovery) = recovery {
                            let (status_zh, status_en) = match recovery.status {
                                AgentResumeRecoveryStatus::Pending => ("待核对", "needs readback"),
                                AgentResumeRecoveryStatus::Unknown => {
                                    ("结果未知", "has an unknown result")
                                }
                            };
                            Some(
                                crate::locale::text(
                                    format!(
                                        "恢复事务{status_zh}，原终端所有权已保留。请使用“核对恢复”，不要重复启动。"
                                    ),
                                    format!(
                                        "Recovery {status_en}; the original terminal owner is retained. Use Reconcile recovery instead of starting another CLI."
                                    ),
                                )
                                .to_string(),
                            )
                        } else if cancel_requested {
                            Some(
                                crate::locale::text(
                                    "操作已完成；取消请求到达时，结果已经提交。",
                                    "The operation completed before the cancellation request took effect.",
                                )
                                .to_string(),
                            )
                        } else {
                            success.map(|(zh, en)| crate::locale::text(zh, en).to_string())
                        };
                        panel.publish_selection(cx);
                        panel.reload(cx);
                    }
                    Err(error)
                        if cancel_requested
                            && error.public_code()
                                == kerminal_application::PublicErrorCode::Cancelled =>
                    {
                        panel.status = Some(
                            crate::locale::text(
                                "本次操作已停止，请查看当前会话状态；已有待核对记录仍需处理。",
                                "The operation stopped. Review the current chat state; any existing recovery still needs reconciliation.",
                            )
                            .to_string(),
                        );
                        panel.reload(cx);
                    }
                    Err(error) => {
                        let needs_readback = error.public_code()
                            == kerminal_application::PublicErrorCode::OutcomeUnknown;
                        panel.show_operation_error(
                            "Agent 操作失败",
                            "Agent operation failed",
                            error,
                        );
                        if needs_readback {
                            panel.reload(cx);
                        }
                    }
                }
                cx.notify();
            });
            if update_result.is_ok() && close_confirmation
                && let Some(window) = confirmation_window {
                let _ = cx.update_window(window, |_, window, app| window.close_dialog(app));
            }
        })
        .detach();
        cx.notify();
    }

    /// When the lifecycle success receipt remains unchanged after the baseline selection, the
    /// selection is applied. When archiving the current session, the selection is cleared to avoid
    /// continuing to point to deprecated historical items.
    ///
    /// @author kongweiguang
    pub(super) fn apply_lifecycle_success_selection(
        &mut self,
        target_id: &AgentSessionId,
        selected_before: &Option<AgentSessionId>,
        view: &AgentSessionView,
        select_after_success: bool,
    ) {
        if &self.selected_agent != selected_before {
            return;
        }
        let id = view.session.agent_session_id.clone();
        let archived = view.session.status == kerminal_domain::agents::AgentSessionStatus::Archived;
        if archived && &id == target_id && self.selected_agent.as_ref() == Some(&id) {
            self.selected_agent = None;
        } else if !archived && select_after_success {
            self.selected_agent = Some(id);
        }
    }

    /// Based on the aggregated identity, the unique list is replaced to prevent duplicate entries for the same agent due to concurrent refreshes.
    fn replace_session_view(&mut self, view: AgentSessionView) {
        let id = view.session.agent_session_id.clone();
        self.sessions
            .retain(|item| item.session.agent_session_id != id);
        self.sessions.push(view);
    }

    /// When an error occurs, only security-related messages will be displayed. For unknown submission statuses, it’s recommended to check the actual list first before deciding whether to retry or not.
    fn show_operation_error(&mut self, action_zh: &str, action_en: &str, error: AppError) {
        let message =
            if error.public_code() == kerminal_application::PublicErrorCode::OutcomeUnknown {
                crate::locale::text(
                format!("{action_zh}：操作结果暂时无法确认，请刷新列表核对后再决定是否重试。"),
                format!(
                    "{action_en}: The result is not confirmed. Refresh the list before retrying."
                ),
            )
            .to_string()
            } else {
                let detail = localized_error(&error);
                crate::locale::text(
                    format!("{action_zh}：{detail}"),
                    format!("{action_en}: {detail}"),
                )
                .to_string()
            };
        self.status = Some(message);
    }
}

/// A new preferred terminal generation is only generated when explicit continuation is allowed, the session ownership permits, and the candidate still belongs to the current tab.
///
/// @author kongweiguang
pub(super) fn preferred_target_binding_for_explicit_continue(
    view: &AgentSessionView,
    current_scope: &AgentSessionScope,
    candidate: Option<&AgentTargetBinding>,
) -> Option<AgentTargetBinding> {
    let scope_allows_refresh = match view.session.scope.as_ref() {
        Some(AgentSessionScope::Global) => true,
        Some(session_scope) => session_scope == current_scope,
        None => {
            let stored_tab_id = view
                .session
                .target
                .as_ref()
                .and_then(|target| target.tab_id.as_ref());
            match (current_scope, stored_tab_id) {
                (AgentSessionScope::Global, None) => true,
                (AgentSessionScope::Tab { tab_id }, Some(stored_tab_id)) => tab_id == stored_tab_id,
                _ => false,
            }
        }
    };
    if !scope_allows_refresh {
        return None;
    }
    let mut binding = candidate?.clone();
    if let AgentSessionScope::Tab { tab_id } = current_scope
        && binding.tab_id.as_ref() != Some(tab_id)
    {
        return None;
    }
    binding.generation = view
        .session
        .target
        .as_ref()
        .map_or(0, |current| current.generation)
        .saturating_add(1);
    Some(binding)
}

/// To succeed in reading back the data, it is necessary for both the “Feedback Agent” and the currently selected value to match. Additionally, it is important to ensure that the message “Typed Exited” is also present. Any unknown/error conditions will never be cleared.
///
/// @author kongweiguang
pub(super) fn should_clear_terminal_feedback_after_reload(
    feedback: &super::AgentTerminalFeedback,
    selected_agent: Option<&AgentSessionId>,
    sessions: &[AgentSessionView],
) -> bool {
    if !feedback.source.clears_after_confirmed_exit()
        || selected_agent != Some(&feedback.agent_session_id)
    {
        return false;
    }

    sessions
        .iter()
        .find(|view| view.session.agent_session_id == feedback.agent_session_id)
        .and_then(|view| view.terminal.as_ref())
        .is_some_and(|terminal| {
            terminal.lifecycle == kerminal_domain::sessions::SessionLifecycle::Exited
        })
}

/// Only the successful cancellation of the explicit Resume process can effectively clear old
/// feedback. It also ensures that the Agent owner, running status, and PTY identity have been
/// updated correctly. Regular refreshes, verifications, archiving, cancellations/failures, and
/// delayed old PTY notifications cannot eliminate real runtime issues.
///
/// @author kongweiguang
pub(super) fn should_clear_terminal_feedback_after_lifecycle_success(
    reset: &super::AgentTerminalFeedbackReset,
    target_id: &AgentSessionId,
    view: &AgentSessionView,
) -> bool {
    let super::AgentTerminalFeedbackReset::OnNewRunningTerminal {
        previous_terminal_session_id,
    } = reset
    else {
        return false;
    };
    if &view.session.agent_session_id != target_id
        || view.session.status != kerminal_domain::agents::AgentSessionStatus::Active
        || view.resume_recovery.is_some()
    {
        return false;
    }
    let Some(terminal) = view.terminal.as_ref() else {
        return false;
    };
    if terminal.lifecycle != kerminal_domain::sessions::SessionLifecycle::Running
        || !matches!(
            &terminal.owner,
            kerminal_domain::sessions::SessionOwner::Agent { agent_session_id }
                if agent_session_id == target_id
        )
    {
        return false;
    }
    previous_terminal_session_id
        .as_ref()
        .is_none_or(|previous| previous != &terminal.session_id)
}

/// Select the English safety message based on the error code. At the same time, keep the detailed Chinese message defined in the application.
fn localized_error(error: &AppError) -> String {
    use kerminal_application::PublicErrorCode;

    let english = match error.public_code() {
        PublicErrorCode::Invalid => "Some input is invalid.",
        PublicErrorCode::NotFound => "The requested Agent resource was not found.",
        PublicErrorCode::Unsupported => "This operation is unavailable.",
        PublicErrorCode::CapabilityNotSupported => {
            "This connection does not support the requested capability."
        }
        PublicErrorCode::Conflict => "The Agent state changed. Refresh and try again.",
        PublicErrorCode::Cancelled => "The operation was cancelled.",
        PublicErrorCode::Infrastructure => {
            "An internal service failed. Check the session state and try again."
        }
        PublicErrorCode::OutcomeUnknown => {
            "The result is unknown. Refresh to verify before retrying."
        }
        PublicErrorCode::AuthenticationFailed => "Authentication failed.",
        PublicErrorCode::Timeout => "The operation timed out.",
        PublicErrorCode::RemoteExit => "The remote command exited.",
        PublicErrorCode::ConfigurationCorrupt => "Configuration is damaged and requires recovery.",
    };
    crate::locale::text(error.public_message(), english).to_string()
}

/// Only provide setup checks for cases where the initiation definition may fail. Authentication, cancellation, and unknown acknowledgments use their respective recovery processes.
///
/// @author kongweiguang
pub(super) fn should_offer_launcher_setup_help(
    code: kerminal_application::PublicErrorCode,
) -> bool {
    matches!(
        code,
        kerminal_application::PublicErrorCode::Invalid
            | kerminal_application::PublicErrorCode::NotFound
            | kerminal_application::PublicErrorCode::Unsupported
            | kerminal_application::PublicErrorCode::Infrastructure
            | kerminal_application::PublicErrorCode::ConfigurationCorrupt
    )
}

/// Submission is only allowed when the current owner matches exactly the required owner, and there are no other agent operations occurring at the same time.
///
/// @author kongweiguang
fn archive_confirmation_can_submit(
    current: Option<&AgentArchiveConfirmationOwner>,
    submitted: &AgentArchiveConfirmationOwner,
    busy: bool,
) -> bool {
    !busy && current.is_some_and(|current| current.matches(submitted))
}

/// The archiving confirmation only accepts the reply receipts from the same session. Failure, non-archiving, and late sessions will all trigger a pop-up message.
///
/// @author kongweiguang
fn archive_confirmation_should_close(
    current: Option<&AgentArchiveConfirmationOwner>,
    submitted: &AgentArchiveConfirmationOwner,
    receipt: Option<(&AgentSessionId, bool)>,
) -> bool {
    current.is_some_and(|current| current.matches(submitted))
        && receipt.is_some_and(|(receipt_id, archived)| receipt_id == &submitted.id && archived)
}

#[cfg(test)]
#[path = "../../../tests/unit/agent_archive_confirmation.rs"]
mod archive_confirmation_tests;

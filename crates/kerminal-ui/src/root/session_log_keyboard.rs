//! 终端录制控制（页头按钮、快捷键、录制列表停止）与一键导出终端输出，统一经日志服务门禁执行。
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity, WeakEntity, Window};
use kerminal_application::{
    AppError,
    sessions::{
        UiSessionBinding,
        logging::{SessionLogExportRequest, SessionLogFormat, SessionLogState},
    },
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{LocalSessionTarget, SessionOwner, SessionTarget, SshSessionTarget},
};

use crate::features::{
    commands::LogsView,
    terminal_tools::TerminalToolsView,
    workspace_panes::{PaneRecordingAction, PaneRecordingProjection},
};

use super::{
    RootView,
    terminal_tool_actions::{LogAction, run_log_action},
    terminal_tools_runtime::{
        TerminalToolsRequestKind, TerminalToolsRequestPolicy, owner_is_current, resolve_owner,
    },
};

/// 单次导出当前终端缓冲区的字节上限（16 MiB），避免异常超长缓冲拖垮界面内存。
const MAX_TERMINAL_EXPORT_BYTES: usize = 16 * 1024 * 1024;

impl RootView {
    /// 读取指定 pane 当前录制可用性、活动态、忙碌态与格式，供页头录制按钮投影。
    ///
    /// @author kongweiguang
    pub(super) fn pane_recording_projection(
        &self,
        pane_id: &PaneId,
        cx: &Context<Self>,
    ) -> PaneRecordingProjection {
        let Some(session_id) = self.workspace_runtime.session_for_pane(pane_id) else {
            return PaneRecordingProjection::default();
        };
        if self.services.session_logs.is_none() {
            return PaneRecordingProjection::default();
        }
        let Some(tools) = self.workspace_tools.get(session_id) else {
            return PaneRecordingProjection::default();
        };
        let (available, active, pending, format) = tools.read(cx).log_status_projection(cx);
        PaneRecordingProjection {
            available,
            active,
            pending,
            format,
        }
    }

    /// 快捷键与命令面板统一复用“未录制则直接开始 `.log`，已录制则停止”的一键语义。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_keyboard_session_log(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(binding) = self
            .logical_focused_pane_binding(cx)
            .or_else(|| self.logical_focused_terminal_view_binding(cx))
        else {
            self.set_action_status(
                "当前没有可录制的终端。",
                "There is no focused terminal to record.",
                cx,
            );
            return;
        };
        self.toggle_session_log_for_binding(binding, None, window, cx);
    }

    /// 响应页头录制按钮的左键一键启停与右键格式/记录/目录动作，始终固定触发时的 pane 身份。
    ///
    /// @author kongweiguang
    pub(super) fn handle_pane_recording_action(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        action: PaneRecordingAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaneRecordingAction::OpenRecordings => {
                self.open_recordings_panel(window, cx);
                return;
            }
            PaneRecordingAction::OpenDirectory => {
                self.open_session_logs_directory(cx);
                return;
            }
            PaneRecordingAction::ToggleDefault
            | PaneRecordingAction::Start(_)
            | PaneRecordingAction::Stop => {}
        }

        let Some(binding) = self.pane_session_binding_for_action(&tab_id, &pane_id) else {
            self.set_action_status(
                "当前终端尚未就绪，无法执行录制操作。",
                "The terminal is not ready for recording.",
                cx,
            );
            return;
        };
        match action {
            PaneRecordingAction::ToggleDefault => {
                self.toggle_session_log_for_binding(binding, None, window, cx);
            }
            PaneRecordingAction::Start(format) => {
                self.toggle_session_log_for_binding(binding, Some(format), window, cx);
            }
            PaneRecordingAction::Stop => {
                self.stop_recording_for_session(binding.session_id, cx);
            }
            PaneRecordingAction::OpenRecordings | PaneRecordingAction::OpenDirectory => {}
        }
    }

    /// 供页头按钮与右侧“终端录制”列表直接停止任意正在录制的会话，不要求先切换焦点。
    ///
    /// @author kongweiguang
    pub(super) fn stop_recording_for_session(
        &mut self,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        self.stop_recording_for_session_from_logs(session_id, None, cx);
    }

    /// 执行录制停止并在成功、失败、忙态拒绝或目标失效时统一回传结果给 `LogsView`，避免停止忙态残留。
    ///
    /// @author kongweiguang
    pub(super) fn stop_recording_for_session_from_logs(
        &mut self,
        session_id: SessionId,
        logs_source: Option<WeakEntity<LogsView>>,
        cx: &mut Context<Self>,
    ) {
        let Some(logs) = self.services.session_logs.clone() else {
            let message = crate::locale::text(
                "终端录制能力尚未装配。",
                "Terminal recording is unavailable.",
            )
            .to_string();
            self.status = Some(message.clone().into());
            self.finish_recording_stop_for_logs(logs_source, &session_id, Some(message), cx);
            cx.notify();
            return;
        };

        let source = self.workspace_tools.get(&session_id).cloned().or_else(|| {
            (self.agent_terminal_session_id.as_ref() == Some(&session_id))
                .then(|| self.agent_terminal_tools.clone())
                .flatten()
        });
        if let Some(source) = source
            && let Some(owner) = resolve_owner(self, &source, &session_id, cx)
        {
            self.terminal_tools_runtime
                .cancel(&owner, TerminalToolsRequestKind::LogRead);
            let Some(request) = self.terminal_tools_runtime.begin(
                owner,
                TerminalToolsRequestKind::LogMutation,
                None,
                TerminalToolsRequestPolicy::RejectWhileRunning,
            ) else {
                let message = crate::locale::text(
                    "日志操作仍在处理中，请稍后查看状态。",
                    "A log operation is still running. Check its status shortly.",
                )
                .to_string();
                source.update(cx, |tools, cx| {
                    tools.set_log_pending(&session_id, false, cx);
                    tools.set_log_error(&session_id, message.clone(), cx);
                });
                self.status = Some(message.clone().into());
                self.finish_recording_stop_for_logs(logs_source, &session_id, Some(message), cx);
                cx.notify();
                return;
            };

            source.update(cx, |tools, cx| tools.set_log_pending(&session_id, true, cx));
            cx.notify();

            let sessions = self.services.sessions.clone();
            let executor = self.services.executor.clone();
            let request_session_id = session_id.clone();
            let expected_binding = self.terminal_view_bindings.get(&session_id).cloned();
            let callback_binding = expected_binding.clone();
            let callback_request = request.clone();
            let task = cx.spawn(async move |root, cx| {
                let result: kerminal_application::AppResult<(
                    Option<SessionLogState>,
                    Option<String>,
                )> = executor
                    .run(move |cancellation| async move {
                        if let Some(binding) = expected_binding.as_ref() {
                            let context = sessions
                                .terminal_command_context(request_session_id.clone())
                                .await?;
                            if context.session_id != binding.session_id
                                || context.owner != binding.owner
                                || context.session_generation != binding.session_generation
                            {
                                return Err(AppError::conflict("终端已重连，请重新执行录制操作"));
                            }
                        }
                        match logs
                            .stop(cancellation.clone(), request_session_id.clone())
                            .await
                        {
                            Ok(state) => Ok((Some(state), None)),
                            Err(error) => {
                                let message = error.public_message().to_owned();
                                let state = if !cancellation.is_cancelled() {
                                    logs.state(cancellation, request_session_id).await.ok()
                                } else {
                                    None
                                };
                                Ok((state, Some(message)))
                            }
                        }
                    })
                    .await;

                let _ = root.update(cx, |root, cx| {
                    if !root.terminal_tools_runtime.is_current(&callback_request) {
                        root.finish_recording_stop_for_logs(logs_source, &session_id, None, cx);
                        return;
                    }
                    root.terminal_tools_runtime.finish(&callback_request);
                    if !owner_is_current(root, &callback_request.owner, cx)
                        || callback_binding.as_ref().is_some_and(|binding| {
                            root.terminal_view_bindings.get(&session_id) != Some(binding)
                        })
                    {
                        root.finish_recording_stop_for_logs(logs_source, &session_id, None, cx);
                        return;
                    }
                    let stop_error = match result {
                        Ok((state, error)) => {
                            if let Some(state) = state {
                                if error.is_none() && !state.active {
                                    root.status = Some(recording_saved_status(&state));
                                }
                                source.update(cx, |tools, cx| {
                                    tools.set_log_state(&session_id, state, cx);
                                });
                            } else {
                                source.update(cx, |tools, cx| {
                                    tools.set_log_pending(&session_id, false, cx);
                                });
                            }
                            if let Some(message) = error.clone() {
                                source.update(cx, |tools, cx| {
                                    tools.set_log_error(&session_id, message.clone(), cx);
                                });
                                root.status = Some(message.into());
                            }
                            error
                        }
                        Err(error) => {
                            let message = error.public_message().to_owned();
                            source.update(cx, |tools, cx| {
                                tools.set_log_pending(&session_id, false, cx);
                                tools.set_log_error(&session_id, message.clone(), cx);
                            });
                            root.status = Some(message.clone().into());
                            Some(message)
                        }
                    };
                    root.finish_recording_stop_for_logs(logs_source, &session_id, stop_error, cx);
                    cx.notify();
                });
            });
            self.terminal_tools_runtime.install_task(&request, task);
            return;
        }

        let executor = self.services.executor.clone();
        let request_session_id = session_id.clone();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move { logs.stop(cancel, request_session_id).await })
                .await;
            let _ = root.update(cx, |root, cx| {
                let stop_error = match result {
                    Ok(state) => {
                        root.status = Some(recording_saved_status(&state));
                        None
                    }
                    Err(error) => {
                        let message = error.public_message().to_owned();
                        root.status = Some(message.clone().into());
                        Some(message)
                    }
                };
                root.finish_recording_stop_for_logs(logs_source, &session_id, stop_error, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 将指定分屏的当前屏幕与历史输出一键脱敏导出为 `.log` 文件，并在右侧“终端录制”中立即可见。
    ///
    /// @author kongweiguang
    pub(super) fn export_pane_terminal_output(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(logs) = self.services.session_logs.clone() else {
            self.set_action_status(
                "终端导出能力尚未装配。",
                "Terminal export is unavailable.",
                cx,
            );
            return;
        };
        let Some(binding) = self.pane_session_binding_for_action(&tab_id, &pane_id) else {
            self.set_action_status(
                "当前终端尚未就绪，无法导出输出。",
                "The terminal is not ready to export output.",
                cx,
            );
            return;
        };
        if !self.export_in_flight.insert(pane_id.clone()) {
            self.set_action_status(
                "当前终端输出正在导出中，请稍候。",
                "Terminal output export is already in progress.",
                cx,
            );
            return;
        }
        let title = self.workspace_pane_title(&pane_id, cx).to_string();
        let (shell, cwd) = self
            .workspace_runtime
            .pane(&pane_id)
            .and_then(|pane| pane.target.as_ref())
            .map(export_target_metadata)
            .unwrap_or_else(|| ("terminal".to_owned(), None));
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let session_id = binding.session_id.clone();
        let query_binding = binding.clone();
        let guard_pane_id = pane_id.clone();
        cx.spawn_in(window, async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled(
                            "导出终端输出已取消",
                        ));
                    }
                    let content = sessions
                        .export_terminal_text_ui(query_binding, MAX_TERMINAL_EXPORT_BYTES)
                        .await?;
                    if content.trim().is_empty() {
                        return Err(kerminal_application::AppError::invalid(
                            "当前终端暂无可导出的输出内容",
                        ));
                    }
                    logs.export_snapshot(
                        cancel,
                        SessionLogExportRequest {
                            session_id,
                            title,
                            shell,
                            cwd,
                            content,
                        },
                    )
                    .await
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = root.update(app, |root, cx| {
                    root.export_in_flight.remove(&guard_pane_id);
                    match result {
                        Ok(record) => {
                            let size_label =
                                crate::features::commands::format_byte_size_label(record.bytes);
                            root.status = Some(crate::locale::text(
                                format!("已导出终端输出：{} ({size_label})", record.file_name),
                                format!(
                                    "Exported terminal output: {} ({size_label})",
                                    record.file_name
                                ),
                            ));
                            root.open_recordings_panel(window, cx);
                        }
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
    }

    /// 先查询服务端真实录制状态再决定启动或停止；明确指定格式时若未录制直接启动该格式，避免弹窗打断。
    ///
    /// @author kongweiguang
    fn toggle_session_log_for_binding(
        &mut self,
        binding: UiSessionBinding,
        explicit_format: Option<SessionLogFormat>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = match &binding.owner {
            SessionOwner::Ui { .. } => self.workspace_tools.get(&binding.session_id).cloned(),
            SessionOwner::Agent { .. } => self.agent_terminal_tools.clone(),
            SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        };
        let Some(source) = source else {
            return;
        };
        let Some(logs) = self.services.session_logs.clone() else {
            self.set_action_status("终端录制不可用。", "Terminal recording is unavailable.", cx);
            return;
        };
        let Some(owner) = resolve_owner(self, &source, &binding.session_id, cx) else {
            return;
        };
        let Some(ticket) = self.terminal_tools_runtime.begin(
            owner,
            TerminalToolsRequestKind::LogMutation,
            None,
            TerminalToolsRequestPolicy::RejectWhileRunning,
        ) else {
            return;
        };
        source.update(cx, |tools, cx| {
            tools.set_log_pending(&binding.session_id, true, cx);
        });
        cx.notify();

        let executor = self.services.executor.clone();
        let request_session = binding.session_id.clone();
        let callback_ticket = ticket.clone();
        let task = cx.spawn_in(window, async move |root, cx| {
            let result = executor
                .run(move |cancel| async move { logs.state(cancel, request_session).await })
                .await;
            let _ = cx.update(|_, app| {
                let _ = root.update(app, |root, cx| {
                    if !root.terminal_tools_runtime.is_current(&callback_ticket) {
                        return;
                    }
                    root.terminal_tools_runtime.finish(&callback_ticket);
                    if !owner_is_current(root, &callback_ticket.owner, cx)
                        || !log_target_is_current(root, &binding, &source, cx)
                    {
                        source.update(cx, |tools, cx| {
                            tools.set_log_pending(&binding.session_id, false, cx);
                        });
                        cx.notify();
                        return;
                    }
                    match result {
                        Ok(state) if state.active => {
                            if explicit_format.is_some() {
                                source.update(cx, |tools, cx| {
                                    tools.set_log_state(&binding.session_id, state, cx);
                                });
                                root.status = Some(crate::locale::text(
                                    "当前终端正在录制中，请先停止后再切换格式。",
                                    "Recording is already active; stop it before switching format.",
                                ));
                                cx.notify();
                            } else {
                                run_log_action(
                                    root,
                                    source,
                                    binding.session_id,
                                    LogAction::Stop,
                                    cx,
                                );
                            }
                        }
                        Ok(_) => {
                            let format = explicit_format.unwrap_or(SessionLogFormat::PlainText);
                            run_log_action(
                                root,
                                source,
                                binding.session_id,
                                LogAction::Start(format),
                                cx,
                            );
                        }
                        Err(error) => {
                            source.update(cx, |tools, cx| {
                                tools.set_log_pending(&binding.session_id, false, cx);
                            });
                            root.status = Some(error.public_message().to_owned().into());
                            cx.notify();
                        }
                    }
                });
            });
        });
        self.terminal_tools_runtime.install_task(&ticket, task);
    }

    /// 根据明确 `(TabId, PaneId)` 解析当前同代会话绑定，支持运行态及已断开只读历史窗格。
    ///
    /// @author kongweiguang
    fn pane_session_binding_for_action(
        &self,
        tab_id: &TabId,
        pane_id: &PaneId,
    ) -> Option<UiSessionBinding> {
        let pane = self.workspace_runtime.pane(pane_id)?;
        if pane.tab_id != *tab_id {
            return None;
        }
        let session_id = pane.session_id.as_ref()?;
        self.pane_input_handlers
            .get(session_id)
            .map(|registration| registration.binding.clone())
            .or_else(|| self.terminal_view_bindings.get(session_id).cloned())
    }
}

/// 异步回执只作用于发起时同一视图绑定及工具实体，避免切代次后写错会话。
///
/// @author kongweiguang
fn log_target_is_current(
    root: &RootView,
    binding: &UiSessionBinding,
    source: &Entity<TerminalToolsView>,
    cx: &Context<RootView>,
) -> bool {
    root.terminal_view_bindings.get(&binding.session_id) == Some(binding)
        && root.terminal_snapshot_for_binding(binding).is_some()
        && resolve_owner(root, source, &binding.session_id, cx).is_some()
}

/// 从 pane 持久目标元数据提取导出头信息，避免从屏幕文本猜测 shell 或目录。
///
/// @author kongweiguang
fn export_target_metadata(target: &SessionTarget) -> (String, Option<String>) {
    match target {
        SessionTarget::Local(LocalSessionTarget {
            program,
            working_directory,
            ..
        }) => (
            program.to_string_lossy().into_owned(),
            working_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        ),
        SessionTarget::Ssh(SshSessionTarget {
            working_directory, ..
        }) => (
            "ssh".to_owned(),
            working_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        ),
        SessionTarget::Telnet(_) => ("telnet".to_owned(), None),
        SessionTarget::Serial(_) => ("serial".to_owned(), None),
        SessionTarget::Container(_) => ("container".to_owned(), None),
    }
}

/// 统一构造录制停止成功后的状态提示，确保页头与录制列表共享相同文件名与容量展示。
///
/// @author kongweiguang
fn recording_saved_status(state: &SessionLogState) -> gpui_kit::SharedString {
    let file_label = state
        .path
        .as_deref()
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("session.log");
    let size_label = crate::features::commands::format_byte_size_label(state.bytes_written);
    crate::locale::text(
        format!("录制已保存：{file_label} ({size_label})"),
        format!("Recording saved: {file_label} ({size_label})"),
    )
}

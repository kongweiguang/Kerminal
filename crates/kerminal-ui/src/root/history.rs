//! Historical data is integrated into the unified application service used for terminal recording and management. Functions such as focus return, directory opening, and use of built-in editors are handled by the Root module.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{AppContext as _, Context, Entity, Subscription, WeakEntity, Window};
use kerminal_application::{
    commands::SnippetExecutionService, configuration_directory::ConfigurationDirectoryKind,
    preferences::ToolRailToolId,
};
use kerminal_domain::{files::FileEndpoint, identity::SessionId};

use crate::features::{
    commands::{LogsPanelTab, LogsRecordingEvent, LogsTerminalFillCompleted, LogsView},
    workspace_panes::PaneRecordingAction,
};

use super::{AppServices, CenterPanel, RootView};

impl RootView {
    /// Each tag retains its own history and recording list status. However, both the filling process and recording management rely on the shared application service.
    ///
    /// @author kongweiguang
    pub(super) fn create_logs_view(
        services: &AppServices,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<LogsView>> {
        let commands = services.commands.clone()?;
        let fill = Arc::new(SnippetExecutionService::new(
            commands.clone(),
            services.sessions.clone(),
        ));
        let executor = services.executor.clone();
        let session_logs = services.session_logs.clone();
        Some(cx.new(|cx| {
            let mut view = LogsView::new(commands, executor, window, cx);
            view.set_terminal_fill_service(Some(fill), cx);
            view.set_session_logs_service(session_logs, cx);
            view
        }))
    }

    /// Subscriptions are transferred between tag caches along with historical entities. They also handle actions such as returning focus to the previous state and managing recording files.
    ///
    /// @author kongweiguang
    pub(super) fn subscribe_logs_view(
        view: Option<&Entity<LogsView>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let Some(view) = view else {
            return Vec::new();
        };
        let fill_sub = cx.subscribe_in(
            view,
            window,
            |root, source, event: &LogsTerminalFillCompleted, window, cx| {
                if root.center_panel != CenterPanel::Terminal
                    || !root.tab_tool_contents_are_current()
                    || root.tool_panel_focus_is_blocked_except_snippet_editor(window, cx, false)
                    || root.quick_open_modal_open
                    || window.focused(cx) != event.expected_focus
                    || root
                        .logs_view
                        .as_ref()
                        .is_none_or(|view| view.entity_id() != source.entity_id())
                    || !source.read(cx).terminal_fill_completion_is_current(event)
                    || root.logical_focused_terminal_view_binding(cx).as_ref()
                        != Some(&event.binding)
                {
                    return;
                }
                let panels = root
                    .tool_rail_state
                    .clone()
                    .project(&root.current_tool_rail_settings())
                    .panels;
                if ![panels.attached, panels.left, panels.bottom, panels.center]
                    .contains(&Some(ToolRailToolId::Logs))
                {
                    return;
                }
                let Some(handler) = root
                    .pane_input_handlers
                    .get(&event.binding.session_id)
                    .filter(|registration| registration.binding == event.binding)
                    .map(|registration| registration.entity.clone())
                else {
                    return;
                };
                let Some(tools) = root.workspace_tools.get(&event.binding.session_id).cloned()
                else {
                    return;
                };
                root.focus_terminal_canvas_target(&event.binding, handler, tools, window, cx);
            },
        );
        let recording_sub = cx.subscribe_in(
            view,
            window,
            |root, source, event: &LogsRecordingEvent, window, cx| {
                if root
                    .logs_view
                    .as_ref()
                    .is_none_or(|view| view.entity_id() != source.entity_id())
                {
                    return;
                }
                match event.clone() {
                    LogsRecordingEvent::OpenInEditor { path } => {
                        let opened = root.open_file_endpoint_with_lease(
                            FileEndpoint::Local { path },
                            None,
                            window,
                            cx,
                        );
                        if !opened {
                            root.set_action_status(
                                "当前无法在编辑器中打开该录制文件。",
                                "Could not open the recording in the editor right now.",
                                cx,
                            );
                        }
                    }
                    LogsRecordingEvent::RevealInFolder { file_name } => {
                        root.reveal_session_log_file(file_name, cx);
                    }
                    LogsRecordingEvent::OpenDirectory => {
                        root.open_session_logs_directory(cx);
                    }
                    LogsRecordingEvent::StopActiveRecording { session_id } => {
                        root.stop_recording_for_session_from_logs(
                            session_id,
                            Some(source.downgrade()),
                            cx,
                        );
                    }
                    LogsRecordingEvent::StartActiveRecording {
                        tab_id,
                        pane_id,
                        format,
                    } => {
                        root.handle_pane_recording_action(
                            tab_id,
                            pane_id,
                            PaneRecordingAction::Start(format),
                            window,
                            cx,
                        );
                    }
                    LogsRecordingEvent::ExportActiveTerminal { tab_id, pane_id } => {
                        root.export_pane_terminal_output(tab_id, pane_id, window, cx);
                    }
                    LogsRecordingEvent::SaveCommandAsSnippet { command } => {
                        root.open_new_snippet_from_history(command, window, cx);
                    }
                }
            },
        );
        vec![fill_sub, recording_sub]
    }

    /// Respond to the "Save as Fragment..." menu in the right rail: Once the fragment capabilities are verified to be available, open the fragment editor and pre-fill the commands.
    ///
    /// @author kongweiguang
    fn open_new_snippet_from_history(
        &mut self,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.commands_content_enabled() {
            self.set_action_status(
                "命令片段功能已禁用，未打开编辑器。",
                "Snippets are disabled; the editor was not opened.",
                cx,
            );
            return;
        }
        self.ensure_tool_panel_visible(ToolRailToolId::Snippets, window, cx);
        let Some(commands) = self.commands_view.clone() else {
            self.set_action_status(
                "命令片段服务尚未装配。",
                "The snippet editor is unavailable.",
                cx,
            );
            return;
        };
        commands.update(cx, |view, cx| {
            view.open_new_snippet_from_command(command, window, cx);
        });
    }

    /// Synchronize the completion or failure notifications related to the paused recording with the initiating party and the currently visible `LogsView` status. This helps prevent the system from becoming permanently stuck in a busy state.
    ///
    /// @author kongweiguang
    pub(super) fn finish_recording_stop_for_logs(
        &mut self,
        logs_source: Option<WeakEntity<LogsView>>,
        session_id: &SessionId,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut notified_entity = None;
        if let Some(source) = logs_source.and_then(|weak| weak.upgrade()) {
            notified_entity = Some(source.entity_id());
            source.update(cx, |view, cx| {
                view.finish_stop_recording(session_id, error.clone(), cx);
            });
        }
        if let Some(current) = self.logs_view.clone()
            && notified_entity != Some(current.entity_id())
        {
            current.update(cx, |view, cx| {
                view.finish_stop_recording(session_id, error, cx);
            });
        }
    }

    /// Make sure that the “Command History / Terminal Recording” panel on the right side is visible. Also, switch to the “Terminal Recording” page. Make sure that this function is not turned off when it is enabled.
    ///
    /// @author kongweiguang
    pub(super) fn open_recordings_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.services.session_logs.is_none() {
            self.set_action_status(
                "终端录制能力尚未装配。",
                "Terminal recording is unavailable.",
                cx,
            );
            return;
        }
        let tool = ToolRailToolId::Logs;
        if !self.tool_rail_tool_enabled(tool) {
            self.set_action_status(
                "右侧「命令历史」工具已隐藏，请先在工具栏设置中启用，或直接打开录制目录。",
                "The Command History rail tool is hidden; enable it in toolbar settings or open the recordings folder.",
                cx,
            );
            return;
        }
        let panels = self
            .tool_rail_state
            .clone()
            .project(&self.current_tool_rail_settings())
            .panels;
        let already_visible = [panels.attached, panels.left, panels.bottom, panels.center]
            .contains(&Some(tool))
            || self.tool_rail_rendered_compact == (true, Some(tool));
        if !already_visible {
            self.activate_tool_rail_panel_from_shortcut(tool, window, cx);
        }
        if let Some(view) = self.logs_view.clone() {
            view.update(cx, |view, cx| {
                view.select_tab(LogsPanelTab::Recordings, cx);
            });
        }
        cx.notify();
    }

    /// Once the recording process is completed or the terminal exports the data, notify the recording management list on the right side to refresh asynchronously. This ensures that the red indicators remain synchronized with the file list.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_recordings_panel(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.logs_view.clone() {
            view.update(cx, |view, cx| {
                view.refresh_recordings(cx);
            });
        }
    }

    /// Open the `logs/sessions` directory in the system file manager by specifying the corresponding port from the configuration file.
    ///
    /// @author kongweiguang
    pub(super) fn open_session_logs_directory(&mut self, cx: &mut Context<Self>) {
        let Some(directory_service) = self.services.configuration_directory.clone() else {
            self.set_action_status(
                "当前构建未启用打开目录能力。",
                "Opening directories is unavailable in this build.",
                cx,
            );
            return;
        };
        let executor = self.services.executor.clone();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    directory_service
                        .open(ConfigurationDirectoryKind::SessionLogs, cancel)
                        .await
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if let Err(error) = result {
                    root.status = Some(error.public_message().to_owned().into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// By using the fixed directory port, you can locate individual recording/export files within the system file manager. Only the file name is transmitted during this process.
    ///
    /// @author kongweiguang
    pub(super) fn reveal_session_log_file(&mut self, file_name: String, cx: &mut Context<Self>) {
        let Some(directory_service) = self.services.configuration_directory.clone() else {
            self.set_action_status(
                "当前构建未启用定位文件能力。",
                "Revealing files is unavailable in this build.",
                cx,
            );
            return;
        };
        let executor = self.services.executor.clone();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    directory_service
                        .reveal_session_log(file_name, cancel)
                        .await
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if let Err(error) = result {
                    root.status = Some(error.public_message().to_owned().into());
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

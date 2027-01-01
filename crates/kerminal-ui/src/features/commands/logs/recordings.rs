//! In the "Command History" panel on the right side, you can find the sub-view for managing terminal recordings and exports.
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, Div, Hsla, IntoElement, ParentElement as _,
    Rems, SharedString, Styled as _, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, WindowExt as _,
        button::{Button, ButtonVariant, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative, rems,
};
use kerminal_application::sessions::logging::{
    SessionLogFormat, SessionLogRecord, SessionLogService,
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

use crate::primitives::AsyncSlot;
use crate::{theme::ThemeTokens, ui_button::icon_button};

use super::{HistoryGeometry, LogsView};

/// The format icons (`.log` / `.cast`) require a fixed minimum width. This ensures that they are aligned vertically when displayed in multiple lines. Additionally, they can be rendered at three different densities and font sizes, yet still fit within the size specified by `.cast`.
const RECORDING_FORMAT_BADGE_MIN_WIDTH: Rems = rems(3.25);

/// Switch between the two columns at the top of the log panel on the right side. By default, “Command History” remains enabled to ensure compatibility with existing interactive processes and automated validation mechanisms.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum LogsPanelTab {
    #[default]
    History,
    Recordings,
}

/// The recording list and history menu returns the side effects related to workspace tags, clip forms, platform directories, or active sessions as typed events to Root.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LogsRecordingEvent {
    OpenInEditor {
        path: PathBuf,
    },
    RevealInFolder {
        file_name: String,
    },
    OpenDirectory,
    StopActiveRecording {
        session_id: SessionId,
    },
    StartActiveRecording {
        tab_id: TabId,
        pane_id: PaneId,
        format: SessionLogFormat,
    },
    ExportActiveTerminal {
        tab_id: TabId,
        pane_id: PaneId,
    },
    SaveCommandAsSnippet {
        command: String,
    },
}

/// Record the independent loading, stop status, and deletion confirmation status of each generation, to avoid overlapping with the command history query generations or feedback.
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct RecordingsTabState {
    pub(super) service: Option<SessionLogService>,
    pub(super) records: Vec<SessionLogRecord>,
    pub(super) loaded: bool,
    pub(super) loading: bool,
    pub(super) deleting_file: Option<String>,
    pub(super) stopping_sessions: HashSet<SessionId>,
    pub(super) pending_delete_recording: Option<String>,
    pub(super) copied_file: Option<String>,
    pub(super) error: Option<String>,
    pub(super) status: Option<String>,
    pub(super) read_request: AsyncSlot<()>,
}

impl RecordingsTabState {
    /// Returns information on whether there is any active recording being written to the system. This information is used to display a red notification icon next to the corresponding segment labels.
    ///
    /// @author kongweiguang
    pub(super) fn has_active_recording(&self) -> bool {
        self.records.iter().any(|record| record.active)
    }

    /// Cancel reading the in-transit list to prevent hidden or duplicate refreshes from overwriting new data.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_read(&mut self) {
        self.read_request.cancel();
    }

    /// When switching between tabs or hiding panels, clean up any temporary notifications, markers indicating local copies, and items pending deletion. This helps prevent any lingering feedback from remaining after the switch.
    ///
    /// @author kongweiguang
    pub(super) fn clear_transient_state(&mut self) {
        self.status = None;
        self.copied_file = None;
        self.pending_delete_recording = None;
    }
}

impl LogsView {
    /// Inject the session log service so that the "Command History" panel can display the "Terminal Recording" management sub-page as needed.
    ///
    /// @author kongweiguang
    pub(crate) fn set_session_logs_service(
        &mut self,
        service: Option<SessionLogService>,
        cx: &mut Context<Self>,
    ) {
        self.recordings.service = service;
        if self.recordings.service.is_none() {
            self.active_tab = LogsPanelTab::History;
            self.recordings.cancel_read();
            self.recordings.records.clear();
            self.recordings.loaded = false;
            self.recordings.loading = false;
            self.recordings.deleting_file = None;
            self.recordings.stopping_sessions.clear();
            self.recordings.clear_transient_state();
            self.recordings.error = None;
        }
        cx.notify();
    }

    /// Switch between the “Command History” and “Terminal Recording” tabs. Clean up any temporary feedback messages, and actively refresh the file list when moving to the recording page.
    ///
    /// @author kongweiguang
    pub(crate) fn select_tab(&mut self, tab: LogsPanelTab, cx: &mut Context<Self>) {
        if tab == LogsPanelTab::Recordings && self.recordings.service.is_none() {
            return;
        }
        let changed = self.active_tab != tab;
        self.active_tab = tab;
        self.recordings.clear_transient_state();
        self.pending_clear_confirmation = None;
        self.copied_entry_id = None;
        if tab == LogsPanelTab::Recordings {
            self.reload_recordings(cx);
        } else if changed {
            cx.notify();
        }
    }

    /// This feature allows Root to trigger a refresh after the recording or export process is completed. Even if the panel is currently displayed on the history page, the red indicator will still remain visible.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_recordings(&mut self, cx: &mut Context<Self>) {
        if self.recordings.service.is_some() {
            self.reload_recordings(cx);
        }
    }

    /// A request to stop recording has been sent. Using `stopping_sessions`, repeated clicks will be prevented from triggering further stops.
    ///
    /// @author kongweiguang
    pub(super) fn request_stop_recording(
        &mut self,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.recordings.stopping_sessions.insert(session_id.clone()) {
            return false;
        }
        self.recordings.error = None;
        cx.emit(LogsRecordingEvent::StopActiveRecording { session_id });
        cx.notify();
        true
    }

    /// Received a real confirmation message from the Root server indicating that recording has been stopped. The system is now no longer in the busy state. If there is a failure, readable error messages are retained; if the operation succeeds, the list is updated asynchronously.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_stop_recording(
        &mut self,
        session_id: &SessionId,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.recordings.stopping_sessions.remove(session_id);
        if let Some(error) = error {
            self.recordings.error = Some(error);
        } else if self.recordings.service.is_some() {
            self.reload_recordings(cx);
        }
        cx.notify();
    }

    /// Asynchronously enumerate the `logs/sessions` directory; debounce by generation, discard expired acknowledgments, and clear the stopped busy state of completed sessions.
    ///
    /// @author kongweiguang
    pub(super) fn reload_recordings(&mut self, cx: &mut Context<Self>) {
        let Some(service) = self.recordings.service.clone() else {
            return;
        };
        let ticket = self.recordings.read_request.begin();
        self.recordings.loading = true;
        self.recordings.error = None;
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(
                    ticket.clone_token(),
                    move |operation_cancellation| async move {
                        service.list_records(operation_cancellation).await
                    },
                )
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.recordings.read_request.finish_ok(&ticket, ()) {
                    return;
                }
                view.recordings.loading = false;
                match result {
                    Ok(records) => {
                        view.recordings.stopping_sessions.retain(|session_id| {
                            records.iter().any(|record| {
                                record.active
                                    && record.active_session_id.as_ref() == Some(session_id)
                            })
                        });
                        view.recordings.records = records;
                        view.recordings.loaded = true;
                        view.recordings.error = None;
                    }
                    Err(error)
                        if error.public_code()
                            != kerminal_application::PublicErrorCode::Cancelled =>
                    {
                        view.recordings.error = Some(error.public_message().to_owned());
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Before deleting the recorded file, please freeze the file name and display a modal dialog box for further confirmation. Make sure you are sure about the file name, as any changes cannot be undone later.
    ///
    /// @author kongweiguang
    pub(super) fn request_delete_recording_confirmation(
        &mut self,
        file_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.arm_delete_recording_confirmation(file_name.clone(), cx) {
            return false;
        }
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        let entity = cx.entity().clone();
        let expected_file = file_name.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let confirm_entity = entity.clone();
            let cancel_entity = entity.clone();
            let close_entity = entity.clone();
            let confirm_file = expected_file.clone();
            alert
                .backdrop_blur(theme.modal_blur_radius)
                .surface_backdrop_filter(theme.floating_blur_radius, theme.floating_saturation)
                .bg(theme.floating_surface)
                .rounded(theme.radius_dialog)
                .title(crate::locale::text(
                    "删除录制文件？",
                    "Delete recording file?",
                ))
                .description(crate::locale::text(
                    format!("将永久删除「{file_name}」，此操作无法撤销。"),
                    format!("Permanently delete \"{file_name}\"? This action cannot be undone."),
                ))
                .confirm()
                .cancel_text(crate::locale::text("取消", "Cancel"))
                .ok_text(crate::locale::text("删除文件", "Delete file"))
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, app| {
                    confirm_entity.update(app, |view, cx| {
                        view.confirm_delete_recording(&confirm_file, cx);
                    });
                    true
                })
                .on_cancel(move |_, _, app| {
                    cancel_entity.update(app, |view, cx| {
                        view.cancel_delete_recording_confirmation(cx);
                    });
                    true
                })
                .on_close(move |_, _, app| {
                    close_entity.update(app, |view, cx| {
                        view.cancel_delete_recording_confirmation(cx);
                    });
                })
        });
        true
    }

    /// Verified that the target file is in a deletable, inactive state. The file name has been frozen for testing purposes, to be used by the dialog box and status machine.
    ///
    /// @author kongweiguang
    pub(super) fn arm_delete_recording_confirmation(
        &mut self,
        file_name: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.recordings.service.is_none() || self.recordings.deleting_file.is_some() {
            return false;
        }
        let is_active = self
            .recordings
            .records
            .iter()
            .any(|record| record.file_name == file_name && record.active);
        if is_active {
            return false;
        }
        self.recordings.pending_delete_recording = Some(file_name);
        cx.notify();
        true
    }

    /// Cancel the confirmation state of deleting recorded files, without affecting existing recorded records.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_delete_recording_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.recordings.pending_delete_recording.take().is_some() {
            cx.notify();
        }
    }

    /// Deletion will only occur if it is confirmed that the object still matches the frozen file name, and if no further active recordings have occurred.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_delete_recording(
        &mut self,
        expected_file_name: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.recordings.pending_delete_recording.take() else {
            return false;
        };
        if pending != expected_file_name {
            cx.notify();
            return false;
        }
        let still_active = self
            .recordings
            .records
            .iter()
            .any(|record| record.file_name == pending && record.active);
        if still_active {
            cx.notify();
            return false;
        }
        self.delete_recording(pending, cx);
        true
    }

    /// Copy the path to each recorded file and record the state of the local copy. If not inserted, the status bar will overflow and affect the height of the list.
    ///
    /// @author kongweiguang
    fn copy_recording_path(&mut self, file_name: String, path: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(path));
        self.recordings.copied_file = Some(file_name);
        cx.notify();
    }

    /// Safely delete a single inactive recorded/exported file; lock the row during deletion, and after successful deletion, quietly read-back the directory list.
    ///
    /// @author kongweiguang
    fn delete_recording(&mut self, file_name: String, cx: &mut Context<Self>) {
        let Some(service) = self.recordings.service.clone() else {
            return;
        };
        if self.recordings.deleting_file.is_some() {
            return;
        }
        self.recordings.deleting_file = Some(file_name.clone());
        self.recordings.error = None;
        self.recordings.status = None;
        let executor = self.executor.clone();
        let target_file = file_name.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move { service.delete_record(cancel, target_file).await })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.recordings.deleting_file.as_deref() != Some(file_name.as_str()) {
                    return;
                }
                view.recordings.deleting_file = None;
                match result {
                    Ok(()) => {
                        if view.recordings.copied_file.as_deref() == Some(file_name.as_str()) {
                            view.recordings.copied_file = None;
                        }
                        view.reload_recordings(cx);
                    }
                    Err(error) => {
                        view.recordings.error = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Extract the identity of currently bound visible terminals. This information will be used to provide quick access buttons on the recording interface for actions such as “Start Recording/Export Output”.
    ///
    /// @author kongweiguang
    fn active_terminal_ui_target(&self) -> Option<(TabId, PaneId, SessionId)> {
        let target = self.target.as_ref()?;
        let binding = target.binding();
        match &binding.owner {
            SessionOwner::Ui { tab_id, pane_id } => {
                Some((tab_id.clone(), pane_id.clone(), binding.session_id.clone()))
            }
            SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => None,
        }
    }

    /// Drawn the top section's transition bar; reused the `segmented_tab_bar` element. If the log service is not installed, a simpler title is displayed instead.
    ///
    /// @author kongweiguang
    pub(super) fn render_panel_header(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.recordings.service.is_none() {
            return div()
                .flex_shrink_0()
                .text_size(theme.text_heading)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(crate::locale::text("命令历史", "Command history"))
                .into_any_element();
        }
        let active_tab = self.active_tab;
        let has_active_recording = self.recordings.has_active_recording();
        let history_selected = active_tab == LogsPanelTab::History;
        let recordings_selected = active_tab == LogsPanelTab::Recordings;
        // Optical fine-tuning: Compatible with the 2px outer groove spacing of `segmented_tab_bar`, ensuring consistent circular corners and compact height dimensions.
        let segment_height =
            theme.metrics.control_height - crate::features::commands::ui_helpers::SEGMENT_INSET;
        crate::ui_surface::segmented_tab_bar(theme)
            .id("logs-panel-tab-switcher")
            .w_full()
            .child(
                Button::new("logs-tab-history")
                    .compact()
                    .ghost()
                    .tab_stop(true)
                    .flex_1()
                    .h(segment_height)
                    .rounded(theme.radius_sm)
                    .when(history_selected, |button| {
                        button
                            .bg(theme.surface_selected())
                            .text_color(theme.selected_foreground)
                    })
                    .when(!history_selected, |button| button.text_color(theme.muted))
                    .child(
                        div()
                            .text_size(theme.text_sm)
                            .font_weight(if history_selected {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .child(crate::locale::text("命令历史", "History")),
                    )
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.select_tab(LogsPanelTab::History, cx);
                    })),
            )
            .child(
                Button::new("logs-tab-recordings")
                    .compact()
                    .ghost()
                    .tab_stop(true)
                    .flex_1()
                    .h(segment_height)
                    .rounded(theme.radius_sm)
                    .when(recordings_selected, |button| {
                        button
                            .bg(theme.surface_selected())
                            .text_color(theme.selected_foreground)
                    })
                    .when(!recordings_selected, |button| {
                        button.text_color(theme.muted)
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(theme.metrics.gap / 2.)
                            .when(has_active_recording, |row| {
                                row.child(crate::features::commands::ui_helpers::status_dot(
                                    theme.error,
                                ))
                            })
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(if recordings_selected {
                                        gpui_kit::FontWeight::MEDIUM
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .child(crate::locale::text("终端录制", "Recordings")),
                            ),
                    )
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.select_tab(LogsPanelTab::Recordings, cx);
                    })),
            )
            .into_any_element()
    }

    /// Render "Terminal Recording" management page: Uses a single-container-separated list similar to the historical page, consolidates frequent actions into more menus while maintaining a complete end-to-end entry point.
    ///
    /// @author kongweiguang
    pub(super) fn render_recordings_tab(
        &self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let geometry = HistoryGeometry::from_metrics(theme.metrics);
        let loading = self.recordings.loading;
        let deleting = self.recordings.deleting_file.clone();
        let copied_file = self.recordings.copied_file.clone();
        let records = &self.recordings.records;
        let active_count = records.iter().filter(|record| record.active).count();
        let active_terminal = self.active_terminal_ui_target();
        let active_target_session = active_terminal
            .as_ref()
            .map(|(_, _, session_id)| session_id.clone());
        let active_target_recording = active_target_session.as_ref().is_some_and(|session_id| {
            records.iter().any(|record| {
                record.active && record.active_session_id.as_ref() == Some(session_id)
            })
        });
        let active_target_stopping = active_target_session
            .as_ref()
            .is_some_and(|session_id| self.recordings.stopping_sessions.contains(session_id));

        let summary = if active_count > 0 {
            crate::locale::text(
                format!("录制中 {active_count} · 共 {} 条", records.len()),
                format!("{active_count} recording · {} total", records.len()),
            )
        } else if self.recordings.loaded {
            crate::locale::text(
                format!("共 {} 条记录", records.len()),
                format!("{} recordings", records.len()),
            )
        } else {
            crate::locale::text("终端录制", "Recordings")
        };

        let mut toolbar_actions = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(theme.metrics.gap / 2.);
        if let Some((tab_id, pane_id, session_id)) = active_terminal {
            if active_target_recording {
                let stop_session = session_id.clone();
                toolbar_actions = toolbar_actions.child(
                    icon_button(
                        "logs-recordings-stop-active",
                        IconName::CircleStop,
                        crate::locale::text("停止当前终端录制", "Stop active terminal recording"),
                    )
                    .text_color(theme.error)
                    .loading(active_target_stopping)
                    .disabled(active_target_stopping)
                    .tooltip(crate::locale::text(
                        "停止当前终端录制",
                        "Stop active terminal recording",
                    ))
                    .on_click(cx.listener(
                        move |view, _: &ClickEvent, _, cx| {
                            view.request_stop_recording(stop_session.clone(), cx);
                        },
                    )),
                );
            } else {
                let start_entity = cx.entity().clone();
                let start_tab = tab_id.clone();
                let start_pane = pane_id.clone();
                toolbar_actions = toolbar_actions.child(
                    icon_button(
                        "logs-recordings-start-active",
                        IconName::CircleDot,
                        crate::locale::text("开始录制当前终端", "Start recording active terminal"),
                    )
                    .tooltip(crate::locale::text(
                        "开始录制当前终端",
                        "Start recording active terminal",
                    ))
                    .dropdown_menu(move |menu, _, _| {
                        let entity_log = start_entity.clone();
                        let tab_log = start_tab.clone();
                        let pane_log = start_pane.clone();
                        let entity_cast = start_entity.clone();
                        let tab_cast = start_tab.clone();
                        let pane_cast = start_pane.clone();
                        crate::ui_popup::dropdown_menu(menu, theme)
                            .item(
                                PopupMenuItem::new(crate::locale::text(
                                    "录制纯文本 (.log)",
                                    "Record plain text (.log)",
                                ))
                                .icon(IconName::FileText)
                                .on_click(move |_, _, app| {
                                    entity_log.update(app, |_, cx| {
                                        cx.emit(LogsRecordingEvent::StartActiveRecording {
                                            tab_id: tab_log.clone(),
                                            pane_id: pane_log.clone(),
                                            format: SessionLogFormat::PlainText,
                                        });
                                    });
                                }),
                            )
                            .item(
                                PopupMenuItem::new(crate::locale::text(
                                    "录制终端回放 (.cast)",
                                    "Record terminal replay (.cast)",
                                ))
                                .icon(IconName::CircleDot)
                                .on_click(move |_, _, app| {
                                    entity_cast.update(app, |_, cx| {
                                        cx.emit(LogsRecordingEvent::StartActiveRecording {
                                            tab_id: tab_cast.clone(),
                                            pane_id: pane_cast.clone(),
                                            format: SessionLogFormat::AsciicastV2,
                                        });
                                    });
                                }),
                            )
                    }),
                );
            }
            toolbar_actions = toolbar_actions.child(
                icon_button(
                    "logs-recordings-export-active",
                    IconName::Download,
                    crate::locale::text(
                        "导出当前终端输出 (.log)",
                        "Export active terminal output (.log)",
                    ),
                )
                .tooltip(crate::locale::text(
                    "导出当前终端输出 (.log)",
                    "Export active terminal output (.log)",
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.emit(LogsRecordingEvent::ExportActiveTerminal {
                        tab_id: tab_id.clone(),
                        pane_id: pane_id.clone(),
                    });
                })),
            );
        }
        toolbar_actions = toolbar_actions
            .child(
                icon_button(
                    "logs-recordings-open-dir",
                    IconName::FolderOpen,
                    crate::locale::text("打开录制目录", "Open recordings folder"),
                )
                .tooltip(crate::locale::text(
                    "打开录制目录",
                    "Open recordings folder",
                ))
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    cx.emit(LogsRecordingEvent::OpenDirectory);
                })),
            )
            .child(
                icon_button(
                    "logs-recordings-refresh",
                    IconName::RefreshCw,
                    crate::locale::text("刷新录制列表", "Refresh recordings"),
                )
                .loading(loading)
                .disabled(loading)
                .tooltip(crate::locale::text("刷新录制列表", "Refresh recordings"))
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.recordings.clear_transient_state();
                    view.reload_recordings(cx);
                })),
            );

        let toolbar = div()
            .id("logs-recordings-toolbar")
            .w_full()
            .h(geometry.header_height)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .px(theme.metrics.panel_padding)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(theme.text_xs)
                    .text_color(if active_count > 0 {
                        theme.error
                    } else {
                        theme.muted
                    })
                    .child(summary),
            )
            .child(toolbar_actions);

        let row_count = records.len();
        let entity = cx.entity().clone();
        let rows = records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let file_name = record.file_name.clone();
                let path_for_open = PathBuf::from(&record.path);
                let path_for_menu_open = path_for_open.clone();
                let path_for_copy = record.path.clone();
                let file_for_reveal = record.file_name.clone();
                let file_for_copy = record.file_name.clone();
                let file_for_delete = record.file_name.clone();
                let active_session = record.active_session_id.clone();
                let is_active = record.active;
                let any_deleting = deleting.is_some();
                let is_deleting = deleting.as_deref() == Some(record.file_name.as_str());
                let is_copied = copied_file.as_deref() == Some(record.file_name.as_str());
                let is_stopping = active_session.as_ref().is_some_and(|session_id| {
                    self.recordings.stopping_sessions.contains(session_id)
                });
                let row_selector = format!("rr-logs-recording-row-{file_name}");
                let export_selector = format!("rr-logs-recording-export-{file_name}");
                let format_selector = format!("rr-logs-recording-format-{file_name}");
                let primary_selector = format!("rr-logs-recording-primary-{file_name}");
                let more_selector = format!("rr-logs-recording-more-{file_name}");
                let tooltip_name: SharedString = record.file_name.clone().into();
                let display_name = recording_display_name(record);
                let open_tooltip = recording_open_tooltip(record.format);
                let format_tag = match record.format {
                    SessionLogFormat::PlainText => ".log",
                    SessionLogFormat::AsciicastV2 => ".cast",
                };
                let meta_text = format!(
                    "{} · {}",
                    format_recording_timestamp(record.modified_unix_secs),
                    format_byte_size(record.bytes)
                );
                let row_entity = entity.clone();

                let primary_action: AnyElement = if let Some(session_id) = active_session {
                    icon_button(
                        format!("logs-recording-stop-{file_name}"),
                        IconName::CircleStop,
                        crate::locale::text("停止录制", "Stop recording"),
                    )
                    .debug_selector(move || primary_selector)
                    .text_color(theme.error)
                    .loading(is_stopping)
                    .disabled(is_stopping)
                    .tooltip(crate::locale::text("停止录制", "Stop recording"))
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.request_stop_recording(session_id.clone(), cx);
                    }))
                    .into_any_element()
                } else {
                    icon_button(
                        format!("logs-recording-open-{file_name}"),
                        IconName::FileText,
                        open_tooltip.clone(),
                    )
                    .debug_selector(move || primary_selector)
                    .disabled(is_deleting)
                    .tooltip(open_tooltip.clone())
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(LogsRecordingEvent::OpenInEditor {
                            path: path_for_open.clone(),
                        });
                    }))
                    .into_any_element()
                };

                let more_menu = icon_button(
                    format!("logs-recording-more-{file_name}"),
                    IconName::Ellipsis,
                    crate::locale::text("更多录制操作", "More recording actions"),
                )
                .debug_selector(move || more_selector)
                .loading(is_deleting)
                .disabled(is_deleting)
                .tooltip(crate::locale::text("更多操作", "More actions"))
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
                    if is_active {
                        let entity_open = row_entity.clone();
                        let path_open = path_for_menu_open.clone();
                        menu = menu.item(
                            PopupMenuItem::new(open_tooltip.clone())
                                .icon(IconName::FileText)
                                .on_click(move |_, _, app| {
                                    entity_open.update(app, |_, cx| {
                                        cx.emit(LogsRecordingEvent::OpenInEditor {
                                            path: path_open.clone(),
                                        });
                                    });
                                }),
                        );
                    }
                    let entity_reveal = row_entity.clone();
                    let reveal_name = file_for_reveal.clone();
                    let entity_copy = row_entity.clone();
                    let copy_name = file_for_copy.clone();
                    let copy_path = path_for_copy.clone();
                    let entity_delete = row_entity.clone();
                    let delete_name = file_for_delete.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new(crate::locale::text(
                                "在文件夹中显示",
                                "Reveal in folder",
                            ))
                            .icon(IconName::FolderOpen)
                            .on_click(move |_, _, app| {
                                entity_reveal.update(app, |_, cx| {
                                    cx.emit(LogsRecordingEvent::RevealInFolder {
                                        file_name: reveal_name.clone(),
                                    });
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new(crate::locale::text(
                                "复制文件路径",
                                "Copy file path",
                            ))
                            .icon(IconName::Copy)
                            .on_click(move |_, _, app| {
                                entity_copy.update(app, |view, cx| {
                                    view.copy_recording_path(
                                        copy_name.clone(),
                                        copy_path.clone(),
                                        cx,
                                    );
                                });
                            }),
                        )
                        .item(PopupMenuItem::separator())
                        .item(
                            PopupMenuItem::new(crate::locale::text("删除记录", "Delete recording"))
                                .danger()
                                .icon(IconName::Trash)
                                // Keep the same serial deletion method as
                                // `arm_delete_recording_confirmation` to avoid displaying the item as
                                // available while other rows are still being deleted, resulting in
                                // ineffective silent operations.
                                .disabled(is_active || any_deleting)
                                .on_click(move |_, window, app| {
                                    entity_delete.update(app, |view, cx| {
                                        view.request_delete_recording_confirmation(
                                            delete_name.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        );
                    menu
                });

                let (format_bg, format_fg) = if record.format == SessionLogFormat::AsciicastV2 {
                    (theme.surface_selected(), theme.accent)
                } else {
                    (theme.secondary, theme.muted)
                };

                let badges = div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .when(!is_active && record.exported, |badges| {
                        badges.child(
                            render_recording_badge(
                                crate::locale::text("导出", "Export"),
                                theme.secondary,
                                theme.muted,
                                theme,
                            )
                            .debug_selector(move || export_selector),
                        )
                    })
                    .child(
                        render_recording_badge(format_tag.into(), format_bg, format_fg, theme)
                            .min_w(RECORDING_FORMAT_BADGE_MIN_WIDTH)
                            .font_family(mono_font.clone())
                            .debug_selector(move || format_selector),
                    );

                div()
                    .id(format!("logs-recording-row-{}", record.file_name))
                    .debug_selector(move || row_selector)
                    .w_full()
                    .min_h(geometry.row_height)
                    .flex_shrink_0()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.panel_padding / 2.)
                    .when(index + 1 < row_count, |row| {
                        row.border_b_1().border_color(theme.border)
                    })
                    .hover(|style| style.bg(theme.surface_hover()))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap / 4.)
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap / 2.)
                                    .when(is_active, |row| {
                                        row.child(
                                            // The 6px optical status dots along with text descriptions help to clearly indicate the recording status of activities.
                                            crate::features::commands::ui_helpers::status_dot(
                                                theme.error,
                                            ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(format!("logs-recording-name-{file_name}"))
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(theme.text_sm)
                                            .line_height(theme.text_sm * (20. / 14.))
                                            .text_color(theme.foreground)
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(tooltip_name.clone()).build(window, cx)
                                            })
                                            .child(display_name),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap / 2.)
                                    .child(
                                        div()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(theme.text_xs)
                                            .line_height(theme.text_xs * 1.5)
                                            .text_color(if is_active {
                                                theme.error
                                            } else {
                                                theme.muted
                                            })
                                            .child(if is_active {
                                                format!(
                                                    "{} · {meta_text}",
                                                    crate::locale::text("录制中", "Recording")
                                                )
                                            } else {
                                                meta_text
                                            }),
                                    )
                                    .when(is_copied, |meta| {
                                        meta.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(theme.text_xs)
                                                .line_height(theme.text_xs * 1.5)
                                                .text_color(theme.success)
                                                .child(crate::locale::text(
                                                    "· 已复制路径",
                                                    "· Path copied",
                                                )),
                                        )
                                    }),
                            ),
                    )
                    .child(badges)
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .child(primary_action)
                            .child(more_menu),
                    )
            })
            .collect::<Vec<_>>();

        let error = self.recordings.error.clone();
        let inline_error = (!rows.is_empty()).then(|| error.clone()).flatten();

        let body: AnyElement = if !rows.is_empty() {
            div()
                .id("logs-recordings-list")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(rows)
                .into_any_element()
        } else if let Some(error_message) = error {
            div()
                .id("logs-recordings-error")
                .flex_1()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .child(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::CircleAlert,
                        crate::locale::text("录制列表加载失败", "Failed to load recordings"),
                        Some(error_message.into()),
                    )
                    .child(
                        Button::new("logs-recordings-retry")
                            .compact()
                            .outline()
                            .label(crate::locale::text("重试", "Retry"))
                            .disabled(loading)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.reload_recordings(cx);
                            })),
                    ),
                )
                .into_any_element()
        } else if self.recordings.loaded {
            div()
                .id("logs-recordings-empty")
                .flex_1()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .child(crate::ui_surface::panel_empty_state(
                    theme,
                    IconName::FileText,
                    crate::locale::text("暂无终端录制记录", "No recordings yet"),
                    None,
                ))
                .into_any_element()
        } else {
            div().flex_1().into_any_element()
        };

        div()
            .id("logs-recordings-panel")
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .flex()
            .flex_col()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.content_surface())
            .overflow_hidden()
            .child(toolbar)
            .when_some(inline_error, |panel, error_message| {
                panel.child(
                    div()
                        .id("logs-recordings-inline-error")
                        .w_full()
                        .flex_shrink_0()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .border_b_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .child(error_message),
                        )
                        .child(
                            Button::new("logs-recordings-inline-retry")
                                .compact()
                                .ghost()
                                .label(crate::locale::text("重试", "Retry"))
                                .disabled(loading)
                                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                    view.reload_recordings(cx);
                                })),
                        ),
                )
            })
            .child(body)
            .into_any_element()
    }
}

/// Unify the "Export" button and format icons on the layout: Use explicit optical row height and centered layout to ensure that they are flush with the operation buttons on the right side of the row.
///
/// @author kongweiguang
fn render_recording_badge(
    label: SharedString,
    background: Hsla,
    foreground: Hsla,
    theme: ThemeTokens,
) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .px(theme.metrics.gap / 2.)
        .py(theme.metrics.gap / 4.)
        .rounded(theme.radius_sm)
        .bg(background)
        .text_color(foreground)
        .text_size(theme.text_xs)
        .line_height(relative(1.2))
        .whitespace_nowrap()
        .child(label)
}

/// It is necessary to clearly distinguish between the text log represented by `.log`, and the original ASCII file version 2 represented by `.cast`. This distinction is important for proper viewing in editors.
///
/// @author kongweiguang
pub(super) fn recording_open_tooltip(format: SessionLogFormat) -> SharedString {
    match format {
        SessionLogFormat::PlainText => crate::locale::text("在编辑器中打开查看", "Open in editor"),
        SessionLogFormat::AsciicastV2 => crate::locale::text(
            "在编辑器中查看原始 .cast 文件（asciicast v2）",
            "Inspect raw .cast file in editor (asciicast v2)",
        ),
    }
}

/// The real terminal/host name mentioned in the file header will be displayed first. If it is missing, a short identifier will be provided based on the standard file name. The full file name will be displayed with a floating indicator.
///
/// @author kongweiguang
fn recording_display_name(record: &SessionLogRecord) -> SharedString {
    if let Some(title) = record
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return title.to_owned().into();
    }
    let stem = record
        .file_name
        .strip_suffix(".log")
        .or_else(|| record.file_name.strip_suffix(".cast"))
        .unwrap_or(&record.file_name);
    if let Some(rest) = stem
        .strip_prefix("export-")
        .or_else(|| stem.strip_prefix("session-"))
        && let Some((_, tail)) = rest.split_once('-')
        && !tail.is_empty()
    {
        return tail.to_owned().into();
    }
    stem.to_owned().into()
}

/// Format Unix timestamp values in a uniform manner, making them look like standard local timestamps (month, day, hour, minute). This format is consistent with those used in command history.
///
/// @author kongweiguang
pub(crate) fn format_recording_timestamp(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "-".to_owned();
    }
    super::super::history_query::history_timestamp(&unix_secs.to_string())
}

/// Convert the number of bytes in a file to compact human-readable units: B, KB, and MB.
///
/// @author kongweiguang
pub(crate) fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.2} MB", bytes as f64 / MB)
    }
}

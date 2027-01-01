//! Raw output logging state of the current terminal and its start/stop operation buttons.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, EventEmitter, IntoElement, Render, SharedString, Window,
    base::Selectable as _,
    component::{
        Disableable, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::sessions::logging::{
    SessionLogFailureReason, SessionLogFormat, SessionLogState,
};
use kerminal_domain::identity::SessionId;

use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;

/// The logging control only publishes explicit operations; async execution of start/stop/state is the responsibility of Root's logging use case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalLogEvent {
    Start {
        session_id: SessionId,
        format: SessionLogFormat,
    },
    Stop {
        session_id: SessionId,
    },
    Refresh {
        session_id: SessionId,
    },
}

/// The logging state view never accesses the file system; paths and raw terminal content are never directly exposed in the toolbar.
pub struct TerminalLogControls {
    session_id: Option<SessionId>,
    selected_format: SessionLogFormat,
    state: SessionLogState,
    pending: bool,
    error: Option<String>,
}

impl EventEmitter<TerminalLogEvent> for TerminalLogControls {}

impl TerminalLogControls {
    /// Initialized to the disabled state with plain-text as the default format; when the service is not assembled the host should hide this control rather than show dead operations.
    ///
    /// @author kongweiguang
    pub fn new(session_id: Option<SessionId>) -> Self {
        Self {
            session_id,
            selected_format: SessionLogFormat::PlainText,
            state: SessionLogState::inactive(),
            pending: false,
            error: None,
        }
    }

    /// Clears old session state and resets the format selection to plain text, so switching sessions in the shared tool view never carries the previous `.cast` into the new session.
    ///
    /// @author kongweiguang
    pub fn set_session(&mut self, session_id: Option<SessionId>, cx: &mut Context<Self>) {
        if self.session_id != session_id {
            self.session_id = session_id;
            self.selected_format = SessionLogFormat::PlainText;
            self.state = SessionLogState::inactive();
            self.pending = false;
            self.error = None;
            cx.notify();
        }
    }

    /// Only log state snapshots of the current session are accepted, blocking late requests from overwriting the active target state;
    /// active recording syncs the real format, ensuring `.cast` recordings started via shortcut are faithfully presented in the panel.
    ///
    /// @author kongweiguang
    pub fn set_state(
        &mut self,
        session_id: &SessionId,
        state: SessionLogState,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        if state.active {
            self.selected_format = resolve_state_log_format(&state);
        }
        self.state = state;
        self.pending = false;
        self.error = None;
        cx.notify();
    }

    /// Format switching only happens when a target session exists, is not recording, and has no in-flight request, preventing fake states without a target or during recording.
    ///
    /// @author kongweiguang
    fn set_selected_format(&mut self, format: SessionLogFormat, cx: &mut Context<Self>) {
        if self.session_id.is_none()
            || self.state.active
            || self.pending
            || self.selected_format == format
        {
            return;
        }
        self.selected_format = format;
        cx.notify();
    }

    /// Reports explicit use case failures and restores operation buttons, never faking that logging started or stopped.
    pub fn set_error(
        &mut self,
        session_id: &SessionId,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.pending = false;
        self.error = Some(message.into());
        cx.notify();
    }

    /// Locks duplicate submissions while the logging use case request runs; the UI thread never waits on I/O.
    pub fn set_pending(&mut self, session_id: &SessionId, pending: bool, cx: &mut Context<Self>) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.pending = pending;
        cx.notify();
    }

    /// Returns whether the current session is actively recording, for the page-header recording indicator.
    ///
    /// @author kongweiguang
    pub fn is_active(&self) -> bool {
        self.state.active
    }

    /// Returns whether the current session has an in-flight start/stop request, preventing duplicate submissions.
    ///
    /// @author kongweiguang
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// Returns the real format of the active recording, or None when not recording.
    ///
    /// @author kongweiguang
    pub fn active_format(&self) -> Option<SessionLogFormat> {
        self.state
            .active
            .then(|| resolve_state_log_format(&self.state))
    }

    /// Publishes logging operations by session ID; the start action carries the currently selected format and no request is sent without an active target.
    ///
    /// @author kongweiguang
    fn emit_action(&self, action: LogAction, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let event = match action {
            LogAction::Start => TerminalLogEvent::Start {
                session_id,
                format: self.selected_format,
            },
            LogAction::Stop => TerminalLogEvent::Stop { session_id },
            LogAction::Refresh => TerminalLogEvent::Refresh { session_id },
        };
        cx.emit(event);
    }
}

impl Render for TerminalLogControls {
    /// Shows recording state, byte count, format switching, and operation buttons; the format control always occupies its slot and is only disabled (never hidden) while recording or busy, avoiding layout jitter.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let summary = log_status_summary(&self.state);
        let state_format = resolve_state_log_format(&self.state);
        let state_label = log_status_label(summary, state_format);
        let state_color = match summary {
            LogStatusSummary::Recording { .. } => theme.accent,
            LogStatusSummary::RecordingTruncated { .. }
            | LogStatusSummary::Truncated { .. }
            | LogStatusSummary::Failed { .. } => theme.error,
            LogStatusSummary::Saved { .. } | LogStatusSummary::NotRecording => theme.muted,
        };
        let failure = self.state.failure_reason.map(log_failure_label);
        let error = self.error.clone();
        let has_session = self.session_id.is_some();
        let format_locked = !has_session || self.state.active || self.pending;
        let active_format = if self.state.active {
            state_format
        } else {
            self.selected_format
        };
        div()
            .id("terminal-log-controls")
            .w_full()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .rounded_md()
            .bg(theme.panel)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(crate::locale::text("终端日志", "Terminal log"))
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(state_color)
                            .child(state_label),
                    ),
            )
            .when_some(failure, |panel, failure| {
                panel.child(div().text_size(px(11.)).text_color(theme.error).child(
                    crate::locale::text(
                        format!("{failure}；日志内容可能不完整"),
                        format!("{failure}; log contents may be incomplete."),
                    ),
                ))
            })
            .when_some(error, |panel, error| {
                panel.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.error)
                        .child(error),
                )
            })
            .child(
                div()
                    .id("terminal-log-format-selector")
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .children(
                        [
                            (
                                "terminal-log-format-plain",
                                SessionLogFormat::PlainText,
                                crate::locale::text("纯文本 (.log)", "Plain text (.log)"),
                            ),
                            (
                                "terminal-log-format-cast",
                                SessionLogFormat::AsciicastV2,
                                crate::locale::text("终端回放 (.cast)", "Terminal replay (.cast)"),
                            ),
                        ]
                        .into_iter()
                        .map(|(id, format, label)| {
                            let selected = active_format == format;
                            Button::new(id)
                                .compact()
                                .outline()
                                .flex_auto()
                                .min_w(px(0.))
                                .label(label)
                                .selected(selected)
                                .when(selected, |button| {
                                    button
                                        .bg(theme.surface_selected())
                                        .text_color(theme.selected_foreground)
                                })
                                .disabled(format_locked)
                                .on_click(cx.listener(move |controls, _: &ClickEvent, _, cx| {
                                    controls.set_selected_format(format, cx);
                                }))
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("terminal-log-start")
                            .compact()
                            .primary()
                            .label(if self.pending {
                                crate::locale::text("处理中…", "Working…")
                            } else {
                                crate::locale::text("开始记录", "Start recording")
                            })
                            .disabled(!has_session || self.pending || self.state.active)
                            .on_click(cx.listener(|controls, _: &ClickEvent, _, cx| {
                                controls.emit_action(LogAction::Start, cx);
                                controls.pending = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("terminal-log-stop")
                            .compact()
                            .label(crate::locale::text("停止并刷新", "Stop and refresh"))
                            .disabled(!has_session || self.pending || !self.state.active)
                            .on_click(cx.listener(|controls, _: &ClickEvent, _, cx| {
                                controls.emit_action(LogAction::Stop, cx);
                                controls.pending = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        icon_button(
                            "terminal-log-refresh",
                            gpui_kit::assets::IconName::RefreshCw,
                            crate::locale::text("刷新终端日志状态", "Refresh terminal log status"),
                        )
                        .with_size(gpui_kit::component::Size::Medium)
                        .disabled(!has_session || self.pending)
                        .on_click(cx.listener(
                            |controls, _: &ClickEvent, _, cx| {
                                controls.emit_action(LogAction::Refresh, cx);
                                controls.pending = true;
                                cx.notify();
                            },
                        )),
                    ),
            )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogStatusSummary {
    Recording { bytes_written: u64 },
    RecordingTruncated { bytes_written: u64 },
    Saved { bytes_written: u64 },
    Truncated { bytes_written: u64 },
    Failed { bytes_written: u64 },
    NotRecording,
}

/// Prefers the explicitly persisted recording format in the snapshot, with compatibility for legacy state carrying only the `.cast` path suffix.
///
/// @author kongweiguang
fn resolve_state_log_format(state: &SessionLogState) -> SessionLogFormat {
    if state.format == SessionLogFormat::AsciicastV2
        || state
            .path
            .as_deref()
            .is_some_and(|path| path.ends_with(".cast"))
    {
        SessionLogFormat::AsciicastV2
    } else {
        SessionLogFormat::PlainText
    }
}

/// Generates compact status copy from the state summary and recording format; `.cast` playback explicitly annotates the suffix while plain text stays concise.
///
/// @author kongweiguang
fn log_status_label(summary: LogStatusSummary, format: SessionLogFormat) -> SharedString {
    let is_cast = format == SessionLogFormat::AsciicastV2;
    match summary {
        LogStatusSummary::Recording { bytes_written } if is_cast => crate::locale::text(
            format!("记录中 (.cast) · {bytes_written} B"),
            format!("Recording (.cast) · {bytes_written} B"),
        ),
        LogStatusSummary::Recording { bytes_written } => crate::locale::text(
            format!("记录中 · {bytes_written} B"),
            format!("Recording · {bytes_written} B"),
        ),
        LogStatusSummary::RecordingTruncated { bytes_written } if is_cast => crate::locale::text(
            format!("记录中 (.cast)，内容已截断 · {bytes_written} B"),
            format!("Recording (.cast) is truncated · {bytes_written} B"),
        ),
        LogStatusSummary::RecordingTruncated { bytes_written } => crate::locale::text(
            format!("记录中，内容已截断 · {bytes_written} B"),
            format!("Recording is truncated · {bytes_written} B"),
        ),
        LogStatusSummary::Saved { bytes_written } if is_cast => crate::locale::text(
            format!("已保存 (.cast) · {bytes_written} B"),
            format!("Saved (.cast) · {bytes_written} B"),
        ),
        LogStatusSummary::Saved { bytes_written } => crate::locale::text(
            format!("已保存 · {bytes_written} B"),
            format!("Saved · {bytes_written} B"),
        ),
        LogStatusSummary::Truncated { bytes_written } if is_cast => crate::locale::text(
            format!("记录已截断 (.cast) · {bytes_written} B"),
            format!("Recording (.cast) was truncated · {bytes_written} B"),
        ),
        LogStatusSummary::Truncated { bytes_written } => crate::locale::text(
            format!("记录已截断 · {bytes_written} B"),
            format!("Recording was truncated · {bytes_written} B"),
        ),
        LogStatusSummary::Failed { bytes_written } if is_cast => crate::locale::text(
            format!("记录失败 (.cast) · {bytes_written} B"),
            format!("Recording (.cast) failed · {bytes_written} B"),
        ),
        LogStatusSummary::Failed { bytes_written } => crate::locale::text(
            format!("记录失败 · {bytes_written} B"),
            format!("Recording failed · {bytes_written} B"),
        ),
        LogStatusSummary::NotRecording => crate::locale::text("未记录", "Not recording"),
    }
}

/// Projects the use case's terminal log snapshot into bounded UI state, without depending on path existence or leaking file locations.
fn log_status_summary(state: &SessionLogState) -> LogStatusSummary {
    if state.active && state.truncated {
        LogStatusSummary::RecordingTruncated {
            bytes_written: state.bytes_written,
        }
    } else if state.active {
        LogStatusSummary::Recording {
            bytes_written: state.bytes_written,
        }
    } else if state.truncated {
        LogStatusSummary::Truncated {
            bytes_written: state.bytes_written,
        }
    } else if state.failure_reason.is_some() {
        LogStatusSummary::Failed {
            bytes_written: state.bytes_written,
        }
    } else if state.path.is_some() {
        LogStatusSummary::Saved {
            bytes_written: state.bytes_written,
        }
    } else {
        LogStatusSummary::NotRecording
    }
}

/// Maps internal failure enums to stable short hints, never bringing OS paths or low-level error strings into the UI.
fn log_failure_label(reason: SessionLogFailureReason) -> String {
    match reason {
        SessionLogFailureReason::QueueFull => {
            crate::locale::text("日志队列已满", "The log queue is full.").to_string()
        }
        SessionLogFailureReason::SequenceGap => {
            crate::locale::text("输出片段缺失", "An output chunk is missing.").to_string()
        }
        SessionLogFailureReason::WriterIo => {
            crate::locale::text("日志写入失败", "Writing the log failed.").to_string()
        }
        SessionLogFailureReason::WriterStopped => {
            crate::locale::text("日志写入器已停止", "The log writer stopped.").to_string()
        }
        SessionLogFailureReason::Shutdown => {
            crate::locale::text("应用正在关闭", "The application is shutting down.").to_string()
        }
        SessionLogFailureReason::RedactionSafetyLimit => crate::locale::text(
            "脱敏安全限制已触发",
            "The redaction safety limit was reached.",
        )
        .to_string(),
    }
}

#[derive(Clone, Copy)]
enum LogAction {
    Start,
    Stop,
    Refresh,
}

#[cfg(test)]
#[path = "../../../tests/unit/terminal_log_status.rs"]
mod tests;

//! 当前终端原始输出日志状态与 start/stop 操作按钮。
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

/// 日志控件只发布显式操作；start/stop/state 的异步执行由 Root 的日志 use case 负责。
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

/// 日志状态视图不访问文件系统，路径和原始终端内容不会直接暴露在工具栏。
pub struct TerminalLogControls {
    session_id: Option<SessionId>,
    selected_format: SessionLogFormat,
    state: SessionLogState,
    pending: bool,
    error: Option<String>,
}

impl EventEmitter<TerminalLogEvent> for TerminalLogControls {}

impl TerminalLogControls {
    /// 初始化为未启用状态与纯文本默认格式；服务没有装配时宿主应隐藏该控件而非显示空操作。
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

    /// 清除旧 session 状态并重置格式选择为纯文本，避免共享工具视图切会话时把上一次 `.cast` 带入新会话。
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

    /// 只接受当前 session 的日志状态快照，阻止迟到请求覆盖活动目标状态；
    /// 活动录制同步真实格式，确保通过快捷键启动的 `.cast` 录制在面板中如实呈现。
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

    /// 仅在存在目标会话、非录制且无在途请求时切换格式，防止无目标或录制期间产生虚假状态。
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

    /// 反馈明确的用例失败并恢复操作按钮，不伪造日志已启动或已停止。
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

    /// 请求运行中的日志用例时锁定重复提交，界面线程不等待 I/O。
    pub fn set_pending(&mut self, session_id: &SessionId, pending: bool, cx: &mut Context<Self>) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.pending = pending;
        cx.notify();
    }

    /// 返回当前会话是否处于活动录制态，供页头录制指示灯读取。
    ///
    /// @author kongweiguang
    pub fn is_active(&self) -> bool {
        self.state.active
    }

    /// 返回当前会话是否有在途启停请求，避免重复提交。
    ///
    /// @author kongweiguang
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// 返回活动录制对应的真实格式，未录制时为 None。
    ///
    /// @author kongweiguang
    pub fn active_format(&self) -> Option<SessionLogFormat> {
        self.state
            .active
            .then(|| resolve_state_log_format(&self.state))
    }

    /// 按会话 ID 发布日志操作；启动动作携带当前所选格式，缺少活动目标时不发送请求。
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
    /// 展示录制状态、字节数、格式切换与操作按钮；格式控件常驻占位，录制或忙碌时仅禁用不隐藏，避免布局抖动。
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

/// 优先读取快照中显式持久化的录制格式，并兼容仅携带 `.cast` 路径后缀的历史状态。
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

/// 按状态摘要与录制格式生成紧凑状态文案；`.cast` 回放显式标注后缀，纯文本保持简洁原样。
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

/// 将 use case 的终端日志快照投影为有限 UI 状态，不依赖路径存在或泄露文件位置。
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

/// 将内部失败枚举映射成稳定简短提示，不把 OS 路径或低层错误串带入 UI。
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

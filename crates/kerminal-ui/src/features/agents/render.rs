//! The compact entry page, history list, preview for sending, and status feedback in the right rail of the agent.
//!
//! @author kongweiguang

use chrono::{DateTime, Local};
use gpui_kit::{
    ClickEvent, Context, InteractiveElement as _, IntoElement, KeyDownEvent, Pixels, Render,
    StatefulInteractiveElement as _, Window,
    assets::IconName,
    component::{
        Disableable, Icon,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        input::{Escape, Input},
        menu::{DropdownMenu as _, PopupMenuItem},
        scroll::ScrollableElement as _,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_core::model::{
    agents::{AgentProvider, AgentSessionScope, AgentSessionStatus},
    identity::AgentSessionId,
    sessions::SessionLifecycle,
};
use kerminal_core::{
    PublicErrorCode,
    agents::{
        AgentHistoryMode, AgentResumeCapability, AgentResumeRecoveryStatus, AgentSessionView,
    },
};

use crate::locale::UiLanguage;
use crate::theme::ThemeTokens;

#[cfg(test)]
use super::header::{
    TerminalExitProjection, TerminalStatusTone, should_render_continue, terminal_exit_message,
    terminal_exit_projection, terminal_header_status, terminal_header_status_row,
};
use super::{
    AgentArchiveConfirmationOwner, AgentPanelEvent, AgentPendingSendPreview, AgentRenameTarget,
    AgentSendHistoryMetadata, AgentSendOutcome, AgentTerminalFeedback, AgentTerminalFeedbackSource,
    AgentsPanel, header::header_session_title,
};

/// It includes a stable identity for the historical filtering button, support for both languages, and real-time counting functions. The theme and GPUI context are still explicitly passed in as parameters.
///
/// @author kongweiguang
struct HistoryFilterOption {
    id: &'static str,
    label_zh: &'static str,
    label_en: &'static str,
    description_zh: &'static str,
    description_en: &'static str,
    count: usize,
    mode: AgentHistoryMode,
}

/// The History section displays three complete rows by default. The height of the viewport is fixed, and the number of records displayed cannot be changed without affecting the position of the upper entry.
const HISTORY_VISIBLE_ROWS: usize = 3;

/// The right side of the list always contains a scrollbar-suitable space. This space is aligned
/// with the width of the Kit scrollbar, and does not scale with the rem size. This ensures that
/// when there are three or four items listed, the text remains horizontally arranged.
const HISTORY_SCROLLBAR_GUTTER: Pixels = px(16.);

/// Two lines of compact text: The first line contains the title and other persistent elements,
/// using the same height as the actual button. The second line contains information about identity
/// and status. Both normal and renamed states are processed with the same precision; the height of
/// the input fields is also taken into account, ensuring that buttons aren’t stretched or cut too
/// much due to the varying lengths of individual elements.
///
/// @author kongweiguang
fn history_row_height(theme: ThemeTokens, rem: Pixels) -> Pixels {
    // The total height of p_2 is 1rem. A gap of gap_1 is maintained between the two rows, ensuring that the header row and identity row do not overlap each other.
    let padding = rem * 1.0;
    let row_gap = rem * 0.25;
    // The management button uses the default 2rem icon size. Even when the font size is increased to text_sm, it still remains in the same line of text.
    let first_row = (rem * 2.)
        .max(theme.text_sm * 1.5)
        .max(theme.metrics.control_height);
    // The second line of text has a fixed height of 1.25 lines. The minimum font size of 14px ensures that even at smaller sizes, the clickable text remains readable.
    let second_row = (theme.text_xs * 1.25).max(px(14.));
    (padding + first_row + row_gap + second_row).ceil()
}

/// The height of the viewport remains constant, being equal to the height of three lines. The line-based list has no outer border, and therefore no compensation is provided for the absence of upper and lower borders.
///
/// @author kongweiguang
fn history_viewport_height(theme: ThemeTokens, rem: Pixels) -> Pixels {
    history_row_height(theme, rem) * HISTORY_VISIBLE_ROWS as f32
}

/// The historical cursor behavior only switches between the selected state and the hovering state.
/// In other words, selection takes precedence over hovering, ensuring that “attached” and “past the
/// cursor” have distinct meanings.
///
/// @author kongweiguang
fn history_row_surface(theme: ThemeTokens, active: bool, hovered: bool) -> gpui_kit::Hsla {
    if active {
        theme.surface_selected()
    } else if hovered {
        theme.surface_hover()
    } else {
        theme.panel.alpha(0.)
    }
}

/// The row separator line is positioned using absolute positioning, and does not contribute to the
/// overall row height budget. The left and right margins are reduced accordingly, ensuring that the
/// separator line remains visible without covering the entire row. This also prevents the separator
/// line from being obscured when the scroll bar appears.
///
/// @author kongweiguang
fn history_row_separator(theme: ThemeTokens, rem: Pixels) -> impl IntoElement {
    div()
        .absolute()
        .left(rem * 0.5)
        .right(HISTORY_SCROLLBAR_GUTTER)
        .bottom(px(0.))
        .h(px(1.))
        .bg(theme.border.opacity(0.5))
}

/// Second line of identity information: The current target filters out duplicate entries. Only
/// those that have been fully filtered are included in the result. The complete identity
/// information still retains the “scope” field, which is used in tooltips and for easy access by
/// users.
///
/// @author kongweiguang
fn history_metadata_text(
    provider: &str,
    scope: &str,
    time: &str,
    mode: AgentHistoryMode,
    is_current_target: bool,
) -> (String, String) {
    let full = format!("{provider} · {scope} · {time}");
    // All visible rows in the current target filter belong to the current target. Duplicate entries
    // contain no useful information. However, in case a row does not belong to the current target,
    // the “scope” parameter is still retained, to avoid any potential issues related to identity
    // verification.
    let display = if mode == AgentHistoryMode::CurrentTarget && is_current_target {
        format!("{provider} · {time}")
    } else {
        full.clone()
    };
    (display, full)
}

impl Render for AgentsPanel {
    /// The root container exposes the material of the unique tool host. The Agent terminal and
    /// cards continue to use their respective surfaces. Faults in the running terminal are
    /// displayed exclusively on the top bar status line, without being repeated at the bottom.
    /// Errors or cancelable states are indicated by a bottom overlay bar, ensuring that they do not
    /// crowd the centrally positioned entrance bar above.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        let terminal_attached = has_selected_agent_terminal_surface(self.selected_view());
        let has_send_section =
            self.pending_send.is_some() || !self.visible_send_history().is_empty();

        let mut panel = div()
            .id("agents-panel")
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.tool_panel_surface)
            .text_color(theme.foreground);
        if terminal_attached {
            panel = panel.child(self.render_header(theme, terminal_attached, cx));
        }

        if let Some(view) = self.selected_view()
            && let Some(recovery) = &view.resume_recovery
        {
            panel = panel.child(self.render_recovery_banner(
                view.session.agent_session_id.clone(),
                header_session_title(view),
                recovery.status,
                theme,
                cx,
            ));
        }

        if !terminal_attached {
            panel = panel
                .relative()
                .h_full()
                .min_h(px(0.))
                .child(self.render_landing_content(theme, window.rem_size(), cx));
        }

        if has_send_section {
            panel = panel.child(self.render_pending_send(theme, cx));
        }
        // The failure of the running terminal is uniquely presented in the top bar #agents-terminal-status-row. This section only serves as a fallback for non-running terminals.
        if !terminal_attached && let Some(feedback) = self.visible_terminal_feedback() {
            panel = panel.child(render_terminal_feedback(theme, feedback.message.clone()));
        }
        if let Some(status) = self
            .status
            .clone()
            .filter(|status| !terminal_attached || !is_terminal_success_notice(status))
        {
            let cancel_button =
                self.operation_cancellation.as_ref().map(|cancellation| {
                    let cancel_requested = cancellation.is_cancelled();
                    let (label_zh, label_en, tooltip_zh, tooltip_en) = if cancel_requested {
                        (
                            "正在取消…",
                            "Cancelling…",
                            "正在等待当前操作回执。",
                            "Waiting for the current operation result.",
                        )
                    } else {
                        (
                            "取消操作",
                            "Cancel operation",
                            "请求取消；界面会等待实际结果。",
                            "Request cancellation; the panel will wait for the actual result.",
                        )
                    };
                    Button::new("agents-cancel-operation")
                        .compact()
                        .secondary()
                        .label(crate::locale::text(label_zh, label_en))
                        .tooltip(crate::locale::text(tooltip_zh, tooltip_en))
                        .accessibility_label(crate::locale::text(label_zh, label_en))
                        .disabled(cancel_requested)
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.cancel_agent_operation(cx)
                        }))
                });
            let launcher_settings_button = self.launcher_setup_prompt.then(|| {
                self.render_launcher_settings_button(
                    "agents-failure-launcher-settings",
                    "检查设置",
                    "Review settings",
                    cx,
                )
            });
            panel = panel.child(render_status(
                theme,
                status,
                cancel_button,
                launcher_settings_button,
                !terminal_attached,
            ));
        }
        panel
    }
}

impl AgentsPanel {
    /// Present the next steps of the Pending/Unknown state directly, and indicate the session title associated with them. This prevents misjudgment of objects in multi-session scenarios.
    ///
    /// @author kongweiguang
    fn render_recovery_banner(
        &self,
        id: AgentSessionId,
        session_title: String,
        status: AgentResumeRecoveryStatus,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title_zh, title_en) = match status {
            AgentResumeRecoveryStatus::Pending => ("恢复待核对", "Recovery needs readback"),
            AgentResumeRecoveryStatus::Unknown => ("恢复结果未知", "Recovery result unknown"),
        };
        let session_tooltip = session_title.clone();
        div()
            .id("agents-recovery-banner")
            .flex_shrink_0()
            .mx(theme.metrics.gap)
            .mt(theme.metrics.gap / 2.)
            .p(theme.metrics.gap)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.warning.opacity(0.35))
            .bg(theme.content_surface())
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .flex_none()
                            .text_size(theme.text_xs)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.warning)
                            .child(crate::locale::text(title_zh, title_en)),
                    )
                    .child(
                        div()
                            .id("agents-recovery-session-title")
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(theme.text_xs)
                            .text_color(theme.foreground)
                            .child(session_title)
                            .tooltip(move |window, cx| {
                                Tooltip::new(session_tooltip.clone()).build(window, cx)
                            }),
                    ),
            )
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "核对仅处理原恢复事务，不启动新的 CLI。待核对期间不能改名或删除记录；可保留记录并先执行“核对恢复”。",
                        "Check only the original recovery without starting another CLI. Rename and deletion stay locked until verified; keep the record and reconcile first.",
                    )),
            )
            .child(
                Button::new("agents-reconcile-recovery")
                    .compact()
                    .secondary()
                    .label(crate::locale::text("核对恢复", "Reconcile recovery"))
                    .disabled(self.busy || self.loading || !self.sessions_verified)
                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        if panel.ensure_recovery_selection(&id, cx) && panel.can_reconcile_selected()
                        {
                            panel.reconcile_agent(id.clone(), cx);
                        }
                    })),
            )
    }

    /// Only errors of agents that are still selected and in the running state will be written to this panel. Late results of sessions that have been switched or archived will be discarded.
    ///
    /// @author kongweiguang
    pub fn report_terminal_failure(
        &mut self,
        agent_session_id: &AgentSessionId,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.selected_agent.as_ref() != Some(agent_session_id) {
            return;
        }
        self.record_terminal_feedback(AgentTerminalFeedback {
            agent_session_id: agent_session_id.clone(),
            message,
            source: AgentTerminalFeedbackSource::RuntimeFailure,
        });
        cx.notify();
    }

    /// Root separates the typed feedback related to terminal operations from the business status. Late operations are not rejected, thereby avoiding the need to cover up real runtime failures.
    ///
    /// @author kongweiguang
    pub fn report_terminal_operation_failure(
        &mut self,
        agent_session_id: &AgentSessionId,
        code: PublicErrorCode,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.selected_agent.as_ref() != Some(agent_session_id) {
            return;
        }
        let requires_exit_readback =
            AgentTerminalFeedbackSource::OperationFailure(code).clears_after_confirmed_exit();
        self.record_terminal_feedback(AgentTerminalFeedback {
            agent_session_id: agent_session_id.clone(),
            message,
            source: AgentTerminalFeedbackSource::OperationFailure(code),
        });
        if requires_exit_readback {
            self.reload(cx);
        }
        cx.notify();
    }

    /// The content of the entry and history panels is left blank for consistency; the columns are
    /// limited in maximum width to avoid repeated indentation when the docking direction and
    /// density change. The entry and history are vertically centered within the available height;
    /// the history viewport always has three rows high. Changes to the number of records,
    /// filtering, refreshing, and error reading only affect the viewport itself, without moving the
    /// upper entry. When the content exceeds the viewport height, it is scrollable outside the
    /// viewport. The centered container only ensures a minimum height and does not cut off any
    /// excess content. The content layer must be prevented from shrinking using flex: panel_content
    /// is flex_col. By default, shrink will push the tall content back into the viewport height,
    /// while justify_center will then trim the column tops out of the scrollable area, preventing
    /// the outer layer from accessing the actual content height.
    ///
    /// @author kongweiguang
    fn render_landing_content(
        &self,
        theme: ThemeTokens,
        rem: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        crate::ui_surface::panel_content(theme)
            .id("agents-landing-scroll")
            .debug_selector(|| "rr-agent-landing-scroll".into())
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(
                div()
                    .id("agents-landing-scroll-content")
                    .debug_selector(|| "rr-agent-landing-scroll-content".into())
                    .w_full()
                    .min_h(relative(1.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("agents-landing-column")
                            .debug_selector(|| "rr-agent-landing-column".into())
                            .w_full()
                            .max_w(px(320.))
                            .flex_shrink_0()
                            .py(theme.metrics.gap)
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.panel_padding)
                            .child(self.render_launcher(theme, cx))
                            .child(self.render_session_history(theme, rem, cx)),
                    ),
            )
    }

    /// The recovery prompt may remain visible during the asynchronous refresh process. It is necessary to recheck the original session identity and the current list/operation status before proceeding.
    ///
    /// @author kongweiguang
    fn ensure_recovery_selection(
        &mut self,
        expected_id: &kerminal_core::model::identity::AgentSessionId,
        cx: &mut Context<Self>,
    ) -> bool {
        let failure = if self.selected_agent.as_ref() != Some(expected_id) {
            Some((
                "所选 Agent 已变化，请重新选择该会话后核对恢复。",
                "The selected Agent changed. Select the session again to reconcile.",
            ))
        } else if self.busy {
            Some((
                "另一个 Agent 操作正在进行。",
                "Another Agent action is in progress.",
            ))
        } else if self.loading {
            Some((
                "Agent 列表正在刷新，请稍后重试。",
                "The Agent list is refreshing.",
            ))
        } else if !self.sessions_verified {
            Some((
                "Agent 列表不可用，请刷新后重试。",
                "The Agent list is unavailable. Refresh and try again.",
            ))
        } else {
            match self.selected_view() {
                Some(view) if view.session.status != AgentSessionStatus::Archived => None,
                Some(_) => Some((
                    "已删除记录不能执行此操作。",
                    "Deleted records cannot use this action.",
                )),
                None => Some((
                    "所选 Agent 已不存在，请刷新列表。",
                    "The selected Agent no longer exists.",
                )),
            }
        };
        if let Some((zh, en)) = failure {
            self.show_action_notice(zh, en, cx);
            false
        } else {
            true
        }
    }

    /// The “Pending Verification” status only allows the original verification process to be carried out. This prevents the “Continue” button from being used to initiate a second CLI session.
    ///
    /// @author kongweiguang
    fn can_reconcile_selected(&self) -> bool {
        self.selected_view().is_some_and(agent_can_reconcile)
    }

    /// Expired operations will not automatically become silent or select a new target. The specific reasons should be indicated in the panel’s status section.
    ///
    /// @author kongweiguang
    pub(super) fn show_action_notice(&mut self, zh: &str, en: &str, cx: &mut Context<Self>) {
        self.status = Some(crate::locale::text(zh, en).to_string());
        cx.notify();
    }

    /// The selector and the startup action are separated by the `theme.metrics.gap` symbol. Both
    /// maintain their original rounded corners and consistent row height. Empty directories can
    /// still be accessed through the selection menu for custom configuration management.
    ///
    /// @author kongweiguang
    fn render_launcher(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("agents-launcher")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .child(self.render_new_chat_target(theme))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.render_launcher_selector(theme, cx)),
                    )
                    .child({
                        // The "Enter" button at the top always creates a new session. Running
                        // sessions can only be explicitly continued from the historical list below.
                        // Therefore, only one main button is kept here, and there is no need to
                        // switch between primary and secondary buttons for temporary selection.
                        Button::new("agents-launcher-start")
                            .compact()
                            .primary()
                            .flex_none()
                            .rounded(theme.control_radius)
                            .min_w(theme.metrics.control_height * 1.75)
                            .h(theme.metrics.control_height + theme.metrics.gap * 1.5)
                            .accessibility_label(crate::locale::text("启动 Agent", "Start Agent"))
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .line_height(relative(1.25))
                                    .font_weight(gpui_kit::FontWeight::NORMAL)
                                    .child(crate::locale::text("进入", "Start")),
                            )
                            .disabled(!self.can_create_with_selected_launcher())
                            .on_click(
                                cx.listener(|panel, _: &ClickEvent, _, cx| panel.create_agent(cx)),
                            )
                    }),
            )
            .when_some(self.launcher_load_error.as_ref(), |element, error| {
                let retry_enabled =
                    !self.busy && !self.launcher_selection_busy && !self.launcher_catalog_loading;
                element.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .child(crate::locale::text(
                                    format!("无法读取 Launcher 配置：{error}"),
                                    format!("Could not read launcher settings: {error}"),
                                )),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap_1()
                                .child(
                                    Button::new("agents-launcher-catalog-retry")
                                        .compact()
                                        .ghost()
                                        .label(crate::locale::text("重试", "Retry"))
                                        .disabled(!retry_enabled)
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.reload_launcher_catalog(cx)
                                        })),
                                )
                                .child(self.render_launcher_settings_button(
                                    "agents-launcher-load-error-settings",
                                    "设置",
                                    "Settings",
                                    cx,
                                )),
                        ),
                )
            })
            .when_some(self.launcher_selection_error.as_ref(), |element, error| {
                let retry_enabled = !self.busy && !self.launcher_selection_busy;
                element.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .text_size(theme.text_xs)
                                .text_color(theme.warning)
                                .child(crate::locale::text(
                                    format!("选择未保存：{error}"),
                                    format!("Selection was not saved: {error}"),
                                )),
                        )
                        .child(
                            Button::new("agents-launcher-retry")
                                .compact()
                                .ghost()
                                .label(crate::locale::text("重试", "Retry"))
                                .disabled(!retry_enabled)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.retry_launcher_selection(cx)
                                })),
                        ),
                )
            })
    }

    /// Please leave the configuration of the entry point to Root. The panel neither modifies preferences directly, nor attempts to guess the specific reasons for the failure to start.
    ///
    /// @author kongweiguang
    fn render_launcher_settings_button(
        &self,
        id: &'static str,
        label_zh: &'static str,
        label_en: &'static str,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .compact()
            .ghost()
            .label(crate::locale::text(label_zh, label_en))
            .accessibility_label(crate::locale::text(label_zh, label_en))
            .tooltip(crate::locale::text(
                "若错误涉及启动命令或参数，可搜索“Agent 启动器”检查配置；不会自动切换或重试。",
                "If the error involves the launch command or arguments, review Agent Launcher settings. No automatic switch or retry is performed.",
            ))
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                cx.emit(AgentPanelEvent::OpenAgentLauncherSettings);
            }))
    }

    /// Continue to follow the directory order and install the snapshot. The icons should be colored
    /// from `ThemeTokens::accent`, and any unnecessary opaque boxes should be removed. Keep
    /// `theme.control_radius` intact and align it with the left border.
    ///
    /// @author kongweiguang
    fn render_launcher_selector(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected_key = self.launcher_key.clone();
        let options = self
            .launcher_catalog
            .as_ref()
            .map(|catalog| {
                catalog
                    .options
                    .iter()
                    .map(|option| {
                        (
                            option.key.clone(),
                            option.label.clone(),
                            option.provider,
                            catalog.installation_for(option.provider),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let selected_provider = selected_key.as_ref().and_then(|key| {
            options
                .iter()
                .find(|(option_key, _, _, _)| option_key == key)
                .map(|(_, _, provider, _)| *provider)
        });
        let selected_installation = selected_key.as_ref().and_then(|key| {
            options
                .iter()
                .find(|(option_key, _, _, _)| option_key == key)
                .and_then(|(_, _, _, installation)| *installation)
        });
        let selected_icon = selected_provider.map_or(IconName::Bot, launcher_icon);
        let selected_descriptor = selected_provider
            .map(|provider| launcher_status_descriptor(provider, selected_installation));
        let label = selected_key
            .as_ref()
            .and_then(|key| {
                options
                    .iter()
                    .find(|(option_key, _, _, _)| option_key == key)
                    .map(|(_, label, _, _)| label.clone())
            })
            .unwrap_or_else(|| {
                if self.launcher_catalog_loading {
                    crate::locale::text("正在读取 Agent 选项…", "Loading Agent options…")
                        .to_string()
                } else if self.launcher_load_error.is_some() {
                    crate::locale::text("Agent 选项不可用", "Agent options unavailable").to_string()
                } else if self
                    .launcher_catalog
                    .as_ref()
                    .is_some_and(|catalog| catalog.options.is_empty())
                {
                    crate::locale::text("未配置 Agent", "No Agent configured").to_string()
                } else {
                    crate::locale::text("选择 Agent", "Select an Agent").to_string()
                }
            });
        let accessibility_detail = selected_descriptor
            .as_deref()
            .map_or_else(String::new, |detail| format!(" · {detail}"));
        let accessibility_label = crate::locale::text(
            format!("选择 Agent · {label}{accessibility_detail}"),
            format!("Select an Agent · {label}{accessibility_detail}"),
        );
        let tooltip_text = format!(
            "{}\n{}",
            accessibility_label,
            self.launcher_technical_detail()
        );
        let entity = cx.entity().clone();
        let disabled = self.busy || self.launcher_selection_busy || self.launcher_catalog_loading;
        let scale = theme.text_body.as_f32() / 14.;

        Button::new("agents-launcher-selector")
            .compact()
            .secondary()
            .outline()
            .rounded(theme.control_radius)
            .px(theme.metrics.panel_padding)
            .w_full()
            .min_w(px(0.))
            .h(theme.metrics.control_height + theme.metrics.gap * 1.5)
            .dropdown_caret(true)
            .debug_selector(|| "rr-agent-picker".into())
            .accessibility_label(accessibility_label)
            .tooltip(tooltip_text)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .debug_selector(|| "rr-agent-launcher-icon".into())
                            .size(theme.metrics.icon_size)
                            .flex_none()
                            .text_color(theme.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(selected_icon).size(theme.metrics.icon_size)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap_0()
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .line_height(relative(1.25))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(label),
                            )
                            .when_some(selected_descriptor, |element, detail| {
                                element.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .text_size(theme.text_xs)
                                        .line_height(relative(1.25))
                                        .text_color(theme.subtle)
                                        .child(launcher_installation_dot(
                                            theme,
                                            selected_installation,
                                        ))
                                        .child(detail),
                                )
                            }),
                    ),
            )
            .disabled(disabled)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = crate::ui_popup::agent_launcher_menu(menu, theme);
                for (key, label, provider, installation) in &options {
                    let selected = selected_key.as_ref() == Some(key);
                    let key = key.clone();
                    let label = label.clone();
                    let provider = *provider;
                    let installation = *installation;
                    let entity = entity.clone();
                    let detail = launcher_menu_descriptor(provider, installation);
                    let icon = launcher_icon(provider);
                    let option_id = format!("agents-launcher-option-{}", key.as_str());
                    let option_accessibility_label = format!("{} · {}", label, detail);
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| {
                            div()
                                .id(option_id.clone())
                                .debug_selector(|| "rr-agent-launcher-option".into())
                                .aria_label(option_accessibility_label.clone())
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(theme.metrics.control_height)
                                .py(theme.metrics.gap / 2.)
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap)
                                .child(
                                    div()
                                        .size(theme.metrics.icon_size)
                                        .flex_none()
                                        .text_color(theme.accent)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(Icon::new(icon).size(theme.metrics.icon_size)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap_0()
                                        .child(
                                            div()
                                                .w_full()
                                                .text_size(theme.text_sm)
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .child(label.clone()),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .text_size(theme.text_xs)
                                                .line_height(relative(1.25))
                                                .text_color(theme.subtle)
                                                .child(launcher_installation_dot(
                                                    theme,
                                                    installation,
                                                ))
                                                .child(detail.clone()),
                                        ),
                                )
                        })
                        .checked(selected)
                        .on_click(move |_, _, app| {
                            let key = key.clone();
                            entity.update(app, |panel, cx| panel.select_launcher(key, cx));
                        }),
                    );
                }
                let manage_entity = entity.clone();
                menu = menu.item(PopupMenuItem::separator());
                menu.item(
                    PopupMenuItem::element(move |_, _| {
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Icon::new(IconName::Settings2)
                                    .size(theme.metrics.icon_size)
                                    .text_color(theme.muted),
                            )
                            .child(crate::locale::text(
                                "管理自定义 Agent…",
                                "Manage custom Agents…",
                            ))
                    })
                    .on_click(move |_, _, app| {
                        manage_entity.update(app, |_panel, cx| {
                            cx.emit(AgentPanelEvent::OpenCustomAgentManager);
                        });
                    }),
                )
            })
            .available_height(px(152. * scale), px(320. * scale))
            .offset(px(6.))
            .trigger_width(px(220. * scale), px(320. * scale))
    }

    /// The details of the target and launch command remain at a secondary level. Any unnecessary buttons that don’t require interaction have been removed, replaced by non-interactive icons and tooltips.
    ///
    /// @author kongweiguang
    fn render_new_chat_target(&self, theme: ThemeTokens) -> impl IntoElement {
        let summary = self.target_summary.as_deref().or_else(|| {
            self.candidate
                .as_ref()
                .map(|candidate| candidate.label.as_str())
        });
        let target_label = summary
            .map(str::to_owned)
            .unwrap_or_else(|| crate::locale::text("未绑定终端", "Unbound").to_string());
        let target_tooltip = target_label.clone();
        let detail_tooltip = self.launcher_technical_detail();
        div()
            .w_full()
            .px_1()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(theme.metrics.icon_size)
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .overflow_hidden()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text("当前目标 ·", "Current target · "))
                    .child(
                        div()
                            .id("agents-new-chat-target")
                            .flex_1()
                            .min_w(px(0.))
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_weight(gpui_kit::FontWeight::NORMAL)
                            .text_color(theme.muted)
                            .tooltip(move |window, cx| {
                                Tooltip::new(target_tooltip.clone()).build(window, cx)
                            })
                            .child(target_label),
                    ),
            )
            .child(
                div()
                    .id("agents-launcher-details")
                    .flex_none()
                    .size(theme.metrics.icon_size)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme.muted)
                    .child(Icon::new(IconName::Info).size(theme.text_xs))
                    .tooltip(move |window, cx| {
                        Tooltip::new(detail_tooltip.clone()).build(window, cx)
                    }),
            )
    }

    /// The details section only displays the original custom commands or built-in startup parameters. This helps prevent the target identity from being mixed together with the other startup commands.
    ///
    /// @author kongweiguang
    fn launcher_technical_detail(&self) -> String {
        self.launcher_catalog
            .as_ref()
            .and_then(|catalog| {
                self.launcher_key.as_ref().and_then(|key| {
                    catalog
                        .custom_command_for_display(key)
                        .map(str::to_owned)
                        .or_else(|| {
                            catalog
                                .options
                                .iter()
                                .find(|option| &option.key == key)
                                .map(|option| launcher_command_detail(option.provider))
                        })
                })
            })
            .map(|command| {
                crate::locale::text(
                    format!("启动命令：{command}"),
                    format!("Command: {command}"),
                )
                .to_string()
            })
            .unwrap_or_else(|| {
                crate::locale::text("未选择启动器", "No launcher selected").to_string()
            })
    }

    /// Only the current key in the directory can be used to start the process, to avoid failures during saving or reverting to another Agent due to external changes.
    ///
    /// @author kongweiguang
    pub(super) fn can_create_with_selected_launcher(&self) -> bool {
        !self.busy
            && !self.launcher_selection_busy
            && !self.launcher_catalog_loading
            && !self.loading
            && self.sessions_verified
            && self.launcher_catalog.as_ref().is_some_and(|catalog| {
                self.launcher_key
                    .as_ref()
                    .is_some_and(|key| catalog.options.iter().any(|option| &option.key == key))
            })
    }

    /// Two-stage filtering is utilized for reuse `segmented_tab_bar`; rounded corners are used, and no shadows are added. Long texts can be truncated, with complete instructions provided along with the text.
    ///
    /// @author kongweiguang
    fn render_history_filter(
        &self,
        option: HistoryFilterOption,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let HistoryFilterOption {
            id,
            label_zh,
            label_en,
            description_zh,
            description_en,
            count,
            mode,
        } = option;
        let selected = self.history_mode == mode;
        let foreground = if selected {
            theme.foreground
        } else {
            theme.muted
        };
        let label =
            history_filter_display_text(crate::locale::text(label_zh, label_en).as_ref(), count);
        let description = crate::locale::text(description_zh, description_en).to_string();
        let accessibility_label = format!("{description} · {count}");

        Button::new(id)
            .compact()
            .ghost()
            .flex_shrink_1()
            .min_w(px(0.))
            .h(theme.metrics.control_height - px(4.))
            .p_0()
            .accessibility_label(accessibility_label)
            .tooltip(description)
            .child(
                div()
                    .h_full()
                    .min_w(px(0.))
                    .rounded(theme.radius_sm)
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(theme.metrics.gap * 0.75)
                    .when(selected, |element| element.bg(theme.panel))
                    .child(
                        div()
                            .min_w(px(0.))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.25))
                            .font_weight(if selected {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(foreground)
                            .child(label),
                    ),
            )
            .on_click(
                cx.listener(move |panel, _: &ClickEvent, _, cx| panel.set_history_mode(mode, cx)),
            )
    }

    /// In the historical section, titles, refresh options, and segment filtering mechanisms are all
    /// arranged in the same alignment. Narrow columns allow for more compact filtering options
    /// while still maintaining complete and accessible names. The refresh progress is displayed
    /// next to the title button, while the original list layout remains intact. The error section
    /// maintains its scrolling state despite any successful retries.
    ///
    /// @author kongweiguang
    fn render_session_history(
        &self,
        theme: ThemeTokens,
        rem: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut history = div()
            .id("agents-session-history")
            .w_full()
            .pt_1()
            .pb_2()
            .flex()
            .flex_col()
            .gap_1();
        let refresh_disabled = self.loading
            || self.busy
            || self.launcher_catalog_loading
            || self.launcher_selection_busy;
        history = history.child(
            div()
                .id("agents-history-heading")
                .debug_selector(|| "rr-agent-history-heading".into())
                .w_full()
                .mb_1()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(theme.metrics.icon_size)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .flex()
                        .items_center()
                        .text_size(theme.text_sm)
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(crate::locale::text("对话", "Chats")),
                )
                .child(
                    Button::new("agents-history-refresh")
                        .compact()
                        .ghost()
                        .w(theme.metrics.control_height)
                        .h(theme.metrics.control_height)
                        .icon(IconName::RefreshCw)
                        .loading(self.loading)
                        .accessibility_label(crate::locale::text("刷新会话", "Refresh chats"))
                        .tooltip(crate::locale::text("刷新会话", "Refresh chats"))
                        .disabled(refresh_disabled)
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.reload_all(cx))),
                )
                .child(
                    crate::ui_surface::segmented_tab_bar(theme)
                        .id("agents-history-filter")
                        .flex_shrink_1()
                        .child(self.render_history_filter(
                            HistoryFilterOption {
                                id: "agents-history-current",
                                label_zh: "当前目标",
                                label_en: "Current target",
                                description_zh: "当前目标会话",
                                description_en: "Chats for the current target",
                                count: self.current_target_count,
                                mode: AgentHistoryMode::CurrentTarget,
                            },
                            theme,
                            cx,
                        ))
                        .child(self.render_history_filter(
                            HistoryFilterOption {
                                id: "agents-history-all",
                                label_zh: "全部",
                                label_en: "All",
                                description_zh: "全部未删除会话",
                                description_en: "All active chats",
                                count: self.all_count,
                                mode: AgentHistoryMode::All,
                            },
                            theme,
                            cx,
                        )),
                ),
        );
        let mut body = div()
            .id("agents-history-body")
            .debug_selector(|| "rr-agent-history-body".into())
            .w_full()
            .h(history_viewport_height(theme, rem))
            .min_h(px(0.))
            .flex()
            .flex_col();
        if !self.loading && !self.sessions_verified {
            let error = self.history_load_error.clone().unwrap_or_else(|| {
                crate::locale::text("暂时无法读取会话。", "Chats are temporarily unavailable.")
                    .to_string()
            });
            body = body.child(
                div()
                    .id("agent-history-error")
                    .debug_selector(|| "rr-agent-history-error".into())
                    .flex_shrink_0()
                    .max_h(px(96.))
                    .overflow_y_scroll()
                    .p(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .bg(theme.content_surface())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .text_size(theme.text_xs)
                    .text_color(theme.warning)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .when(!self.visible_session_ids.is_empty(), |element| {
                                element.child(crate::locale::text(
                                    "刷新失败，保留上次结果。",
                                    "Refresh failed; previous results are preserved.",
                                ))
                            })
                            .child(error),
                    )
                    .child(
                        Button::new("agents-refresh")
                            .compact()
                            .ghost()
                            .label(crate::locale::text("重试", "Retry"))
                            .disabled(refresh_disabled)
                            .on_click(
                                cx.listener(|panel, _: &ClickEvent, _, cx| panel.reload_all(cx)),
                            ),
                    ),
            );
        }
        if self.visible_session_ids.is_empty() {
            if !self.loading && !self.sessions_verified {
                return history.child(body);
            }
            return history.child(body.child(self.render_empty_state(theme)));
        }
        // The tabular layout removes the border and background color of the cells, leaving only the
        // vertical separator lines between them. The outer viewport maintains a stable “debug”
        // state, while the inner scrolling container uses Kit-style scroll bars. A gutter is always
        // reserved to the right side of the text content; this ensures that the scroll bar doesn’t
        // overlap the text when it appears. By gathering all visible rows at once, we avoid
        // unnecessary iterations and conflicting calculations related to filtering conditions,
        // thereby preventing inconsistent determination of the last row’s separator line.
        let visible: Vec<&AgentSessionView> = self
            .sessions
            .iter()
            .filter(|view| {
                self.visible_session_ids
                    .contains(&view.session.agent_session_id)
            })
            .collect();
        let visible_count = visible.len();
        let mut rows = div()
            .id("agents-session-list")
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_y_scrollbar();
        for (visible_index, view) in visible.into_iter().enumerate() {
            rows = rows.child(self.render_session_row(
                view,
                visible_index + 1 < visible_count,
                theme,
                rem,
                cx,
            ));
        }
        let list = div()
            .id("agents-session-list-viewport")
            .debug_selector(|| "rr-agent-history-list".into())
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(rows);
        history.child(body.child(list))
    }

    /// The main button continues the original session; both renaming and deletion capture the
    /// stable identity, preventing actions from affecting records selected later. Two-line layout:
    /// the first line contains titles and fixed operation slots, while the second line displays
    /// identities and statuses. The renaming state intercepts non-IME combined states without any
    /// modifications. The escape key cancels editing and prevents bubbling, avoiding accidental
    /// closure of the entire right-side tool panel.
    ///
    /// @author kongweiguang
    fn render_session_row(
        &self,
        view: &AgentSessionView,
        show_separator: bool,
        theme: ThemeTokens,
        rem: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.selected_agent.as_ref() == Some(&view.session.agent_session_id);
        let selectable = self.sessions_verified && !self.loading;
        let id = view.session.agent_session_id.clone();
        let title = view.session.title.clone();
        let can_rename = view.resume_recovery.is_none();
        let can_archive = agent_can_archive(view);
        let running = has_running_agent_terminal(view);
        let mode = self.history_mode;
        let scope = self.scope.clone();
        let candidate = self.candidate.as_ref().map(|value| value.binding.clone());
        let is_current_target = session_matches_current_target(view, &scope);
        let provider = session_provider_label(view.session.agent_id);
        let scope_label = session_scope_label(view, is_current_target);
        let time = format_session_time(view);
        let (display_metadata, full_identity) =
            history_metadata_text(&provider, &scope_label, &time, mode, is_current_target);
        let status_label = lifecycle_label(view);
        let status_color = if view.resume_recovery.is_some() {
            theme.warning
        } else if running {
            theme.accent
        } else if view
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Failed)
        {
            theme.error
        } else {
            theme.muted
        };
        // On the right side of the two-row layout: In the normal state, it shows “Rename/Delete”.
        // In the rename state, the same position is used for “Save/Cancel”. The width of the slot
        // is determined by two 2rem icon buttons plus gap_1 budget. The title and input fields
        // occupy the remaining space, while the row height remains unchanged regardless of the
        // state.
        let action_slot = rem * 4.25;

        if self
            .rename_target
            .as_ref()
            .is_some_and(|(rename_id, _)| rename_id == &id)
        {
            let rename_title_valid =
                super::can_save_agent_session_title(self.rename_title.read(cx).value().as_ref());
            let rename_row_debug = format!("rr-agent-history-row-{}", id.as_str());
            let escape_input = self.rename_title.clone();
            let key_input = self.rename_title.clone();
            return div()
                .id(format!("agent-session-rename-{}", id.as_str()))
                .debug_selector(move || rename_row_debug.clone())
                .relative()
                .w_full()
                .h(history_row_height(theme, rem))
                .flex_shrink_0()
                .p_2()
                .pr(HISTORY_SCROLLBAR_GUTTER)
                .flex()
                .flex_col()
                .gap_1()
                .capture_action(move |_: &Escape, window, cx| {
                    crate::features::input_composition::cancel_input_composition(
                        &escape_input,
                        window,
                        cx,
                    );
                })
                .on_action(cx.listener(|panel, _: &Escape, _, cx| {
                    if !panel.busy {
                        panel.cancel_agent_rename(cx);
                    }
                    cx.stop_propagation();
                }))
                .on_key_down(cx.listener(move |panel, event: &KeyDownEvent, _, cx| {
                    if key_input.read(cx).is_composing() {
                        return;
                    }
                    if !event.keystroke.modifiers.modified()
                        && event.keystroke.key.eq_ignore_ascii_case("escape")
                    {
                        if !panel.busy {
                            panel.cancel_agent_rename(cx);
                        }
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            // The input field and the save/cancel button are located on the same line.
                            // The slots on the right side have the same width as the regular state.
                            // Switching between names will not cause any changes in the title column
                            // or row height.
                            div()
                                .debug_selector(|| "rr-agent-rename-input".into())
                                .flex_1()
                                .min_w(px(0.))
                                .child(
                                    gpui_kit::Styled::h(
                                        Input::new(&self.rename_title).w_full(),
                                        theme.metrics.control_height,
                                    )
                                    .disabled(self.busy || !selectable || !can_rename),
                                ),
                        )
                        .child(
                            div()
                                .debug_selector(|| "rr-agent-history-rename-actions".into())
                                // It remains consistent with the operations of ordinary state slots: The
                                // gap between the save/cancel buttons cannot penetrate into the row-level
                                // hit area, and the scroll wheel can still scroll through the list.
                                .block_mouse_except_scroll()
                                .w(action_slot)
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap_1()
                                .child(
                                    Button::new(format!("agent-session-save-{}", id.as_str()))
                                        .compact()
                                        .ghost()
                                        .icon(IconName::Check)
                                        .accessibility_label(crate::locale::text(
                                            "保存标题",
                                            "Save title",
                                        ))
                                        .tooltip(crate::locale::text("保存标题", "Save title"))
                                        .disabled(
                                            self.busy
                                                || !selectable
                                                || !can_rename
                                                || !rename_title_valid,
                                        )
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.save_agent_title(cx)
                                        })),
                                )
                                .child(
                                    Button::new(format!("agent-session-cancel-{}", id.as_str()))
                                        .compact()
                                        .ghost()
                                        .icon(IconName::X)
                                        .accessibility_label(crate::locale::text(
                                            "取消改名",
                                            "Cancel rename",
                                        ))
                                        .tooltip(crate::locale::text("取消改名", "Cancel rename"))
                                        .disabled(self.busy)
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.cancel_agent_rename(cx)
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(session_metadata(
                            &display_metadata,
                            &full_identity,
                            theme,
                            &id,
                        ))
                        .child(session_status_text(&status_label, status_color, theme, &id)),
                )
                .when(show_separator, |element| {
                    element.child(history_row_separator(theme, rem))
                });
        }

        let continue_id = id.clone();
        let continue_title = title.clone();
        let continue_scope = scope.clone();
        let continue_candidate = candidate.clone();
        // The complete identity and status information are written into the accessible names and
        // tooltips. In the current target filtering settings, the “scope” field can be omitted for
        // the second row of data. However, auxiliary technologies still have access to information
        // such as the provider, ownership, time, and actual lifecycle of the object.
        let continue_label = crate::locale::text(
            format!("继续对话 {title} · {full_identity} · {status_label}"),
            format!("Continue chat {title} · {full_identity} · {status_label}"),
        );
        // The entire main button uses a transparent custom variant: the “ghost()” effect for the
        // hover state creates a highlighted background, covering the neutral background color of
        // the rest of the button. All states—normal, hover, and active—are set to transparent. The
        // focus indicator, however, remains visible on the keyboard, using the same text color as
        // the main text.
        let transparent = theme.panel.alpha(0.);
        let primary_variant = ButtonCustomVariant::new(cx)
            .color(transparent)
            .foreground(theme.foreground)
            .hover_foreground(theme.foreground)
            .hover(transparent)
            .active(transparent);
        let primary = Button::new(format!("agent-session-continue-{}", id.as_str()))
            .compact()
            .custom(primary_variant)
            .accessibility_label(continue_label.clone())
            .tooltip(continue_label)
            .disabled(!selectable || self.busy)
            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                panel.continue_agent_from_history(
                    continue_id.clone(),
                    continue_title.clone(),
                    mode,
                    continue_scope.clone(),
                    continue_candidate.clone(),
                    cx,
                );
            }));

        let rename_id = id.clone();
        let rename_title = title.clone();
        let rename_scope = scope.clone();
        let rename_candidate = candidate.clone();
        let rename = Button::new(format!("agent-session-rename-{}", id.as_str()))
            .block_mouse_except_scroll()
            .compact()
            .ghost()
            .icon(IconName::Pencil)
            .accessibility_label(crate::locale::text(
                format!("重命名 {title}"),
                format!("Rename {title}"),
            ))
            .tooltip(crate::locale::text("重命名", "Rename"))
            .disabled(self.busy || !selectable || !can_rename)
            .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                panel.begin_rename_agent(
                    AgentRenameTarget {
                        id: rename_id.clone(),
                        expected_title: rename_title.clone(),
                    },
                    mode,
                    rename_scope.clone(),
                    rename_candidate.clone(),
                    window,
                    cx,
                );
            }));

        let confirmation_owner = AgentArchiveConfirmationOwner {
            id: id.clone(),
            expected_title: title.clone(),
            mode,
            scope: scope.clone(),
            candidate: candidate.clone(),
            generation: 0,
        };
        let delete = Button::new(format!("agent-session-delete-{}", id.as_str()))
            .block_mouse_except_scroll()
            .compact()
            .ghost()
            .icon(IconName::Trash)
            .accessibility_label(crate::locale::text(
                format!("删除记录 {title}"),
                format!("Delete record {title}"),
            ))
            .tooltip(crate::locale::text("删除记录", "Delete record"))
            .disabled(self.busy || !selectable || !can_archive)
            .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                panel.open_archive_confirmation(confirmation_owner.clone(), window, cx);
            }));

        let row_debug = format!("rr-agent-history-row-{}", id.as_str());
        div()
            .id(format!("agent-history-row-{}", id.as_str()))
            .debug_selector(move || row_debug.clone())
            .relative()
            .w_full()
            .h(history_row_height(theme, rem))
            .flex_shrink_0()
            .p_2()
            // The gutter on the right side is fixed to match the width of the Kit scroll bar. When there are four or more thumbs visible, they no longer flow horizontally.
            .pr(HISTORY_SCROLLBAR_GUTTER)
            .flex()
            .flex_col()
            .gap_1()
            .when(active, |element| {
                element.bg(history_row_surface(theme, true, false))
            })
            .when(!active, |element| {
                element.hover(move |style| style.bg(history_row_surface(theme, false, true)))
            })
            .child(primary.absolute().inset_0().size_full())
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        // The title and the action button are located on the same line. The action
                        // button has a fixed width, while the title takes up the remaining space,
                        // with all its text rendered in a single line. The full title is still
                        // displayed in both the accessible name of the main button and the tooltip.
                        div()
                            .debug_selector(|| "rr-agent-history-title".into())
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(theme.text_sm)
                            .line_height(relative(1.25))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .debug_selector(|| "rr-agent-history-actions".into())
                            // The gap between the two icon buttons still belongs to the hit area of
                            // the main button in that row. The container must block non-roller mouse
                            // events; otherwise, the click gap may be accidentally triggered, causing
                            // the session to continue. The roller remains pass through, and the list
                            // can still scroll on the operation slot.
                            .block_mouse_except_scroll()
                            .w(action_slot)
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_1()
                            .child(rename)
                            .child(delete),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(session_metadata(
                        &display_metadata,
                        &full_identity,
                        theme,
                        &id,
                    ))
                    .child(session_status_text(&status_label, status_color, theme, &id)),
            )
            .when(show_separator, |element| {
                element.child(history_row_separator(theme, rem))
            })
    }

    /// Both the empty state and the loaded state are uniformly filled with three fixed lines of the viewport. The fixed 16px text box height is canceled to prevent scaling and cropping when the size is doubled.
    ///
    /// @author kongweiguang
    fn render_empty_state(&self, theme: ThemeTokens) -> impl IntoElement {
        let (title, body) = if self.loading {
            (
                crate::locale::text("正在读取会话", "Loading chats"),
                crate::locale::text(
                    "读取完成后会显示最近会话。",
                    "Recent chats appear after loading.",
                ),
            )
        } else if self.history_mode == AgentHistoryMode::CurrentTarget {
            (
                crate::locale::text("当前目标暂无对话", "No chats for this target"),
                crate::locale::text(
                    "可切换到全部历史查看其他会话。",
                    "Switch to All to view other chats.",
                ),
            )
        } else {
            (
                crate::locale::text("暂无 Agent 对话", "No chat history"),
                crate::locale::text("新建后的会话会显示在这里。", "New chats will appear here."),
            )
        };
        div()
            .id("agents-empty-state")
            .debug_selector(|| "rr-agent-empty-state".into())
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.content_surface())
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(theme.metrics.gap / 2.)
            .text_center()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_sm)
                    .line_height(relative(1.4))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted)
                    .child(title),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.subtle)
                    .child(body),
            )
    }

    /// It displays the short-term sending preview provided by the root user, along with the
    /// non-textual historical records that can be collapsed or cleared. Event notifications only
    /// contain opaque IDs. The code preview uses `theme.code_surface()` for real-color rendering,
    /// while containers use `theme.content_surface()` to prevent transparency issues.
    ///
    /// @author kongweiguang
    fn render_pending_send(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pending = self.pending_send.clone();
        let preview = self.pending_send_preview.clone();
        let history: Vec<AgentSendHistoryMetadata> =
            self.visible_send_history().into_iter().cloned().collect();
        let selected_agent = self.selected_agent.clone();
        let history_expanded = self.send_history_expanded;
        let mut content = div()
            .id("agents-pending-send")
            .w_full()
            .max_h(px(300.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.content_surface());

        if let Some(pending) = pending {
            let preview = preview.filter(|preview| preview.request_id == pending.request_id);
            content = content.child(
                div()
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Icon::new(IconName::Send)
                            .size(theme.metrics.icon_size)
                            .text_color(theme.accent)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(crate::locale::text("发送到 Agent", "Send to Agent")),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(pending.source_label.clone()),
                            ),
                    ),
            );
            if let Some(preview) = preview {
                let expired = pending_send_preview_expired(&preview);
                let target_matches = selected_agent.as_ref() == Some(&preview.agent_session_id);
                let confirm_request_id = preview.request_id.clone();
                let confirm_preview_id = preview.preview_id.clone();
                let confirm_agent_id = preview.agent_session_id.clone();
                let cancel_request_id = pending.request_id;
                let mut preview_body = div()
                    .id("agents-pending-send-body")
                    .min_h(px(0.))
                    .max_h(px(136.))
                    .mx(theme.metrics.panel_padding)
                    .mt(theme.metrics.gap)
                    .overflow_y_scroll()
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.code_surface())
                    .p(theme.metrics.gap)
                    .font_family(
                        gpui_kit::component::ActiveTheme::theme(&**cx)
                            .mono_font_family
                            .clone(),
                    )
                    .text_size(theme.text_xs)
                    .text_color(theme.foreground)
                    .child(gpui_kit::text!(
                        id = "agents-pending-send-body-text",
                        preview.text.clone()
                    ));
                if preview.redacted || preview.truncated || expired || !target_matches {
                    let warning = if expired {
                        crate::locale::text(
                            "发送预览已过期，请重新选择内容。",
                            "The send preview expired. Select the content again.",
                        )
                    } else if !target_matches {
                        crate::locale::text(
                            "预览关联的 Agent 已变化，请选择对应会话。",
                            "The preview belongs to another Agent session. Select that session to continue.",
                        )
                    } else if preview.truncated {
                        crate::locale::text("预览内容已截断。", "The preview is truncated.")
                    } else {
                        crate::locale::text(
                            "预览内容包含脱敏数据。",
                            "The preview contains redacted data.",
                        )
                    };
                    preview_body = preview_body.text_color(theme.warning);
                    content = content.child(
                        div()
                            .mx(theme.metrics.panel_padding)
                            .mt(theme.metrics.gap)
                            .text_size(theme.text_xs)
                            .text_color(theme.warning)
                            .child(warning),
                    );
                }
                let preview_details = crate::locale::text(
                    format!(
                        "{} · {} B · 截止 {}",
                        pending_source_short_label(&pending.source_label),
                        preview.byte_length,
                        send_preview_expiry_label(&preview.expires_at)
                    ),
                    format!(
                        "{} · {} B · Expires {}",
                        pending_source_short_label(&pending.source_label),
                        preview.byte_length,
                        send_preview_expiry_label(&preview.expires_at)
                    ),
                );
                content = content.child(preview_body).child(
                    crate::ui_surface::dialog_actions(theme)
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .child(
                            Button::new("agents-pending-send-cancel")
                                .compact()
                                .ghost()
                                .icon(IconName::X)
                                .label(crate::locale::text("取消", "Cancel"))
                                .disabled(self.busy)
                                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                    panel.pending_send = None;
                                    panel.pending_send_preview = None;
                                    cx.emit(AgentPanelEvent::PendingSendCancelled {
                                        request_id: cancel_request_id.clone(),
                                    });
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("agents-pending-send-confirm")
                                .compact()
                                .primary()
                                .icon(IconName::ArrowRight)
                                .label(crate::locale::text("确认发送", "Send"))
                                .disabled(self.busy || expired || !target_matches)
                                .tooltip(preview_details)
                                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                    if panel.pending_send_preview.as_ref().is_none_or(|current| {
                                        current.request_id != confirm_request_id
                                            || current.preview_id != confirm_preview_id
                                            || pending_send_preview_expired(current)
                                    }) || panel.selected_agent.as_ref()
                                        != Some(&confirm_agent_id)
                                    {
                                        return;
                                    }
                                    panel.pending_send_preview = None;
                                    cx.emit(AgentPanelEvent::PendingSendConfirmed {
                                        agent_session_id: confirm_agent_id.clone(),
                                        request_id: confirm_request_id.clone(),
                                        preview_id: confirm_preview_id.clone(),
                                    });
                                })),
                        ),
                );
            } else {
                content = content.child(
                    div()
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "选择一个 Agent 会话后生成安全预览。",
                            "Select an Agent session to create a safe preview.",
                        )),
                );
            }
        }

        if !history.is_empty() {
            let count = history.len();
            let toggle_icon = if history_expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            let toggle_label = crate::locale::text(
                format!("最近发送 ({count})"),
                format!("Recent sends ({count})"),
            );
            content = content.child(
                div()
                    .id("agents-send-history-bar")
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .when(self.pending_send.is_some(), |row| {
                        row.border_t_1().border_color(theme.border)
                    })
                    .child(
                        Button::new("agents-send-history-toggle")
                            .compact()
                            .ghost()
                            .flex_1()
                            .min_w(px(0.))
                            .justify_start()
                            .icon(Icon::new(toggle_icon).size(theme.text_xs))
                            .label(toggle_label)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.toggle_send_history(cx);
                            })),
                    )
                    .child(
                        Button::new("agents-send-history-clear")
                            .compact()
                            .ghost()
                            .label(crate::locale::text("清空", "Clear"))
                            .accessibility_label(crate::locale::text(
                                "清空最近发送记录",
                                "Clear recent sends",
                            ))
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.clear_send_history(cx);
                            })),
                    ),
            );
            if history_expanded {
                content = content.child(render_send_history(&history, theme));
            }
        }
        content
    }
}

/// Items that have exceeded the expiration date will be treated as invalid. The Root Service remains the authoritative source for final verification before sending any data.
///
/// @author kongweiguang
fn pending_send_preview_expired(preview: &AgentPendingSendPreview) -> bool {
    DateTime::parse_from_rfc3339(&preview.expires_at).map_or(true, |expires| {
        expires.timestamp_millis() <= chrono::Utc::now().timestamp_millis()
    })
}

/// Root supplies a sanitized source label; keep the displayed label bounded in the narrow rail.
///
/// @author kongweiguang
fn pending_source_short_label(label: &str) -> String {
    const MAX_CHARS: usize = 42;
    let mut chars = label.chars();
    let value = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        format!("{value}…")
    } else {
        value
    }
}

/// Render historical metadata into a readable list without text.
///
/// @author kongweiguang
fn render_send_history(
    history: &[AgentSendHistoryMetadata],
    theme: ThemeTokens,
) -> impl IntoElement {
    let mut list = div()
        .id("agents-send-history")
        .w_full()
        .max_h(px(104.))
        .overflow_y_scroll()
        .border_t_1()
        .border_color(theme.border);
    for item in history.iter().take(8) {
        // The transmission results are clearly distinguished between successful and pending states, using semantic colors for this purpose. No brand-specific colors are used interchangeably.
        let (outcome, color) = match item.outcome {
            AgentSendOutcome::Sent => (crate::locale::text("已发送", "Sent"), theme.success),
            AgentSendOutcome::Queued => (crate::locale::text("已排队", "Queued"), theme.warning),
            AgentSendOutcome::Cancelled => {
                (crate::locale::text("已取消", "Cancelled"), theme.muted)
            }
            AgentSendOutcome::Expired => (crate::locale::text("已过期", "Expired"), theme.warning),
            AgentSendOutcome::Failed => (crate::locale::text("失败", "Failed"), theme.error),
        };
        list = list.child(
            div()
                .id(format!("agents-send-history-{}", item.request_id))
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap / 2.)
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.foreground)
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(pending_source_short_label(&item.source_label)),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(format!("{} · {} B", item.created_at, item.byte_length)),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(theme.text_xs)
                        .text_color(color)
                        .child(outcome),
                ),
        );
    }
    list
}

/// Display the ISO time as local clock time. If the format is invalid, retain the source string for troubleshooting purposes.
///
/// @author kongweiguang
fn send_preview_expiry_label(value: &str) -> String {
    DateTime::parse_from_rfc3339(value)
        .map(|expires| {
            expires
                .with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| value.to_owned())
}

/// The identity row is fixed at one line; duplicate scopes can be omitted in the display text.
/// However, the tooltips still maintain their full content. This ensures that the status text
/// remains within the fixed line height, even when there are multiple lines due to narrow columns
/// or other factors.
///
/// @author kongweiguang
fn session_metadata(
    display: &str,
    full_identity: &str,
    theme: ThemeTokens,
    row_id: &AgentSessionId,
) -> impl IntoElement {
    let tooltip = full_identity.to_owned();
    div()
        .id(format!("agent-history-metadata-{}", row_id.as_str()))
        .debug_selector(|| "rr-agent-history-metadata".into())
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_size(theme.text_xs)
        .line_height(relative(1.25))
        .text_color(theme.subtle)
        .child(display.to_owned())
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
}

/// States are represented using text and semantic colors, with no need for decorative badges. The
/// text itself conveys information about whether the operation is successful, failed, or requires
/// further verification. Colors serve only as visual aids to help distinguish between different
/// states. States in narrow columns are designed to be readable with minimal space, and can be
/// omitted when necessary. Complete state information is still provided through tooltips and
/// accessible labels located at the main buttons on the page. Otherwise, long English text will
/// overflow the column and cover up the scroll bar space.
///
/// @author kongweiguang
fn session_status_text(
    label: &str,
    status_color: gpui_kit::Hsla,
    theme: ThemeTokens,
    row_id: &AgentSessionId,
) -> impl IntoElement {
    let tooltip = label.to_owned();
    div()
        .id(format!("agent-session-status-{}", row_id.as_str()))
        .debug_selector(|| "rr-agent-history-status".into())
        .flex_shrink_1()
        .min_w(theme.text_xs * 3.)
        // The status information occupies up to 60% of the second row. This allows for a non-zero
        // budget to be allocated for the “provider · relative time” field. If there is insufficient
        // space, the information in that row can be omitted. However, the full description of the
        // status remains available through the tooltip and the accessible labels located at the top
        // of each row.
        .max_w(relative(0.6))
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_size(theme.text_xs)
        .line_height(relative(1.25))
        .text_color(status_color)
        .child(label.to_owned())
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
}

/// The tag associated with the card remains consistent with the historical filtering results of the application. A reconnection by the terminal does not affect the tab to which the session belongs.
///
/// @author kongweiguang
fn session_matches_current_target(
    view: &AgentSessionView,
    current_scope: &AgentSessionScope,
) -> bool {
    view.session.scope.as_ref() == Some(current_scope)
}

/// The current target record is referred to as “Current Target”. All other historical records are displayed within the scope of the main user’s global/tab permissions.
///
/// @author kongweiguang
fn session_scope_label(view: &AgentSessionView, is_current_target: bool) -> String {
    if is_current_target {
        return crate::locale::text("当前目标", "Current target").to_string();
    }
    let scope = view.session.scope.as_ref();
    match scope {
        Some(AgentSessionScope::Tab { .. }) => {
            crate::locale::text("当前 Tab", "Current tab").to_string()
        }
        Some(AgentSessionScope::Global) => {
            crate::locale::text("整个 Kerminal", "Entire Kerminal").to_string()
        }
        None if view
            .session
            .target
            .as_ref()
            .is_some_and(|target| target.tab_id.is_some()) =>
        {
            crate::locale::text("当前 Tab", "Current tab").to_string()
        }
        None => crate::locale::text("整个 Kerminal", "Entire Kerminal").to_string(),
    }
}

/// The Provider tag corresponds to the keywords in the main historical cards. Any custom startup commands are not displayed in the list.
///
/// @author kongweiguang
pub(super) fn session_provider_label(provider: AgentProvider) -> String {
    let (zh, en) = match provider {
        AgentProvider::Codex => ("Codex", "Codex"),
        AgentProvider::Claude => ("Claude", "Claude"),
        AgentProvider::Pi => ("PI Agent", "PI Agent"),
        AgentProvider::Custom => ("Custom", "Custom"),
    };
    crate::locale::text(zh, en).to_string()
}

/// The history row displays the session creation time: `created_at` is a string representing the
/// Unix epoch in seconds. After converting it to the local time zone, only the format `M/D HH:MM`
/// is retained. `updated_at` records changes in business status and cannot replace the creation
/// time. Empty, non-numeric, or invalid values are marked as unknown, and missing values are not
/// falsified with the current time.
///
/// @author kongweiguang
fn format_session_time(view: &AgentSessionView) -> String {
    format_session_time_for_language(view, crate::locale::current_language())
}

/// The explicit language version allows testing of fallback scenarios without improving the level
/// of locale settings; the production wrapper still only reads current_language, avoiding
/// concurrent testing that might affect the global language settings of other modules.
///
/// @author kongweiguang
fn format_session_time_for_language(view: &AgentSessionView, language: UiLanguage) -> String {
    view.session
        .created_at
        .trim()
        .parse::<i64>()
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .map(|timestamp| {
            timestamp
                .with_timezone(&Local)
                .format("%-m/%-d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| match language {
            UiLanguage::ZhCn => "时间未知".to_owned(),
            UiLanguage::EnUs => "Time unknown".to_owned(),
        })
}

/// The icon identity is now mapped to a concise command prompt. This ensures that there are no conflicting instructions in the menu or when selecting items.
///
/// @author kongweiguang
pub(super) fn launcher_icon(provider: AgentProvider) -> IconName {
    match provider {
        AgentProvider::Codex => IconName::Terminal,
        AgentProvider::Claude => IconName::Sparkles,
        AgentProvider::Pi => IconName::Pi,
        AgentProvider::Custom => IconName::Wrench,
    }
}

/// The results of this directory detection are displayed first. If no detection is performed, or if the option “Custom” is selected, then the source status will still be displayed, and it cannot be determined whether the command can be executed or not.
///
/// @author kongweiguang
fn launcher_status_descriptor(provider: AgentProvider, installation: Option<bool>) -> String {
    if let Some(descriptor) = launcher_installation_descriptor(provider, installation) {
        return descriptor;
    }
    let descriptor = match provider {
        AgentProvider::Codex => {
            crate::locale::text("内置启动器 · codex", "Built-in launcher · codex")
        }
        AgentProvider::Claude => {
            crate::locale::text("内置启动器 · claude", "Built-in launcher · claude")
        }
        AgentProvider::Pi => crate::locale::text("内置启动器 · pi", "Built-in launcher · pi"),
        AgentProvider::Custom => {
            crate::locale::text("已保存 · 自定义命令", "Saved · Custom command")
        }
    };
    descriptor.to_string()
}

/// The menu uses the same installation snapshot; "Unknown" and "Custom" should remain neutral in their descriptions to avoid confusing directory members with executable files.
///
/// @author kongweiguang
fn launcher_menu_descriptor(provider: AgentProvider, installation: Option<bool>) -> String {
    if let Some(descriptor) = launcher_installation_descriptor(provider, installation) {
        return descriptor;
    }
    match provider {
        AgentProvider::Codex => crate::locale::text("内置 · codex", "Built-in · codex"),
        AgentProvider::Claude => crate::locale::text("内置 · claude", "Built-in · claude"),
        AgentProvider::Pi => crate::locale::text("内置 · pi", "Built-in · pi"),
        AgentProvider::Custom => {
            crate::locale::text("已保存 · 自定义命令", "Saved · custom command")
        }
    }
    .to_string()
}

/// Only those installation results that are clearly detected by the built-in system will be considered for processing. Calls related to Custom methods or cases where no detection data is available will return None.
///
/// @author kongweiguang
fn launcher_installation_descriptor(
    provider: AgentProvider,
    installation: Option<bool>,
) -> Option<String> {
    let command = match provider {
        AgentProvider::Codex => "codex",
        AgentProvider::Claude => "claude",
        AgentProvider::Pi => "pi",
        AgentProvider::Custom => return None,
    };
    let installed = installation?;
    let (zh, en) = if installed {
        ("可用", "Available")
    } else {
        ("需安装", "Needs installation")
    };
    Some(crate::locale::text(format!("{zh} · {command}"), format!("{en} · {command}")).to_string())
}

/// The default commands in the technical tips are set to match the argv used during the initial startup of the application. However, the status of the application still cannot be determined based on static information.
///
/// @author kongweiguang
fn launcher_command_detail(provider: AgentProvider) -> String {
    kerminal_core::agents::builtin_launch_command_line(provider).unwrap_or_else(|| {
        crate::locale::text(
            "自定义命令（在管理器中查看）",
            "Custom command (see manager)",
        )
        .to_string()
    })
}

/// Semantic colors are used only for those items whose detection results are confirmed. For items without any detection results, the original appearance is retained.
///
/// @author kongweiguang
fn launcher_installation_dot(theme: ThemeTokens, installation: Option<bool>) -> impl IntoElement {
    let color = match installation {
        Some(true) => theme.success,
        Some(false) => theme.warning,
        None => theme.muted,
    };
    div().size(px(6.)).rounded_full().bg(color)
}

/// The counting and labeling elements are placed within the same non-wrapping text area. This ensures that narrow flex items won’t overlap with values that equal zero.
///
/// @author kongweiguang
fn history_filter_display_text(label: &str, count: usize) -> String {
    format!("{label} {count}")
}

/// It will only expand to a limited height in cases of errors or when it can be canceled. The
/// entrance page uses a bottom overlay for positioning, ensuring that it never pushes against the
/// central baseline above it. The background consumes solid colors `theme.panel`, preventing
/// `for_tool_panel()` from becoming transparent and causing a loss of depth.
///
/// @author kongweiguang
fn render_status(
    theme: ThemeTokens,
    status: String,
    cancel_button: Option<Button>,
    launcher_settings_button: Option<Button>,
    overlay_on_landing: bool,
) -> impl IntoElement {
    let tooltip_status = status.clone();
    let mut row = div()
        .id("agents-status")
        .w_full()
        .max_h(px(96.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap / 2.)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap / 2.)
        .overflow_y_scroll()
        .bg(theme.panel)
        .border_t_1()
        .border_color(theme.border);
    if overlay_on_landing {
        row = row.absolute().left_0().right_0().bottom_0();
    }
    if let Some(button) = cancel_button {
        row = row.child(button);
    }
    if let Some(button) = launcher_settings_button {
        row = row.child(button);
    }
    row.child(
        div()
            .id("agents-status-message")
            .flex_1()
            .min_w_0()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(status)
            .tooltip(move |window, cx| Tooltip::new(tooltip_status.clone()).build(window, cx)),
    )
}

/// Fallback terminal failure in non-running state; the running state is uniquely presented by the top bar `#agents-terminal-status-row`.
///
/// @author kongweiguang
fn render_terminal_feedback(theme: ThemeTokens, message: String) -> impl IntoElement {
    let tooltip_message = message.clone();
    div()
        .id("agents-terminal-feedback")
        .w_full()
        .max_h(px(96.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap / 2.)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap / 2.)
        .overflow_y_scroll()
        .bg(theme.panel)
        .border_t_1()
        .border_color(theme.border)
        .child(
            Icon::new(IconName::CircleAlert)
                .size(theme.text_sm)
                .text_color(theme.error)
                .flex_shrink_0(),
        )
        .child(
            div()
                .id("agents-terminal-feedback-message")
                .flex_1()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(theme.error)
                .child(message)
                .tooltip(move |window, cx| Tooltip::new(tooltip_message.clone()).build(window, cx)),
        )
}

/// The confirmation of the agent startup has been verified by the terminal canvas, to avoid duplicate display and overcrowding of the session name in the right rail top bar.
///
/// @author kongweiguang
fn is_terminal_success_notice(status: &str) -> bool {
    matches!(
        status,
        "Agent CLI 已启动。"
            | "Agent CLI started."
            | "Agent 已完成启动，已打开新会话。"
            | "Agent finished starting and opened a new chat."
            | "Agent 已继续运行。"
            | "Agent resumed."
            | "已切回运行中的 Agent 会话。"
            | "Returned to the running Agent chat."
    )
}

/// Retain the terminal projections of active agents, including those that have exited; archive and pending recovery states are returned to the entry point.
///
/// @author kongweiguang
pub(super) fn has_agent_terminal_surface(view: &AgentSessionView) -> bool {
    view.session.status != AgentSessionStatus::Archived
        && view.resume_recovery.is_none()
        && view.terminal.is_some()
}

/// Draw the Launcher when no session is selected. Switching to the new mode only hides the original terminal projection, without changing its lifecycle.
///
/// @author kongweiguang
fn has_selected_agent_terminal_surface(selected: Option<&AgentSessionView>) -> bool {
    selected.is_some_and(has_agent_terminal_surface)
}

/// The status description appears both in the session title and in the history row. This ensures consistent determination, preventing different lifecycle information from being displayed on two different interfaces.
///
/// @author kongweiguang
pub(super) fn lifecycle_label(view: &AgentSessionView) -> String {
    if let Some(recovery) = &view.resume_recovery {
        let (zh, en) = match recovery.status {
            AgentResumeRecoveryStatus::Pending => ("待核对", "Needs readback"),
            AgentResumeRecoveryStatus::Unknown => ("结果未知", "Unknown result"),
        };
        return crate::locale::text(zh, en).to_string();
    }
    if view.session.status == AgentSessionStatus::Archived {
        return crate::locale::text("已删除", "Deleted").to_string();
    }
    if has_running_agent_terminal(view) {
        return crate::locale::text("运行中", "Running").to_string();
    }
    if let Some(terminal) = view.terminal.as_ref() {
        let label = match super::header::terminal_exit_projection(view) {
            Some(super::header::TerminalExitProjection::Normal) => {
                Some(("已正常退出", "Exited normally"))
            }
            Some(super::header::TerminalExitProjection::Failure) => {
                Some(("异常退出", "Exited with an error"))
            }
            Some(super::header::TerminalExitProjection::Unknown) => {
                Some(("退出结果待确认", "Exit result unconfirmed"))
            }
            Some(super::header::TerminalExitProjection::Closed) => Some(("已关闭", "Closed")),
            Some(super::header::TerminalExitProjection::Failed) => Some(("运行失败", "Failed")),
            None => match terminal.lifecycle {
                SessionLifecycle::Starting => Some(("启动中", "Starting")),
                SessionLifecycle::Closing => Some(("正在关闭", "Closing")),
                SessionLifecycle::Closed => Some(("已关闭", "Closed")),
                SessionLifecycle::Failed => Some(("运行失败", "Failed")),
                SessionLifecycle::Running | SessionLifecycle::Exited => None,
            },
        };
        if let Some((zh, en)) = label {
            return crate::locale::text(zh, en).to_string();
        }
    }
    let (zh, en) = match view.resume_capability {
        AgentResumeCapability::Supported => ("可继续", "Ready to resume"),
        AgentResumeCapability::Unsupported => ("已结束", "Ended"),
        AgentResumeCapability::MetadataUnavailable => ("恢复信息待检查", "Check recovery metadata"),
    };
    crate::locale::text(zh, en).to_string()
}

/// Only the CLI that is currently running is considered as an active terminal. Previously exited handles cannot occupy the running layout.
///
/// @author kongweiguang
pub(super) fn has_running_agent_terminal(view: &AgentSessionView) -> bool {
    view.session.status == AgentSessionStatus::Active
        && view.resume_recovery.is_none()
        && view
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
}

/// It allows the reuse of session records from terminated terminals, but prevents the repeated launch of the CLI during the processes of Starting, Running, or Closing.
///
/// @author kongweiguang
fn terminal_can_be_resumed(terminal: Option<&kerminal_core::model::sessions::SessionInfo>) -> bool {
    terminal.is_none_or(|terminal| {
        matches!(
            terminal.lifecycle,
            SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed
        )
    })
}

/// Only when recovery is explicitly supported, and the old PTY has been exited, and there are no pending checks, can the process continue. No attempts will be made to use custom providers.
///
/// @author kongweiguang
pub(super) fn agent_can_resume(view: &AgentSessionView) -> bool {
    view.resume_capability == AgentResumeCapability::Supported
        && view.session.status != AgentSessionStatus::Archived
        && view.resume_recovery.is_none()
        && terminal_can_be_resumed(view.terminal.as_ref())
}

/// The verification is only performed on those restoration transactions that are visible. It has nothing to do with whether the terminal is still running or not. This makes it easier to handle cases where the terminal becomes unavailable.
///
/// @author kongweiguang
pub(super) fn agent_can_reconcile(view: &AgentSessionView) -> bool {
    view.session.status != AgentSessionStatus::Archived && view.resume_recovery.is_some()
}

/// Deleting records will alter the agent’s lifecycle and may cause conflicts with unfinished recovery transactions. Therefore, only those records that have been verified can be deleted.
///
/// @author kongweiguang
pub(super) fn agent_can_archive(view: &AgentSessionView) -> bool {
    view.session.status != AgentSessionStatus::Archived && view.resume_recovery.is_none()
}

/// For custom sessions that do not have a named title, the saved launcher label will be used instead of the default provider title. However, the session title filled in by the user will still be retained.
///
/// @author kongweiguang
pub(super) fn session_picker_title(view: &AgentSessionView) -> &str {
    let title = view.session.title.as_str();
    let launcher_label = view.session.launch.command_label.trim();
    if view.session.agent_id == AgentProvider::Custom
        && title == "Custom Agent"
        && !launcher_label.is_empty()
    {
        launcher_label
    } else {
        title
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/agent_recovery_projection.rs"]
mod recovery_projection_tests;

#[cfg(test)]
#[path = "../../../tests/unit/agent_pending_send.rs"]
mod pending_send_tests;

#[cfg(test)]
#[path = "../../../tests/unit/agent_landing_visual.rs"]
mod agent_landing_visual_tests;

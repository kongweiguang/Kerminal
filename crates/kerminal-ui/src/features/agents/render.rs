//! Agent 右栏的紧凑入口页、历史列表、待发送预览与状态反馈。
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
use kerminal_application::{
    PublicErrorCode,
    agents::{
        AgentHistoryMode, AgentResumeCapability, AgentResumeRecoveryStatus, AgentSessionView,
    },
};
use kerminal_domain::{
    agents::{AgentProvider, AgentSessionScope, AgentSessionStatus},
    identity::AgentSessionId,
    sessions::SessionLifecycle,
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

/// 一项历史筛选按钮的稳定身份、双语文案和实时计数；theme 与 GPUI 上下文仍显式传入。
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

/// 历史区默认展示三条完整行；视口高度固定，记录数量变化不能移动上方入口。
const HISTORY_VISIBLE_ROWS: usize = 3;

/// 行式列表右侧始终为滚动条预留的 gutter；用固定物理像素与 Kit 滚动条宽度对齐，
/// 不随 rem 放大，避免 3→4 条时正文横向回流。
const HISTORY_SCROLLBAR_GUTTER: Pixels = px(16.);

/// 两行紧凑行高：第一行标题与常驻操作共用真实 Button 高度，第二行身份与状态单行。
/// 普通态和 rename 态都按同一预算取整，输入框高度也计入，避免逐条内容撑高或裁掉按钮。
///
/// @author kongweiguang
fn history_row_height(theme: ThemeTokens, rem: Pixels) -> Pixels {
    // 上下 p_2 合计 1rem；两行之间保留 gap_1，让标题行和身份行不互相挤压。
    let padding = rem * 1.0;
    let row_gap = rem * 0.25;
    // 管理按钮为 Kit 默认 2rem 图标按钮；标题升至 text_sm 后仍落入同一行高预算。
    let first_row = (rem * 2.)
        .max(theme.text_sm * 1.5)
        .max(theme.metrics.control_height);
    // 第二行文字固定 1.25 行高；14px 下限保证小字号下仍有可读的点击行。
    let second_row = (theme.text_xs * 1.25).max(px(14.));
    (padding + first_row + row_gap + second_row).ceil()
}

/// 视口高度恒为三条行高；行式列表没有外框，不再补偿不存在的上下边框。
///
/// @author kongweiguang
fn history_viewport_height(theme: ThemeTokens, rem: Pixels) -> Pixels {
    history_row_height(theme, rem) * HISTORY_VISIBLE_ROWS as f32
}

/// 历史行表面只在真实选中和中性悬停之间切换；选中优先于悬停，
/// 让“已附着”和“指针经过”保持不同语义。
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

/// 行分隔线绝对定位，不参与行高预算；左右内缩并避开滚动条 gutter，
/// 避免像外框一样包住整行，也避免滚动条出现时压住分隔线。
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

/// 第二行身份文案：当前目标筛选下省略重复的“当前目标”，全部筛选才补归属；
/// 完整身份始终保留 scope，供 tooltip 和可访问名称使用。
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
    // 当前目标筛选里所有可见行都属于当前目标，重复文案没有信息量；
    // 但异常情况下若行不属于当前目标，仍保留 scope，避免身份丢失。
    let display = if mode == AgentHistoryMode::CurrentTarget && is_current_target {
        format!("{provider} · {time}")
    } else {
        full.clone()
    };
    (display, full)
}

impl Render for AgentsPanel {
    /// 根容器透出唯一工具宿主的材质，Agent 终端及卡片继续使用各自的内容表面。
    /// 运行态终端故障由顶栏状态行独占呈现，不再在底部重复绘制；入口页的错误或可取消忙态
    /// 采用底部覆层条，绝不推挤上方居中入口基线。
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
        // 运行态终端故障已由顶栏 #agents-terminal-status-row 唯一呈现，此处仅作非运行态兜底。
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
    /// 将 Pending/Unknown 的下一步直接呈现，并标明所属会话标题，避免在多会话场景下误判对象。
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

    /// 只将仍选中的 Agent 运行态错误写入该面板，丢弃已切换或已归档会话的迟到结果。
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

    /// Root 将终端操作的 typed 回执与业务状态分离，且不以迟到操作拒绝覆盖真实 runtime 故障。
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

    /// 入口和历史共用面板内容留白；列只限制最大宽度，避免停靠方向和密度变化时重复缩进。
    /// 入口与历史作为一组在可用高度内垂直居中；历史视口恒为三条行高，记录数量、筛选、
    /// 刷新和读取错误只改变视口内部，不移动上方入口。内容高于视口时由外层滚动兜底，
    /// 居中容器只保证最小高度，不会裁掉超出部分。
    /// 内容层必须禁止 flex 收缩：panel_content 是 flex_col，默认 shrink 会把高内容压回
    /// 视口高，justify_center 随即在负空间里把列顶裁出滚动范围，外层也拿不到真实内容高度。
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

    /// 恢复提示可能在异步刷新期间保持可见；执行前复核原会话身份和当前列表/操作状态。
    ///
    /// @author kongweiguang
    fn ensure_recovery_selection(
        &mut self,
        expected_id: &kerminal_domain::identity::AgentSessionId,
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

    /// 待核对状态只开放原事务核对动作，避免把“继续”按钮变成第二次 CLI 启动。
    ///
    /// @author kongweiguang
    fn can_reconcile_selected(&self) -> bool {
        self.selected_view().is_some_and(agent_can_reconcile)
    }

    /// 过期操作不静默失效也不自动选新目标，把具体原因留在面板状态区。
    ///
    /// @author kongweiguang
    pub(super) fn show_action_notice(&mut self, zh: &str, en: &str, cx: &mut Context<Self>) {
        self.status = Some(crate::locale::text(zh, en).to_string());
        cx.notify();
    }

    /// 选择器与启动动作以共享 `theme.metrics.gap` 分离，各自保持完整圆角与一致双行高度；
    /// 空目录仍通过选择菜单进入自定义定义管理。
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
                        // 顶部“进入”始终创建新会话；运行中会话只能从下方历史行显式继续，
                        // 因此这里保持唯一主按钮，不再为临时选择切换主次样式。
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

    /// 将设置入口交给 Root 处理；面板不直接修改偏好，也不猜测具体启动失败原因。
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

    /// 沿用目录顺序与安装快照；图标统一从 `ThemeTokens::accent` 取色并去除多余不透明方盒，
    /// 保持完整 `theme.control_radius` 与左侧对齐线。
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

    /// 目标与启动命令详情保持辅助层级；去掉无点击动作的假按钮，用非交互图标与 Tooltip 呈现。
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

    /// 详情提示只显示原始自定义命令或内置启动参数，避免把目标身份混入启动命令提示。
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

    /// 只有目录中的当前 key 才能启动，避免保存失败或配置外部变更后回退到另一 Agent。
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

    /// 两段筛选复用共享 `segmented_tab_bar` 同心圆角且不附加阴影；长文案可截断并提供完整提示。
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

    /// 历史区将标题、刷新和分段筛选保持在同一对齐行；窄栏允许筛选收缩并保留完整可访问名称。
    /// 刷新进度留在标题按钮中，保留原列表几何；错误栏以稳定 ID 持有滚动状态，成功重试后收起。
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
        // 行式列表去掉卡片外框和底色，只保留行内分隔线；外层视口持有稳定 debug 身份，
        // 内层滚动容器使用 Kit 滚动条。行内容右侧始终留出 gutter，滚动条出现时不再挤压正文。
        // 先一次性收集可见行，避免重复遍历和两套过滤条件产生不一致的末行分隔线判断。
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

    /// 主按钮继续原会话；改名和删除均捕获稳定身份，避免动作落到后来选中的记录。
    /// 两行行式布局：第一行标题与固定操作槽，第二行身份与状态；改名态拦截非 IME 组合态的
    /// 无修饰 Escape 取消编辑并阻止冒泡，避免误关整个右侧工具面板。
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
        // 两行布局的右侧固定槽：普通态放改名/删除，rename 态在同一位置换成保存/取消。
        // 槽宽按两个 2rem 图标按钮加 gap_1 预算，标题和输入只占剩余宽度，行高不随状态变化。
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
                            // 输入框与保存/取消共用第一行；右侧槽位与普通态同宽，
                            // 切换改名不会让标题列或行高跳动。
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
                                // 与普通态操作槽保持一致：保存/取消按钮之间的间隙也不能
                                // 穿透到行级命中区，滚轮仍可滚动列表。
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
        // 完整身份与状态写入可访问名称和 tooltip；当前目标筛选下第二行可省略重复 scope，
        // 但辅助技术仍能读到 provider、归属、时间和真实生命周期。
        let continue_label = crate::locale::text(
            format!("继续对话 {title} · {full_identity} · {status_label}"),
            format!("Continue chat {title} · {full_identity} · {status_label}"),
        );
        // 整行主按钮用透明自定义变体：ghost() 的 hover 会画强调色，覆盖外行中性表面；
        // 这里把 normal/hover/active 都设为透明，焦点线仍用正文色保持键盘可见。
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
            // 右侧 gutter 固定为 Kit 滚动条宽度；4 条以上出现 thumb 时不再横向回流。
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
                        // 标题与操作同处第一行：操作槽固定宽度，标题占剩余空间并单行省略；
                        // 完整标题仍在主按钮的可访问名称与 tooltip 中。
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
                            // 两个图标按钮之间的 gap 仍属于整行主按钮的命中区；容器必须
                            // 挡住非滚轮鼠标事件，否则点间隙会误触继续会话。滚轮保持透传，
                            // 列表仍可在操作槽上滚动。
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

    /// 空态与加载态统一填满固定三行视口，取消固定 16px 文字盒高以防 200% 缩放裁切。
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

    /// 显示 Root 提供的短期发送预览与可折叠/清空的无正文历史；确认事件只携带 opaque IDs。
    /// 代码预览消费实色 `theme.code_surface()`，容器消费 `theme.content_surface()` 防止透底。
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

/// 过期预览按失效处理；Root service 仍是发送前最终校验的权威来源。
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

/// 将历史 metadata 渲染为不含正文的可扫读列表。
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
        // 发送结果严格使用语义状态色区分成功与排队等待，不混用品牌强调色。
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

/// 把 ISO 时间显示为本地时钟时间；格式无效时保留来源字符串以便故障核对。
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

/// 身份行固定单行省略；显示文案可省略重复 scope，但 tooltip 始终保留完整身份，
/// 避免窄栏或 rem2 时换行把状态文字挤出固定行高。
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

/// 状态只用文字和语义色表达，不再画描边 badge；文字本身承载运行/失败/待核对语义，
/// 颜色只做辅助，避免仅靠颜色区分状态。
/// 窄行下状态保留最小可读宽度并可收缩省略，完整状态仍由 tooltip 和行主按钮的
/// 无障碍标签承载；否则长英文状态会横向溢出整行并压住滚动条留白。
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
        // 状态最多占第二行六成，给 provider · 相对时间留出非零预算；超出时
        // 单行省略，完整状态仍由 tooltip 和行主按钮的无障碍标签承载。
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

/// 卡片归属标签与 application 的历史筛选保持一致；终端重连不改变会话所属 Tab。
///
/// @author kongweiguang
fn session_matches_current_target(
    view: &AgentSessionView,
    current_scope: &AgentSessionScope,
) -> bool {
    view.session.scope.as_ref() == Some(current_scope)
}

/// 当前目标记录简称为“当前目标”，其它历史按 main 的 global/tab 权限范围显示。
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

/// Provider 标签与 main 历史卡片的词汇保持一致，不把自定义启动命令内容展开到列表。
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

/// 历史行固定展示会话创建时间：created_at 是 Unix epoch 秒字符串，转成本地时区后
/// 只保留 M/D HH:MM。updated_at 记录业务状态变化，不能替代创建时间；空、非数字和
/// 超出 chrono 范围的记录显示未知，不把缺失伪造成当前时间。
///
/// @author kongweiguang
fn format_session_time(view: &AgentSessionView) -> String {
    format_session_time_for_language(view, crate::locale::current_language())
}

/// 显式语言版本让测试验证中英文兜底而不改进程级 locale；生产 wrapper 仍只读取
/// current_language，避免测试并发污染其它模块的全局语言。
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

/// 将图标身份与安全的短命令提示统一映射，菜单和当前选择不会出现相互矛盾的说明。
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

/// 优先呈现本次目录探测结果；未探测或 Custom 时继续显示来源状态，不推断命令可运行。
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

/// 菜单使用同一份安装快照；未知和 Custom 保持中性来源文案，避免目录成员被误读成可运行。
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

/// 只有 builtin 的明确探测结果才生成安装状态，Custom 与未接入探测的调用返回 None。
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

/// 技术提示里的默认命令与应用层首次启动 argv 保持一致；可运行状态仍不由静态目录推断。
///
/// @author kongweiguang
fn launcher_command_detail(provider: AgentProvider) -> String {
    kerminal_application::agents::builtin_launch_command_line(provider).unwrap_or_else(|| {
        crate::locale::text(
            "自定义命令（在管理器中查看）",
            "Custom command (see manager)",
        )
        .to_string()
    })
}

/// 仅对明确探测结果使用语义色；无探测时以中性点保留原有外观。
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

/// 计数与标签留在同一不换行文本中，避免窄 flex 段压掉零值。
///
/// @author kongweiguang
fn history_filter_display_text(label: &str, count: usize) -> String {
    format!("{label} {count}")
}

/// 只在错误或可取消忙态时展开有限高度；入口页采用底部覆层定位，绝不推挤上方居中基线。
/// 背景消费实色 `theme.panel`，避免 `for_tool_panel()` 透明化导致透底。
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

/// 非运行态兜底终端故障条；运行态已由顶栏 `#agents-terminal-status-row` 唯一呈现。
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

/// Agent 启动确认已由终端画布证明，避免在右栏顶栏重复显示并挤压会话名称。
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

/// 保留活跃 Agent 的终端投影，包括 Exited 快照；归档与待核对恢复状态回到入口。
///
/// @author kongweiguang
pub(super) fn has_agent_terminal_surface(view: &AgentSessionView) -> bool {
    view.session.status != AgentSessionStatus::Archived
        && view.resume_recovery.is_none()
        && view.terminal.is_some()
}

/// 没有选中的会话时绘制 Launcher；切换新建模式只隐藏原终端投影，不改变它的生命周期。
///
/// @author kongweiguang
fn has_selected_agent_terminal_surface(selected: Option<&AgentSessionView>) -> bool {
    selected.is_some_and(has_agent_terminal_surface)
}

/// 状态文案同时出现在会话标题和历史行，统一判定避免两处界面给出不同生命周期。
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

/// 只把实际处于 Running 的 CLI 当作活动终端，Exited 的历史句柄不能占据运行布局。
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

/// 允许复用已退出的终端记录继续会话，但阻止 Starting、Running 或 Closing 时重复启动 CLI。
///
/// @author kongweiguang
fn terminal_can_be_resumed(terminal: Option<&kerminal_domain::sessions::SessionInfo>) -> bool {
    terminal.is_none_or(|terminal| {
        matches!(
            terminal.lifecycle,
            SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed
        )
    })
}

/// 只有显式支持恢复且旧 PTY 已退出、无未决核对时才开放继续；不猜 Custom provider 能力。
///
/// @author kongweiguang
pub(super) fn agent_can_resume(view: &AgentSessionView) -> bool {
    view.resume_capability == AgentResumeCapability::Supported
        && view.session.status != AgentSessionStatus::Archived
        && view.resume_recovery.is_none()
        && terminal_can_be_resumed(view.terminal.as_ref())
}

/// 核对只针对可见的原恢复事务，与 terminal 是否仍运行无关，便于处理停止后的 Unknown。
///
/// @author kongweiguang
pub(super) fn agent_can_reconcile(view: &AgentSessionView) -> bool {
    view.session.status != AgentSessionStatus::Archived && view.resume_recovery.is_some()
}

/// 删除会改变 Agent 生命周期并与未完成恢复事务冲突，因此只允许删除已核对记录。
///
/// @author kongweiguang
pub(super) fn agent_can_archive(view: &AgentSessionView) -> bool {
    view.session.status != AgentSessionStatus::Archived && view.resume_recovery.is_none()
}

/// Custom 未命名会话用保存的启动器标签替代通用 provider 标题，同时保留用户填写的会话标题。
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

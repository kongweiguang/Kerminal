//! The agent’s running state is displayed in the top bar, with target binding shown, quick session switching, and status information displayed on the status line.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, InteractiveElement as _, IntoElement, KeyDownEvent,
    assets::IconName,
    component::{
        Disableable, Icon,
        button::{Button, ButtonVariants},
        input::{Escape, Input},
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::agents::AgentSessionView;
use kerminal_domain::{
    agents::{AgentSessionScope, AgentSessionStatus, AgentTargetBinding, AgentTargetLiveStatus},
    sessions::SessionLifecycle,
};

use crate::theme::ThemeTokens;

use super::{
    AgentArchiveConfirmationOwner, AgentTargetCandidate, AgentTerminalFeedback, AgentsPanel,
    actions::preferred_target_binding_for_explicit_continue,
    render::{
        agent_can_archive, agent_can_resume, has_running_agent_terminal, launcher_icon,
        lifecycle_label, session_picker_title, session_provider_label,
    },
};

/// The exit mechanism for the historical terminal only involves exporting data from the typed lifecycle and receipt phase. No error messages are parsed during this process.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TerminalExitProjection {
    Normal,
    Failure,
    Unknown,
    Closed,
    Failed,
}

/// The summary text in the top bar should be kept concise. Detailed error messages can be displayed in the status line and tooltips, thereby avoiding duplication with the information at the bottom of the panel.
///
/// @author kongweiguang
pub(super) struct TerminalHeaderStatus {
    pub(super) message: String,
    pub(super) tone: TerminalStatusTone,
}

/// When the terminal successfully exits, the status of “Pending Verification” and “Actual Failure” is represented by neutral, warning, and error colors respectively.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TerminalStatusTone {
    Neutral,
    Warning,
    Error,
}

/// For the title in the running state, there is no mandatory 18-character limit. Instead, it can be omitted using flexible container techniques, with the full title displayed in the tooltip.
///
/// @author kongweiguang
pub(super) fn header_session_title(view: &AgentSessionView) -> String {
    let title = session_picker_title(view).trim();
    if title.is_empty() {
        crate::locale::text("未命名会话", "Untitled chat").to_string()
    } else {
        title.to_owned()
    }
}

/// Construct user-friendly target descriptions from the preferred targets for session persistence.
/// Prioritize reusing currently matching candidate tags to avoid directly exposing internal working
/// directory paths or pretending that ineffective targets are still usable.
///
/// @author kongweiguang
pub(super) fn bound_target_label(
    view: &AgentSessionView,
    candidate: Option<&AgentTargetCandidate>,
) -> String {
    let Some(target) = view.session.target.as_ref() else {
        return crate::locale::text("未绑定终端", "Unbound").to_string();
    };
    if target.live_status == AgentTargetLiveStatus::Unbound
        && target.terminal_session_id.is_none()
        && target.target_ref.is_none()
    {
        return crate::locale::text("未绑定终端", "Unbound").to_string();
    }
    let base = if let Some(cand) = candidate
        && target.points_to_same_session(&cand.binding)
    {
        cand.label.clone()
    } else {
        match target.target_kind.as_deref() {
            Some("local") => target
                .shell
                .as_deref()
                .filter(|shell| !shell.trim().is_empty())
                .map(|shell| {
                    crate::locale::text(format!("本地 · {shell}"), format!("Local · {shell}"))
                        .to_string()
                })
                .unwrap_or_else(|| crate::locale::text("本地终端", "Local terminal").to_string()),
            Some("ssh") => target
                .target_ref
                .as_deref()
                .map(|value| value.strip_prefix("ssh:").unwrap_or(value))
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "SSH".to_owned()),
            Some("dockerContainer" | "container") => target
                .target_ref
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| crate::locale::text("容器终端", "Container").to_string()),
            _ => target
                .target_ref
                .as_deref()
                .or(target.shell.as_deref())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| crate::locale::text("已绑定终端", "Bound terminal").to_string()),
        }
    };
    match target.live_status {
        AgentTargetLiveStatus::Ready | AgentTargetLiveStatus::Unbound => base,
        AgentTargetLiveStatus::Stale => {
            crate::locale::text(format!("{base}（待确认）"), format!("{base} (stale)")).to_string()
        }
        AgentTargetLiveStatus::Closed => {
            crate::locale::text(format!("{base}（已关闭）"), format!("{base} (closed)")).to_string()
        }
    }
}

/// In the running state, the subheading at the top of the interface displays "Current Bound Target · Launcher Name", replacing the lengthy internal session directory path.
///
/// @author kongweiguang
pub(super) fn header_subtitle(
    view: &AgentSessionView,
    candidate: Option<&AgentTargetCandidate>,
) -> String {
    let target = bound_target_label(view, candidate);
    let launcher_label = view.session.launch.command_label.trim();
    let launcher = if launcher_label.is_empty() {
        session_provider_label(view.session.agent_id)
    } else {
        launcher_label.to_owned()
    };
    format!("{target} · {launcher}")
}

/// Explicit rebinding is only allowed when the candidate terminal is active, ownership permission
/// is granted, and the target has not been bound to the current session. In contrast, when
/// switching to a different tab, the target will not be automatically updated; users must click the
/// rebinding button at the top bar to submit the request.
///
/// @author kongweiguang
pub(super) fn rebind_target_for_selected(
    view: &AgentSessionView,
    current_scope: &AgentSessionScope,
    candidate: Option<&AgentTargetCandidate>,
) -> Option<AgentTargetBinding> {
    if view.session.status == AgentSessionStatus::Archived || view.resume_recovery.is_some() {
        return None;
    }
    let candidate = candidate?;
    if candidate.binding.live_status != AgentTargetLiveStatus::Ready {
        return None;
    }
    if view.session.target.as_ref().is_some_and(|current| {
        current.live_status == AgentTargetLiveStatus::Ready
            && current.points_to_same_session(&candidate.binding)
    }) {
        return None;
    }
    preferred_target_binding_for_explicit_continue(view, current_scope, Some(&candidate.binding))
}

impl AgentsPanel {
    /// The entered agent is reused for shared use `ui_surface::panel_header`. It provides functions
    /// such as return, identity verification, quick switching, explicit re-binding, continuation in
    /// exit state, and access to the “More” management menu. The status bar serves as the only
    /// display of the terminal’s current operating state.
    ///
    /// @author kongweiguang
    pub(super) fn render_header(
        &mut self,
        theme: ThemeTokens,
        terminal_attached: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.selected_view();
        let selected_id = selected.map(|view| view.session.agent_session_id.clone());
        let title = selected.map_or_else(String::new, header_session_title);
        let subtitle = selected.map_or_else(String::new, |view| {
            header_subtitle(view, self.candidate.as_ref())
        });
        let icon = selected.map_or(IconName::Bot, |view| launcher_icon(view.session.agent_id));
        let continue_visible = should_render_continue(selected);
        let status = terminal_header_status_row(
            selected,
            terminal_attached,
            self.visible_terminal_feedback(),
            continue_visible,
        );
        let is_renaming_selected = selected_id.as_ref().is_some_and(|id| {
            self.rename_target
                .as_ref()
                .is_some_and(|(rename_id, _)| rename_id == id)
        });
        let rebind_candidate_label = selected.and_then(|view| {
            rebind_target_for_selected(view, &self.scope, self.candidate.as_ref())
                .and_then(|_| self.candidate.as_ref().map(|cand| cand.label.clone()))
        });
        let selectable = self.sessions_verified && !self.loading;
        let can_rename = selected.is_some_and(|view| {
            view.session.status != AgentSessionStatus::Archived && view.resume_recovery.is_none()
        });
        let can_archive = selected.is_some_and(agent_can_archive);
        let can_create = self.can_create_with_selected_launcher();

        let switch_options: Vec<_> = self
            .sessions
            .iter()
            .filter(|view| view.session.status != AgentSessionStatus::Archived)
            .map(|view| {
                (
                    view.session.agent_session_id.clone(),
                    header_session_title(view),
                    lifecycle_label(view),
                    launcher_icon(view.session.agent_id),
                )
            })
            .collect();
        let has_other_sessions = switch_options.len() > 1;

        let mut toolbar = crate::ui_surface::panel_header(theme)
            .id("agents-header-toolbar")
            .w_full()
            .min_h(theme.metrics.toolbar_height)
            .border_b_0()
            .child(
                crate::ui_button::icon_button(
                    "agents-back",
                    IconName::ChevronLeft,
                    crate::locale::text("返回对话列表", "Back to chats"),
                )
                .tooltip(crate::locale::text("返回对话列表", "Back to chats"))
                .disabled(self.busy || self.launcher_selection_busy)
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.show_new_chat(cx))),
            );

        if is_renaming_selected {
            let rename_valid =
                super::can_save_agent_session_title(self.rename_title.read(cx).value().as_ref());
            let escape_input = self.rename_title.clone();
            let key_input = self.rename_title.clone();
            toolbar = toolbar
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
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap / 2.)
                        .child(
                            crate::ui_button::icon_button(
                                "agents-header-rename-save",
                                IconName::Check,
                                crate::locale::text("保存标题", "Save title"),
                            )
                            .tooltip(crate::locale::text("保存标题", "Save title"))
                            .disabled(self.busy || !selectable || !can_rename || !rename_valid)
                            .on_click(cx.listener(
                                |panel, _: &ClickEvent, _, cx| panel.save_agent_title(cx),
                            )),
                        )
                        .child(
                            crate::ui_button::icon_button(
                                "agents-header-rename-cancel",
                                IconName::X,
                                crate::locale::text("取消改名", "Cancel rename"),
                            )
                            .tooltip(crate::locale::text("取消改名", "Cancel rename"))
                            .disabled(self.busy)
                            .on_click(cx.listener(
                                |panel, _: &ClickEvent, _, cx| panel.cancel_agent_rename(cx),
                            )),
                        ),
                );
        } else {
            let title_tooltip = title.clone();
            let subtitle_tooltip = subtitle.clone();
            toolbar = toolbar
                .child(
                    Icon::new(icon)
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
                                .id("agents-header-title")
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(theme.text_sm)
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(title)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(title_tooltip.clone()).build(window, cx)
                                }),
                        )
                        .child(
                            div()
                                .id("agents-header-subtitle")
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(subtitle)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(subtitle_tooltip.clone()).build(window, cx)
                                }),
                        ),
                );

            let mut actions = div()
                .id("agents-header-actions")
                .flex_none()
                .flex()
                .items_center()
                .gap(theme.metrics.gap / 2.);

            if continue_visible && let Some(resume_id) = selected_id.clone() {
                actions = actions.child(
                    Button::new("agents-header-resume")
                        .compact()
                        .secondary()
                        .icon(IconName::Play)
                        .label(crate::locale::text("继续", "Resume"))
                        .accessibility_label(crate::locale::text("继续会话", "Resume chat"))
                        .tooltip(crate::locale::text(
                            "恢复并继续当前 Agent 会话",
                            "Resume this Agent chat",
                        ))
                        .disabled(self.busy || !selectable)
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                            panel.resume_agent(resume_id.clone(), cx);
                        })),
                );
            }

            if let Some(cand_label) = rebind_candidate_label {
                let rebind_tooltip = crate::locale::text(
                    format!("绑定到当前终端：{cand_label}"),
                    format!("Bind to current terminal: {cand_label}"),
                );
                actions = actions.child(
                    crate::ui_button::icon_button(
                        "agents-header-rebind",
                        IconName::Link2,
                        rebind_tooltip.clone(),
                    )
                    .tooltip(rebind_tooltip)
                    .disabled(self.busy || !selectable)
                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                        panel.rebind_selected_to_candidate(cx);
                    })),
                );
            }

            if has_other_sessions {
                let switch_entity = cx.entity().clone();
                let current_id = selected_id.clone();
                actions = actions.child(
                    crate::ui_button::icon_button(
                        "agents-header-switch",
                        IconName::ChevronDown,
                        crate::locale::text("切换会话", "Switch chat"),
                    )
                    .tooltip(crate::locale::text("切换会话", "Switch chat"))
                    .disabled(self.busy || !selectable)
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = crate::ui_popup::dropdown_menu(menu, theme);
                        for (option_id, option_title, option_status, option_icon) in &switch_options
                        {
                            let is_current = current_id.as_ref() == Some(option_id);
                            let target_id = option_id.clone();
                            let title_text = option_title.clone();
                            let status_text = option_status.clone();
                            let item_icon = *option_icon;
                            let entity = switch_entity.clone();
                            menu = menu.item(
                                PopupMenuItem::element(move |_, _| {
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .items_center()
                                        .gap(theme.metrics.gap)
                                        .child(
                                            Icon::new(item_icon)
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
                                                        .w_full()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_ellipsis()
                                                        .text_size(theme.text_sm)
                                                        .text_color(theme.foreground)
                                                        .child(title_text.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_ellipsis()
                                                        .text_size(theme.text_xs)
                                                        .text_color(theme.muted)
                                                        .child(status_text.clone()),
                                                ),
                                        )
                                })
                                .checked(is_current)
                                .on_click(move |_, _, app| {
                                    let target_id = target_id.clone();
                                    entity.update(app, |panel, cx| {
                                        panel.switch_to_agent_from_header(target_id, cx);
                                    });
                                }),
                            );
                        }
                        menu
                    }),
                );
            }

            let more_entity = cx.entity().clone();
            let archive_owner = selected.map(|view| AgentArchiveConfirmationOwner {
                id: view.session.agent_session_id.clone(),
                expected_title: view.session.title.clone(),
                mode: self.history_mode,
                scope: self.scope.clone(),
                candidate: self.candidate.as_ref().map(|cand| cand.binding.clone()),
                generation: 0,
            });
            let rename_disabled = self.busy || !selectable || !can_rename;
            let archive_disabled =
                self.busy || !selectable || !can_archive || archive_owner.is_none();
            let create_disabled = !can_create;

            actions = actions.child(
                crate::ui_button::icon_button(
                    "agents-header-more",
                    IconName::Ellipsis,
                    crate::locale::text("更多操作", "More actions"),
                )
                .tooltip(crate::locale::text("更多操作", "More actions"))
                .disabled(self.busy && self.launcher_selection_busy)
                .dropdown_menu(move |menu, _, _| {
                    let new_entity = more_entity.clone();
                    let rename_entity = more_entity.clone();
                    let archive_entity = more_entity.clone();
                    let owner = archive_owner.clone();
                    let delete_color = if archive_disabled {
                        theme.muted
                    } else {
                        theme.error
                    };
                    crate::ui_popup::dropdown_menu(menu, theme)
                        .item(
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .text_color(if create_disabled {
                                        theme.muted
                                    } else {
                                        theme.foreground
                                    })
                                    .child(Icon::new(IconName::Plus).size(theme.metrics.icon_size))
                                    .child(crate::locale::text("新开会话", "New chat"))
                            })
                            .disabled(create_disabled)
                            .on_click(move |_, _, app| {
                                new_entity.update(app, |panel, cx| panel.create_agent(cx));
                            }),
                        )
                        .item(
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .text_color(if rename_disabled {
                                        theme.muted
                                    } else {
                                        theme.foreground
                                    })
                                    .child(
                                        Icon::new(IconName::Pencil).size(theme.metrics.icon_size),
                                    )
                                    .child(crate::locale::text("重命名…", "Rename…"))
                            })
                            .disabled(rename_disabled)
                            .on_click(move |_, window, app| {
                                rename_entity.update(app, |panel, cx| {
                                    panel.begin_rename_selected_agent(window, cx);
                                });
                            }),
                        )
                        .item(PopupMenuItem::separator())
                        .item(
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .text_color(delete_color)
                                    .child(
                                        Icon::new(IconName::Trash)
                                            .size(theme.metrics.icon_size)
                                            .text_color(delete_color),
                                    )
                                    .child(crate::locale::text("删除记录…", "Delete record…"))
                            })
                            .disabled(archive_disabled)
                            .on_click(move |_, window, app| {
                                if let Some(owner) = owner.clone() {
                                    archive_entity.update(app, |panel, cx| {
                                        panel.open_archive_confirmation(owner, window, cx);
                                    });
                                }
                            }),
                        )
                }),
            );

            toolbar = toolbar.child(actions);
        }

        let mut header = div()
            .id("agents-header")
            .w_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .bg(theme.panel)
            .border_b_1()
            .border_color(theme.border)
            .child(toolbar);

        if let Some(status) = status {
            let tooltip_status = status.message.clone();
            let (status_icon, color) = match status.tone {
                TerminalStatusTone::Neutral => (IconName::CircleCheck, theme.muted),
                TerminalStatusTone::Warning => (IconName::CircleAlert, theme.warning),
                TerminalStatusTone::Error => (IconName::CircleAlert, theme.error),
            };
            header = header.child(
                div()
                    .id("agents-terminal-status-row")
                    .debug_selector(|| "rr-agent-terminal-status-row".into())
                    .w_full()
                    .min_h(theme.metrics.row_height - theme.metrics.gap / 2.)
                    .flex_shrink_0()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .text_size(theme.text_xs)
                    .text_color(color)
                    .child(
                        Icon::new(status_icon)
                            .size(theme.text_sm)
                            .text_color(color)
                            .flex_shrink_0(),
                    )
                    .child(div().flex_1().min_w(px(0.)).child(status.message))
                    .tooltip(move |window, cx| {
                        Tooltip::new(tooltip_status.clone()).build(window, cx)
                    }),
            );
        }
        header
    }
}

/// The ExitStatus success flag cannot replace the explicit zero code. Incomplete or contradictory receipts remain pending confirmation. A true non-zero value or “signal” indicates a failure.
///
/// @author kongweiguang
pub(super) fn terminal_exit_projection(view: &AgentSessionView) -> Option<TerminalExitProjection> {
    let terminal = view.terminal.as_ref()?;
    match terminal.lifecycle {
        SessionLifecycle::Exited => match terminal.exit_status.as_ref() {
            Some(status) if status.success && status.code == Some(0) && status.signal.is_none() => {
                Some(TerminalExitProjection::Normal)
            }
            Some(status)
                if !status.success
                    || status.code.is_some_and(|code| code != 0)
                    || status.signal.is_some() =>
            {
                Some(TerminalExitProjection::Failure)
            }
            _ => Some(TerminalExitProjection::Unknown),
        },
        SessionLifecycle::Closed => Some(TerminalExitProjection::Closed),
        SessionLifecycle::Failed => Some(TerminalExitProjection::Failed),
        SessionLifecycle::Starting | SessionLifecycle::Running | SessionLifecycle::Closing => None,
    }
}

/// The “typed” exit category mapping is converted into a short description; non-zero exit codes or signals are retained, ensuring that the actual failure reasons are not hidden.
///
/// @author kongweiguang
pub(super) fn terminal_exit_message(
    view: &AgentSessionView,
) -> Option<(String, TerminalStatusTone)> {
    let projection = terminal_exit_projection(view)?;
    let terminal = view.terminal.as_ref()?;
    let message = match projection {
        TerminalExitProjection::Normal => {
            crate::locale::text("已正常退出", "Exited normally").to_string()
        }
        TerminalExitProjection::Failure | TerminalExitProjection::Failed => {
            let detail = terminal.exit_status.as_ref().and_then(|status| {
                status
                    .code
                    .map(|code| {
                        crate::locale::text(format!("退出码 {code}"), format!("exit code {code}"))
                            .to_string()
                    })
                    .or_else(|| {
                        status.signal.as_ref().map(|signal| {
                            crate::locale::text(
                                format!("信号 {signal}"),
                                format!("signal {signal}"),
                            )
                            .to_string()
                        })
                    })
            });
            detail.map_or_else(
                || crate::locale::text("终端运行失败", "Terminal failed").to_string(),
                |detail| {
                    crate::locale::text(
                        format!("终端异常退出（{detail}）"),
                        format!("Terminal exited unsuccessfully ({detail})"),
                    )
                    .to_string()
                },
            )
        }
        TerminalExitProjection::Unknown => {
            crate::locale::text("已结束，退出结果待确认", "Exited; result unconfirmed").to_string()
        }
        TerminalExitProjection::Closed => {
            crate::locale::text("终端已关闭", "Terminal closed").to_string()
        }
    };
    let tone = match projection {
        TerminalExitProjection::Normal | TerminalExitProjection::Closed => {
            TerminalStatusTone::Neutral
        }
        TerminalExitProjection::Unknown => TerminalStatusTone::Warning,
        TerminalExitProjection::Failure | TerminalExitProjection::Failed => {
            TerminalStatusTone::Error
        }
    };
    Some((message, tone))
}

/// Real runtime errors are given priority over derived exit messages. Lifecycle summaries are only displayed when there are no runtime errors reported.
///
/// @author kongweiguang
pub(super) fn terminal_header_status(
    selected_view: Option<&AgentSessionView>,
    feedback: Option<&AgentTerminalFeedback>,
) -> Option<TerminalHeaderStatus> {
    if let Some(feedback) = feedback {
        return Some(TerminalHeaderStatus {
            message: feedback.message.clone(),
            tone: TerminalStatusTone::Error,
        });
    }
    let (message, tone) = terminal_exit_message(selected_view?)?;
    Some(TerminalHeaderStatus { message, tone })
}

/// During normal operation, the process is represented through the terminal canvas, without requiring any additional status lines. In cases of exit, failures, or pending recovery, clear notifications are still provided.
///
/// @author kongweiguang
pub(super) fn terminal_header_status_row(
    selected_view: Option<&AgentSessionView>,
    terminal_attached: bool,
    feedback: Option<&AgentTerminalFeedback>,
    continue_visible: bool,
) -> Option<TerminalHeaderStatus> {
    let status = terminal_header_status(
        if terminal_attached {
            selected_view
        } else {
            None
        },
        feedback,
    );
    status.or_else(|| {
        if terminal_attached || continue_visible {
            selected_view
                .filter(|view| !has_running_agent_terminal(view))
                .map(|view| TerminalHeaderStatus {
                    message: lifecycle_label(view),
                    tone: TerminalStatusTone::Neutral,
                })
        } else {
            None
        }
    })
}

/// “Continue” only appears when the gate is reopened after the current process is completed. “Pending/Unknown” still only allows for verification of the original transaction.
///
/// @author kongweiguang
pub(super) fn should_render_continue(view: Option<&AgentSessionView>) -> bool {
    view.is_some_and(agent_can_resume)
}

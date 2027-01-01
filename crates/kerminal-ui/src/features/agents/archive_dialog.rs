//! Confirmation dialog box for deleting (archiving) agent session records; sharing owner, busy, and error status with the panel.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, Render, Subscription, Window,
    assets::IconName,
    component::{
        Disableable, WindowExt as _,
        button::{Button, ButtonVariants},
        dialog::{DialogDescription, DialogEntrance, DialogFooter, DialogTitle},
    },
    div,
    prelude::*,
    px, relative,
};

use crate::theme::ThemeTokens;

use super::{AgentArchiveConfirmationOwner, AgentsPanel, render::has_running_agent_terminal};

impl AgentsPanel {
    /// Freeze the context of historical rows and reuse the focus and close semantics of the Kit component. Short fade-in/fade-out effects do not affect the already confirmed operation targets.
    ///
    /// @author kongweiguang
    pub(super) fn open_archive_confirmation(
        &mut self,
        mut owner: AgentArchiveConfirmationOwner,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.archive_confirmation_owner.is_some() {
            return;
        }
        self.archive_confirmation_generation =
            self.archive_confirmation_generation.wrapping_add(1).max(1);
        owner.generation = self.archive_confirmation_generation;
        self.archive_confirmation_owner = Some(owner.clone());
        self.archive_confirmation_error = None;
        let entity = cx.entity().clone();
        let runtime_active = self.sessions.iter().any(|view| {
            view.session.agent_session_id == owner.id
                && view.session.title == owner.expected_title
                && has_running_agent_terminal(view)
        });
        let runtime_description = if runtime_active {
            crate::locale::text(
                "该会话当前仍在 Kerminal 中运行，删除记录后会同时关闭这里的 Agent 终端。",
                "This chat is still running in Kerminal. Deleting the record also closes its Agent terminal here.",
            )
        } else {
            crate::locale::text(
                "删除后，这条会话将不再出现在 Kerminal 的历史列表中。",
                "This chat will no longer appear in Kerminal's history list.",
            )
        };
        let footer_entity =
            cx.new(|cx| AgentArchiveConfirmationFooter::new(entity.clone(), owner.clone(), cx));
        let content_entity = cx.new(|cx| {
            AgentArchiveConfirmationContent::new(
                entity.clone(),
                owner.clone(),
                runtime_description.to_string(),
                footer_entity.clone(),
                cx,
            )
        });
        window.open_dialog(cx, move |dialog, window, app| {
            let theme = entity.update(app, |_, cx| {
                ThemeTokens::current(window, cx).for_tool_panel()
            });
            let confirm_entity = entity.clone();
            let confirm_owner = owner.clone();
            let cancel_entity = entity.clone();
            let cancel_owner = owner.clone();
            let dialog_content = content_entity.clone();
            dialog
                .centered()
                .entrance(DialogEntrance::Fade)
                .p_0()
                .gap_0()
                .min_h(px(0.))
                .close_button(false)
                .backdrop_blur(theme.modal_blur_radius)
                .surface_backdrop_filter(theme.floating_blur_radius, theme.floating_saturation)
                .bg(theme.floating_surface)
                .border_color(theme.tool_panel_border)
                .rounded(theme.radius_dialog)
                .child(dialog_content)
                .on_ok(move |_, window, app| {
                    let owner = confirm_owner.clone();
                    let window_handle = window.window_handle();
                    confirm_entity.update(app, |panel, cx| {
                        panel.confirm_archive_confirmation(&owner, window_handle, cx);
                    });
                    false
                })
                .on_cancel(move |_, _, app| {
                    cancel_entity.update(app, |panel, cx| {
                        panel.cancel_archive_confirmation(&cancel_owner, cx)
                    })
                })
        });
        cx.notify();
    }
}

/// Confirm the status of the panel, including its owner status, whether it is busy, and any errors that may occur. This helps prevent asynchronous failures from being obscured by the modal window.
///
/// @author kongweiguang
struct AgentArchiveConfirmationContent {
    panel: Entity<AgentsPanel>,
    owner: AgentArchiveConfirmationOwner,
    runtime_description: String,
    footer: Entity<AgentArchiveConfirmationFooter>,
    _panel_subscription: Subscription,
}

impl AgentArchiveConfirmationContent {
    /// Subscribe to the unique panel status source. If there are failures, retrying is possible. The submit button will be disabled, and a loading icon will be displayed.
    ///
    /// @author kongweiguang
    fn new(
        panel: Entity<AgentsPanel>,
        owner: AgentArchiveConfirmationOwner,
        runtime_description: String,
        footer: Entity<AgentArchiveConfirmationFooter>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _panel_subscription = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            owner,
            runtime_description,
            footer,
            _panel_subscription,
        }
    }
}

impl Render for AgentArchiveConfirmationContent {
    /// The fixed header and footer remain intact, along with the bounded body text. The status
    /// information appears only once; the pop-up window is refreshed simultaneously with the active
    /// theme. The icon box uses actual colors `theme.panel`, rather than surfaces that have been
    /// made transparent by `for_tool_panel()`. This prevents any transparency issues.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (busy, _, error) = self
            .panel
            .read(cx)
            .archive_confirmation_feedback(&self.owner);
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        let foreground = theme.foreground;
        let title = self.owner.expected_title.clone();
        let runtime_description = self.runtime_description.clone();
        let cancel_parent = self.panel.clone();
        let cancel_owner = self.owner.clone();
        let max_height = (theme.metrics.control_height * 9.)
            .min((window.viewport_size().height - theme.metrics.dialog_padding * 2.).max(px(0.)));

        let mut body = div()
            .id("agent-archive-confirmation-content")
            .w_full()
            .min_h(px(0.))
            .flex_1()
            .flex()
            .flex_col()
            .gap(theme.metrics.panel_padding)
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.panel_padding)
                    .p(theme.metrics.panel_padding)
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.tool_panel_border)
                    .bg(theme.muted_surface())
                    .child(
                        div()
                            .size(theme.metrics.control_height)
                            .flex_none()
                            .rounded(theme.control_radius)
                            .bg(theme.panel)
                            .text_color(theme.muted)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(IconName::MessageSquare),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_sm)
                            .text_color(foreground)
                            .line_height(relative(1.5))
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    ),
            )
            .child(
                div()
                    .text_size(theme.text_xs)
                    .line_height(relative(1.5))
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "Codex、Claude 或其他 Agent 服务商自身保存的历史不会被删除。",
                        "History saved by Codex, Claude, or another Agent provider is not deleted.",
                    )),
            );
        if let Some(error) = error {
            body = body.child(
                div()
                    .id("agent-archive-confirmation-error")
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(error),
            );
        }
        div()
            .id("agent-archive-confirmation-surface")
            .w_full()
            .max_h(max_height)
            .min_h(px(0.))
            .text_color(foreground)
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(theme.metrics.section_gap)
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.section_gap)
                    .border_b_1()
                    .border_color(theme.tool_panel_border)
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                DialogTitle::new()
                                    .text_size(theme.text_heading)
                                    .line_height(relative(1.25))
                                    .child(crate::locale::text(
                                        "删除会话记录？",
                                        "Delete chat record?",
                                    )),
                            )
                            .child(
                                DialogDescription::new()
                                    .text_size(theme.text_xs)
                                    .line_height(relative(1.5))
                                    .text_color(theme.muted)
                                    .child(runtime_description),
                            ),
                    )
                    .child(
                        crate::ui_button::icon_button(
                            "agent-archive-close",
                            IconName::Close,
                            crate::locale::text("关闭弹窗", "Close dialog"),
                        )
                        .disabled(busy)
                        .on_click(move |_, window, app| {
                            cancel_parent.update(app, |panel, cx| {
                                if panel.cancel_archive_confirmation(&cancel_owner, cx) {
                                    window.close_dialog(cx);
                                }
                            });
                        }),
                    ),
            )
            .child(body)
            .child(self.footer.clone())
    }
}

/// Confirm that the button is subscribed to the same panel owner as the text, to avoid repeated archiving or cancellation when the pop-up window is busy.
///
/// @author kongweiguang
struct AgentArchiveConfirmationFooter {
    panel: Entity<AgentsPanel>,
    owner: AgentArchiveConfirmationOwner,
    _panel_subscription: Subscription,
}

impl AgentArchiveConfirmationFooter {
    /// The footer section has its own projection area, but the “busy” message is not displayed here. It shares the same panel as the main text. The outer border and focus of this section are still managed by the Kit Dialog component.
    ///
    /// @author kongweiguang
    fn new(
        panel: Entity<AgentsPanel>,
        owner: AgentArchiveConfirmationOwner,
        cx: &mut Context<Self>,
    ) -> Self {
        let _panel_subscription = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            owner,
            _panel_subscription,
        }
    }
}

impl Render for AgentArchiveConfirmationFooter {
    /// If it fails, it will remain in the original owner’s control for retrying. Dangerous actions should share the same font size as cancel operations, and irreversible results should be clearly distinguished from those that can be undone.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (busy, owner_is_current, _) = self
            .panel
            .read(cx)
            .archive_confirmation_feedback(&self.owner);
        let parent = self.panel.clone();
        let owner = self.owner.clone();
        let cancel_parent = parent.clone();
        let cancel_owner = owner.clone();
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        DialogFooter::new()
            .w_full()
            .flex_shrink_0()
            .justify_end()
            .flex_wrap()
            .gap(theme.metrics.gap)
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .border_t_1()
            .border_color(theme.tool_panel_border)
            .child(
                Button::new("agent-archive-cancel")
                    .ghost()
                    .h(theme.metrics.control_height)
                    .px(theme.metrics.panel_padding)
                    .text_size(theme.text_sm)
                    .line_height(relative(1.25))
                    .font_weight(gpui_kit::FontWeight::NORMAL)
                    .label(crate::locale::text("取消", "Cancel"))
                    .disabled(busy)
                    .on_click(move |_, window, cx| {
                        cancel_parent.update(cx, |panel, cx| {
                            if panel.cancel_archive_confirmation(&cancel_owner, cx) {
                                window.close_dialog(cx);
                            }
                        });
                    }),
            )
            .child(
                Button::new("agent-archive-confirm")
                    .danger()
                    .h(theme.metrics.control_height)
                    .px(theme.metrics.panel_padding)
                    .text_size(theme.text_sm)
                    .line_height(relative(1.25))
                    .font_weight(gpui_kit::FontWeight::NORMAL)
                    .icon(IconName::Trash)
                    .label(if busy {
                        crate::locale::text("正在删除", "Deleting")
                    } else {
                        crate::locale::text("删除记录", "Delete record")
                    })
                    .disabled(busy || !owner_is_current)
                    .on_click(move |_, window, cx| {
                        let window_handle = window.window_handle();
                        parent.update(cx, |panel, cx| {
                            panel.confirm_archive_confirmation(&owner, window_handle, cx);
                        });
                    }),
            )
    }
}

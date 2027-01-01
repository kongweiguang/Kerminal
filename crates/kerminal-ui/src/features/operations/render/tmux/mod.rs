//! tmux-specific drawing and interaction interfaces. These components are organized into main lists, tree-structured details, quick-access options, and pop-up windows, ensuring cohesion within the system.
//!
//! @author kongweiguang

mod dialogs;
mod quickref;
mod tree;

use std::collections::HashSet;

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, SharedString,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable, Icon,
        button::{Button, ButtonVariants},
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_application::operations::TmuxCapability;
use kerminal_domain::operations::TmuxSession;

use super::super::TmuxDetailState;
use super::{
    OperationsView, SectionPhase, error_row, localized_text, section_page, tmux_attach_guidance,
};
use crate::theme::ThemeTokens;
use tree::transparent_row_button_variant;

#[cfg(test)]
pub(super) use dialogs::tmux_panel_dialog_needs_recheck;
#[cfg(test)]
pub(super) use quickref::{
    tmux_quickref_can_direct_send, tmux_quickref_copy_text, tmux_tool_rail_quickref_toggle,
};
#[cfg(test)]
pub(super) use tree::tmux_pane_summary;

/// Unified construction of the session window and client count text, eliminating duplicate concatenation in both the toolbar and the full operation page.
///
/// @author kongweiguang
fn tmux_session_counts_label(session: &TmuxSession) -> String {
    let windows_unit = localized_text(
        "个窗口",
        if session.windows == 1 {
            "window"
        } else {
            "windows"
        },
    );
    let clients_unit = localized_text(
        "个客户端",
        if session.clients == 1 {
            "client"
        } else {
            "clients"
        },
    );
    format!(
        "{} {} · {} {}",
        session.windows, windows_unit, session.clients, clients_unit
    )
}

/// Unified mapping of session semantic status indicators ensures that the compact columns and complete pages use the same visual standard.
///
/// @author kongweiguang
fn tmux_session_status_color(current: bool, attached: bool, theme: ThemeTokens) -> gpui_kit::Hsla {
    if current {
        theme.active_connection_indicator()
    } else if attached {
        theme.ready_connection_indicator()
    } else {
        theme.muted
    }
}

/// The base width of the additional menu items in a session is adjusted according to the current text scaling ratio, so that they can be displayed at a 200% scale.
const TMUX_SESSION_MENU_BASE_WIDTH: f32 = 216.;

/// The right rail only retains the collapsed state of the visible list itself, to avoid the details being affected by the display state.
///
/// @author kongweiguang
#[derive(Debug, Default, Eq, PartialEq)]
pub(in crate::features::operations) struct TmuxPanelPresentation {
    pub(super) expanded_session_ids: HashSet<String>,
    pub(in crate::features::operations) quickref_open: bool,
}

impl TmuxPanelPresentation {
    /// The acceptance process involves verifying the actual state of disclosure. No modifications across modules or additional network access points are allowed.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(in crate::features::operations) fn acceptance_quickref_open(&self) -> bool {
        self.quickref_open
    }

    /// The same panel can independently display multiple sessions. Stable session IDs ensure that refreshing and rearranging the list does not affect user selections.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn toggle_session_details(
        &mut self,
        session_id: &str,
    ) -> bool {
        if self.expanded_session_ids.remove(session_id) {
            false
        } else {
            self.expanded_session_ids.insert(session_id.to_owned());
            true
        }
    }

    /// The Quick Reference Table is a separate area for progressive disclosure purposes. It no longer utilizes the folded state of the entire workspace.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_quickref(&mut self) {
        self.quickref_open = !self.quickref_open;
    }
}

impl OperationsView {
    /// Place the target, capability status, and session list at the same visual level; the creation, renaming, and termination processes are handled exclusively by the Root host.
    ///
    /// @author kongweiguang
    pub(super) fn render_tmux(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        if self.section_selection.is_fixed() {
            return self.render_tmux_tool_rail(theme, cx).into_any_element();
        }

        let sessions = self
            .tmux
            .data()
            .map(|snapshot| snapshot.sessions.clone())
            .unwrap_or_default();
        let attach_ready = self.tmux_attach_ready();
        let capability = self.tmux.data().map(|snapshot| &snapshot.capability);
        let create_enabled = self.tmux.phase() == SectionPhase::Ready
            && super::super::actions::tmux_session_creation_enabled(
                self.busy,
                self.tmux_target_available(),
                capability,
            );
        let mut body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(self.render_tmux_header(theme, create_enabled, cx));

        if !self.tmux_target_available() {
            body = body.child(crate::ui_surface::panel_empty_state(
                theme,
                IconName::PanelsTopLeft,
                crate::locale::text("目标不可用", "Target unavailable"),
                Some(crate::locale::text(
                    "请选择 SSH 主机或聚焦本机终端，再连接或管理 tmux 会话。",
                    "Select an SSH host or focus a local terminal to manage tmux sessions.",
                )),
            ));
        } else {
            if let Some((zh_cn, en_us)) =
                tmux_attach_guidance(attach_ready, self.tmux_attach_binding.is_some())
            {
                body = body.child(
                    div()
                        .w_full()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(zh_cn, en_us)),
                );
            }
            if let Some(snapshot) = self.tmux.data() {
                if tmux_tool_rail_feedback_visible(self.tmux.phase(), self.tmux.error().is_some()) {
                    body = body.child(self.render_tmux_inline_refresh_recovery(theme, cx));
                }
                if !snapshot.capability.available {
                    let reason = snapshot.capability.reason.clone().unwrap_or_else(|| {
                        crate::locale::text(
                            "目标未安装 tmux。",
                            "tmux is not installed on this target.",
                        )
                        .to_string()
                    });
                    body = body.child(
                        crate::ui_surface::panel_empty_state(
                            theme,
                            IconName::TriangleAlert,
                            crate::locale::text("目标未安装 tmux", "tmux unavailable"),
                            Some(reason.into()),
                        )
                        .child(self.render_tmux_retry_button(
                            "tmux-full-recheck",
                            crate::locale::text("重新检测", "Recheck"),
                            theme,
                            cx,
                        )),
                    );
                } else if sessions.is_empty() {
                    body = body.child(
                        crate::ui_surface::panel_empty_state(
                            theme,
                            IconName::PanelsTopLeft,
                            crate::locale::text("暂无会话", "No sessions"),
                            Some(crate::locale::text(
                                "新建一个 tmux 会话即可开始。",
                                "Create a tmux session to get started.",
                            )),
                        )
                        .child(self.render_tmux_empty_create_button(
                            "tmux-full-empty-create",
                            create_enabled,
                            theme,
                            cx,
                        )),
                    );
                } else {
                    for session in sessions {
                        body = body.child(self.render_tmux_session(session, theme, cx));
                    }
                }
            } else if self.tmux.phase() == SectionPhase::Failed || self.tmux.error().is_some() {
                let reason = self.tmux.error().map(ToOwned::to_owned).unwrap_or_else(|| {
                    crate::locale::text("无法读取 tmux 会话列表。", "Could not load tmux sessions.")
                        .to_string()
                });
                body = body.child(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::CircleAlert,
                        crate::locale::text("读取失败", "Failed to load"),
                        Some(reason.into()),
                    )
                    .child(self.render_tmux_retry_button(
                        "tmux-full-retry",
                        crate::locale::text("重试", "Retry"),
                        theme,
                        cx,
                    )),
                );
            } else if self.tmux.phase() == SectionPhase::Cancelled {
                body = body.child(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::CircleAlert,
                        crate::locale::text("读取已取消", "Load cancelled"),
                        Some(crate::locale::text(
                            "可以重新读取当前目标的 tmux 会话。",
                            "You can reload tmux sessions for this target.",
                        )),
                    )
                    .child(self.render_tmux_retry_button(
                        "tmux-full-retry-cancelled",
                        crate::locale::text("重试", "Retry"),
                        theme,
                        cx,
                    )),
                );
            }
            body = body.child(self.render_tmux_quickref(theme, cx));
        }

        section_page(
            crate::locale::text("tmux", "tmux"),
            body,
            theme,
            self.compact_layout,
            self.section_selection.is_fixed(),
        )
        .into_any_element()
    }

    /// Fix the right rail to eliminate duplicate entries for page headers and empty states: The
    /// target is unavailable/installed/failed/empty list should be presented only once. During
    /// snapshot refresh, no placeholder insertions are allowed; sendable quick reference tables are
    /// hidden when the target is unavailable.
    ///
    /// @author kongweiguang
    fn render_tmux_tool_rail(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let capability = self.tmux.data().map(|snapshot| &snapshot.capability);
        let data_opacity = self.fixed_data_entrance_opacity();
        let create_enabled = self.tmux.phase() == SectionPhase::Ready
            && super::super::actions::tmux_session_creation_enabled(
                self.busy,
                self.tmux_target_available(),
                capability,
            );
        let mut body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(self.render_tmux_tool_rail_header(theme, create_enabled, cx))
            .children(self.compact_operation_feedback(theme, cx));

        if !self.tmux_target_available() {
            body = body.child(crate::ui_surface::panel_empty_state(
                theme,
                IconName::PanelsTopLeft,
                crate::locale::text("目标不可用", "Target unavailable"),
                Some(crate::locale::text(
                    "请先聚焦一个已就绪的本机或 SSH 终端。",
                    "Focus a ready local or SSH terminal first.",
                )),
            ));
        } else {
            if let Some(sessions) =
                self.render_tmux_tool_rail_body(create_enabled, data_opacity, theme, cx)
            {
                body = body.child(sessions);
            }
            body = body.child(self.render_tmux_tool_rail_quickref(theme, cx));
        }

        section_page(
            crate::locale::text("tmux", "tmux"),
            body,
            theme,
            self.compact_layout,
            true,
        )
    }

    /// Determine the content of the right rail based on the current snapshot and the reading phase:
    /// Snapshots that already exist should remain stable without any jitter. In cases where there
    /// are no snapshots, failures/cancellations and empty lists will be presented by
    /// `ui_surface::panel_empty_state` as a single point.
    ///
    /// @author kongweiguang
    fn render_tmux_tool_rail_body(
        &self,
        create_enabled: bool,
        data_opacity: f32,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(snapshot) = self.tmux.data() else {
            if self.tmux.phase() == SectionPhase::Failed || self.tmux.error().is_some() {
                let detail = self.tmux.error().map(ToOwned::to_owned).unwrap_or_else(|| {
                    crate::locale::text("无法读取 tmux 会话。", "Could not load tmux sessions.")
                        .to_string()
                });
                return Some(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::CircleAlert,
                        crate::locale::text("读取失败", "Failed to load"),
                        Some(detail.into()),
                    )
                    .child(self.render_tmux_retry_button(
                        "tmux-panel-retry",
                        crate::locale::text("重试", "Retry"),
                        theme,
                        cx,
                    ))
                    .into_any_element(),
                );
            }
            if self.tmux.phase() == SectionPhase::Cancelled {
                return Some(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::CircleAlert,
                        crate::locale::text("读取已取消", "Load cancelled"),
                        Some(crate::locale::text(
                            "可以重新读取当前目标的 tmux 会话。",
                            "You can reload tmux sessions for this target.",
                        )),
                    )
                    .child(self.render_tmux_retry_button(
                        "tmux-panel-retry-cancelled",
                        crate::locale::text("重试", "Retry"),
                        theme,
                        cx,
                    ))
                    .into_any_element(),
                );
            }
            return None;
        };

        let mut container = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap);

        if tmux_tool_rail_feedback_visible(self.tmux.phase(), self.tmux.error().is_some()) {
            container = container.child(self.render_tmux_inline_refresh_recovery(theme, cx));
        }

        if !snapshot.capability.available {
            let reason = snapshot.capability.reason.clone().unwrap_or_else(|| {
                crate::locale::text("目标未安装 tmux。", "tmux is not installed on this target.")
                    .to_string()
            });
            return Some(
                container
                    .child(
                        crate::ui_surface::panel_empty_state(
                            theme,
                            IconName::TriangleAlert,
                            crate::locale::text("目标未安装 tmux", "tmux unavailable"),
                            Some(reason.into()),
                        )
                        .child(self.render_tmux_retry_button(
                            "tmux-panel-recheck",
                            crate::locale::text("重新检测", "Recheck"),
                            theme,
                            cx,
                        )),
                    )
                    .into_any_element(),
            );
        }

        if snapshot.sessions.is_empty() {
            return Some(
                container
                    .child(
                        crate::ui_surface::panel_empty_state(
                            theme,
                            IconName::PanelsTopLeft,
                            crate::locale::text("暂无会话", "No sessions"),
                            Some(crate::locale::text(
                                "新建一个 tmux 会话即可开始。",
                                "Create a tmux session to get started.",
                            )),
                        )
                        .child(self.render_tmux_empty_create_button(
                            "tmux-panel-empty-create",
                            create_enabled,
                            theme,
                            cx,
                        )),
                    )
                    .into_any_element(),
            );
        }

        let current_session_id = self.tmux_panel_current_session_id();
        let current_session_name = self.tmux_current_session_name.as_deref();
        let sessions = sort_tmux_panel_sessions(
            snapshot.sessions.clone(),
            current_session_id,
            current_session_name,
            &snapshot.capability.target_ref,
        );
        let count = sessions.len();
        let mut rows = div()
            .debug_selector(|| "rr-tmux-sessions".into())
            .w_full()
            .min_w_0()
            .flex()
            .flex_col();
        for (index, session) in sessions.into_iter().enumerate() {
            rows = rows.child(self.render_tmux_tool_rail_session(
                session,
                index + 1 < count,
                theme,
                cx,
            ));
        }
        let capability = Some(&snapshot.capability);
        Some(
            container
                .child(rows.when(
                    tmux_data_entrance_applies(capability, data_opacity),
                    |data| data.opacity(data_opacity),
                ))
                .into_any_element(),
        )
    }

    /// When the refresh of an existing snapshot fails or is canceled, a compact single-line retry prompt is provided above the original list, without clearing any existing sessions.
    ///
    /// @author kongweiguang
    fn render_tmux_inline_refresh_recovery(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let message = self.tmux.error().map(ToOwned::to_owned).unwrap_or_else(|| {
            crate::locale::text("读取已取消，可重试。", "Read cancelled; you can retry.")
                .to_string()
        });
        div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .px(theme.metrics.gap)
            .py(theme.metrics.gap / 2.)
            .rounded(theme.control_radius)
            .bg(theme.subtle_background())
            .child(div().min_w_0().flex_1().child(error_row(&message, theme)))
            .child(self.render_tmux_retry_button(
                "tmux-inline-retry",
                crate::locale::text("重试", "Retry"),
                theme,
                cx,
            ))
    }

    /// When the list is empty, provide a controlled `outline` for creating new sessions to avoid using the illegal `.primary()`.
    ///
    /// @author kongweiguang
    fn render_tmux_empty_create_button(
        &self,
        id: &'static str,
        create_enabled: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .compact()
            .outline()
            .rounded(theme.control_radius)
            .icon(IconName::Plus)
            .label(crate::locale::text("新建会话", "Create session"))
            .disabled(self.busy || !create_enabled)
            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                view.request_tmux_create_dialog(window, cx);
            }))
    }

    /// A unified retry button for cases where the read operation fails or the process is canceled.
    ///
    /// @author kongweiguang
    fn render_tmux_retry_button(
        &self,
        id: &'static str,
        label: SharedString,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .compact()
            .outline()
            .rounded(theme.control_radius)
            .icon(IconName::RefreshCw)
            .label(label)
            .disabled(
                self.busy
                    || self.tmux.phase() == SectionPhase::Loading
                    || !self.tmux_target_available(),
            )
            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.load_tmux(cx)))
    }

    /// The titles of fixed columns retain the target aliases. Only for SSH targets, the transmission prefixes added by the tool panel’s helper functions are removed.
    ///
    /// @author kongweiguang
    fn tmux_tool_rail_target_label(&self) -> String {
        let host_id = match self.tool_rail_target.as_ref() {
            Some(super::super::ToolRailOperationTarget::Ssh { host_id }) => Some(host_id),
            None => self.host_target.as_ref(),
            Some(_) => None,
        };
        let Some(host_id) = host_id else {
            return self.tool_rail_target_label();
        };
        let display_name = self
            .host_display_names
            .get(host_id)
            .map(|name| name.to_string());
        tmux_ssh_host_display_label(display_name.as_deref(), host_id.as_str())
    }

    /// The target, version number, and frequently used actions are all displayed on a single panel
    /// header, eliminating the need for duplicate rendering of the second line of status
    /// information. The icon is uniformly set to `IconName::PanelsTopLeft`, and the exit button is
    /// strictly controlled by the `tmux_detach_ready()` gate.
    ///
    /// @author kongweiguang
    fn render_tmux_tool_rail_header(
        &self,
        theme: ThemeTokens,
        create_enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let capability = self.tmux.data().map(|snapshot| &snapshot.capability);
        let status_tone = tmux_header_tone(self.tmux.phase(), capability);
        let status_color = match status_tone {
            TmuxHeaderTone::Ready => theme.ready_connection_indicator(),
            TmuxHeaderTone::Loading => theme.accent,
            TmuxHeaderTone::Error => theme.error,
            TmuxHeaderTone::Neutral => theme.muted,
        };
        let available = self.tmux_target_available()
            && self.tmux.phase() == SectionPhase::Ready
            && capability.is_some_and(|capability| capability.available);
        let version_badge = if self.tmux_target_available() {
            tmux_tool_rail_header_version(capability)
        } else {
            None
        };
        let refresh_enabled = self.tmux_target_available()
            && !self.busy
            && self.tmux.phase() != SectionPhase::Loading;
        let detach_enabled = self.tmux_detach_ready();
        let has_attached_session = self
            .tmux
            .data()
            .is_some_and(|snapshot| snapshot.sessions.iter().any(|session| session.attached));
        let detach_tooltip = if detach_enabled {
            crate::locale::text("退出 tmux（Ctrl-b d）", "Exit tmux (Ctrl-b d)")
        } else if has_attached_session {
            crate::locale::text(
                "当前终端未通过面板附着；若在终端手动进入，可在会话右侧「…」中分离客户端",
                "This terminal was not attached via the panel; if you attached manually, use '…' on the session row to detach",
            )
        } else {
            crate::locale::text(
                "当前终端未附着 tmux 会话，无法退出",
                "Current terminal is not attached to a tmux session",
            )
        };
        let target_label = self.tmux_tool_rail_target_label();
        let target_tooltip = target_label.clone();

        crate::ui_surface::panel_header(theme)
            .w_full()
            .px_0()
            .pt_0()
            .pb(theme.metrics.gap)
            .child(
                Icon::new(IconName::PanelsTopLeft)
                    .size(theme.metrics.icon_size)
                    .text_color(theme.accent),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap * 0.75)
                            .line_height(relative(1.4))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.text_sm)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("tmux"),
                            )
                            .when(available, |row| {
                                row.child(
                                    div()
                                        .size(theme.metrics.gap * 0.75)
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(status_color),
                                )
                            })
                            .when_some(version_badge, |row, version| {
                                row.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(version),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(format!("tmux-panel-target-{}", cx.entity_id().as_u64()))
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .line_height(relative(1.4))
                            .tooltip(move |window, cx| {
                                Tooltip::new(target_tooltip.clone()).build(window, cx)
                            })
                            .child(target_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        crate::ui_button::icon_button(
                            "operations-tmux-refresh",
                            IconName::RefreshCw,
                            crate::locale::text("刷新", "Refresh"),
                        )
                        .debug_selector(|| "rr-tmux-refresh".into())
                        .w(theme.metrics.control_height)
                        .h(theme.metrics.control_height)
                        .rounded(theme.control_radius)
                        .loading_icon(IconName::RefreshCw)
                        .loading(self.tmux.phase() == SectionPhase::Loading)
                        .tooltip(crate::locale::text("刷新", "Refresh"))
                        .disabled(!refresh_enabled)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.load_tmux(cx))),
                    )
                    .child(
                        crate::ui_button::icon_button(
                            "tmux-create-open",
                            IconName::Plus,
                            crate::locale::text("新建会话", "Create session"),
                        )
                        .w(theme.metrics.control_height)
                        .h(theme.metrics.control_height)
                        .rounded(theme.control_radius)
                        .tooltip(crate::locale::text("新建会话", "Create session"))
                        .disabled(self.busy || !create_enabled)
                        .on_click(cx.listener(
                            |view, _: &ClickEvent, window, cx| {
                                view.request_tmux_create_dialog(window, cx);
                            },
                        )),
                    )
                    .child(
                        crate::ui_button::icon_button(
                            "tmux-detach-current",
                            IconName::LogOut,
                            crate::locale::text("退出 tmux", "Exit tmux"),
                        )
                        .w(theme.metrics.control_height)
                        .h(theme.metrics.control_height)
                        .rounded(theme.control_radius)
                        .tooltip(detach_tooltip)
                        .disabled(!detach_enabled)
                        .on_click(cx.listener(
                            |view, _: &ClickEvent, _, cx| {
                                view.request_tmux_detach_current(cx);
                            },
                        )),
                    ),
            )
    }

    /// Right rail single-line session: The entire line in the main area can be clicked to expand
    /// the `Session → Window → Pane` tree. On the right side, only 1 high-frequency main button
    /// (either not attached or currently detached) and 1 `Ellipsis` drop-down menu are retained,
    /// freeing up space for the session name.
    ///
    /// @author kongweiguang
    fn render_tmux_tool_rail_session(
        &self,
        session: TmuxSession,
        has_next: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let display_name = tmux_session_name(&session);
        let expanded = self.tmux_panel.expanded_session_ids.contains(&session.id);
        let current = self.tmux_panel_session_is_current(&session);
        let (status_zh, status_en) = tmux_tool_rail_session_status(current, session.attached);
        let toggle_label = if expanded {
            crate::locale::text(
                format!("收起 {display_name} 详情"),
                format!("Collapse {display_name} details"),
            )
        } else {
            crate::locale::text(
                format!("展开 {display_name} 详情"),
                format!("Expand {display_name} details"),
            )
        };
        let status_color = tmux_session_status_color(current, session.attached, theme);
        let mono_font_family = cx.theme().mono_font_family.clone();
        let state_id = session.id.clone();
        let expand_name = display_name.clone();
        let attach_id = session.id.clone();
        let attach_name = display_name.clone();
        let is_ready = self.tmux.phase() == SectionPhase::Ready;
        let target_available = self.tmux_target_available();
        let primary_action = if current {
            let detach_enabled = self.tmux_detach_ready();
            let tooltip = if detach_enabled {
                crate::locale::text("分离当前终端", "Detach current terminal")
            } else {
                crate::locale::text(
                    "当前终端暂时无法发送分离快捷键",
                    "Cannot detach from the current terminal right now",
                )
            };
            crate::ui_button::icon_button(
                format!("tmux-panel-detach-{}", session.id),
                IconName::LogOut,
                tooltip.clone(),
            )
            .rounded(theme.control_radius)
            .tooltip(tooltip)
            .disabled(!detach_enabled)
            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                view.request_tmux_detach_current(cx);
            }))
        } else {
            let attach_disabled = self.busy
                || !is_ready
                || self.tmux_detach_pending.is_some()
                || !target_available
                || !self.tmux_attach_ready();
            let tooltip = if !self.tmux_attach_ready() {
                crate::locale::text(
                    "请聚焦同目标终端后再连接",
                    "Focus a terminal for this target to attach",
                )
            } else {
                crate::locale::text("连接到当前终端", "Attach to current terminal")
            };
            crate::ui_button::icon_button(
                format!("tmux-panel-attach-{}", session.id),
                IconName::Link2,
                crate::locale::text("连接到当前终端", "Attach to current terminal"),
            )
            .rounded(theme.control_radius)
            .tooltip(tooltip)
            .disabled(attach_disabled)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                view.request_tmux_attach(attach_id.clone(), attach_name.clone(), cx);
            }))
        };

        let more_menu = self.render_tmux_session_more_menu(
            &session,
            &display_name,
            is_ready,
            target_available,
            theme,
            cx,
        );

        let main_toggle = Button::new(format!("tmux-panel-details-{}", session.id))
            .compact()
            .ghost()
            .custom(transparent_row_button_variant(theme, cx))
            .min_w_0()
            .flex_1()
            .h_auto()
            .p_0()
            .justify_start()
            .tab_stop(true)
            .accessibility_label(toggle_label)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                view.toggle_tmux_tool_rail_session(state_id.clone(), expand_name.clone(), cx);
            }))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap * 0.75)
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(theme.text_xs)
                        .text_color(theme.muted),
                    )
                    .child(
                        div()
                            .size(theme.metrics.gap * 0.75)
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(status_color),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap / 4.)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(theme.text_sm)
                                    .font_family(mono_font_family)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if current {
                                        theme.selected_foreground
                                    } else {
                                        theme.foreground
                                    })
                                    .child(display_name.clone()),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap * 0.75)
                                    .text_size(theme.text_xs)
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(if current {
                                                theme.active_connection_indicator()
                                            } else {
                                                theme.muted
                                            })
                                            .child(crate::locale::text(status_zh, status_en)),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(theme.muted)
                                            .child(tmux_session_counts_label(&session)),
                                    ),
                            ),
                    ),
            );

        let header_row = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(theme.metrics.gap / 2.)
            .px(theme.metrics.gap / 2.)
            .py(theme.metrics.gap * 0.75)
            .rounded(theme.control_radius)
            .when(current, |row| row.bg(theme.surface_selected()))
            .when(!current, |row| {
                row.hover(move |style| style.bg(theme.surface_hover()))
            })
            .child(main_toggle)
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(theme.metrics.gap / 4.)
                    .child(primary_action)
                    .child(more_menu),
            );

        let mut item = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .py(theme.metrics.gap / 4.)
            .when(has_next, |row| row.border_b_1().border_color(theme.border))
            .child(header_row);

        if expanded {
            item = item.child(self.render_tmux_tool_rail_session_tree(&session, theme, cx));
        }

        item.into_any_element()
    }

    /// Rename the categories, separate all client-related actions from dangerous session termination actions into a shared floating menu, to reduce the overcrowding of buttons in the right rail.
    ///
    /// @author kongweiguang
    fn render_tmux_session_more_menu(
        &self,
        session: &TmuxSession,
        display_name: &str,
        is_ready: bool,
        target_available: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity().clone();
        let rename_id = session.id.clone();
        let detach_id = session.id.clone();
        let kill_id = session.id.clone();
        let session_clients = session.clients;
        let mutation_disabled = self.busy || !is_ready || !target_available;
        let detach_all_disabled = mutation_disabled || session_clients == 0;
        let scale = theme.text_body.as_f32() / 14.;
        let menu_width = px(TMUX_SESSION_MENU_BASE_WIDTH * scale);

        crate::ui_button::icon_button(
            format!("tmux-panel-more-{}", session.id),
            IconName::Ellipsis,
            crate::locale::text(
                format!("更多操作 {display_name}"),
                format!("More actions for {display_name}"),
            ),
        )
        .rounded(theme.control_radius)
        .tooltip(crate::locale::text("更多操作", "More actions"))
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::context_menu(menu, theme, Some(menu_width));
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("重命名…", "Rename…"))
                    .icon(IconName::Pencil)
                    .disabled(mutation_disabled)
                    .on_click({
                        let entity = entity.clone();
                        let rename_id = rename_id.clone();
                        move |_, window, app| {
                            entity.update(app, |view, cx| {
                                view.request_tmux_rename_dialog(rename_id.clone(), window, cx);
                            });
                        }
                    }),
            );
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text(
                    "分离此会话全部客户端",
                    "Detach all clients",
                ))
                .icon(IconName::Unlink2)
                .disabled(detach_all_disabled)
                .on_click({
                    let entity = entity.clone();
                    let detach_id = detach_id.clone();
                    move |_, _, app| {
                        entity.update(app, |view, cx| {
                            if view.tmux.phase() == SectionPhase::Ready {
                                view.detach_tmux_session(detach_id.clone(), cx);
                            }
                        });
                    }
                }),
            );
            menu = menu.item(PopupMenuItem::separator());
            menu.item(
                PopupMenuItem::new(crate::locale::text("结束会话…", "End session…"))
                    .danger()
                    .icon(IconName::Trash)
                    .disabled(mutation_disabled)
                    .on_click({
                        let entity = entity.clone();
                        let kill_id = kill_id.clone();
                        move |_, _, app| {
                            entity.update(app, |view, cx| {
                                view.request_tmux_kill_dialog(kill_id.clone(), cx);
                            });
                        }
                    }),
            )
        })
        .offset(theme.metrics.gap * 0.75)
        .into_any_element()
    }

    /// When clicking on the session row in the right rail, the real window and split pane trees are pulled in according to needs. When the current details of the session are dismissed, the ongoing reading is canceled and the generation is incremented.
    ///
    /// @author kongweiguang
    fn toggle_tmux_tool_rail_session(
        &mut self,
        session_id: String,
        session_name: String,
        cx: &mut Context<Self>,
    ) {
        let expanded = self.tmux_panel.toggle_session_details(&session_id);
        if expanded {
            if self.tmux_target_available() {
                self.select_tmux_session(session_id, session_name, cx);
            } else {
                cx.notify();
            }
        } else {
            if self.tmux_details.session_id.as_deref() == Some(session_id.as_str()) {
                self.tmux_details.cancel_pending_reads();
                let generation = self.tmux_details.generation.wrapping_add(1).max(1);
                self.tmux_details = TmuxDetailState {
                    generation,
                    ..TmuxDetailState::default()
                };
            }
            cx.notify();
        }
    }

    /// Only reads the pane tmux bindings that have been verified by the root. The intention to expand or attach the panel locally does not affect the current session.
    ///
    /// @author kongweiguang
    fn tmux_panel_current_session_id(&self) -> Option<&str> {
        self.tmux_current_session_id.as_deref()
    }

    /// Status indicators, line highlighting, and acceptance verification use the same identity determination mechanism. This ensures that any reported attached status from other tmux clients is not mistakenly identified as being currently active in the terminal.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn tmux_panel_session_is_current(
        &self,
        session: &TmuxSession,
    ) -> bool {
        let Some(snapshot) = self.tmux.data() else {
            return false;
        };
        tmux_panel_session_matches_current(
            session,
            self.tmux_panel_current_session_id(),
            self.tmux_current_session_name.as_deref(),
            &snapshot.capability.target_ref,
        )
    }

    /// On the complete operation page, the header of the tmux window displays icons marked as
    /// `PanelsTopLeft`. The new entry points use standard icon buttons (not `.primary()`). The
    /// separation of buttons is also strictly controlled by the `tmux_detach_ready()` gate control
    /// system.
    ///
    /// @author kongweiguang
    fn render_tmux_header(
        &self,
        theme: ThemeTokens,
        create_enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let capability = self.tmux.data().map(|snapshot| &snapshot.capability);
        let tone = tmux_header_tone(self.tmux.phase(), capability);
        let status = tmux_header_status(self.tmux.phase(), capability);
        let refresh_enabled = self.tmux_target_available()
            && !self.busy
            && self.tmux.phase() != SectionPhase::Loading;
        let can_detach_current = self.tmux_detach_ready();
        let detach_tooltip = if can_detach_current {
            crate::locale::text(
                "发送 Ctrl-b d 退出当前 tmux 连接。",
                "Send Ctrl-b d to detach from the current tmux session.",
            )
        } else {
            crate::locale::text(
                "当前终端未附着 tmux 会话，无法退出。",
                "Current terminal is not attached to a tmux session.",
            )
        };
        let target_label = self.tool_rail_target_label();
        let version = capability.and_then(|capability| capability.version.as_deref());
        let status_color = match tone {
            TmuxHeaderTone::Ready => theme.success,
            TmuxHeaderTone::Loading => theme.accent,
            TmuxHeaderTone::Error => theme.error,
            TmuxHeaderTone::Neutral => theme.muted,
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.content_surface())
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .size(theme.metrics.control_height)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.control_radius)
                            .bg(theme.secondary)
                            .child(Icon::new(IconName::PanelsTopLeft).text_color(theme.accent)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap / 4.)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .child(
                                        div()
                                            .text_size(theme.text_heading)
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .child("tmux"),
                                    )
                                    .child(
                                        div()
                                            .size(theme.metrics.gap * 0.75)
                                            .rounded_full()
                                            .bg(status_color),
                                    )
                                    .when_some(version, |row, version| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child(version.to_owned()),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(theme.text_sm)
                                    .text_color(theme.muted)
                                    .child(target_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                crate::ui_button::icon_button(
                                    "operations-tmux-refresh",
                                    IconName::RefreshCw,
                                    crate::locale::text("刷新 tmux 会话", "Refresh tmux sessions"),
                                )
                                .rounded(theme.control_radius)
                                .loading_icon(IconName::RefreshCw)
                                .loading(self.tmux.phase() == SectionPhase::Loading)
                                .tooltip(crate::locale::text(
                                    "刷新 tmux 会话",
                                    "Refresh tmux sessions",
                                ))
                                .disabled(!refresh_enabled)
                                .on_click(
                                    cx.listener(|view, _: &ClickEvent, _, cx| view.load_tmux(cx)),
                                ),
                            )
                            .child(
                                crate::ui_button::icon_button(
                                    "tmux-create-open",
                                    IconName::Plus,
                                    crate::locale::text("新建会话", "Create session"),
                                )
                                .rounded(theme.control_radius)
                                .tooltip(crate::locale::text("新建会话", "Create session"))
                                .disabled(self.busy || !create_enabled)
                                .on_click(cx.listener(
                                    |view, _: &ClickEvent, window, cx| {
                                        view.request_tmux_create_dialog(window, cx);
                                    },
                                )),
                            )
                            .child(
                                crate::ui_button::icon_button(
                                    "tmux-detach-current",
                                    IconName::LogOut,
                                    crate::locale::text("退出 tmux", "Exit tmux"),
                                )
                                .rounded(theme.control_radius)
                                .tooltip(detach_tooltip)
                                .disabled(!can_detach_current)
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, _, cx| {
                                        view.request_tmux_detach_current(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(status),
            )
    }

    /// Complete Ops page session row: Click to expand the entire row. Semantic highlighting and a unified "End Session" danger entry are used.
    ///
    /// @author kongweiguang
    fn render_tmux_session(
        &self,
        session: TmuxSession,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let display_name = tmux_session_name(&session);
        let expanded = self.tmux_details.session_id.as_deref() == Some(session.id.as_str());
        let current = self.tmux_panel_session_is_current(&session);
        let (status_zh, status_en) = tmux_tool_rail_session_status(current, session.attached);
        let select_id = session.id.clone();
        let select_name = display_name.clone();
        let attach_session_id = session.id.clone();
        let attach_session_name = display_name.clone();
        let rename_session_id = session.id.clone();
        let kill_session_id = session.id.clone();
        let state_color = tmux_session_status_color(current, session.attached, theme);
        let window_count = format!(
            "{} {}",
            session.windows,
            localized_text(
                "个窗口",
                if session.windows == 1 {
                    "window"
                } else {
                    "windows"
                },
            ),
        );
        let client_count = format!(
            "{} {}",
            session.clients,
            localized_text(
                "个客户端",
                if session.clients == 1 {
                    "client"
                } else {
                    "clients"
                },
            ),
        );

        let mut row = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(if current {
                theme.surface_selected()
            } else {
                theme.content_surface()
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .when(self.compact_layout, |line| line.flex_col().items_stretch())
                    .when(!self.compact_layout, |line| line.items_center())
                    .flex_wrap()
                    .gap(theme.metrics.gap)
                    .child(
                        Button::new(format!("tmux-details-{}", session.id))
                            .compact()
                            .ghost()
                            .custom(transparent_row_button_variant(theme, cx))
                            .min_w_0()
                            .flex_1()
                            .h_auto()
                            .p_0()
                            .justify_start()
                            .tab_stop(true)
                            .accessibility_label(if expanded {
                                crate::locale::text("收起会话详情", "Collapse session details")
                            } else {
                                crate::locale::text("展开会话详情", "Expand session details")
                            })
                            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                                view.toggle_tmux_session_details(
                                    select_id.clone(),
                                    select_name.clone(),
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .child(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(theme.text_xs)
                                        .text_color(theme.muted),
                                    )
                                    .child(
                                        div()
                                            .size(theme.metrics.gap * 0.75)
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(state_color),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(theme.metrics.gap / 4.)
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_size(theme.text_body)
                                                    .font_family(
                                                        cx.theme().mono_font_family.clone(),
                                                    )
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child(display_name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(theme.metrics.gap)
                                                    .text_size(theme.text_xs)
                                                    .text_color(theme.muted)
                                                    .child(crate::locale::text(
                                                        status_zh, status_en,
                                                    ))
                                                    .child(format!(
                                                        "{window_count} · {client_count}"
                                                    )),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                crate::ui_button::icon_button(
                                    format!("tmux-attach-{}", session.id),
                                    IconName::Link2,
                                    crate::locale::text(
                                        "连接到当前终端",
                                        "Attach to current terminal",
                                    ),
                                )
                                .rounded(theme.control_radius)
                                .tooltip(crate::locale::text(
                                    "连接到当前终端",
                                    "Attach to current terminal",
                                ))
                                .disabled(
                                    current
                                        || self.busy
                                        || self.tmux_detach_pending.is_some()
                                        || !self.tmux_target_available()
                                        || !self.tmux_attach_ready(),
                                )
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, _, cx| {
                                        view.request_tmux_attach(
                                            attach_session_id.clone(),
                                            attach_session_name.clone(),
                                            cx,
                                        )
                                    },
                                )),
                            )
                            .child(
                                crate::ui_button::icon_button(
                                    format!("tmux-rename-{}", session.id),
                                    IconName::Pencil,
                                    crate::locale::text("重命名会话", "Rename session"),
                                )
                                .rounded(theme.control_radius)
                                .tooltip(crate::locale::text("重命名会话", "Rename session"))
                                .disabled(self.busy || !self.tmux_target_available())
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, window, cx| {
                                        view.request_tmux_rename_dialog(
                                            rename_session_id.clone(),
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                            .child(
                                crate::ui_button::icon_button(
                                    format!("tmux-kill-{}", session.id),
                                    IconName::Trash,
                                    crate::locale::text("结束会话", "End session"),
                                )
                                .danger()
                                .rounded(theme.control_radius)
                                .tooltip(crate::locale::text("结束会话", "End session"))
                                .disabled(self.busy || !self.tmux_target_available())
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, _, cx| {
                                        view.request_tmux_kill_dialog(kill_session_id.clone(), cx);
                                    },
                                )),
                            ),
                    ),
            );

        if expanded {
            row = row.child(self.render_tmux_details(&session, theme, cx));
        }
        row
    }

    /// When folding, it cancels the details that are still in progress and increments the generation. The late receipt cannot reopen the old session.
    ///
    /// @author kongweiguang
    fn toggle_tmux_session_details(
        &mut self,
        session_id: String,
        session_name: String,
        cx: &mut Context<Self>,
    ) {
        if !self.tmux_target_available() {
            return;
        }
        if self.tmux_details.session_id.as_deref() != Some(session_id.as_str()) {
            self.select_tmux_session(session_id, session_name, cx);
            return;
        }
        self.tmux_details.cancel_pending_reads();
        let generation = self.tmux_details.generation.wrapping_add(1).max(1);
        self.tmux_details = TmuxDetailState {
            generation,
            ..TmuxDetailState::default()
        };
        cx.notify();
    }
}

/// The fallback displays a stable ID for empty session names, ensuring that both the row header and the end confirmation refer to the same tmux object.
///
/// @author kongweiguang
pub(super) fn tmux_session_name(session: &TmuxSession) -> String {
    if session.name.is_empty() {
        session.id.clone()
    } else {
        session.name.clone()
    }
}

/// Adopt the same priority rules as in the main session: connected vs. unconnected, and sort them based on active time and name.
///
/// @author kongweiguang
pub(super) fn sort_tmux_panel_sessions(
    mut sessions: Vec<TmuxSession>,
    current_session_id: Option<&str>,
    current_session_name: Option<&str>,
    target_ref: &str,
) -> Vec<TmuxSession> {
    sessions.sort_by(|left, right| {
        tmux_panel_session_priority(right, current_session_id, current_session_name, target_ref)
            .cmp(&tmux_panel_session_priority(
                left,
                current_session_id,
                current_session_name,
                target_ref,
            ))
            .then_with(|| {
                right
                    .activity_at
                    .unwrap_or_default()
                    .cmp(&left.activity_at.unwrap_or_default())
            })
            .then_with(|| left.name.cmp(&right.name))
    });
    sessions
}

/// Priority is given to ID; if the name of the session still requires the same target_ref, it prevents cross-target sessions with the same name from obtaining the current priority.
///
/// @author kongweiguang
fn tmux_panel_session_priority(
    session: &TmuxSession,
    current_session_id: Option<&str>,
    current_session_name: Option<&str>,
    target_ref: &str,
) -> u8 {
    if tmux_panel_session_matches_current(
        session,
        current_session_id,
        current_session_name,
        target_ref,
    ) {
        2
    } else if session.attached {
        1
    } else {
        0
    }
}

/// The current tag only allows matching within the same target scope. The name fallback is limited to non-empty session names in persistent bindings.
///
/// @author kongweiguang
pub(super) fn tmux_panel_session_matches_current(
    session: &TmuxSession,
    current_session_id: Option<&str>,
    current_session_name: Option<&str>,
    target_ref: &str,
) -> bool {
    session.target_ref == target_ref
        && (current_session_id == Some(session.id.as_str())
            || current_session_name
                .is_some_and(|name| !name.trim().is_empty() && name == session.name))
}

/// Generate a default session name based on the directory or target name of “main” and the local timestamp. If the same target already has a session name, then select the first available suffix.
///
/// @author kongweiguang
pub(in crate::features::operations) fn default_tmux_session_name(
    cwd: Option<&str>,
    target_label: &str,
    timestamp: &str,
    existing_names: &[String],
) -> String {
    let directory_name = cwd
        .map(|cwd| {
            let normalized = cwd.trim().replace('\\', "/");
            normalized
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .unwrap_or_default();
    let source = if directory_name.trim().is_empty() {
        target_label.trim()
    } else {
        directory_name.trim()
    };
    let stem = sanitize_tmux_session_name_component(source);
    let base = format!("{stem}-{timestamp}");
    if !existing_names.iter().any(|name| name == &base) {
        return base;
    }

    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing_names.iter().any(|name| name == &candidate) {
            return candidate;
        }
        let Some(next_suffix) = suffix.checked_add(1) else {
            return base;
        };
        suffix = next_suffix;
    }
}

/// Ensure that the directory or target labels conform to the ASCII character set allowed by the tmux session name, and remain consistent with the main sanitizer’s requirements.
///
/// @author kongweiguang
fn sanitize_tmux_session_name_component(value: &str) -> String {
    let mut sanitized = String::new();
    let mut previous_was_invalid = false;
    for character in value.chars() {
        let character = if matches!(character, '.' | ':') {
            '_'
        } else {
            character
        };
        if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
            sanitized.push(character);
            previous_was_invalid = false;
        } else if !previous_was_invalid {
            sanitized.push('-');
            previous_was_invalid = true;
        }
    }
    let stem = sanitized
        .trim_matches('-')
        .chars()
        .take(32)
        .collect::<String>();
    if stem.is_empty() {
        "kerminal".to_owned()
    } else {
        stem
    }
}

/// The same priority is assigned to both status labels and colors: The current terminal will have precedence over all other connected clients.
///
/// @author kongweiguang
pub(super) fn tmux_tool_rail_session_status(
    current: bool,
    attached: bool,
) -> (&'static str, &'static str) {
    if current {
        ("当前终端", "Current terminal")
    } else if attached {
        ("已连接", "Attached")
    } else {
        ("未连接", "Detached")
    }
}

/// For regular reading, the button animation provides feedback. Only in case of errors or cancels does a text recovery prompt need to be displayed to avoid repeated loading of text which might occupy the layout.
///
/// @author kongweiguang
pub(super) fn tmux_tool_rail_feedback_visible(phase: SectionPhase, has_error: bool) -> bool {
    has_error || phase == SectionPhase::Cancelled
}

/// Only those tmux data that have been confirmed to be available allow for the application of
/// transparency effects. Unavailable data is indicated by its status, not its actual content. It
/// must be fully displayed immediately after being associated with a target object. It cannot be
/// obscured along with unfinished transitions.
///
/// @author kongweiguang
pub(super) fn tmux_data_entrance_applies(
    capability: Option<&TmuxCapability>,
    opacity: f32,
) -> bool {
    capability.is_some_and(|capability| capability.available) && opacity < 1.0
}

/// The tmux version number is placed to the right of the page header title. Duplicates of the `tmux ` prefix are automatically removed, ensuring that `tmux tmux 3.4` is not used twice.
///
/// @author kongweiguang
pub(super) fn tmux_tool_rail_header_version(capability: Option<&TmuxCapability>) -> Option<String> {
    let capability = capability.filter(|capability| capability.available)?;
    let raw = capability.version.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let compact = raw
        .strip_prefix("tmux ")
        .or_else(|| raw.strip_prefix("TMUX "))
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .unwrap_or(raw);
    Some(compact.to_owned())
}

/// The host alias in the right rail represents the target identity, and the SSH protocol is described in terms of tool context. If the alias is missing or empty, it will fall back to HostId.
///
/// @author kongweiguang
pub(super) fn tmux_ssh_host_display_label(alias: Option<&str>, host_id: &str) -> String {
    alias
        .filter(|alias| !alias.trim().is_empty())
        .unwrap_or(host_id)
        .to_owned()
}

/// The color used to represent the state of the last read in tmux only indicates the current status. Missing results are not represented as being “online”.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxHeaderTone {
    Ready,
    Loading,
    Error,
    Neutral,
}

/// The results from the most recent query phase are presented as brief status messages. However, the version number is still displayed as a separate field.
///
/// @author kongweiguang
pub(super) fn tmux_header_status(
    phase: SectionPhase,
    capability: Option<&TmuxCapability>,
) -> String {
    match phase {
        SectionPhase::NotLoaded => localized_text("等待读取", "Waiting to load"),
        SectionPhase::Loading => localized_text("正在读取", "Loading"),
        SectionPhase::Ready => match capability {
            Some(capability) if capability.available => {
                localized_text("tmux 可用", "tmux available")
            }
            Some(capability) => capability.reason.clone().unwrap_or_else(|| {
                localized_text("目标未安装 tmux", "tmux is unavailable on this target")
            }),
            None => localized_text("状态未知", "Status unknown"),
        },
        SectionPhase::Failed => localized_text("读取失败，可重试", "Read failed; retry available"),
        SectionPhase::Cancelled => {
            localized_text("读取已取消，可重试", "Read cancelled; retry available")
        }
    }
}

/// The online status is only displayed when the last read operation was successful and tmux functions are still available. In other situations, the corresponding semantic colors will be used.
///
/// @author kongweiguang
pub(super) fn tmux_header_tone(
    phase: SectionPhase,
    capability: Option<&TmuxCapability>,
) -> TmuxHeaderTone {
    match phase {
        SectionPhase::Loading => TmuxHeaderTone::Loading,
        SectionPhase::Failed => TmuxHeaderTone::Error,
        SectionPhase::Ready if capability.is_some_and(|capability| capability.available) => {
            TmuxHeaderTone::Ready
        }
        SectionPhase::Ready if capability.is_some() => TmuxHeaderTone::Error,
        SectionPhase::NotLoaded | SectionPhase::Cancelled | SectionPhase::Ready => {
            TmuxHeaderTone::Neutral
        }
    }
}

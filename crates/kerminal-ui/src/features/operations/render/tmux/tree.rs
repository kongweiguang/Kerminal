//! tmux session expansion details: compact metadata, the real read-only `Session → Window → Pane` tree, and bounded output capture previews.
//! The backend only provides read-only list and capture interfaces; fabricating close-window or close-pane buttons is strictly forbidden.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, SharedString,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable, Icon,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    relative,
};
use kerminal_core::model::operations::{TmuxPane, TmuxPaneCapture, TmuxSession, TmuxWindow};

use super::super::{OperationsView, bounded_text, error_row, localized_text};
use super::tmux_session_name;
use crate::theme::ThemeTokens;

/// Maximum character count of a pane capture preview, preventing a single capture from blowing up layout and text layout.
const TMUX_CAPTURE_PREVIEW_CHAR_LIMIT: usize = 12_000;

impl OperationsView {
    /// When the fixed sidebar expands a session, show one compact metadata row and attach the real read-only `Session → Window → Pane` tree on demand.
    ///
    /// @author kongweiguang
    pub(super) fn render_tmux_tool_rail_session_tree(
        &self,
        session: &TmuxSession,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono_font_family = cx.theme().mono_font_family.clone();
        let details_active = self.tmux_details.session_id.as_deref() == Some(session.id.as_str());
        let mut container = div()
            .w_full()
            .min_w_0()
            .mt(theme.metrics.gap / 2.)
            .pl(theme.metrics.gap * 1.25)
            .border_l_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 0.75)
            .child(tmux_compact_metadata_row(
                session,
                theme,
                mono_font_family.clone(),
            ));

        if details_active {
            container = container.child(self.render_tmux_window_pane_tree(
                session,
                theme,
                mono_font_family,
                cx,
            ));
        } else {
            let load_id = session.id.clone();
            let load_name = tmux_session_name(session);
            container = container.child(
                div().w_full().flex().items_center().child(
                    Button::new(format!("tmux-panel-inspect-{}", session.id))
                        .compact()
                        .ghost()
                        .h(theme.metrics.row_height)
                        .rounded(theme.control_radius)
                        .tab_stop(true)
                        .icon(IconName::AppWindow)
                        .label(crate::locale::text(
                            "查看窗口与分屏",
                            "Inspect windows & panes",
                        ))
                        .disabled(!self.tmux_target_available())
                        .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                            view.select_tmux_session(load_id.clone(), load_name.clone(), cx);
                        })),
                ),
            );
        }

        container.into_any_element()
    }

    /// Full operations page session expansion details: reuse the same `Window → Pane → Capture` tree and compact metadata,
    /// keeping the low-frequency "detach all clients of this session" in the bottom action row.
    ///
    /// @author kongweiguang
    pub(super) fn render_tmux_details(
        &self,
        session: &TmuxSession,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(session_id) = self.tmux_details.session_id.as_deref() else {
            return div().into_any_element();
        };
        let mono_font_family = cx.theme().mono_font_family.clone();
        let session_clients = session.clients;
        let can_detach_session_clients =
            session_clients > 0 && !self.busy && self.tmux_target_available();
        let detach_session_id = session_id.to_owned();

        div()
            .w_full()
            .min_w_0()
            .pt(theme.metrics.gap)
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(tmux_compact_metadata_row(
                session,
                theme,
                mono_font_family.clone(),
            ))
            .child(self.render_tmux_window_pane_tree(session, theme, mono_font_family, cx))
            .child(
                div()
                    .w_full()
                    .flex()
                    .when(self.compact_layout, |row| row.flex_col().items_stretch())
                    .when(!self.compact_layout, |row| row.items_center())
                    .flex_wrap()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .pt(theme.metrics.gap / 2.)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(crate::locale::text(
                                format!("分离此会话的全部客户端（当前 {session_clients} 个）。"),
                                format!(
                                    "Detach all clients from this session ({session_clients} connected)."
                                ),
                            )),
                    )
                    .child(
                        Button::new(format!("tmux-detach-session-clients-{session_id}"))
                            .compact()
                            .when(self.compact_layout, |button| button.w_full())
                            .ghost()
                            .rounded(theme.control_radius)
                            .icon(IconName::LogOut)
                            .label(crate::locale::text(
                                "分离全部客户端",
                                "Detach all clients",
                            ))
                            .disabled(!can_detach_session_clients)
                            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                                view.detach_tmux_session(detach_session_id.clone(), cx)
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Show the Window → Pane progressive hierarchy and pane output preview of the currently selected session on demand.
    ///
    /// @author kongweiguang
    fn render_tmux_window_pane_tree(
        &self,
        session: &TmuxSession,
        theme: ThemeTokens,
        mono_font_family: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut tree = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.);

        if self.tmux_details.windows_loading && self.tmux_details.windows.is_none() {
            return tree
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text("正在读取窗口…", "Loading windows…")),
                )
                .into_any_element();
        }

        if let Some(error) = &self.tmux_details.windows_error {
            let retry_id = session.id.clone();
            let retry_name = tmux_session_name(session);
            tree = tree.child(tmux_tree_error_retry_row(
                format!("tmux-windows-retry-{}", session.id),
                error,
                theme,
                cx.listener(move |view, _: &ClickEvent, _, cx| {
                    view.select_tmux_session(retry_id.clone(), retry_name.clone(), cx);
                }),
            ));
        }

        let Some(windows) = &self.tmux_details.windows else {
            return tree.into_any_element();
        };

        if windows.is_empty() {
            return tree
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "当前会话暂无窗口。",
                            "No windows in this session.",
                        )),
                )
                .into_any_element();
        }

        for window in windows {
            tree = tree.child(self.render_tmux_window_branch(
                window,
                theme,
                mono_font_family.clone(),
                cx,
            ));
        }

        tree.into_any_element()
    }

    /// A single window node: click to expand and load its panes; clicking an already-expanded error-free window again collapses the pane subtree.
    ///
    /// @author kongweiguang
    fn render_tmux_window_branch(
        &self,
        window: &TmuxWindow,
        theme: ThemeTokens,
        mono_font_family: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected =
            self.tmux_details.pane_target_window_id.as_deref() == Some(window.id.as_str());
        let window_id = window.id.clone();
        let can_collapse = selected
            && !self.tmux_details.panes_loading
            && self.tmux_details.panes.is_some()
            && self.tmux_details.panes_error.is_none();
        let title_text = format!("{}: {}", window.index, window.name);
        let meta_text = format!(
            "{} {} · {}×{}",
            window.pane_count,
            localized_text(
                "分屏",
                if window.pane_count == 1 {
                    "pane"
                } else {
                    "panes"
                },
            ),
            window.width,
            window.height,
        );
        let accessibility_label = crate::locale::text(
            format!("窗口 {}，{}", title_text, meta_text),
            format!("Window {}, {}", title_text, meta_text),
        );

        let window_button = Button::new(format!("tmux-window-{}", window.id))
            .compact()
            .ghost()
            .custom(transparent_row_button_variant(theme, cx))
            .w_full()
            .min_w_0()
            .h_auto()
            .px(theme.metrics.gap / 2.)
            .py(theme.metrics.gap / 2.)
            .rounded(theme.control_radius)
            .justify_start()
            .tab_stop(true)
            .accessibility_label(accessibility_label)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if can_collapse {
                    view.collapse_tmux_window_panes(cx);
                } else {
                    view.load_tmux_panes(window_id.clone(), cx);
                }
            }))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        Icon::new(if selected {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(theme.text_xs)
                        .text_color(theme.muted),
                    )
                    .child(
                        Icon::new(IconName::AppWindow)
                            .size(theme.text_xs)
                            .text_color(if window.active {
                                theme.accent
                            } else {
                                theme.muted
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(theme.text_xs)
                            .font_family(mono_font_family.clone())
                            .font_weight(if window.active || selected {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if selected {
                                theme.selected_foreground
                            } else {
                                theme.foreground
                            })
                            .child(title_text),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(meta_text),
                    ),
            );

        let mut branch = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 4.)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(theme.control_radius)
                    .when(selected, |row| row.bg(theme.surface_selected()))
                    .when(!selected, |row| {
                        row.hover(move |style| style.bg(theme.surface_hover()))
                    })
                    .child(window_button),
            );

        if selected {
            branch = branch.child(self.render_tmux_window_panes(
                &window.id,
                theme,
                mono_font_family,
                cx,
            ));
        }

        branch.into_any_element()
    }

    /// The pane list under an expanded window and click-triggered read-only output preview; no unwired close-pane buttons are offered.
    ///
    /// @author kongweiguang
    fn render_tmux_window_panes(
        &self,
        window_id: &str,
        theme: ThemeTokens,
        mono_font_family: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut subtree = div()
            .w_full()
            .min_w_0()
            .pl(theme.metrics.gap * 1.25)
            .border_l_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.);

        if self.tmux_details.panes_loading && self.tmux_details.panes.is_none() {
            return subtree
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text("正在读取分屏…", "Loading panes…")),
                )
                .into_any_element();
        }

        if let Some(error) = &self.tmux_details.panes_error {
            let retry_window_id = window_id.to_owned();
            subtree = subtree.child(tmux_tree_error_retry_row(
                format!("tmux-panes-retry-{window_id}"),
                error,
                theme,
                cx.listener(move |view, _: &ClickEvent, _, cx| {
                    view.load_tmux_panes(retry_window_id.clone(), cx);
                }),
            ));
        }

        let Some(panes) = &self.tmux_details.panes else {
            return subtree.into_any_element();
        };

        if panes.is_empty() {
            return subtree
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "当前窗口暂无分屏。",
                            "No panes in this window.",
                        )),
                )
                .into_any_element();
        }

        for pane in panes {
            subtree = subtree.child(self.render_tmux_pane_leaf(
                pane,
                theme,
                mono_font_family.clone(),
                cx,
            ));
        }

        subtree.into_any_element()
    }

    /// A single pane node: clicking directly triggers `capture_tmux_pane`, showing a bounded fixed-width read-only preview below it.
    ///
    /// @author kongweiguang
    fn render_tmux_pane_leaf(
        &self,
        pane: &TmuxPane,
        theme: ThemeTokens,
        mono_font_family: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected =
            self.tmux_details.capture_target_pane_id.as_deref() == Some(pane.id.as_str());
        let pane_id = pane.id.clone();
        let summary = tmux_pane_summary(pane);
        let dimensions = format!(
            "{}×{}{}",
            pane.width,
            pane.height,
            if pane.dead {
                localized_text(" · 已退出", " · exited")
            } else {
                String::new()
            }
        );
        let tooltip_text = crate::locale::text(
            "点击捕获最近 200 行输出",
            "Click to capture recent 200 lines",
        );

        let pane_button = Button::new(format!("tmux-pane-{}", pane.id))
            .compact()
            .ghost()
            .custom(transparent_row_button_variant(theme, cx))
            .w_full()
            .min_w_0()
            .h_auto()
            .px(theme.metrics.gap / 2.)
            .py(theme.metrics.gap / 2.)
            .rounded(theme.control_radius)
            .justify_start()
            .tab_stop(true)
            .accessibility_label(crate::locale::text(
                format!("分屏 {}，{}，点击捕获输出", summary, dimensions),
                format!("Pane {}, {}, click to capture output", summary, dimensions),
            ))
            .tooltip(tooltip_text)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                view.capture_tmux_pane(pane_id.clone(), cx);
            }))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        Icon::new(IconName::Terminal)
                            .size(theme.text_xs)
                            .text_color(if pane.active {
                                theme.accent
                            } else {
                                theme.muted
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(theme.text_xs)
                            .font_family(mono_font_family.clone())
                            .text_color(if selected {
                                theme.selected_foreground
                            } else {
                                theme.foreground
                            })
                            .child(summary),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(if pane.dead {
                                theme.warning
                            } else {
                                theme.muted
                            })
                            .child(dimensions),
                    ),
            );

        let mut leaf = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(theme.control_radius)
                    .when(selected, |row| row.bg(theme.surface_selected()))
                    .when(!selected, |row| {
                        row.hover(move |style| style.bg(theme.surface_hover()))
                    })
                    .child(pane_button),
            );

        if selected {
            if self.tmux_details.capture_loading && self.tmux_details.capture.is_none() {
                leaf = leaf.child(
                    div()
                        .px(theme.metrics.gap / 2.)
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text("正在捕获输出…", "Capturing output…")),
                );
            }
            if let Some(error) = &self.tmux_details.capture_error {
                let retry_pane_id = pane.id.clone();
                leaf = leaf.child(tmux_tree_error_retry_row(
                    format!("tmux-capture-retry-{}", pane.id),
                    error,
                    theme,
                    cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.capture_tmux_pane(retry_pane_id.clone(), cx);
                    }),
                ));
            }
            if let Some(capture) = self
                .tmux_details
                .capture
                .as_ref()
                .filter(|capture| capture.pane_id == pane.id)
            {
                leaf = leaf.child(self.render_tmux_capture_preview(
                    capture,
                    theme,
                    mono_font_family,
                    cx,
                ));
            }
        }

        leaf.into_any_element()
    }

    /// Bounded fixed-width read-only output preview: uses `theme.code_surface()` and `cx.theme().mono_font_family`,
    /// caps the preview height with independent scrolling, and provides three light icon actions: copy, refresh, and collapse preview.
    ///
    /// @author kongweiguang
    fn render_tmux_capture_preview(
        &self,
        capture: &TmuxPaneCapture,
        theme: ThemeTokens,
        mono_font_family: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let copy_text = capture.text.clone();
        let refresh_pane_id = capture.pane_id.clone();
        let header_meta = format!(
            "{} · {} {}{}",
            capture.pane_id,
            capture.captured_lines,
            localized_text("行", "lines"),
            if capture.truncated {
                localized_text(" · 已截断", " · truncated")
            } else {
                String::new()
            }
        );

        div()
            .w_full()
            .min_w_0()
            .rounded(theme.control_radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.code_surface())
            .p(theme.metrics.gap)
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(header_meta),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(theme.metrics.gap / 4.)
                            .child(
                                crate::ui_button::icon_button(
                                    format!("tmux-capture-copy-{}", capture.pane_id),
                                    IconName::Copy,
                                    crate::locale::text("复制输出", "Copy output"),
                                )
                                .rounded(theme.control_radius)
                                .tooltip(crate::locale::text("复制输出", "Copy output"))
                                .on_click(cx.listener(
                                    move |_, _: &ClickEvent, _, cx| {
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            copy_text.clone(),
                                        ));
                                    },
                                )),
                            )
                            .child(
                                crate::ui_button::icon_button(
                                    format!("tmux-capture-refresh-{}", capture.pane_id),
                                    IconName::RefreshCw,
                                    crate::locale::text("重新捕获", "Refresh capture"),
                                )
                                .rounded(theme.control_radius)
                                .loading_icon(IconName::RefreshCw)
                                .loading(self.tmux_details.capture_loading)
                                .tooltip(crate::locale::text("重新捕获", "Refresh capture"))
                                .disabled(self.tmux_details.capture_loading)
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, _, cx| {
                                        view.capture_tmux_pane(refresh_pane_id.clone(), cx);
                                    },
                                )),
                            )
                            .child(
                                crate::ui_button::icon_button(
                                    format!("tmux-capture-close-{}", capture.pane_id),
                                    IconName::X,
                                    crate::locale::text("收起预览", "Close preview"),
                                )
                                .rounded(theme.control_radius)
                                .tooltip(crate::locale::text("收起预览", "Close preview"))
                                .on_click(cx.listener(
                                    |view, _: &ClickEvent, _, cx| {
                                        view.clear_tmux_pane_capture(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .id(format!("tmux-capture-output-{}", capture.pane_id))
                    .w_full()
                    .min_w_0()
                    .max_h(theme.metrics.row_height * 6.)
                    .overflow_y_scroll()
                    .font_family(mono_font_family)
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.foreground)
                    .whitespace_normal()
                    .child(bounded_text(&capture.text, TMUX_CAPTURE_PREVIEW_CHAR_LIMIT)),
            )
            .into_any_element()
    }

    /// Bump the details generation when collapsing a window's pane subtree, preventing in-flight pane or capture receipts from reopening collapsed nodes.
    ///
    /// @author kongweiguang
    fn collapse_tmux_window_panes(&mut self, cx: &mut Context<Self>) {
        if self.tmux_details.panes_loading || self.tmux_details.capture_loading {
            self.tmux_details.cancel_pending_reads();
        }
        self.tmux_details.generation = self.tmux_details.generation.wrapping_add(1).max(1);
        self.tmux_details.pane_target_window_id = None;
        self.tmux_details.panes = None;
        self.tmux_details.panes_loading = false;
        self.tmux_details.panes_error = None;
        self.tmux_details.capture_target_pane_id = None;
        self.tmux_details.capture = None;
        self.tmux_details.capture_loading = false;
        self.tmux_details.capture_error = None;
        cx.notify();
    }

    /// Close the output preview and bump the generation, automatically invalidating pending capture results for the same pane.
    ///
    /// @author kongweiguang
    fn clear_tmux_pane_capture(&mut self, cx: &mut Context<Self>) {
        self.tmux_details.generation = self.tmux_details.generation.wrapping_add(1).max(1);
        self.tmux_details.capture_target_pane_id = None;
        self.tmux_details.capture = None;
        self.tmux_details.capture_loading = false;
        self.tmux_details.capture_error = None;
        cx.notify();
    }
}

/// Fold session ID, working directory, and target identity into a single compact wrappable metadata row, eliminating the fourth-cell whitespace gap of the old 2x2 grid.
///
/// @author kongweiguang
fn tmux_compact_metadata_row(
    session: &TmuxSession,
    theme: ThemeTokens,
    mono_font_family: SharedString,
) -> impl IntoElement {
    let cwd = session.current_path.as_deref().unwrap_or("~").to_owned();
    let cwd_tooltip = SharedString::from(cwd.clone());
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme.metrics.gap)
        .gap_y(theme.metrics.gap / 4.)
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(
            div()
                .flex_shrink_0()
                .font_family(mono_font_family.clone())
                .child(session.id.clone()),
        )
        .child("·")
        .child(
            div()
                .id(format!("tmux-session-cwd-{}", session.id))
                .min_w_0()
                .max_w_full()
                .truncate()
                .font_family(mono_font_family.clone())
                .tooltip(move |window, cx| Tooltip::new(cwd_tooltip.clone()).build(window, cx))
                .child(cwd),
        )
        .child("·")
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(mono_font_family)
                .child(session.target_ref.clone()),
        )
}

/// Format a pane summary: prefer index plus current command, supplementing the title when it differs from the command.
///
/// @author kongweiguang
pub(in crate::features::operations::render) fn tmux_pane_summary(pane: &TmuxPane) -> String {
    let command = pane.current_command.trim();
    let title = pane.title.trim();
    if command.is_empty() && title.is_empty() {
        format!("#{} {}", pane.index, pane.id)
    } else if command.is_empty() {
        format!("#{} {title}", pane.index)
    } else if title.is_empty() || title == command {
        format!("#{} {command}", pane.index)
    } else {
        format!("#{} {command} ({title})", pane.index)
    }
}

/// Tree nodes carry inline errors with retry entries, avoiding local read failures blowing up into a whole-page empty state.
///
/// @author kongweiguang
fn tmux_tree_error_retry_row(
    retry_id: String,
    message: &str,
    theme: ThemeTokens,
    on_retry: impl Fn(&ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .child(div().min_w_0().flex_1().child(error_row(message, theme)))
        .child(
            Button::new(retry_id)
                .compact()
                .outline()
                .rounded(theme.control_radius)
                .label(crate::locale::text("重试", "Retry"))
                .on_click(on_retry),
        )
}

/// Row-level main click buttons keep transparent backgrounds; the outer layer uniformly paints hover and `surface_selected()`, avoiding double backgrounds stacking.
///
/// @author kongweiguang
pub(super) fn transparent_row_button_variant(
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> ButtonCustomVariant {
    let transparent = theme.panel.opacity(0.);
    ButtonCustomVariant::new(cx)
        .color(transparent)
        .foreground(theme.foreground)
        .hover(transparent)
        .active(transparent)
}

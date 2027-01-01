//! 命令工作区主布局与主题导航。
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement, Render, Window,
    assets::IconName,
    component::{
        Disableable,
        button::{Button, ButtonVariants},
    },
    div,
    prelude::*,
    px,
};

use crate::theme::ThemeTokens;

use super::{CommandsSection, CommandsView, SendOperationKind, SnippetHostMoveRequested};
use kerminal_domain::sessions::SessionTarget;

#[path = "render/composer.rs"]
mod composer;
#[path = "render/history.rs"]
mod history;
pub(super) use history::history_unavailable_message;
#[path = "render/snippet_advanced.rs"]
mod snippet_advanced;
#[path = "render/snippets.rs"]
mod snippets;
#[cfg(test)]
pub(in crate::features::commands) use snippets::should_render_snippet_delete_confirmation;
#[path = "render/workflows.rs"]
mod workflows;

impl Render for CommandsView {
    /// 右栏在片段与工作流间通过页头分段开关双向切换，既保留完整工作流入口又避免额外导航条占高；
    /// 根层与状态条沿用统一材质与语义令牌，右栏使用局部中性色阶避免影响同实体的中央工作区呈现。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let theme = if self.compact_layout {
            theme.for_tool_panel()
        } else {
            theme
        };
        let compact_snippets_or_workflows = self.compact_layout
            && matches!(
                self.section,
                CommandsSection::Snippets | CommandsSection::Workflows
            );
        let show_navigation = !compact_snippets_or_workflows;
        let navigation =
            show_navigation.then(|| self.render_navigation(theme, cx).into_any_element());
        let content = match self.section {
            CommandsSection::History => self.render_history(theme, cx).into_any_element(),
            CommandsSection::Snippets => self.render_snippets(theme, window, cx).into_any_element(),
            CommandsSection::Workflows => {
                self.render_workflows(theme, window, cx).into_any_element()
            }
        };

        div()
            .id("commands-workspace")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(if compact_snippets_or_workflows {
                theme.tool_panel_surface
            } else {
                theme.materials.shell
            })
            .text_color(theme.foreground)
            .child(self.render_header(theme, cx))
            .when_some(navigation, |view, navigation| view.child(navigation))
            .child(
                div()
                    .id("commands-content-host")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(content),
            )
            .when(
                self.section == CommandsSection::History
                    || self.pending_broadcast.is_some()
                    || (self
                        .send_operation
                        .active
                        .is_some_and(|operation| operation.kind == SendOperationKind::Broadcast)
                        && self.broadcast_control.is_some()),
                |view| view.child(self.render_composer(theme, window, cx)),
            )
            .when_some(self.status.clone(), |view, status| {
                view.child(
                    div()
                        .id("commands-status")
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap / 2.)
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(theme.materials.chrome)
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(status),
                )
            })
    }
}

impl CommandsView {
    /// 分区加载提示只反映该分区真实读取：历史看会话整页，工作流仅在目录被重读时显示，
    /// 片段使用自己的刷新图标；避免切换终端时 Workflows 出现无内容变化的“同步中”。
    ///
    /// @author kongweiguang
    fn panel_reload_indicator_visible(&self) -> bool {
        match self.section {
            CommandsSection::History => self.loading,
            CommandsSection::Workflows => self.loading && self.loading_includes_workflows,
            CommandsSection::Snippets => false,
        }
    }

    /// 紧凑右栏把「片段 | 工作流」分段开关集成在统一 panel_header 内，避免单向陷落且节省纵向空间；
    /// 片段刷新固定在标题栏用同尺寸旋转图标反馈，宿主切换按钮只发意图由 Root 复核实际挂载。
    ///
    /// @author kongweiguang
    fn render_header(&mut self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let compact_snippets_or_workflows = self.compact_layout
            && matches!(
                self.section,
                CommandsSection::Snippets | CommandsSection::Workflows
            );
        let session = self
            .session_info
            .as_ref()
            .map(|session| {
                let target = match &session.target {
                    SessionTarget::Local(_) => crate::locale::text("本地终端", "Local terminal"),
                    SessionTarget::Ssh(_) => crate::locale::text("SSH 终端", "SSH terminal"),
                    SessionTarget::Telnet(_) => {
                        crate::locale::text("Telnet 终端", "Telnet terminal")
                    }
                    SessionTarget::Serial(_) => crate::locale::text("串口终端", "Serial terminal"),
                    SessionTarget::Container(_) => {
                        crate::locale::text("容器终端", "Container terminal")
                    }
                };
                crate::locale::text(format!("目标：{target}"), format!("Target: {target}"))
                    .to_string()
            })
            .unwrap_or_else(|| {
                crate::locale::text("未选择终端", "No terminal selected").to_string()
            });

        let leading = if compact_snippets_or_workflows {
            crate::ui_surface::segmented_tab_bar(theme)
                .id("commands-compact-section-tabs")
                .flex_1()
                .child(self.compact_segmented_tab(
                    crate::locale::text("片段", "Snippets"),
                    CommandsSection::Snippets,
                    theme,
                    cx,
                ))
                .child(self.compact_segmented_tab(
                    crate::locale::text("工作流", "Workflows"),
                    CommandsSection::Workflows,
                    theme,
                    cx,
                ))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w(px(0.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_size(if self.compact_layout {
                    theme.text_sm
                } else {
                    theme.text_heading
                })
                .child(if self.compact_layout {
                    match self.section {
                        CommandsSection::History => crate::locale::text("历史", "History"),
                        CommandsSection::Snippets => crate::locale::text("片段", "Snippets"),
                        CommandsSection::Workflows => crate::locale::text("工作流", "Workflows"),
                    }
                } else {
                    crate::locale::text("命令工作区", "Commands")
                })
                .into_any_element()
        };

        let header = crate::ui_surface::panel_header(theme)
            .w_full()
            .min_h(theme.metrics.toolbar_height)
            .bg(if compact_snippets_or_workflows {
                theme.tool_panel_surface
            } else {
                theme.materials.chrome
            });

        header
            .child(leading)
            .when(
                !compact_snippets_or_workflows && self.section != CommandsSection::Snippets,
                |header| {
                    header.child(
                        div()
                            .max_w(if self.compact_layout {
                                super::ui_helpers::HEADER_TARGET_MAX_WIDTH_COMPACT
                            } else {
                                super::ui_helpers::HEADER_TARGET_MAX_WIDTH_WIDE
                            })
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(session),
                    )
                },
            )
            .when(
                self.section == CommandsSection::Snippets || compact_snippets_or_workflows,
                |bar| {
                    let (id, icon, label, target) = if self.compact_layout {
                        (
                            "commands-move-to-center",
                            IconName::Maximize2,
                            crate::locale::text("移到工作区", "Move to workspace"),
                            SnippetHostMoveRequested::Center,
                        )
                    } else {
                        (
                            "commands-move-to-rail",
                            IconName::PanelRight,
                            crate::locale::text("移到工具栏", "Move to tool rail"),
                            SnippetHostMoveRequested::ToolRail,
                        )
                    };
                    let (refresh_id, refresh_label, refresh_loading) =
                        if self.section == CommandsSection::Workflows {
                            (
                                "workflow-catalog-refresh",
                                crate::locale::text("刷新工作流", "Refresh workflows"),
                                self.loading && self.loading_includes_workflows,
                            )
                        } else {
                            (
                                "snippet-catalog-refresh",
                                crate::locale::text("刷新片段", "Refresh snippets"),
                                self.snippet_page_loading,
                            )
                        };
                    let refresh_section = self.section;
                    bar.child(
                        crate::ui_button::icon_button(id, icon, label.clone())
                            .compact()
                            .tooltip(label)
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| cx.emit(target))),
                    )
                    .child(
                        crate::ui_button::icon_button(
                            refresh_id,
                            IconName::RefreshCw,
                            refresh_label.clone(),
                        )
                        .compact()
                        .loading_icon(IconName::RefreshCw)
                        .loading(refresh_loading)
                        .disabled(refresh_loading)
                        .tooltip(refresh_label)
                        .on_click(cx.listener(
                            move |view, _: &ClickEvent, window, cx| match refresh_section {
                                CommandsSection::Workflows => {
                                    view.reload_panel(super::PanelReload::Catalogs, cx);
                                }
                                CommandsSection::Snippets | CommandsSection::History => {
                                    view.retry_snippet_page(window, cx);
                                }
                            },
                        )),
                    )
                },
            )
            .when(
                !compact_snippets_or_workflows && self.panel_reload_indicator_visible(),
                |bar| {
                    bar.child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(crate::locale::text("同步中…", "Refreshing…")),
                    )
                },
            )
    }

    /// 紧凑右栏分段项遵循同心圆角与中性选中表面，不滥用 `.primary()`。
    ///
    /// @author kongweiguang
    fn compact_segmented_tab(
        &mut self,
        label: gpui_kit::SharedString,
        section: CommandsSection,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.section == section;
        Button::new(format!("commands-section-{section:?}"))
            .compact()
            .flex_1()
            .min_w(px(0.))
            .rounded(theme.radius_sm)
            .text_size(theme.text_xs)
            .when(active, |button| {
                button
                    .secondary()
                    .bg(theme.panel)
                    .text_color(theme.foreground)
            })
            .when(!active, |button| button.ghost().text_color(theme.muted))
            .label(label)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                view.select_section(section, cx);
            }))
    }

    /// 导航使用 chrome 材质区分工作区标题层与内部卡片，并在紧凑槽位换行保留操作空间。
    ///
    /// @author kongweiguang
    fn render_navigation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let navigation = div()
            .w_full()
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .bg(theme.materials.chrome)
            .border_b_1()
            .border_color(theme.border);
        let navigation = if self.compact_layout {
            navigation
                .flex_wrap()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap / 2.)
        } else {
            navigation
                .min_h(theme.metrics.toolbar_height)
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap / 2.)
        };
        navigation.child(
            crate::ui_surface::segmented_tab_bar(theme)
                .when(self.compact_layout, |bar| bar.w_full())
                .child(self.section_button(
                    crate::locale::text("历史", "History"),
                    CommandsSection::History,
                    theme,
                    cx,
                ))
                .child(self.section_button(
                    crate::locale::text("片段", "Snippets"),
                    CommandsSection::Snippets,
                    theme,
                    cx,
                ))
                .child(self.section_button(
                    crate::locale::text("工作流", "Workflows"),
                    CommandsSection::Workflows,
                    theme,
                    cx,
                )),
        )
    }

    /// 任务切换使用中性选中表面，把强调色留给保存、运行等明确提交操作。
    ///
    /// @author kongweiguang
    fn section_button(
        &mut self,
        label: gpui_kit::SharedString,
        section: CommandsSection,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Button {
        let active = self.section == section;
        Button::new(format!("commands-section-{section:?}"))
            .compact()
            .rounded(theme.radius_sm)
            .text_size(theme.text_sm)
            .label(label)
            .when(active, |button| {
                button
                    .secondary()
                    .bg(theme.panel)
                    .text_color(theme.foreground)
            })
            .when(!active, |button| button.ghost().text_color(theme.muted))
            .when(self.compact_layout, |button| button.flex_1())
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                view.select_section(section, cx);
            }))
    }
}

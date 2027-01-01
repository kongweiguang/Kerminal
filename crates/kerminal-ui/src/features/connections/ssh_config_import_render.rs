//! SSH Config 导入向导的稳态布局、局部刷新反馈与固定底栏。
//!
//! @author kongweiguang

use super::{ImportViewTab, Phase, SshConfigImportDialog};
use crate::theme::ThemeTokens;
use gpui_kit::{
    App, ClickEvent, Context, Entity, FontWeight, IntoElement, Pixels, Render, SharedString,
    Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, FocusableExt as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        input::Input,
        scroll::ScrollableElement as _,
        select::Select,
        spinner::Spinner,
    },
    div,
    prelude::*,
    rems,
};
use kerminal_application::connections::{
    SshConfigImportConflict, SshConfigImportEntry, SshConfigImportPreview, SshConfigImportSkipped,
};

/// 列表内容卡片渲染参数，避免主视图与内容卡片之间散落超长位置参数。
/// @author kongweiguang
struct ImportListView<'a> {
    theme: ThemeTokens,
    mono_font: SharedString,
    list_height: Pixels,
    scanning: bool,
    locked: bool,
    has_preview: bool,
    preview: &'a SshConfigImportPreview,
    visible_candidates: &'a [&'a SshConfigImportEntry],
    visible_names: Vec<String>,
    all_visible_selected: bool,
    issues_count: usize,
    query: &'a str,
}

/// 列表视口渲染参数，按状态机共享同一套预览快照与筛选上下文。
/// @author kongweiguang
struct ImportListViewport<'a> {
    theme: ThemeTokens,
    mono_font: SharedString,
    scanning: bool,
    locked: bool,
    has_preview: bool,
    preview: &'a SshConfigImportPreview,
    visible_candidates: &'a [&'a SshConfigImportEntry],
    issues_count: usize,
    query: &'a str,
}

impl Render for SshConfigImportDialog {
    /// 保持来源条与固定高度内容框的稳定骨架；扫描只触发按钮局部旋转，不清空列表也不改变弹框高度。
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let mono_font = cx.theme().mono_font_family.clone();
        let rem = window.rem_size();
        let list_height = rems(17.)
            .to_pixels(rem)
            .min((window.viewport_size().height * 0.42).max(rems(10.).to_pixels(rem)));
        let scanning = self.phase == Phase::Scanning;
        let importing = self.phase == Phase::Importing;
        let locked = importing || self.unknown;
        let query = self.filter.read(cx).value().trim().to_lowercase();
        let has_preview = self.preview.is_some();
        let preview = self.preview.clone().unwrap_or_default();
        let issues_count = preview.conflicts.len() + preview.skipped.len();
        let visible_candidates: Vec<&SshConfigImportEntry> = preview
            .candidates
            .iter()
            .filter(|entry| matches_candidate(entry, &query))
            .collect();
        let visible_names: Vec<String> = visible_candidates
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let all_visible_selected = !visible_names.is_empty()
            && visible_names
                .iter()
                .all(|name| self.selected.contains(name));
        let show_inline_feedback = has_preview && (self.error.is_some() || self.status.is_some());

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.panel_padding)
            .gap(theme.metrics.gap * 1.25)
            .child(self.render_source_bar(theme, scanning, locked, cx))
            .child(self.render_content_card(
                ImportListView {
                    theme,
                    mono_font,
                    list_height,
                    scanning,
                    locked,
                    has_preview,
                    preview: &preview,
                    visible_candidates: &visible_candidates,
                    visible_names,
                    all_visible_selected,
                    issues_count,
                    query: &query,
                },
                cx,
            ))
            .when(show_inline_feedback, |body| {
                body.child(self.render_feedback_banner(
                    theme,
                    scanning || importing || self.picking,
                    cx,
                ))
            })
    }
}

impl SshConfigImportDialog {
    /// 来源路径栏：支持直接编辑后回车扫描、打开文件选择器或原地刷新扫描。
    /// @author kongweiguang
    fn render_source_bar(
        &self,
        theme: ThemeTokens,
        scanning: bool,
        locked: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .child(
                Input::new(&self.path)
                    .flex_1()
                    .min_w_0()
                    .prefix(
                        Icon::new(IconName::FileText)
                            .size(theme.metrics.icon_size)
                            .text_color(theme.muted),
                    )
                    .disabled(locked)
                    .bg(theme.field_surface())
                    .border_color(theme.strong_border())
                    .rounded(theme.control_radius)
                    .accessibility_id("ssh-config-import-path")
                    .aria_label(crate::locale::text("SSH Config 路径", "SSH Config path")),
            )
            .child(
                Button::new("ssh-config-choose")
                    .debug_selector(|| "ssh-config-choose".into())
                    .compact()
                    .outline()
                    .icon(IconName::FolderOpen)
                    .label(crate::locale::text("选择文件…", "Choose file…"))
                    .disabled(locked || self.picking)
                    .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| dialog.choose_file(cx))),
            )
            .child(
                Button::new("ssh-config-scan")
                    .debug_selector(|| "ssh-config-scan".into())
                    .compact()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(crate::locale::text("扫描", "Scan"))
                    .loading(scanning)
                    .disabled(locked || self.picking)
                    .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| dialog.scan(cx))),
            )
    }

    /// 固定高度主内容卡：顶部承载页签切换、筛选与全选，下方统一视口呈现列表或状态说明。
    /// @author kongweiguang
    fn render_content_card(
        &self,
        view: ImportListView<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ImportListView {
            theme,
            mono_font,
            list_height,
            scanning,
            locked,
            has_preview,
            preview,
            visible_candidates,
            visible_names,
            all_visible_selected,
            issues_count,
            query,
        } = view;
        let can_select = has_preview && !locked && !visible_names.is_empty();
        let has_any_items = has_preview && (!preview.candidates.is_empty() || issues_count > 0);
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.content_surface())
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .min_h(theme.metrics.toolbar_height)
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap * 0.5)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(self.render_tab_switcher(
                        theme,
                        preview.candidates.len(),
                        issues_count,
                        has_preview,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Input::new(&self.filter)
                                    .small()
                                    .w(rems(10.5))
                                    .cleanable(true)
                                    .prefix(
                                        Icon::new(IconName::Search)
                                            .size(theme.metrics.icon_size * 0.85)
                                            .text_color(theme.muted),
                                    )
                                    .bg(theme.field_surface())
                                    .border_color(theme.border)
                                    .rounded(theme.control_radius)
                                    .disabled(locked || !has_any_items)
                                    .aria_label(crate::locale::text(
                                        "筛选主机列表",
                                        "Filter hosts",
                                    )),
                            )
                            .when(self.active_tab == ImportViewTab::Available, |bar| {
                                bar.child(
                                    Button::new("ssh-config-select-all")
                                        .compact()
                                        .ghost()
                                        .label(if all_visible_selected {
                                            crate::locale::text("取消全选", "Clear all")
                                        } else {
                                            crate::locale::text("全选", "Select all")
                                        })
                                        .disabled(!can_select)
                                        .on_click(cx.listener(
                                            move |dialog, _: &ClickEvent, _, cx| {
                                                dialog.toggle_visible_selection(
                                                    visible_names.clone(),
                                                    !all_visible_selected,
                                                    cx,
                                                );
                                            },
                                        )),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .id("ssh-config-import-list")
                    .w_full()
                    .h(list_height)
                    .min_h_0()
                    .track_scroll(&self.list_scroll)
                    .overflow_y_scrollbar()
                    .child(self.render_list_viewport(
                        ImportListViewport {
                            theme,
                            mono_font,
                            scanning,
                            locked,
                            has_preview,
                            preview,
                            visible_candidates,
                            issues_count,
                            query,
                        },
                        cx,
                    )),
            )
    }

    /// 卡片内分段切换器，在固定区域内切换可导入主机与冲突/忽略项，避免折叠撑高弹框。
    /// @author kongweiguang
    fn render_tab_switcher(
        &self,
        theme: ThemeTokens,
        available_count: usize,
        issues_count: usize,
        has_preview: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let available_label = if has_preview {
            crate::locale::text(
                format!("可导入 {available_count}"),
                format!("Available {available_count}"),
            )
        } else {
            crate::locale::text("可导入", "Available")
        };
        let issues_label = if has_preview {
            crate::locale::text(
                format!("冲突与忽略 {issues_count}"),
                format!("Skipped {issues_count}"),
            )
        } else {
            crate::locale::text("冲突与忽略", "Skipped")
        };
        div()
            .flex()
            .items_center()
            .gap(theme.metrics.gap * 0.25)
            .p(theme.metrics.gap * 0.25)
            .rounded(theme.control_radius)
            .bg(theme.muted_surface())
            .child(self.render_tab_button(
                "ssh-config-tab-available",
                available_label,
                ImportViewTab::Available,
                theme,
                cx,
            ))
            .child(self.render_tab_button(
                "ssh-config-tab-issues",
                issues_label,
                ImportViewTab::Issues,
                theme,
                cx,
            ))
    }

    /// 单个分段页签按钮，通过填充表面与字重区分激活态而不引入额外装饰边条。
    /// @author kongweiguang
    fn render_tab_button(
        &self,
        id: &'static str,
        label: SharedString,
        tab: ImportViewTab,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_tab == tab;
        div()
            .id(id)
            .px(theme.metrics.gap)
            .py(theme.metrics.gap * 0.35)
            .rounded(theme.radius_sm)
            .text_size(theme.text_xs)
            .when(active, |btn| {
                btn.bg(theme.field_surface())
                    .border_1()
                    .border_color(theme.border)
                    .text_color(theme.foreground)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!active, |btn| {
                btn.border_1()
                    .border_color(theme.border.opacity(0.))
                    .text_color(theme.muted)
                    .hover(|s| s.text_color(theme.foreground))
            })
            .on_click(cx.listener(move |dialog, _: &ClickEvent, _, cx| {
                dialog.switch_tab(tab, cx);
            }))
            .child(label)
    }

    /// 列表视口状态机：区分首次加载、未扫描/报错、可导入列表、筛选无匹配与冲突/忽略详情。
    /// @author kongweiguang
    fn render_list_viewport(
        &self,
        view: ImportListViewport<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ImportListViewport {
            theme,
            mono_font,
            scanning,
            locked,
            has_preview,
            preview,
            visible_candidates,
            issues_count,
            query,
        } = view;
        if !has_preview {
            return self
                .render_unloaded_viewport(theme, scanning, cx)
                .into_any_element();
        }
        match self.active_tab {
            ImportViewTab::Available => {
                if preview.candidates.is_empty() {
                    let mut empty = render_empty_state(
                        IconName::Server,
                        crate::locale::text(
                            "没有新的可导入主机",
                            "No new hosts available to import",
                        ),
                        if issues_count > 0 {
                            Some(crate::locale::text(
                                format!("检测到 {issues_count} 项冲突或已忽略条目。"),
                                format!("Detected {issues_count} conflicted or skipped entries."),
                            ))
                        } else {
                            Some(crate::locale::text(
                                "检查配置文件路径，或选择其他 SSH Config 文件。",
                                "Check the config path or choose another SSH Config file.",
                            ))
                        },
                        theme,
                    );
                    if issues_count > 0 {
                        empty = empty.child(
                            Button::new("ssh-config-view-issues")
                                .compact()
                                .outline()
                                .label(crate::locale::text(
                                    format!("查看冲突与忽略项（{issues_count}）"),
                                    format!("View skipped entries ({issues_count})"),
                                ))
                                .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                                    dialog.switch_tab(ImportViewTab::Issues, cx);
                                })),
                        );
                    }
                    return empty.into_any_element();
                }
                if visible_candidates.is_empty() {
                    return render_empty_state(
                        IconName::Search,
                        crate::locale::text("没有匹配的主机", "No matching hosts"),
                        Some(crate::locale::text(
                            "尝试更换关键词或清除当前筛选。",
                            "Try another keyword or clear the filter.",
                        )),
                        theme,
                    )
                    .child(
                        Button::new("ssh-config-clear-filter")
                            .compact()
                            .outline()
                            .label(crate::locale::text("清除筛选", "Clear filter"))
                            .on_click(cx.listener(|dialog, _: &ClickEvent, window, cx| {
                                dialog.clear_filter(window, cx);
                            })),
                    )
                    .into_any_element();
                }
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .p(theme.metrics.gap * 0.5)
                    .gap(theme.metrics.gap * 0.25)
                    .children(visible_candidates.iter().map(|entry| {
                        self.render_candidate_row(entry, theme, mono_font.clone(), locked, cx)
                    }))
                    .into_any_element()
            }
            ImportViewTab::Issues => {
                if issues_count == 0 {
                    return render_empty_state(
                        IconName::Check,
                        crate::locale::text(
                            "没有冲突或被忽略的条目",
                            "No conflicts or skipped items",
                        ),
                        None,
                        theme,
                    )
                    .into_any_element();
                }
                let visible_conflicts: Vec<&SshConfigImportConflict> = preview
                    .conflicts
                    .iter()
                    .filter(|item| matches_conflict(item, query))
                    .collect();
                let visible_skipped: Vec<&SshConfigImportSkipped> = preview
                    .skipped
                    .iter()
                    .filter(|item| matches_skipped(item, query))
                    .collect();
                if visible_conflicts.is_empty() && visible_skipped.is_empty() {
                    return render_empty_state(
                        IconName::Search,
                        crate::locale::text("没有匹配的冲突或忽略项", "No matching items"),
                        None,
                        theme,
                    )
                    .child(
                        Button::new("ssh-config-clear-issues-filter")
                            .compact()
                            .outline()
                            .label(crate::locale::text("清除筛选", "Clear filter"))
                            .on_click(cx.listener(|dialog, _: &ClickEvent, window, cx| {
                                dialog.clear_filter(window, cx);
                            })),
                    )
                    .into_any_element();
                }
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .p(theme.metrics.gap * 0.5)
                    .gap(theme.metrics.gap * 0.25)
                    .children(visible_conflicts.into_iter().map(|item| {
                        render_issue_row(
                            &item.entry.name,
                            Some(format!(
                                "{}@{}:{}",
                                item.entry.endpoint.username,
                                item.entry.endpoint.host,
                                item.entry.endpoint.port
                            )),
                            &item.reason,
                            true,
                            theme,
                            mono_font.clone(),
                        )
                    }))
                    .children(visible_skipped.into_iter().map(|item| {
                        render_issue_row(
                            &item.name,
                            None,
                            &item.reason,
                            false,
                            theme,
                            mono_font.clone(),
                        )
                    }))
                    .into_any_element()
            }
        }
    }

    /// 尚无有效预览快照时的稳态内容区：承接首次加载、路径已修改、扫描失败或导入后异常核对。
    /// @author kongweiguang
    fn render_unloaded_viewport(
        &self,
        theme: ThemeTokens,
        scanning: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if scanning && !self.unknown {
            return div()
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme.metrics.gap)
                .px(theme.metrics.dialog_padding)
                .child(Spinner::new().color(theme.muted))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "正在读取 SSH Config…",
                            "Reading SSH Config…",
                        )),
                );
        }
        if let Some(error) = &self.error {
            let can_readback =
                self.unknown && !self.unknown_unidentified && !self.unknown_targets.is_empty();
            return div()
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme.metrics.gap)
                .px(theme.metrics.dialog_padding)
                .py(theme.metrics.panel_padding)
                .child(
                    Icon::new(if self.unknown {
                        IconName::TriangleAlert
                    } else {
                        IconName::CircleAlert
                    })
                    .size(theme.metrics.icon_size * 1.25)
                    .text_color(if self.unknown {
                        theme.warning
                    } else {
                        theme.error
                    }),
                )
                .when_some(self.status.clone(), |box_el, status| {
                    box_el.child(
                        div()
                            .text_size(theme.text_sm)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(status),
                    )
                })
                .child(
                    div()
                        .id("ssh-config-error-details")
                        .w_full()
                        .max_h(rems(8.))
                        .overflow_y_scrollbar()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .rounded(theme.control_radius)
                        .bg(theme.error.opacity(0.08))
                        .border_1()
                        .border_color(theme.error.opacity(0.24))
                        .text_size(theme.text_xs)
                        .text_color(theme.error)
                        .child(error.clone()),
                )
                .when(can_readback, |box_el| {
                    box_el.child(
                        Button::new("ssh-config-readback")
                            .compact()
                            .outline()
                            .icon(IconName::RefreshCw)
                            .loading(scanning)
                            .label(crate::locale::text("读回核对", "Read back"))
                            .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                                dialog.readback_unknown(cx);
                            })),
                    )
                })
                .when(!self.unknown, |box_el| {
                    box_el.child(
                        Button::new("ssh-config-retry-scan")
                            .compact()
                            .outline()
                            .icon(IconName::RefreshCw)
                            .label(crate::locale::text("重新扫描", "Retry scan"))
                            .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                                dialog.scan(cx);
                            })),
                    )
                });
        }
        if let Some(status) = &self.status {
            return render_empty_state(
                IconName::Check,
                crate::locale::text("导入结果", "Import result"),
                Some(SharedString::from(status.clone())),
                theme,
            )
            .child(
                Button::new("ssh-config-rescan-after-result")
                    .compact()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(crate::locale::text("重新扫描", "Scan again"))
                    .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                        dialog.scan(cx);
                    })),
            );
        }
        render_empty_state(
            IconName::FileText,
            crate::locale::text("路径已更改", "Path changed"),
            Some(crate::locale::text(
                "按 Enter 或点击“扫描”读取新的 SSH Config。",
                "Press Enter or click Scan to load the updated SSH Config.",
            )),
            theme,
        )
        .child(
            Button::new("ssh-config-scan-empty")
                .compact()
                .outline()
                .icon(IconName::RefreshCw)
                .label(crate::locale::text("立即扫描", "Scan now"))
                .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                    dialog.scan(cx);
                })),
        )
    }

    /// 可导入主机行：整行原生 Checkbox 语义，点击任意处切换勾选，带柔和 hover 与能力标识。
    /// @author kongweiguang
    fn render_candidate_row(
        &self,
        entry: &SshConfigImportEntry,
        theme: ThemeTokens,
        mono_font: SharedString,
        locked: bool,
        cx: &mut Context<Self>,
    ) -> Checkbox {
        let name = entry.name.clone();
        let checked = self.selected.contains(&name);
        let endpoint = format!(
            "{}@{}:{}",
            entry.endpoint.username, entry.endpoint.host, entry.endpoint.port
        );
        let has_jump = !entry.jump_hosts.is_empty();
        let has_agent = entry.forward_agent;
        let has_key = entry.identity_file.is_some();

        Checkbox::new(format!("ssh-import-select-{name}"))
            .w_full()
            .px(theme.metrics.gap * 1.25)
            .py(theme.metrics.gap * 0.75)
            .rounded(theme.control_radius)
            .checked(checked)
            .disabled(locked)
            .focus_ring(true)
            .when(!locked, |row| row.hover(|s| s.bg(theme.hover)))
            .accessibility_label(crate::locale::text(
                format!("选择 {name}"),
                format!("Select {name}"),
            ))
            .on_change(cx.listener(move |dialog, next_checked: &bool, _, cx| {
                dialog.toggle_candidate(&name, *next_checked, cx);
            }))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap * 0.2)
                            .child(
                                div()
                                    .truncate()
                                    .text_size(theme.text_body)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(entry.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .font_family(mono_font)
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(endpoint),
                            ),
                    )
                    .when(has_jump || has_agent || has_key, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap * 0.5)
                                .when(has_jump, |badges| {
                                    badges.child(render_capability_pill("Jump", theme))
                                })
                                .when(has_agent, |badges| {
                                    badges.child(render_capability_pill("Agent", theme))
                                })
                                .when(has_key, |badges| {
                                    badges.child(render_capability_pill(
                                        crate::locale::text("密钥", "Key"),
                                        theme,
                                    ))
                                }),
                        )
                    }),
            )
    }

    /// 已有预览时发生重扫失败或状态反馈，仅在需要时渲染紧凑提示条，无异常时不占空位。
    /// @author kongweiguang
    fn render_feedback_banner(
        &self,
        theme: ThemeTokens,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_error = self.error.is_some();
        let text = self
            .error
            .clone()
            .or_else(|| self.status.clone())
            .unwrap_or_default();
        let can_readback =
            self.unknown && !self.unknown_unidentified && !self.unknown_targets.is_empty();
        div()
            .id("ssh-config-error-details")
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap * 0.75)
            .rounded(theme.control_radius)
            .border_1()
            .when(is_error, |banner| {
                banner
                    .bg(theme.error.opacity(0.08))
                    .border_color(theme.error.opacity(0.24))
            })
            .when(!is_error, |banner| {
                banner.bg(theme.muted_surface()).border_color(theme.border)
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        Icon::new(if is_error {
                            IconName::CircleAlert
                        } else {
                            IconName::Check
                        })
                        .size(theme.metrics.icon_size * 0.9)
                        .text_color(if is_error {
                            theme.error
                        } else {
                            theme.success
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_h(rems(4.))
                            .overflow_y_scrollbar()
                            .text_size(theme.text_xs)
                            .text_color(if is_error { theme.error } else { theme.muted })
                            .child(text),
                    ),
            )
            .when(can_readback, |banner| {
                banner.child(
                    Button::new("ssh-config-readback")
                        .compact()
                        .outline()
                        .label(crate::locale::text("读回核对", "Read back"))
                        .disabled(busy)
                        .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                            dialog.readback_unknown(cx);
                        })),
                )
            })
    }
}

/// 冲突或忽略条目行：区分状态语义色标与原因说明，信息密度清晰克制。
/// @author kongweiguang
fn render_issue_row(
    name: &str,
    endpoint: Option<String>,
    reason: &str,
    is_conflict: bool,
    theme: ThemeTokens,
    mono_font: SharedString,
) -> impl IntoElement {
    let badge_label = if is_conflict {
        crate::locale::text("冲突", "Conflict")
    } else {
        crate::locale::text("忽略", "Skipped")
    };
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .justify_between()
        .gap(theme.metrics.gap)
        .px(theme.metrics.gap * 1.25)
        .py(theme.metrics.gap * 0.75)
        .rounded(theme.control_radius)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 0.2)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(name.to_owned()),
                        )
                        .when_some(endpoint, |line, endpoint| {
                            line.child(
                                div()
                                    .truncate()
                                    .font_family(mono_font)
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(endpoint),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(reason.to_owned()),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(theme.metrics.gap * 0.75)
                .py(theme.metrics.gap * 0.2)
                .rounded(theme.radius_sm)
                .text_size(theme.text_xs)
                .when(is_conflict, |pill| {
                    pill.bg(theme.warning.opacity(0.14))
                        .text_color(theme.warning)
                })
                .when(!is_conflict, |pill| {
                    pill.bg(theme.muted_surface()).text_color(theme.muted)
                })
                .child(badge_label),
        )
}

/// 列表内的轻量化能力标识胶囊，统一中性底色避免彩色噪点。
/// @author kongweiguang
fn render_capability_pill(label: impl Into<SharedString>, theme: ThemeTokens) -> impl IntoElement {
    div()
        .px(theme.metrics.gap * 0.75)
        .py(theme.metrics.gap * 0.2)
        .rounded(theme.radius_sm)
        .bg(theme.muted_surface())
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(label.into())
}

/// 固定视口内的统一居中空态容器，保持说明与下一步动作简洁清晰。
/// @author kongweiguang
fn render_empty_state(
    icon: IconName,
    title: SharedString,
    description: Option<SharedString>,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    div()
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap * 0.75)
        .px(theme.metrics.dialog_padding)
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size * 1.25)
                .text_color(theme.muted),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .when_some(description, |box_el, desc| {
            box_el.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(desc),
            )
        })
}

/// 候选主机匹配规则：按别名、用户名、主机名与端口大小写不敏感匹配。
/// @author kongweiguang
fn matches_candidate(entry: &SshConfigImportEntry, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    entry.name.to_lowercase().contains(query)
        || entry.endpoint.host.to_lowercase().contains(query)
        || entry.endpoint.username.to_lowercase().contains(query)
        || entry.endpoint.port.to_string().contains(query)
}

/// 冲突项匹配规则：同时匹配别名、端点与冲突原因。
/// @author kongweiguang
fn matches_conflict(item: &SshConfigImportConflict, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    matches_candidate(&item.entry, query) || item.reason.to_lowercase().contains(query)
}

/// 忽略项匹配规则：匹配别名与忽略原因。
/// @author kongweiguang
fn matches_skipped(item: &SshConfigImportSkipped, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    item.name.to_lowercase().contains(query) || item.reason.to_lowercase().contains(query)
}

/// 底栏不参与正文滚动；左侧提供目标分组与已选数量，右侧承载关闭与提交动作。
/// @author kongweiguang
pub(super) fn render_dialog_footer(
    dialog: Entity<SshConfigImportDialog>,
    theme: ThemeTokens,
    app: &mut App,
) -> impl IntoElement {
    let state = dialog.read(app);
    let close_blocked = state.close_blocked();
    let importing = state.phase == Phase::Importing;
    let locked = importing || state.unknown;
    let selected_count = state.selected.len();
    let total_candidates = state
        .preview
        .as_ref()
        .map_or(0, |preview| preview.candidates.len());
    let import_disabled =
        state.phase != Phase::Idle || state.picking || state.unknown || selected_count == 0;
    let group_select = state.group_select.clone();
    let close = dialog.clone();
    let import_label = if selected_count > 0 {
        crate::locale::text(
            format!("导入 {selected_count} 项"),
            format!("Import {selected_count}"),
        )
    } else {
        crate::locale::text("导入", "Import")
    };

    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.panel_padding)
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .min_w_0()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .whitespace_nowrap()
                        .child(crate::locale::text("导入到", "Group")),
                )
                .child(
                    Select::new(&group_select)
                        .small()
                        .w(rems(9.5))
                        .disabled(locked)
                        .accessibility_label(crate::locale::text(
                            "目标主机分组",
                            "Target host group",
                        )),
                )
                .when(total_candidates > 0, |meta| {
                    meta.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .whitespace_nowrap()
                            .child(crate::locale::text(
                                format!("已选 {selected_count} / {total_candidates}"),
                                format!("{selected_count} / {total_candidates} selected"),
                            )),
                    )
                }),
        )
        .child(
            crate::ui_surface::dialog_actions(theme)
                .child(
                    Button::new("ssh-config-cancel")
                        .debug_selector(|| "ssh-config-cancel".into())
                        .compact()
                        .outline()
                        .label(crate::locale::text("关闭", "Close"))
                        .disabled(close_blocked)
                        .on_click(move |_, window, app| {
                            close.update(app, |dialog, cx| dialog.dismiss(window, cx))
                        }),
                )
                .child(
                    Button::new("ssh-config-import")
                        .debug_selector(|| "ssh-config-import".into())
                        .compact()
                        .primary()
                        .icon(IconName::Download)
                        .label(import_label)
                        .loading(importing)
                        .disabled(!importing && import_disabled)
                        .on_click(move |_, _, app| {
                            dialog.update(app, |dialog, cx| dialog.import_selected(cx))
                        }),
                ),
        )
}

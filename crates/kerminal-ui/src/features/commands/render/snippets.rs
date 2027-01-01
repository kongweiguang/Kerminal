//! The fragment directory browsing interface; the editing draft is carried by a separate popover, ensuring that the directory remains compact and easy to retrieve.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent,
    StatefulInteractiveElement as _, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable, Icon, Sizable as _,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        checkbox::Checkbox,
        input::Input,
        menu::{DropdownMenu as _, PopupMenuItem},
        spinner::Spinner,
        tab::{Tab, TabBar},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::commands::SnippetCatalogSection;
use kerminal_core::model::commands::{
    SnippetCatalogItem, SnippetCatalogOrigin, SnippetPreferenceKey, SnippetScope,
};

use crate::theme::ThemeTokens;

use super::super::{
    CommandsView,
    snippet_browser::{
        is_snippet_search_shortcut, should_show_snippet_empty_state, snippet_page_is_stale,
        snippet_page_matches_filter,
    },
};

#[path = "snippet_dialog.rs"]
mod dialog;
pub(super) use dialog::compact_snippet_field;
#[cfg(test)]
pub(in crate::features::commands) use dialog::should_render_snippet_delete_confirmation;
#[path = "snippet_manager.rs"]
mod manager;
#[path = "snippet_preview.rs"]
mod preview;

/// The indicators, text descriptions, and available actions in the segment directory must come from the same render snapshot.
///
/// @author kongweiguang
struct SnippetCatalogNotice {
    id: &'static str,
    message: gpui_kit::SharedString,
    is_error: bool,
}

impl CommandsView {
    /// The compact directory continues the 12px padding and grouping spacing used in the right rail
    /// of the main interface; the width of the workspace remains unchanged. The search shortcut
    /// only takes effect within the segment subtree and does not override the focus of the input
    /// controls. The compact directory follows the host’s appearance, avoiding the need for a dark
    /// background with a deeper second layer of panels. The size of the single-line search control
    /// is specified through Styled, ensuring that the multi-line-specific h values of the Input
    /// control do not override the specifications of the right rail. Both layouts share the same
    /// search control dimensions; old lines in the query remain in their original positions and are
    /// disabled based on their source.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippets(
        &mut self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let toolbar = self.render_snippet_toolbar(theme, cx);
        let search_input = gpui_kit::Styled::h(
            Input::new(&self.snippet_query).cleanable(true).w_full(),
            theme.metrics.control_height,
        )
        .text_size(theme.text_sm)
        .aria_label(crate::locale::text("搜索命令片段", "Search snippets"))
        .prefix(
            Icon::new(IconName::Search)
                .size(theme.metrics.icon_size)
                .text_color(theme.subtle),
        );
        let search = div()
            .id("snippet-catalog-search")
            .w_full()
            .when(!self.compact_layout, |search| {
                search
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
            })
            .child(search_input)
            .into_any_element();
        let section_tabs = self.render_snippet_sections(theme, cx);
        let fill_feedback = self.snippet_terminal_fill_feedback_visible().then(|| {
            self.render_snippet_fill_feedback(theme, cx)
                .into_any_element()
        });
        let loading = self.snippet_page_loading;
        let total = self.snippet_total_count;
        let loaded_count = self.snippet_page_items.len();
        let has_more_pages = !self.compact_layout && self.snippet_next_cursor.is_some();
        let query = self.snippet_query.read(cx).value().to_string();
        let loaded_section = self.snippet_page_loaded_section;
        let loaded_query = self.snippet_page_loaded_query.clone();
        let loaded_filter_matches = snippet_page_matches_filter(
            loaded_section,
            loaded_query.as_deref(),
            self.snippet_catalog_section,
            &query,
        );
        let has_error = self.snippet_page_error.is_some();
        let has_loaded_page = loaded_section.is_some();
        let rows_stale = snippet_page_is_stale(
            loaded_section,
            loaded_query.as_deref(),
            self.snippet_catalog_section,
            &query,
            has_error,
            self.snippet_page_retry_cursor.is_some(),
        );
        let row_items = self.snippet_page_items.clone();
        let rows = row_items
            .into_iter()
            .enumerate()
            .map(|(index, item)| self.render_snippet_row(index, item, rows_stale, theme, cx))
            .collect::<Vec<_>>();
        let load_more_footer = (has_more_pages && !rows_stale).then(|| {
            let continuation_failed = has_error && self.snippet_page_retry_cursor.is_some();
            div()
                .id("snippet-catalog-load-more-row")
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .flex()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            format!("已显示 {loaded_count} / {total}"),
                            format!("Showing {loaded_count} of {total}"),
                        )),
                )
                .child(
                    Button::new("snippet-catalog-load-more")
                        .compact()
                        .secondary()
                        .loading(loading)
                        .disabled(loading)
                        .label(if continuation_failed {
                            crate::locale::text("重试加载更多", "Retry load more")
                        } else if loading {
                            crate::locale::text("加载中…", "Loading…")
                        } else {
                            crate::locale::text("加载更多", "Load more")
                        })
                        .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                            if continuation_failed {
                                view.retry_snippet_page(window, cx);
                            } else {
                                view.load_more_snippets(window, cx);
                            }
                        })),
                )
        });
        let empty_state_visible = should_show_snippet_empty_state(
            self.snippet_page_items.len(),
            loading,
            has_error,
            loaded_filter_matches,
        );
        let empty_state = if empty_state_visible {
            Some(self.render_snippet_empty_state(theme, !query.trim().is_empty(), cx))
        } else {
            None
        };
        let count_label = has_loaded_page.then(|| {
            if rows_stale {
                let filter = snippet_filter_description(
                    loaded_section.unwrap_or(self.snippet_catalog_section),
                    loaded_query.as_deref().unwrap_or_default(),
                );
                crate::locale::text(
                    format!("上次成功筛选：{filter} · 共 {total} 个片段"),
                    format!("Last successful filter: {filter} · {total} snippets"),
                )
            } else {
                crate::locale::text(format!("共 {total} 个片段"), format!("{total} snippets"))
            }
        });
        let notice = if let Some(error) = self.snippet_page_error.clone().filter(|_| !loading) {
            let detail = if !has_loaded_page {
                error
            } else if rows_stale {
                let filter = snippet_filter_description(
                    loaded_section.unwrap_or(self.snippet_catalog_section),
                    loaded_query.as_deref().unwrap_or_default(),
                );
                crate::locale::text(
                    format!("{error} · 已保留上次成功的“{filter}”结果，旧条目暂不可操作。"),
                    format!("{error} · Retained the last successful “{filter}” results; older entries are unavailable."),
                )
                .to_string()
            } else {
                crate::locale::text(
                    format!("{error} · 已加载的片段仍可用，可重试读取后续内容。"),
                    format!("{error} · Loaded snippets remain available. Retry to load more."),
                )
                .to_string()
            };
            Some(self.render_snippet_catalog_notice(
                SnippetCatalogNotice {
                    id: "snippet-catalog-error",
                    message: detail.into(),
                    is_error: true,
                },
                theme,
                cx,
            ))
        } else if !has_loaded_page && !loading {
            Some(self.render_snippet_catalog_notice(
                SnippetCatalogNotice {
                    id: "snippet-catalog-unloaded",
                    message: crate::locale::text(
                        "片段目录尚未读取。",
                        "The snippet catalog has not loaded yet.",
                    ),
                    is_error: false,
                },
                theme,
                cx,
            ))
        } else {
            None
        };
        div()
            .id("command-snippets-view")
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if view.snippet_editor_open {
                    return;
                }
                let modifiers = event.keystroke.modifiers;
                let key_lower = event.keystroke.key.to_ascii_lowercase();
                let variable_editor_focused = view
                    .snippet_variables
                    .iter()
                    .any(|field| field.input.read(cx).focus_handle(cx).is_focused(window));
                if !variable_editor_focused
                    && !modifiers.control
                    && !modifiers.platform
                    && !modifiers.alt
                    && !modifiers.shift
                {
                    match key_lower.as_str() {
                        "down" | "arrowdown" => {
                            view.move_snippet_list_focus(1, cx);
                            cx.stop_propagation();
                            return;
                        }
                        "up" | "arrowup" => {
                            view.move_snippet_list_focus(-1, cx);
                            cx.stop_propagation();
                            return;
                        }
                        "enter" => {
                            let search_focused = view
                                .snippet_query
                                .read(cx)
                                .focus_handle(cx)
                                .is_focused(window);
                            if !search_focused && view.activate_focused_snippet(window, cx) {
                                cx.stop_propagation();
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                if !is_snippet_search_shortcut(
                    &event.keystroke.key,
                    modifiers.control,
                    modifiers.platform,
                    modifiers.alt,
                    modifiers.shift,
                ) {
                    return;
                }
                let search_focused = view
                    .snippet_query
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
                if search_focused || variable_editor_focused {
                    return;
                }
                view.snippet_query
                    .update(cx, |input, cx| input.focus(window, cx));
                cx.stop_propagation();
            }))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .when(self.compact_layout, |view| {
                view.gap(theme.metrics.gap)
                    .px(theme.metrics.panel_padding)
                    .pt(theme.metrics.gap)
                    .pb(theme.metrics.panel_padding)
            })
            .overflow_hidden()
            .bg(if self.compact_layout {
                theme.tool_panel_surface
            } else {
                theme.materials.shell
            })
            .child(toolbar)
            .child(search)
            .child(section_tabs)
            .when_some(fill_feedback, |view, feedback| view.child(feedback))
            .when_some(notice, |view, notice| view.child(notice))
            .when_some(
                count_label.filter(|_| !self.compact_layout),
                |view, count| {
                    view.child(
                        div()
                            .id("snippet-catalog-count")
                            .w_full()
                            .px(theme.metrics.panel_padding)
                            .py(theme.metrics.gap / 2.)
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(count),
                    )
                },
            )
            .child(
                div()
                    .id("snippet-catalog-list")
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .overflow_y_scroll()
                    .children(rows)
                    .when_some(load_more_footer, |list, footer| list.child(footer))
                    .when_some(empty_state, |list, empty_state| list.child(empty_state)),
            )
            .into_any_element()
    }

    /// Only the read failure area occupied by the user's processing needs to be notified. The original query use case should be retried, and the expired rows should not be reused.
    ///
    /// @author kongweiguang
    fn render_snippet_catalog_notice(
        &self,
        notice: SnippetCatalogNotice,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let SnippetCatalogNotice {
            id,
            message,
            is_error,
        } = notice;
        super::super::ui_helpers::command_notice_bar(
            id,
            theme,
            if is_error {
                super::super::ui_helpers::NoticeTone::Warning
            } else {
                super::super::ui_helpers::NoticeTone::Error
            },
            message,
        )
        .child(
            Button::new("snippet-catalog-retry")
                .compact()
                .secondary()
                .label(crate::locale::text("重试", "Retry"))
                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                    view.retry_snippet_page(window, cx);
                })),
        )
        .into_any_element()
    }

    /// Root provides a unique, modal interface; it includes a 17px heading at the top of the main window, along with two adjacent rows of candidate layouts. The “Unknown” option is only available for querying the original batch of items.
    ///
    /// @author kongweiguang
    pub(super) fn render_snippet_import_review(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use super::super::snippet_transfer_ui::SnippetImportPhase;

        let Some(review) = self.snippet_import_review.as_ref() else {
            return div().id("snippet-import-review-empty").into_any_element();
        };
        let phase = review.phase;
        let candidates_empty = review.candidates.is_empty();
        let candidate_count = review.candidates.len();
        let mono_font = cx.theme().mono_font_family.clone();
        let candidate_rows = review
            .candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                let source_index = candidate.source_index;
                let selected = candidate.selected;
                let title = candidate.title.clone();
                let command = candidate.command.clone();
                let conflict = candidate.title_conflicts;
                let accessible_title =
                    crate::locale::text(format!("导入 {title}"), format!("Import {title}"));
                let candidate_entity = cx.entity().clone();
                Checkbox::new(format!("snippet-import-candidate-{source_index}"))
                    .checked(selected)
                    .disabled(!matches!(
                        phase,
                        SnippetImportPhase::Reviewing | SnippetImportPhase::NotCommitted
                    ))
                    .accessibility_label(accessible_title)
                    .w_full()
                    .gap(theme.metrics.gap)
                    .items_start()
                    .px(theme.metrics.gap)
                    .py(theme.metrics.gap)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_start()
                            .gap(theme.metrics.gap)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(0.))
                                    .child(
                                        div()
                                            .w_full()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(theme.text_sm)
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .font_family(mono_font.clone())
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(command),
                                    ),
                            )
                            .when(conflict, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .whitespace_nowrap()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.warning)
                                        .child(crate::locale::text(
                                            "同名，将另存",
                                            "Same name; saved as a copy",
                                        )),
                                )
                            }),
                    )
                    .when(index + 1 < candidate_count, |row| {
                        row.border_b_1().border_color(theme.border)
                    })
                    .on_change(move |checked, _, app| {
                        candidate_entity.update(app, |view, cx| {
                            view.set_snippet_import_candidate_selected(source_index, *checked, cx);
                        });
                    })
            })
            .collect::<Vec<_>>();
        let status = review.status.clone();
        let issues = review
            .issues
            .iter()
            .enumerate()
            .map(|(index, issue)| {
                div()
                    .id(format!("snippet-import-issue-{index}"))
                    .w_full()
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(issue.clone())
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let show_error_area = !issues.is_empty() || status.is_some();
        let can_change_selection = matches!(
            phase,
            SnippetImportPhase::Reviewing | SnippetImportPhase::NotCommitted
        );
        let can_close = !matches!(
            phase,
            SnippetImportPhase::Committing | SnippetImportPhase::OutcomeUnknown
        ) && !self.snippet_transfer_busy;
        let can_confirm =
            can_change_selection && review.selected_count() > 0 && !self.snippet_transfer_busy;
        let can_reconcile =
            phase == SnippetImportPhase::OutcomeUnknown && !self.snippet_transfer_busy;
        let status_color = match phase {
            SnippetImportPhase::OutcomeUnknown | SnippetImportPhase::NotCommitted => theme.warning,
            SnippetImportPhase::Committed => theme.success,
            SnippetImportPhase::Reviewing | SnippetImportPhase::Committing => theme.muted,
        };

        div()
            .id("snippet-import-review")
            .w_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(theme.foreground)
            .child(
                super::super::ui_helpers::command_dialog_header(
                    "snippet-import-review-header",
                    theme,
                    crate::locale::text("导入命令片段", "Import snippets"),
                )
                .flex_shrink_0()
                .child(
                    crate::ui_button::icon_button(
                        "snippet-import-review-close",
                        IconName::X,
                        crate::locale::text("关闭", "Close"),
                    )
                    .compact()
                    .track_focus(&self.snippet_manager_focus)
                    .w(theme.metrics.control_height)
                    .h(theme.metrics.control_height)
                    .rounded(theme.control_radius)
                    .tooltip(crate::locale::text("关闭", "Close"))
                    .disabled(!can_close)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.cancel_snippet_import_review(cx);
                    })),
                ),
            )
            .child(
                div()
                    .id("snippet-import-review-body")
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.panel_padding)
                    .min_h(px(0.))
                    .when(show_error_area, |body| {
                        body.child(
                            div()
                                .id("snippet-import-review-errors")
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(theme.metrics.gap / 2.)
                                .children(issues)
                                .when_some(status, |area, status| {
                                    area.child(
                                        div()
                                            .id("snippet-import-review-status")
                                            .w_full()
                                            .text_size(theme.text_xs)
                                            .text_color(status_color)
                                            .child(status),
                                    )
                                }),
                        )
                    })
                    .when(candidates_empty, |body| {
                        body.child(
                            div()
                                .w_full()
                                .text_size(theme.text_body)
                                .text_color(theme.muted)
                                .child(crate::locale::text(
                                    "没有可导入的片段。",
                                    "No snippets to import.",
                                )),
                        )
                    })
                    .when(!candidates_empty, |body| {
                        body.child(
                            div()
                                .id("snippet-import-review-list")
                                .w_full()
                                .max_h(super::super::ui_helpers::SNIPPET_IMPORT_LIST_MAX_HEIGHT)
                                .overflow_y_scroll()
                                .border_y_1()
                                .border_color(theme.border)
                                .children(candidate_rows),
                        )
                    }),
            )
            .child(
                crate::ui_surface::dialog_actions(theme)
                    .id("snippet-import-review-footer")
                    .w_full()
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.panel_padding)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        snippet_import_button(
                            "snippet-import-review-cancel",
                            crate::locale::text("取消", "Cancel"),
                            None,
                            theme,
                        )
                        .ghost()
                        .disabled(!can_close)
                        .on_click(cx.listener(
                            |view, _: &ClickEvent, _, cx| {
                                view.cancel_snippet_import_review(cx);
                            },
                        )),
                    )
                    .when(phase == SnippetImportPhase::OutcomeUnknown, |footer| {
                        footer.child(
                            snippet_import_button(
                                "snippet-import-reconcile",
                                crate::locale::text("查询批次状态", "Check batch status"),
                                Some(IconName::RefreshCw),
                                theme,
                            )
                            .primary()
                            .disabled(!can_reconcile)
                            .on_click(cx.listener(
                                |view, _: &ClickEvent, _, cx| {
                                    view.reconcile_snippet_import(cx);
                                },
                            )),
                        )
                    })
                    .when(
                        matches!(
                            phase,
                            SnippetImportPhase::Reviewing
                                | SnippetImportPhase::NotCommitted
                                | SnippetImportPhase::Committing
                        ),
                        |footer| {
                            footer.child(
                                snippet_import_button(
                                    "snippet-import-confirm",
                                    crate::locale::text("导入所选", "Import selected"),
                                    Some(IconName::Upload),
                                    theme,
                                )
                                .primary()
                                .disabled(!can_confirm)
                                .on_click(cx.listener(
                                    |view, _: &ClickEvent, _, cx| {
                                        view.confirm_snippet_import(cx);
                                    },
                                )),
                            )
                        },
                    ),
            )
            .into_any_element()
    }

    /// Right rail is designed to be a single-line target (semantic status point + name). `+` for
    /// creating new targets, and `...` for menu options such as import, export, and clip library
    /// management. This prevents four parallel buttons from overlapping the target names in the
    /// narrow 256px right rail. Additionally, the redundant subtitle “Currently entered target” is
    /// removed.
    ///
    /// @author kongweiguang
    fn render_snippet_toolbar(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let (target, bound, target_tooltip) = self.snippet_current_target_labels();
        let transfer_available = self.snippet_transfer_files.is_some();
        let manager_available = self.configuration_directory.is_some();
        let view_entity = cx.entity().clone();
        div()
            .id("snippet-catalog-toolbar")
            .w_full()
            .flex()
            .items_center()
            .gap(theme.metrics.gap / 2.)
            .when(!self.compact_layout, |toolbar| {
                toolbar
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
            })
            .child(
                div()
                    .id("snippet-current-target")
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .tooltip(move |window, cx| {
                        Tooltip::new(target_tooltip.clone()).build(window, cx)
                    })
                    .child(super::super::ui_helpers::status_dot(if bound {
                        theme.ready_connection_indicator()
                    } else {
                        theme.subtle
                    }))
                    .child(
                        div()
                            .id("snippet-current-target-name")
                            .flex_1()
                            .min_w(px(0.))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(theme.text_xs)
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(if bound { theme.foreground } else { theme.muted })
                            .aria_label(target.clone())
                            .child(target),
                    ),
            )
            .child(
                crate::ui_button::icon_button(
                    "snippet-new",
                    IconName::Plus,
                    crate::locale::text("新建片段", "New snippet"),
                )
                .compact()
                .tooltip(crate::locale::text("新建片段", "New snippet"))
                .disabled(self.snippet_saving || self.confirm_snippet_delete)
                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                    view.new_snippet(window, cx);
                })),
            )
            .child(
                crate::ui_button::icon_button(
                    "snippet-more-actions",
                    IconName::Ellipsis,
                    crate::locale::text("更多操作", "More actions"),
                )
                .compact()
                .tooltip(crate::locale::text("更多操作", "More actions"))
                .disabled(!transfer_available && !manager_available)
                .dropdown_menu(move |menu, _, _| {
                    let menu = crate::ui_popup::dropdown_menu(menu, theme);
                    let import_view = view_entity.clone();
                    let export_view = view_entity.clone();
                    let manager_view = view_entity.clone();
                    menu.item(
                        PopupMenuItem::new(crate::locale::text("导入片段…", "Import snippets…"))
                            .icon(IconName::Upload)
                            .disabled(!transfer_available)
                            .on_click(move |_, _, app| {
                                import_view.update(app, |view, cx| {
                                    view.preview_snippet_import(cx);
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(crate::locale::text("导出片段…", "Export snippets…"))
                            .icon(IconName::Download)
                            .disabled(!transfer_available)
                            .on_click(move |_, _, app| {
                                export_view.update(app, |view, cx| {
                                    view.export_snippets(cx);
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(crate::locale::text("片段库管理…", "Snippet library…"))
                            .icon(IconName::Settings2)
                            .disabled(!manager_available)
                            .on_click(move |_, _, app| {
                                manager_view.update(app, |view, cx| {
                                    view.open_snippet_library_manager(cx);
                                });
                            }),
                    )
                }),
            )
            .into_any_element()
    }

    /// The compact column uses tokenized underline classification labels, and the isolated 16px
    /// large font size is removed. The wide directory continues to use Kit TabBar. Both layouts are
    /// processed by the same focus handle for keyboard input and selection changes, preventing
    /// forks in the keyboard path after switching layouts.
    ///
    /// @author kongweiguang
    fn render_snippet_sections(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let tabs = [
            (
                SnippetCatalogSection::Common,
                crate::locale::text("常用", "Common"),
            ),
            (
                SnippetCatalogSection::Mine,
                crate::locale::text("我的", "Mine"),
            ),
            (
                SnippetCatalogSection::Library,
                crate::locale::text("命令库", "Library"),
            ),
        ];
        let selected_index = section_index(self.snippet_catalog_section);
        let compact_layout = self.compact_layout;

        div()
            .id("snippet-catalog-section-focus")
            .w_full()
            .when(!self.compact_layout, |tabs| {
                tabs.px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap / 2.)
            })
            .track_focus(&self.snippet_catalog_focus)
            .tab_index(0)
            .tab_stop(true)
            .role(gpui_kit::Role::TabList)
            .aria_label(crate::locale::text("片段分类", "Snippet categories"))
            .aria_keyshortcuts("ArrowLeft ArrowRight Home End Enter Space")
            .focus_visible(|style| style.border_color(theme.accent))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift {
                    return;
                }
                let current = section_index(view.snippet_catalog_section);
                let key = event.keystroke.key.to_ascii_lowercase();
                let target = match key.as_str() {
                    "left" | "arrowleft" => Some((current + 2) % 3),
                    "right" | "arrowright" => Some((current + 1) % 3),
                    "home" => Some(0),
                    "end" => Some(2),
                    "enter" | "space" | " " => Some(current),
                    _ => None,
                };
                if let Some(index) = target {
                    view.select_snippet_catalog_section(section_at(index), window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(if compact_layout {
                div()
                    .id("snippet-catalog-sections")
                    .w_full()
                    .h(theme.metrics.control_height)
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .children(tabs.into_iter().map(|(section, label)| {
                        let selected = section == self.snippet_catalog_section;
                        let tab_label = label.clone();
                        div()
                            .id(format!("snippet-catalog-tab-{}", section_index(section)))
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_b_2()
                            .border_color(if selected {
                                theme.accent
                            } else {
                                theme.tool_panel_surface
                            })
                            .text_size(theme.text_sm)
                            .font_weight(if selected {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if selected {
                                theme.foreground
                            } else {
                                theme.muted
                            })
                            .cursor_pointer()
                            .role(gpui_kit::Role::Tab)
                            .aria_label(tab_label)
                            .aria_selected(selected)
                            .aria_keyshortcuts("Enter Space")
                            .tab_index(-1)
                            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                                window.focus(&view.snippet_catalog_focus, cx);
                                view.select_snippet_catalog_section(section, window, cx);
                            }))
                            .child(label)
                    }))
                    .into_any_element()
            } else {
                TabBar::new("snippet-catalog-sections")
                    .underline()
                    .small()
                    .selected_index(selected_index)
                    .w_full()
                    .h(theme.metrics.control_height)
                    .border_b_1()
                    .border_color(theme.border)
                    .text_size(theme.text_sm)
                    .children(tabs.into_iter().map(|(section, label)| {
                        let aria_label = label.clone();
                        Tab::new()
                            .flex_1()
                            .justify_center()
                            .aria_label(aria_label)
                            .label(label)
                            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                                window.focus(&view.snippet_catalog_focus, cx);
                                view.select_snippet_catalog_section(section, window, cx);
                            }))
                    }))
                    .into_any_element()
            })
            .into_any_element()
    }

    /// The compact row uses tokenized double-line summaries, allowing quick filling with one click
    /// without variables, and the entire row can be expanded for detailed viewing. The wide
    /// directory retains a more flexible layout. The selected row uses `theme.selected_foreground`,
    /// and the up/down arrow keys can be used to focus and highlight it.
    ///
    /// @author kongweiguang
    fn render_snippet_row(
        &mut self,
        index: usize,
        item: SnippetCatalogItem,
        stale: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let key = SnippetPreferenceKey {
            origin: item.origin,
            snippet_id: item.id.clone(),
        };
        let title = item.title.clone();
        let description = item.description.clone();
        let favorite = item.favorite;
        let favorite_pending = self.snippet_favorite_pending.contains(&key);
        let favorite_label = crate::locale::text(
            if favorite_pending {
                format!("正在更新收藏 {title}")
            } else if favorite {
                format!("取消收藏 {title}")
            } else {
                format!("收藏 {title}")
            },
            if favorite_pending {
                format!("Updating favorite {title}")
            } else if favorite {
                format!("Remove favorite {title}")
            } else {
                format!("Favorite {title}")
            },
        );
        let selected = self.selected_snippet_matches_key(&key);
        let keyboard_focused = self.snippet_focused_index == Some(index);
        let preview_open = self.snippet_inline_preview.matches_key(&key);
        let preview_loading = self.snippet_inline_preview.is_loading_key(&key);
        let (metadata, metadata_details) = row_metadata(
            item.origin,
            &item.category,
            item.scope,
            &item.platforms,
            &item.shells,
            self.snippet_catalog_section,
        );
        let mono_font = cx.theme().mono_font_family.clone();
        let has_target = self.ui_session_binding.is_some() && self.session_id.is_some();
        let quick_fill_available = item.variables.is_empty()
            && !item.template.trim().is_empty()
            && (!self.compact_layout
                || (has_target
                    && self.snippet_execution.is_some()
                    && !item.template.trim().contains(['\r', '\n'])));
        let quick_fill_disabled = stale
            || self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
            || (self.compact_layout && self.snippet_terminal_fill_blocked());
        let quick_fill_item = item.clone();
        let quick_fill_label = if self.compact_layout {
            crate::locale::text("快速填入终端", "Quick fill into terminal")
        } else {
            crate::locale::text("快速填入草稿", "Quick fill into draft")
        };
        let open_key = key.clone();
        let chevron_key = key.clone();
        let favorite_key = key.clone();
        let preview = self.render_snippet_inline_preview(&key, stale, theme, cx);
        let preview_icon = if preview_open {
            IconName::ChevronUp
        } else {
            IconName::ChevronDown
        };
        let title_action = crate::locale::text(
            if preview_open {
                format!("{}，收起预览", title)
            } else {
                format!("{}，展开预览", title)
            },
            if preview_open {
                format!("{} · Collapse preview", title)
            } else {
                format!("{} · Expand preview", title)
            },
        );
        if self.compact_layout {
            let summary_is_template = description.trim().is_empty();
            let summary = if summary_is_template {
                item.template.clone()
            } else {
                description.clone()
            };
            let row_button_variant = ButtonCustomVariant::new(cx)
                .foreground(theme.foreground)
                .hover(theme.hover)
                .active(theme.hover);

            return div()
                .id(format!(
                    "snippet-row-{}-{}",
                    origin_key(item.origin),
                    item.id
                ))
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(theme.border)
                .when(selected, |row| row.bg(theme.surface_selected()))
                .when(!selected && keyboard_focused, |row| {
                    row.bg(theme.surface_hover())
                })
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .when(!selected && !keyboard_focused, |row| {
                            row.hover(|style| style.bg(theme.surface_hover()))
                        })
                        .child(
                            Button::new(format!(
                                "snippet-favorite-{}-{}",
                                origin_key(item.origin),
                                item.id
                            ))
                            .compact()
                            .custom(row_button_variant)
                            .w(theme.metrics.control_height)
                            .h(theme.metrics.control_height)
                            .child(if favorite_pending {
                                Spinner::new()
                                    .with_size(theme.metrics.icon_size)
                                    .color(theme.subtle)
                                    .into_any_element()
                            } else {
                                Icon::new(IconName::Star)
                                    .size(theme.metrics.icon_size)
                                    .text_color(if favorite {
                                        theme.warning
                                    } else {
                                        theme.subtle
                                    })
                                    .into_any_element()
                            })
                            .accessibility_label(favorite_label.clone())
                            .tooltip(favorite_label.clone())
                            .disabled(stale || favorite_pending)
                            .on_click(cx.listener(
                                move |view, _: &ClickEvent, _, cx| {
                                    view.set_snippet_favorite(favorite_key.clone(), !favorite, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(format!(
                                "snippet-open-{}-{}",
                                origin_key(item.origin),
                                item.id
                            ))
                            .compact()
                            .custom(row_button_variant)
                            .flex_1()
                            .min_w(px(0.))
                            .h_auto()
                            .min_h(theme.metrics.row_height)
                            .px(theme.metrics.gap / 2.)
                            .py(theme.metrics.gap / 2.)
                            .accessibility_label(title_action.clone())
                            .disabled(stale)
                            .text_color(if selected {
                                theme.selected_foreground
                            } else {
                                theme.foreground
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(theme.text_sm)
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if selected {
                                                theme.selected_foreground
                                            } else {
                                                theme.foreground
                                            })
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(theme.text_xs)
                                            .when(summary_is_template, |line| {
                                                line.font_family(mono_font.clone())
                                            })
                                            .text_color(theme.muted)
                                            .child(summary),
                                    ),
                            )
                            .when(!metadata.is_empty(), |row| {
                                row.child(
                                    div()
                                        .id(format!(
                                            "snippet-metadata-{}-{}",
                                            origin_key(item.origin),
                                            item.id
                                        ))
                                        .flex_shrink_0()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.subtle)
                                        .whitespace_nowrap()
                                        .aria_label(metadata_details.clone())
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(metadata_details.clone()).build(window, cx)
                                        })
                                        .child(metadata),
                                )
                            })
                            .child(if preview_loading {
                                Spinner::new()
                                    .with_size(theme.metrics.icon_size)
                                    .color(theme.subtle)
                                    .into_any_element()
                            } else {
                                Icon::new(preview_icon)
                                    .size(theme.metrics.icon_size)
                                    .text_color(theme.subtle)
                                    .into_any_element()
                            })
                            .on_click(cx.listener(
                                move |view, _: &ClickEvent, window, cx| {
                                    view.snippet_focused_index = Some(index);
                                    view.toggle_snippet_preview(open_key.clone(), window, cx);
                                },
                            )),
                        )
                        .when(quick_fill_available, |row| {
                            row.child(
                                crate::ui_button::icon_button(
                                    format!(
                                        "snippet-quick-fill-{}-{}",
                                        origin_key(item.origin),
                                        item.id
                                    ),
                                    IconName::Terminal,
                                    quick_fill_label.clone(),
                                )
                                .compact()
                                .tooltip(quick_fill_label.clone())
                                .disabled(quick_fill_disabled)
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, window, cx| {
                                        view.quick_fill_catalog_item(
                                            quick_fill_item.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            )
                        }),
                )
                .when_some(preview, |row, preview| row.child(preview))
                .into_any_element();
        }

        div()
            .id(format!(
                "snippet-row-{}-{}",
                origin_key(item.origin),
                item.id
            ))
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .border_b_1()
            .border_color(theme.border)
            .when(selected, |row| row.bg(theme.surface_selected()))
            .when(!selected && keyboard_focused, |row| {
                row.bg(theme.surface_hover())
            })
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        crate::ui_button::icon_button(
                            format!("snippet-favorite-{}-{}", origin_key(item.origin), item.id),
                            IconName::Star,
                            favorite_label.clone(),
                        )
                        .compact()
                        .loading(favorite_pending)
                        .text_color(if favorite {
                            theme.warning
                        } else {
                            theme.subtle
                        })
                        .tooltip(favorite_label)
                        .disabled(stale || favorite_pending)
                        .on_click(cx.listener(
                            move |view, _: &ClickEvent, _, cx| {
                                view.set_snippet_favorite(favorite_key.clone(), !favorite, cx);
                            },
                        )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(0.))
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .child(
                                        Button::new(format!(
                                            "snippet-open-{}-{}",
                                            origin_key(item.origin),
                                            item.id
                                        ))
                                        .compact()
                                        .h(theme.metrics.row_height)
                                        .text_size(theme.text_body)
                                        .flex_1()
                                        .min_w(px(0.))
                                        .ghost()
                                        .justify_start()
                                        .accessibility_label(title_action.clone())
                                        .disabled(stale)
                                        .text_color(if selected {
                                            theme.selected_foreground
                                        } else {
                                            theme.foreground
                                        })
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .child(title),
                                        )
                                        .on_click(
                                            cx.listener(move |view, _: &ClickEvent, window, cx| {
                                                view.snippet_focused_index = Some(index);
                                                view.toggle_snippet_preview(
                                                    open_key.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .when(!metadata.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .id(format!(
                                                    "snippet-metadata-{}-{}",
                                                    origin_key(item.origin),
                                                    item.id
                                                ))
                                                .flex_shrink_0()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.subtle)
                                                .whitespace_nowrap()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .aria_label(metadata_details.clone())
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(metadata_details.clone())
                                                        .build(window, cx)
                                                })
                                                .child(metadata),
                                        )
                                    }),
                            )
                            .when(!description.trim().is_empty(), |row| {
                                row.child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(description),
                                )
                            }),
                    )
                    .when(quick_fill_available, |row| {
                        row.child(
                            crate::ui_button::icon_button(
                                format!(
                                    "snippet-quick-fill-{}-{}",
                                    origin_key(item.origin),
                                    item.id
                                ),
                                IconName::Terminal,
                                quick_fill_label.clone(),
                            )
                            .compact()
                            .tooltip(quick_fill_label)
                            .disabled(quick_fill_disabled)
                            .on_click(cx.listener(
                                move |view, _: &ClickEvent, window, cx| {
                                    view.quick_fill_catalog_item(
                                        quick_fill_item.clone(),
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        )
                    })
                    .child(
                        crate::ui_button::icon_button(
                            format!("snippet-toggle-{}-{}", origin_key(item.origin), item.id),
                            preview_icon,
                            title_action.clone(),
                        )
                        .compact()
                        .loading(preview_loading)
                        .tooltip(title_action)
                        .disabled(stale)
                        .on_click(cx.listener(
                            move |view, _: &ClickEvent, window, cx| {
                                view.snippet_focused_index = Some(index);
                                view.toggle_snippet_preview(chevron_key.clone(), window, cx);
                            },
                        )),
                    ),
            )
            .when_some(preview, |row, preview| row.child(preview))
            .into_any_element()
    }

    /// In the idle state, shared resources can be reused. Currently, individual recovery actions are provided based on the query results and classification information.
    ///
    /// @author kongweiguang
    fn render_snippet_empty_state(
        &mut self,
        theme: ThemeTokens,
        has_query: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let section = self.snippet_catalog_section;
        let (icon, message, action_label) = if has_query {
            (
                IconName::Search,
                crate::locale::text("没有匹配项。", "No matching snippets."),
                crate::locale::text("清除搜索", "Clear search"),
            )
        } else {
            match section {
                SnippetCatalogSection::Common => (
                    IconName::Star,
                    crate::locale::text("常用片段会显示在这里。", "Common snippets appear here."),
                    crate::locale::text("浏览命令库", "Browse library"),
                ),
                SnippetCatalogSection::Mine => (
                    IconName::Terminal,
                    crate::locale::text("还没有自己的片段。", "You do not have any snippets yet."),
                    crate::locale::text("新建片段", "Create snippet"),
                ),
                SnippetCatalogSection::Library => (
                    IconName::Terminal,
                    crate::locale::text(
                        "命令库中没有匹配项。",
                        "No snippets in the library match.",
                    ),
                    crate::locale::text("返回常用", "Back to Common"),
                ),
            }
        };
        let action = if has_query {
            Button::new("snippet-empty-clear-query")
                .compact()
                .secondary()
                .label(action_label)
                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                    view.set_snippet_query(String::new(), window, cx);
                }))
                .into_any_element()
        } else if section == SnippetCatalogSection::Mine {
            Button::new("snippet-empty-create")
                .compact()
                .secondary()
                .label(action_label)
                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                    view.new_snippet(window, cx);
                }))
                .into_any_element()
        } else {
            let destination = if section == SnippetCatalogSection::Common {
                SnippetCatalogSection::Library
            } else {
                SnippetCatalogSection::Common
            };
            Button::new("snippet-empty-change-section")
                .compact()
                .secondary()
                .label(action_label)
                .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                    view.select_snippet_catalog_section(destination, window, cx);
                }))
                .into_any_element()
        };

        crate::ui_surface::panel_empty_state(theme, icon, message, None)
            .id("snippet-catalog-empty")
            .child(action)
            .into_any_element()
    }

    /// Return the name of the single target, indicate whether it is already bound to a terminal, and provide detailed information in the tooltip. Remove the unnecessary subtitle “Currently filled with target information”.
    ///
    /// @author kongweiguang
    fn snippet_current_target_labels(
        &self,
    ) -> (gpui_kit::SharedString, bool, gpui_kit::SharedString) {
        if let Some(label) = self.session_target_label() {
            let name = crate::locale::text(label.to_owned(), label.to_owned());
            return (name.clone(), true, name);
        }
        let Some(info) = self.session_info.as_ref() else {
            return (
                crate::locale::text("未选择终端", "No terminal selected"),
                false,
                crate::locale::text(
                    "选择分屏后可填入或运行片段",
                    "Choose a pane to fill or run snippets",
                ),
            );
        };
        let (target_zh, target_en) = match &info.target {
            kerminal_core::model::sessions::SessionTarget::Local(_) => {
                ("本地终端", "Local terminal")
            }
            kerminal_core::model::sessions::SessionTarget::Ssh(_) => ("SSH 终端", "SSH terminal"),
            kerminal_core::model::sessions::SessionTarget::Telnet(_) => {
                ("Telnet 终端", "Telnet terminal")
            }
            kerminal_core::model::sessions::SessionTarget::Serial(_) => {
                ("串口终端", "Serial terminal")
            }
            kerminal_core::model::sessions::SessionTarget::Container(_) => {
                ("容器终端", "Container terminal")
            }
        };
        let session_id = info.session_id.as_str();
        let short_id = session_id
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        let bound = self.ui_session_binding.is_some();
        let label = crate::locale::text(
            format!("{target_zh} · {short_id}"),
            format!("{target_en} · {short_id}"),
        );
        let tooltip = if bound {
            label.clone()
        } else {
            crate::locale::text(
                format!("{target_zh} · {short_id}（未绑定分屏）"),
                format!("{target_en} · {short_id} (pane not bound)"),
            )
        };
        (label, bound, tooltip)
    }
}

/// For pages that are in the “old pages” status, it’s important to clearly indicate the last category and search terms under which those pages were successfully categorized. This helps users avoid mistakenly assuming these pages as new results.
///
/// @author kongweiguang
fn snippet_filter_description(
    section: SnippetCatalogSection,
    query: &str,
) -> gpui_kit::SharedString {
    let (section_zh, section_en) = match section {
        SnippetCatalogSection::Common => ("常用", "Common"),
        SnippetCatalogSection::Mine => ("我的", "Mine"),
        SnippetCatalogSection::Library => ("命令库", "Library"),
    };
    if query.trim().is_empty() {
        crate::locale::text(section_zh, section_en)
    } else {
        let query = query.trim();
        crate::locale::text(
            format!("{section_zh} · 搜索“{query}”"),
            format!("{section_en} · search “{query}”"),
        )
    }
}

/// Custom categories are displayed first, at the end of the line. If there are no custom categories
/// under the “My” tab, then the field is left empty. This prevents the “My” section from occupying
/// too much space on the screen. The tooltip always provides detailed information about the
/// category, its source, scope, platform, and shell details.
///
/// @author kongweiguang
fn row_metadata(
    origin: SnippetCatalogOrigin,
    category: &str,
    scope: SnippetScope,
    platforms: &[String],
    shells: &[String],
    active_section: SnippetCatalogSection,
) -> (gpui_kit::SharedString, gpui_kit::SharedString) {
    let (source_zh, source_en) = match origin {
        SnippetCatalogOrigin::User => ("我的", "Mine"),
        SnippetCatalogOrigin::Builtin => ("内置", "Built-in"),
    };
    let (scope_zh, scope_en) = match scope {
        SnippetScope::Any => ("通用", "Any"),
        SnippetScope::Local => ("本地", "Local"),
        SnippetScope::Ssh => ("SSH", "SSH"),
    };
    let platforms_zh = if platforms.is_empty() {
        "不限".to_owned()
    } else {
        platforms.join("、")
    };
    let platforms_en = if platforms.is_empty() {
        "Any".to_owned()
    } else {
        platforms.join(", ")
    };
    let shells_zh = if shells.is_empty() {
        "不限".to_owned()
    } else {
        shells.join("、")
    };
    let shells_en = if shells.is_empty() {
        "Any".to_owned()
    } else {
        shells.join(", ")
    };
    let trimmed_category = category.trim();
    let has_custom_category = !trimmed_category.is_empty() && trimmed_category != "custom";
    let (badge_zh, badge_en) = if has_custom_category {
        (trimmed_category.to_owned(), trimmed_category.to_owned())
    } else {
        match origin {
            SnippetCatalogOrigin::User if active_section == SnippetCatalogSection::Mine => {
                (String::new(), String::new())
            }
            SnippetCatalogOrigin::User => ("我的".to_owned(), "Mine".to_owned()),
            SnippetCatalogOrigin::Builtin => {
                (trimmed_category.to_owned(), trimmed_category.to_owned())
            }
        }
    };
    let (detail_category_zh, detail_category_en) = if has_custom_category {
        (trimmed_category.to_owned(), trimmed_category.to_owned())
    } else if origin == SnippetCatalogOrigin::User {
        ("未分类".to_owned(), "Uncategorized".to_owned())
    } else {
        (trimmed_category.to_owned(), trimmed_category.to_owned())
    };
    (
        crate::locale::text(badge_zh, badge_en),
        crate::locale::text(
            format!(
                "分类：{detail_category_zh} · 来源：{source_zh} · 范围：{scope_zh} · 平台：{platforms_zh} · Shell：{shells_zh}"
            ),
            format!(
                "Category: {detail_category_en} · Source: {source_en} · Scope: {scope_en} · Platforms: {platforms_en} · Shells: {shells_en}"
            ),
        ),
    )
}

/// The button for confirming imports should follow the same rules as those related to the density control and semantic font sizes. It’s also important to maintain the focus and disabled state of the button, as per the design requirements of the Kit.
///
/// @author kongweiguang
fn snippet_import_button(
    id: &'static str,
    label: gpui_kit::SharedString,
    icon: Option<IconName>,
    theme: ThemeTokens,
) -> Button {
    Button::new(id)
        .compact()
        .h(theme.metrics.control_height)
        .rounded(theme.control_radius)
        .accessibility_label(label.clone())
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme.metrics.gap / 2.)
                .text_size(theme.text_sm)
                .when_some(icon, |row, icon| {
                    row.child(Icon::new(icon).size(theme.metrics.icon_size))
                })
                .child(label),
        )
}

/// The source prefix is used to uniquely identify components. Users can share human-readable titles with built-in templates.
///
/// @author kongweiguang
fn origin_key(origin: SnippetCatalogOrigin) -> &'static str {
    match origin {
        SnippetCatalogOrigin::User => "user",
        SnippetCatalogOrigin::Builtin => "builtin",
    }
}

/// The classification index is only used for the local TabList keyboard navigation mechanism. The mapping between categories and their corresponding positions remains consistent with that in the UI layout.
///
/// @author kongweiguang
fn section_index(section: SnippetCatalogSection) -> usize {
    match section {
        SnippetCatalogSection::Common => 0,
        SnippetCatalogSection::Mine => 1,
        SnippetCatalogSection::Library => 2,
    }
}

/// The keyboard-based navigation targets are generated from three fixed sections, and do not depend on list items or pagination content.
///
/// @author kongweiguang
fn section_at(index: usize) -> SnippetCatalogSection {
    match index % 3 {
        0 => SnippetCatalogSection::Common,
        1 => SnippetCatalogSection::Mine,
        _ => SnippetCatalogSection::Library,
    }
}

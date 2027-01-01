//! The render in the right rail command history view is formatted for both display and focus, maintaining the `logs.rs` focus state machine and asynchronous lifecycle.
//!
//! @author kongweiguang

use std::{collections::HashMap, time::Instant};

use gpui_kit::{
    ClickEvent, Context, IntoElement, Render, SharedString, Window,
    assets::IconName,
    base::TestSupportExt as _,
    canvas,
    component::input::Input,
    component::{
        ActiveTheme as _, Disableable as _,
        button::{Button, ButtonVariants as _},
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::commands::CommandHistoryAvailability;
use kerminal_domain::{
    commands::{CommandHistoryEntry, CommandHistorySource},
    identity::HostId,
};

use super::super::history_query::{
    history_timestamp, page_window as logs_page_window, source_label,
};
use super::{
    HISTORY_LIMIT, HistoryFillStatus, HistoryGeometry, LogsPanelTab, LogsTarget, LogsView,
    history_fill_command_is_valid,
};
use crate::{theme::ThemeTokens, ui_button::icon_button};

impl Render for LogsView {
    /// The historical page now combines the target information and actions at the top of the card,
    /// freeing up space in the vertical list area. Regular feedback is displayed in a dedicated
    /// slot at the top, without affecting the height of the card. Errors, unavailable items, and
    /// unknown results are displayed within a bounded area inside the card, with links to retry or
    /// verify options provided, preventing unnecessary recalculations due to pagination issues.
    /// Only the first valid result after the target change has a slight transparency effect on the
    /// data list; the title and toolbar remain fully visible throughout.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        let panel_header = self.render_panel_header(theme, cx);
        if self.active_tab == LogsPanelTab::Recordings && self.recordings.service.is_some() {
            return div()
                .id("terminal-logs-view")
                .size_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .p(theme.metrics.panel_padding)
                .overflow_hidden()
                .child(panel_header)
                .child(self.render_recordings_tab(theme, window, cx));
        }

        let mono_font = cx.theme().mono_font_family.clone();
        let now = Instant::now();
        let reduce_motion = cx.reduce_motion();
        // Render as a pure function: When the motion effect is enabled, it is drawn with an opacity of 1.0 directly, skipping frame scheduling. The state is not rewritten during the rendering period.
        if self.active && !reduce_motion && self.data_entrance.is_running(now) {
            window.request_animation_frame();
        }
        let data_opacity = if reduce_motion {
            1.0
        } else {
            self.data_entrance.opacity(now)
        };
        let geometry = HistoryGeometry::from_metrics(theme.metrics);
        let target = self.target.clone();
        let selected_source = self.source;
        let source_options = source_options();
        let selected_source_label = source_options
            .iter()
            .find(|(source, _)| *source == selected_source)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| crate::locale::text("全部来源", "All sources"));
        let source_accessibility_label = crate::locale::text(
            format!("命令来源：{selected_source_label}"),
            format!("Command source: {selected_source_label}"),
        );
        let source_entity = cx.entity().clone();
        let source_filter = if let Some(active_source) = selected_source {
            let short_label = source_label(active_source);
            Button::new("logs-source-filter")
                .debug_selector(|| "rr-logs-source".into())
                .compact()
                .ghost()
                .tab_stop(true)
                .flex_shrink_0()
                .icon(IconName::ListFilter)
                .h(theme.metrics.control_height)
                .px(theme.metrics.gap)
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.accent.opacity(0.45))
                .bg(theme.surface_selected())
                .text_color(theme.selected_foreground)
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child(short_label),
                )
        } else {
            Button::new("logs-source-filter")
                .debug_selector(|| "rr-logs-source".into())
                .compact()
                .ghost()
                .tab_stop(true)
                .flex_shrink_0()
                .icon(IconName::ListFilter)
                .size(theme.metrics.control_height)
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.field_surface())
                .text_color(theme.muted)
        }
        .accessibility_label(source_accessibility_label.clone())
        .tooltip(source_accessibility_label)
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::dropdown_menu(menu, theme);
            for (source, label) in &source_options {
                let source = *source;
                let selected = source == selected_source;
                let label = label.clone();
                let entity = source_entity.clone();
                menu = menu.item(PopupMenuItem::new(label).checked(selected).on_click(
                    move |_, _, app| {
                        entity.update(app, |view, cx| view.set_source(source, cx));
                    },
                ));
            }
            menu
        })
        .offset(crate::features::commands::ui_helpers::POPUP_OFFSET_Y);

        let available = matches!(
            self.commands.history_availability(),
            CommandHistoryAvailability::Available
        );
        let loading = self.loading;
        let clearing = self.clear_target_in_flight.is_some();
        let filling_entry = self
            .fill_operation
            .as_ref()
            .map(|operation| operation.entry_id.clone());
        let fill_blocked = !self.active
            || loading
            || clearing
            || self.target.is_none()
            || self.terminal_fill_service.is_none()
            || self.fill_operation.is_some()
            || self.fill_feedback.unknown_target.is_some();
        let (confirmed_fill_status, fill_problem) = match self.fill_feedback.status.as_ref() {
            Some(HistoryFillStatus::Confirmed(message)) => (Some(message.clone()), None),
            Some(HistoryFillStatus::Problem(message)) => (None, Some(message.clone())),
            None => (None, None),
        };
        let status = self.status.clone();
        let copied_entry_id = self.copied_entry_id.clone();
        let unknown_target = self.fill_feedback.unknown_target.clone();
        let history_snapshot_is_current = self.history_snapshot_is_current();
        let visible_entries = self.displayed_entries();
        let visible_entry_count = visible_entries.len();
        let (current_page, start, end) =
            logs_page_window(self.page, visible_entry_count, self.page_size);
        let page_count = visible_entry_count.div_ceil(self.page_size).max(1);
        let view = cx.entity().downgrade();
        let card_measurement = canvas(
            move |bounds, _, cx| {
                let Some(entity) = view.upgrade() else {
                    return;
                };
                let height = f32::from(bounds.size.height);
                let state = entity.read(cx);
                if state.page_size
                    == history_page_size(height, state.displayed_entries().len(), geometry)
                {
                    return;
                }
                // Postpone updates to avoid reentrancy during the layout phase; maintain the page number to prevent the capacity from increasing after page flipping, and then jumping back to the previous page.
                cx.defer(move |cx| {
                    entity.update(cx, |state, cx| {
                        let page_size =
                            history_page_size(height, state.displayed_entries().len(), geometry);
                        if state.page_size != page_size {
                            state.page_size = page_size;
                            state.page = logs_page_window(
                                state.page,
                                state.displayed_entries().len(),
                                page_size,
                            )
                            .0;
                            cx.notify();
                        }
                    });
                });
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0();

        let page_row_count = end.saturating_sub(start);
        let row_entity = cx.entity().clone();
        let rows = visible_entries[start..end]
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let entry_id = entry.id.clone();
                let copy_entry_id = entry_id.clone();
                let fill_entry_id = entry_id.clone();
                let save_entry_id = entry_id.clone();
                let delete_entry_id = entry_id.clone();
                let copy_selector = format!("rr-logs-copy-{entry_id}");
                let fill_selector = format!("rr-logs-fill-{entry_id}");
                let row_selector = format!("rr-logs-row-{entry_id}");
                let command = entry.command.clone();
                let command_tooltip = command.clone();
                let valid_fill_command = history_fill_command_is_valid(&command);
                let is_copied = copied_entry_id.as_deref() == Some(entry_id.as_str());
                let fill_label =
                    crate::locale::text("填入终端，不执行", "Fill terminal without executing");
                let fill_tooltip = if valid_fill_command {
                    fill_label.clone()
                } else {
                    crate::locale::text(
                        "仅支持填入单行命令；多行内容可复制",
                        "Only single-line commands can be filled; copy multiline content instead",
                    )
                };
                let copy_label = if is_copied {
                    crate::locale::text("已复制命令", "Command copied")
                } else {
                    crate::locale::text("复制命令", "Copy command")
                };
                let (metadata_text, metadata_tooltip) =
                    format_history_metadata(entry, target.as_ref(), &self.host_display_names);
                let menu_entity = row_entity.clone();
                let more_menu = icon_button(
                    format!("logs-history-more-{entry_id}"),
                    IconName::Ellipsis,
                    crate::locale::text("更多历史操作", "More history actions"),
                )
                .tooltip(crate::locale::text("更多操作", "More actions"))
                .dropdown_menu(move |menu, _, _| {
                    let entity_save = menu_entity.clone();
                    let entity_delete = menu_entity.clone();
                    let save_id = save_entry_id.clone();
                    let delete_id = delete_entry_id.clone();
                    crate::ui_popup::dropdown_menu(menu, theme)
                        .item(
                            PopupMenuItem::new(crate::locale::text(
                                "保存为片段…",
                                "Save as snippet…",
                            ))
                            .icon(IconName::Bookmark)
                            .on_click(move |_, _, app| {
                                entity_save.update(app, |view, cx| {
                                    view.save_entry_as_snippet(&save_id, cx);
                                });
                            }),
                        )
                        .item(PopupMenuItem::separator())
                        .item(
                            PopupMenuItem::new(crate::locale::text(
                                "删除历史记录",
                                "Delete history entry",
                            ))
                            .danger()
                            .icon(IconName::Trash)
                            .disabled(loading || clearing)
                            .on_click(move |_, _, app| {
                                entity_delete.update(app, |view, cx| {
                                    view.delete_entry(&delete_id, cx);
                                });
                            }),
                        )
                });

                let mut copy_button = icon_button(
                    format!("logs-history-copy-{entry_id}"),
                    if is_copied {
                        IconName::Check
                    } else {
                        IconName::Copy
                    },
                    copy_label.clone(),
                )
                .debug_selector(move || copy_selector)
                .tooltip(copy_label)
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    view.copy_entry(&copy_entry_id, cx);
                }));
                if is_copied {
                    copy_button = copy_button.text_color(theme.success);
                }

                div()
                    .id(format!("logs-history-row-{entry_id}"))
                    .debug_selector(move || row_selector)
                    .w_full()
                    .h(geometry.row_height)
                    .flex_shrink_0()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.panel_padding / 2.)
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .when(index + 1 < page_row_count, |row| {
                        row.border_b_1().border_color(theme.border)
                    })
                    .hover(|style| style.bg(theme.surface_hover()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap / 4.)
                            .child(
                                div()
                                    .id(format!("logs-history-command-{entry_id}"))
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(theme.text_sm)
                                    .line_height(theme.text_sm * (20. / 14.))
                                    .font_family(mono_font.clone())
                                    .text_color(theme.foreground)
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(command_tooltip.clone()).build(window, cx)
                                    })
                                    .child(command),
                            )
                            .child(
                                div()
                                    .id(format!("logs-history-metadata-{entry_id}"))
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(theme.text_xs)
                                    .line_height(theme.text_xs * 1.5)
                                    .text_color(theme.muted)
                                    .aria_label(metadata_tooltip.clone())
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(metadata_tooltip.clone()).build(window, cx)
                                    })
                                    .child(metadata_text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                icon_button(
                                    format!("logs-history-fill-{entry_id}"),
                                    IconName::Send,
                                    fill_label,
                                )
                                .debug_selector(move || fill_selector)
                                .tooltip(fill_tooltip)
                                .loading(filling_entry.as_deref() == Some(entry_id.as_str()))
                                .disabled(fill_blocked || !valid_fill_command)
                                .on_click(cx.listener(
                                    move |view, _: &ClickEvent, window, cx| {
                                        view.fill_entry(&fill_entry_id, window, cx);
                                    },
                                )),
                            )
                            .child(copy_button)
                            .child(more_menu),
                    )
            });

        let unbound = self.target.is_none();
        let error = self.error.clone();
        let has_active_filters = self.has_active_filters();
        let count_label =
            history_count_label(history_snapshot_is_current, start, end, visible_entry_count);
        let count_aria_label =
            history_count_aria_label(history_snapshot_is_current, start, end, visible_entry_count);
        let clear_enabled = self.target.is_some()
            && !visible_entries.is_empty()
            && available
            && !loading
            && !clearing;
        // Only the successfully filtered snapshots can prove that the list is empty. The same snapshot will be used for filtering and refreshing. Snapshots that have not been loaded or are in an unknown state cannot be displayed as empty.
        let show_empty_state = visible_entries.is_empty()
            && error.is_none()
            && !unbound
            && history_snapshot_is_current;
        let show_empty_error = visible_entries.is_empty() && error.is_some();
        let inline_error = (!visible_entries.is_empty())
            .then(|| error.clone())
            .flatten();
        let unavailable = match self.commands.history_availability() {
            CommandHistoryAvailability::Available => None,
            CommandHistoryAvailability::Unavailable { reason } => {
                Some(super::super::render::history_unavailable_message(reason))
            }
        };

        let empty_state_content = if has_active_filters {
            div()
                .debug_selector(|| "rr-logs-empty".into())
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::Search,
                        crate::locale::text("无匹配命令历史", "No matching commands"),
                        None,
                    )
                    .child(
                        Button::new("logs-clear-filters")
                            .debug_selector(|| "rr-logs-clear-filters".into())
                            .compact()
                            .outline()
                            .label(crate::locale::text("清除筛选", "Clear filters"))
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.clear_filters(window, cx);
                            })),
                    ),
                )
        } else {
            div()
                .debug_selector(|| "rr-logs-empty".into())
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .child(crate::ui_surface::panel_empty_state(
                    theme,
                    IconName::Clock,
                    crate::locale::text("暂无命令历史", "No command history"),
                    None,
                ))
        };

        let refresh_label = if loading {
            crate::locale::text("正在加载命令历史", "Loading command history")
        } else {
            crate::locale::text("刷新命令历史", "Refresh command history")
        };
        let target_label = target
            .as_ref()
            .map(LogsTarget::label)
            .unwrap_or_else(|| crate::locale::text("当前终端", "Current terminal"));
        let target_detail = target
            .as_ref()
            .map(|target| target.detail().to_owned())
            .unwrap_or_else(|| {
                crate::locale::text("未聚焦终端", "No focused terminal").to_string()
            });
        let target_detail_tooltip = target_detail.clone();

        let card_header_left = if let Some(status_text) = status {
            let status_tooltip = status_text.clone();
            div()
                .id("logs-action-status")
                .debug_selector(|| "rr-logs-action-status".into())
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .tooltip(move |window, cx| Tooltip::new(status_tooltip.clone()).build(window, cx))
                .child(status_text)
                .into_any_element()
        } else if let Some(fill_text) = confirmed_fill_status {
            let fill_tooltip = fill_text.clone();
            div()
                .id("logs-fill-status")
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .tooltip(move |window, cx| Tooltip::new(fill_tooltip.clone()).build(window, cx))
                .child(fill_text)
                .into_any_element()
        } else {
            div()
                .id("logs-history-target")
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .gap(theme.metrics.gap / 2.)
                .child(
                    div()
                        .flex_shrink_0()
                        .px(theme.metrics.gap / 2.)
                        .rounded(theme.radius_sm)
                        .bg(theme.secondary)
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .child(target_label),
                )
                .child(
                    div()
                        .id("logs-history-target-detail")
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .font_family(mono_font.clone())
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .tooltip(move |window, cx| {
                            Tooltip::new(target_detail_tooltip.clone()).build(window, cx)
                        })
                        .child(target_detail),
                )
                .into_any_element()
        };

        let mut query_input = Input::new(&self.query).prefix(IconName::Search);
        if !self.query_value.is_empty() {
            query_input = query_input.suffix(
                icon_button(
                    "logs-clear-search",
                    IconName::X,
                    crate::locale::text("清空命令搜索", "Clear command search"),
                )
                .tooltip(crate::locale::text("清空命令搜索", "Clear command search"))
                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                    view.clear_search(window, cx);
                })),
            );
        }
        let query_input = gpui_kit::Styled::h(
            query_input.flex_1().min_w(px(0.)),
            theme.metrics.control_height,
        )
        .bg(theme.field_surface())
        .border_color(theme.border)
        .text_color(theme.foreground)
        .text_size(theme.text_sm);

        div()
            .id("terminal-logs-view")
            .size_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .overflow_hidden()
            .child(panel_header)
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(query_input)
                    .child(source_filter),
            )
            .child(
                div()
                    .id("logs-history-card")
                    .debug_selector(|| "rr-logs-card".into())
                    .w_full()
                    .flex_1()
                    .min_h(px(0.))
                    .relative()
                    .flex()
                    .flex_col()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.content_surface())
                    .overflow_hidden()
                    .child(card_measurement)
                    .child(
                        div()
                            .id("logs-history-card-header")
                            .w_full()
                            .h(geometry.header_height)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme.metrics.gap)
                            .px(theme.metrics.panel_padding)
                            .border_b_1()
                            .border_color(theme.border)
                            .child(card_header_left)
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(theme.metrics.gap / 2.)
                                    .child(
                                        div()
                                            .id("logs-history-count")
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(count_label)
                                            // Nodes that only have an id and ariaLabel attribute will not be included
                                            // in the AccessKit tree. GPUI requires a valid role to create nodes. Range
                                            // labels are non-interactive static text elements, which are mapped to UIA
                                            // Text, macOS StaticText, or AT-SPI Labels. According to AccessKit
                                            // standards, the text content of Label roles should be placed in the value
                                            // attribute. In Windows, accessible names are read-only values. If only
                                            // the label is specified, the node will have no name attribute. Therefore,
                                            // both the label and value attributes must be defined for a node to be
                                            // considered a valid node in AccessKit.
                                            .role(gpui_kit::Role::Label)
                                            .aria_label(count_aria_label.clone())
                                            .aria_value(count_aria_label)
                                            .test_support(),
                                    )
                                    .child(
                                        icon_button(
                                            "logs-refresh",
                                            IconName::RefreshCw,
                                            refresh_label.clone(),
                                        )
                                        .debug_selector(|| {
                                            if loading {
                                                "rr-logs-refresh-loading".into()
                                            } else {
                                                "rr-logs-refresh-idle".into()
                                            }
                                        })
                                        .loading(loading)
                                        .tooltip(refresh_label)
                                        .disabled(unbound || !available || loading || clearing)
                                        .on_click(
                                            cx.listener(|view, _: &ClickEvent, _, cx| {
                                                // Explicit refresh is a new user action: the previous operation prompt
                                                // will immediately disappear, and it cannot wait until the read-back is
                                                // successful before disappearing, temporarily pretending to be the current
                                                // state.
                                                view.fill_feedback.begin_interaction();
                                                view.status = None;
                                                view.copied_entry_id = None;
                                                view.reload_history(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        icon_button(
                                            "logs-clear",
                                            IconName::Trash,
                                            crate::locale::text(
                                                "清空命令历史",
                                                "Clear command history",
                                            ),
                                        )
                                        .debug_selector(|| {
                                            if clear_enabled {
                                                "rr-logs-clear-enabled".into()
                                            } else {
                                                "rr-logs-clear-disabled".into()
                                            }
                                        })
                                        .text_color(theme.error)
                                        .tooltip(crate::locale::text(
                                            "清空命令历史",
                                            "Clear command history",
                                        ))
                                        .disabled(!clear_enabled)
                                        .on_click(
                                            cx.listener(|view, _: &ClickEvent, window, cx| {
                                                view.request_clear_history_confirmation(window, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .when_some(unknown_target, |card, target| {
                        let detail = target.detail().to_owned();
                        card.child(
                            div()
                                .id("logs-fill-unknown")
                                .w_full()
                                .flex_shrink_0()
                                .px(theme.metrics.panel_padding)
                                .py(theme.metrics.gap)
                                .border_b_1()
                                .border_color(theme.border)
                                .flex()
                                .flex_col()
                                .gap(theme.metrics.gap / 2.)
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .child(crate::locale::text(
                                    format!("填入结果未知，请检查原终端：{detail}"),
                                    format!(
                                        "Fill result unknown; check the original terminal: {detail}"
                                    ),
                                ))
                                .child(
                                    Button::new("logs-fill-reviewed")
                                        .compact()
                                        .outline()
                                        .label(crate::locale::text(
                                            "已检查原终端，允许再次填入",
                                            "Original terminal checked; allow another fill",
                                        ))
                                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                            view.fill_feedback.unknown_target = None;
                                            view.fill_feedback.status =
                                                Some(HistoryFillStatus::Confirmed(
                                                    crate::locale::text(
                                                        "已核对原终端",
                                                        "Original terminal checked",
                                                    )
                                                    .to_string(),
                                                ));
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(fill_problem, |card, problem| {
                        card.child(
                            div()
                                .id("logs-fill-status")
                                .w_full()
                                .flex_shrink_0()
                                .px(theme.metrics.panel_padding)
                                .py(theme.metrics.gap)
                                .border_b_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(theme.metrics.gap)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(theme.text_xs)
                                        .text_color(theme.error)
                                        .child(problem),
                                )
                                .child(
                                    icon_button(
                                        "logs-fill-problem-dismiss",
                                        IconName::X,
                                        crate::locale::text("关闭提示", "Dismiss"),
                                    )
                                    .on_click(cx.listener(
                                        |view, _: &ClickEvent, _, cx| {
                                            view.dismiss_fill_problem(cx);
                                        },
                                    )),
                                ),
                        )
                    })
                    .when_some(inline_error, |card, error_message| {
                        card.child(
                            div()
                                .id("logs-history-error")
                                .w_full()
                                .flex_shrink_0()
                                .px(theme.metrics.panel_padding)
                                .py(theme.metrics.gap)
                                .border_b_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(theme.metrics.gap)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(theme.text_xs)
                                        .text_color(theme.error)
                                        .child(error_message),
                                )
                                .child(
                                    Button::new("logs-history-inline-retry")
                                        .compact()
                                        .ghost()
                                        .label(crate::locale::text("重试", "Retry"))
                                        .disabled(loading || clearing || unbound || !available)
                                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                            view.reload_history(cx);
                                        })),
                                ),
                        )
                    })
                    .when_some(unavailable, |card, message| {
                        card.child(
                            div()
                                .id("logs-history-unavailable")
                                .w_full()
                                .flex_shrink_0()
                                .px(theme.metrics.panel_padding)
                                .py(theme.metrics.gap)
                                .border_b_1()
                                .border_color(theme.border)
                                .text_color(theme.error)
                                .text_size(theme.text_xs)
                                .child(message),
                        )
                    })
                    .child(
                        div()
                            .id("logs-history-list")
                            .debug_selector(|| "rr-logs-list".into())
                            .w_full()
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .when(data_opacity < 1.0, |list| list.opacity(data_opacity))
                            .children(rows)
                            .when(show_empty_state, move |list| {
                                list.child(empty_state_content)
                            })
                            .when(show_empty_error, |list| {
                                let error_message = error.clone().unwrap_or_default();
                                list.child(
                                    div()
                                        .id("logs-history-error")
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .child(
                                            crate::ui_surface::panel_empty_state(
                                                theme,
                                                IconName::CircleAlert,
                                                crate::locale::text(
                                                    "命令历史加载失败",
                                                    "Failed to load command history",
                                                ),
                                                Some(error_message.into()),
                                            )
                                            .child(
                                                Button::new("logs-history-retry")
                                                    .compact()
                                                    .outline()
                                                    .label(crate::locale::text("重试", "Retry"))
                                                    .disabled(
                                                        loading
                                                            || clearing
                                                            || unbound
                                                            || !available,
                                                    )
                                                    .on_click(cx.listener(
                                                        |view, _: &ClickEvent, _, cx| {
                                                            view.reload_history(cx);
                                                        },
                                                    )),
                                            ),
                                        ),
                                )
                            })
                            .when(unbound, |list| {
                                list.child(crate::ui_surface::panel_empty_state(
                                    theme,
                                    IconName::Terminal,
                                    crate::locale::text("未聚焦终端", "No focused terminal"),
                                    Some(crate::locale::text(
                                        "聚焦一个终端后查看该终端的命令历史",
                                        "Focus a terminal to view its command history",
                                    )),
                                ))
                            }),
                    )
                    .when(
                        pagination_visible(visible_entry_count, self.page_size),
                        |card| {
                            card.child(
                                div()
                                    .id("logs-history-pagination")
                                    .debug_selector(|| "rr-logs-pagination".into())
                                    .w_full()
                                    .h(geometry.pagination_height)
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(theme.metrics.gap / 2.)
                                    .px(theme.metrics.gap)
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .text_color(theme.muted)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme.metrics.gap / 2.)
                                            .child(
                                                icon_button(
                                                    "logs-page-previous",
                                                    IconName::ChevronLeft,
                                                    crate::locale::text(
                                                        "上一页命令历史",
                                                        "Previous history page",
                                                    ),
                                                )
                                                .debug_selector(|| "rr-logs-previous".into())
                                                .disabled(current_page <= 1)
                                                .on_click(cx.listener(
                                                    |view, _: &ClickEvent, _, cx| {
                                                        view.set_page(
                                                            view.page.saturating_sub(1).max(1),
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .child(
                                                div()
                                                    .debug_selector(|| "rr-logs-page-label".into())
                                                    .min_w(theme.metrics.control_height * 2.)
                                                    .h(theme.metrics.control_height)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_center()
                                                    .text_size(theme.text_xs)
                                                    .child(format!(
                                                        "{current_page} / {page_count}"
                                                    )),
                                            )
                                            .child(
                                                icon_button(
                                                    "logs-page-next",
                                                    IconName::ChevronRight,
                                                    crate::locale::text(
                                                        "下一页命令历史",
                                                        "Next history page",
                                                    ),
                                                )
                                                .debug_selector(|| "rr-logs-next".into())
                                                .disabled(current_page >= page_count)
                                                .on_click(cx.listener(
                                                    |view, _: &ClickEvent, _, cx| {
                                                        view.set_page(
                                                            view.page.saturating_add(1),
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            ),
                                    ),
                            )
                        },
                    ),
            )
    }
}

/// The source menu covers five categories of historical sources. Those that haven’t been filtered out are retained as explicit defaults.
///
/// @author kongweiguang
pub(super) fn source_options() -> [(Option<CommandHistorySource>, SharedString); 6] {
    [
        (None, crate::locale::text("全部来源", "All sources")),
        (
            Some(CommandHistorySource::User),
            crate::locale::text("用户输入", "User input"),
        ),
        (
            Some(CommandHistorySource::Broadcast),
            crate::locale::text("批量发送", "Broadcast"),
        ),
        (
            Some(CommandHistorySource::Snippet),
            crate::locale::text("片段", "Snippet"),
        ),
        (
            Some(CommandHistorySource::Workflow),
            crate::locale::text("工作流", "Workflow"),
        ),
        (
            Some(CommandHistorySource::Tool),
            crate::locale::text("工具", "Tool"),
        ),
    ]
}

/// The compact metadata for the assembly history entries is combined with detailed descriptions. Information from non-User sources is no longer duplicated, eliminating the need to concatenate directory structures or host details.
///
/// @author kongweiguang
pub(super) fn format_history_metadata(
    entry: &CommandHistoryEntry,
    target: Option<&LogsTarget>,
    host_display_names: &HashMap<HostId, SharedString>,
) -> (String, String) {
    let context = history_entry_context(entry, target, host_display_names);
    let context_detail = history_entry_context_detail(entry, target, host_display_names);
    let created_at = history_timestamp(&entry.created_at);
    if entry.source == CommandHistorySource::User {
        (
            format!("{created_at} · {context}"),
            format!("{created_at} · {context_detail}"),
        )
    } else {
        let source = source_label(entry.source);
        (
            format!("{created_at} · {context} · {source}"),
            format!("{created_at} · {context_detail} · {source}"),
        )
    }
}

/// Fallback session is displayed first; if it is missing, the host or session fallback is marked to avoid mistaking the opaque identifier for a path.
///
/// @author kongweiguang
pub(super) fn history_entry_context(
    entry: &CommandHistoryEntry,
    target: Option<&LogsTarget>,
    host_display_names: &HashMap<HostId, SharedString>,
) -> String {
    if let Some(cwd) = entry.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()) {
        return cwd.to_owned();
    }
    if let Some(host_id) = entry.remote_host_id.as_ref() {
        let name = host_display_names.get(host_id);
        return name.map_or_else(
            || {
                crate::locale::text(format!("主机 · {host_id}"), format!("Host · {host_id}"))
                    .to_string()
            },
            |name| {
                crate::locale::text(format!("主机 · {name}"), format!("Host · {name}")).to_string()
            },
        );
    }
    if let Some(session_id) = entry.session_id.as_ref() {
        return crate::locale::text(
            format!("会话 · {session_id}"),
            format!("Session · {session_id}"),
        )
        .to_string();
    }
    target.map_or_else(
        || crate::locale::text("未绑定上下文", "Unbound context").to_string(),
        |target| target.label().to_string(),
    )
}

/// When the name is visible, a floating/secondary text will be displayed to clearly indicate the HostId. This prevents duplicate entries when the hostname is not provided during the concatenation process.
///
/// @author kongweiguang
pub(super) fn history_entry_context_detail(
    entry: &CommandHistoryEntry,
    target: Option<&LogsTarget>,
    host_display_names: &HashMap<HostId, SharedString>,
) -> String {
    let context = history_entry_context(entry, target, host_display_names);
    let Some(host_id) = entry.remote_host_id.as_ref() else {
        return context;
    };
    let Some(name) = host_display_names.get(host_id) else {
        return context;
    };
    if entry
        .cwd
        .as_deref()
        .is_some_and(|cwd| !cwd.trim().is_empty())
    {
        crate::locale::text(
            format!("{context} · 主机 {name} · ID {host_id}"),
            format!("{context} · Host {name} · ID {host_id}"),
        )
        .to_string()
    } else {
        format!("{context} · ID {host_id}")
    }
}

/// The pagination control is only displayed when there is a next page available. This prevents empty lists or lists that occupy all space in the narrow panel.
///
/// @author kongweiguang
pub(super) fn pagination_visible(entry_count: usize, page_size: usize) -> bool {
    entry_count > page_size
}

/// The capacity depends on the actual height of the card. Spare space for the bottom bar is only
/// needed when pagination is required, to avoid fixing high panels within the eight-character
/// limit. The capacity is determined by sharing the same density and rem geometry with the main
/// rendering. In cases where the window size is very small, at least one extra line is reserved,
/// with any excess content being handled by the list layout.
///
/// @author kongweiguang
pub(super) fn history_page_size(
    card_height: f32,
    total: usize,
    geometry: HistoryGeometry,
) -> usize {
    let available = (card_height - 2. - geometry.header_height.as_f32()).max(0.);
    let without_footer = (available / geometry.row_height.as_f32()).floor() as usize;
    let available = if total > without_footer {
        (available - geometry.pagination_height.as_f32()).max(0.)
    } else {
        available
    };
    ((available / geometry.row_height.as_f32()).floor() as usize).clamp(1, HISTORY_LIMIT)
}

/// The confirmed range will only be displayed if the successful results still match the current
/// target/query/source. Otherwise, a neutral placeholder will be used. The original count will
/// continue to be used for filtering updates. New filters or new targets cannot use the old
/// quantities as current results.
///
/// @author kongweiguang
pub(super) fn history_count_label(trusted: bool, start: usize, end: usize, total: usize) -> String {
    if trusted {
        history_range_label(start, end, total)
    } else {
        "— / —".to_owned()
    }
}

/// The placeholder for counting is only suitable for visual representation. Screen readers cannot
/// determine whether it represents an "unconfirmed" or "empty history" state based on this
/// placeholder. For unknown states, use clear localized names instead; if the data is still
/// considered reliable, continue using the actual range to avoid adding another layer of semantics.
///
/// @author kongweiguang
pub(super) fn history_count_aria_label(
    trusted: bool,
    start: usize,
    end: usize,
    total: usize,
) -> SharedString {
    if trusted {
        history_range_label(start, end, total).into()
    } else {
        crate::locale::text(
            "命令历史数量尚未确认",
            "Command history count not yet confirmed",
        )
    }
}

/// The list cards continue to use the same inner-page format as used in the main page. When an empty list is successfully retrieved, `0 / 0` will be displayed.
///
/// @author kongweiguang
pub(super) fn history_range_label(start: usize, end: usize, total: usize) -> String {
    if total == 0 || start >= end {
        return "0 / 0".to_owned();
    }

    format!("{}-{} / {total}", start.saturating_add(1), end.min(total))
}

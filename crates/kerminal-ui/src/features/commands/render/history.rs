//! Command history search, backfilling, deletion, and range cleaning interfaces.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement, Window,
    assets::IconName,
    component::input::Input,
    component::{
        ActiveTheme as _, Disableable,
        button::{Button, ButtonVariants},
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::commands::{CommandHistoryAvailability, CommandHistoryUnavailableReason};

use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;

use super::super::history_query::history_workspace_metadata;
use super::super::{CommandsSection, CommandsView};

impl CommandsView {
    /// Open the new segment form from the command history on the right rail, fill in the commands in advance, and continue to use the existing draft protection settings for the gate.
    ///
    /// @author kongweiguang
    pub(crate) fn open_new_snippet_from_command(
        &mut self,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if command.trim().is_empty() {
            return;
        }
        self.select_section(CommandsSection::Snippets, cx);
        self.request_new_snippet(Some(command), window, cx);
    }

    /// Historical searches are explicitly limited to the current session. Search results that are
    /// easily identifiable are represented by icons. Other cleanup operations still indicate the
    /// scope and require confirmation. When searching, the original slot is retained, and duplicate
    /// submissions are prevented. If the search fails, it can be retried. Clicking on records only
    /// restores the draft version of the data.
    ///
    /// @author kongweiguang
    pub(super) fn render_history(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let all_history = self.session_id.is_none();
        let history_available = self.commands.history_availability();
        let unavailable_message = match history_available {
            CommandHistoryAvailability::Available => None,
            CommandHistoryAvailability::Unavailable { reason } => {
                Some(history_unavailable_message(reason))
            }
        };
        let available = unavailable_message.is_none();
        let history_busy = self.loading || self.history_read.is_busy();
        let row_count = self.history.len();
        let rows = self.history.iter().enumerate().map(|(index, entry)| {
            let entry_id = entry.id.clone();
            let command = entry.command.clone();
            let display_command = entry.command.clone();
            let metadata = history_workspace_metadata(entry);
            let delete_id = entry.id.clone();
            div()
                .id(format!("command-history-row-{entry_id}"))
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .when(index + 1 < row_count, |row| {
                    row.border_b_1().border_color(theme.border)
                })
                .hover(|style| style.bg(theme.surface_hover()))
                .cursor_pointer()
                .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                    view.use_history_command(command.clone(), window, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap / 2.)
                        .child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .truncate()
                                .font_family(mono_font.clone())
                                .text_size(theme.text_sm)
                                .text_color(theme.foreground)
                                .child(display_command),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(metadata),
                        ),
                )
                .child(
                    Button::new(format!("command-history-delete-{delete_id}"))
                        .compact()
                        .ghost()
                        .text_color(theme.error)
                        .label(crate::locale::text("删除", "Delete"))
                        .disabled(!available || history_busy)
                        .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            if view.loading || view.history_read.is_busy() {
                                return;
                            }
                            view.delete_history_entry(entry_id.clone(), cx);
                        })),
                )
        });
        let search_input = gpui_kit::Styled::h(
            Input::new(&self.history_query).flex_1().min_w(px(0.)),
            theme.metrics.control_height,
        )
        .bg(theme.field_surface())
        .border_color(theme.border)
        .text_color(theme.foreground)
        .text_size(theme.text_sm);
        let mut content = div()
            .id("command-history-view")
            .size_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .flex()
                    .when(self.compact_layout, |row| row.flex_wrap())
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(search_input)
                    .child(
                        icon_button(
                            "command-history-search",
                            IconName::Search,
                            crate::locale::text("搜索命令历史", "Search command history"),
                        )
                        .tooltip(crate::locale::text(
                            "搜索命令历史",
                            "Search command history",
                        ))
                        .loading(history_busy)
                        .disabled(!available || history_busy)
                        .on_click(cx.listener(
                            |view, _: &ClickEvent, _, cx| {
                                view.search_history(cx);
                            },
                        )),
                    )
                    .child(
                        Button::new("command-history-clear")
                            .compact()
                            .label(crate::locale::text(
                                if all_history {
                                    "清空全部"
                                } else {
                                    "清空本会话"
                                },
                                if all_history {
                                    "Clear all"
                                } else {
                                    "Clear this session"
                                },
                            ))
                            .disabled(!available || self.history.is_empty() || history_busy)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.confirm_clear_history = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("command-history-list")
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.content_surface())
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows)
                    .when(
                        self.history.is_empty() && !history_busy && available,
                        |list| {
                            list.child(crate::ui_surface::panel_empty_state(
                                theme,
                                IconName::Clock,
                                crate::locale::text(
                                    "没有符合条件的命令历史",
                                    "No matching command history",
                                ),
                                None,
                            ))
                        },
                    ),
            );

        if let Some(message) = unavailable_message {
            content = content.child(
                div()
                    .id("command-history-unavailable")
                    .w_full()
                    .p(theme.metrics.panel_padding)
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.content_surface())
                    .text_color(theme.error)
                    .text_size(theme.text_xs)
                    .child(message),
            );
        }

        if self.confirm_clear_history {
            let target = if all_history {
                crate::locale::text("全部命令历史", "all command history")
            } else {
                crate::locale::text("当前会话的命令历史", "this session's command history")
            };
            content = content.child(
                div()
                    .p(theme.metrics.panel_padding)
                    .flex()
                    .when(self.compact_layout, |row| row.flex_col().items_start())
                    .when(!self.compact_layout, |row| row.items_center())
                    .flex_wrap()
                    .gap(theme.metrics.gap)
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.content_surface())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_sm)
                            .text_color(theme.foreground)
                            .child(crate::locale::text(
                                format!("确认清理{target}？此操作无法撤销。"),
                                format!("Clear {target}? This action cannot be undone."),
                            )),
                    )
                    .child(
                        Button::new("command-history-clear-cancel")
                            .compact()
                            .label(crate::locale::text("取消", "Cancel"))
                            .disabled(history_busy)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.confirm_clear_history = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("command-history-clear-confirm")
                            .compact()
                            .danger()
                            .label(crate::locale::text("确认清理", "Confirm clear"))
                            .disabled(history_busy)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                if view.loading || view.history_read.is_busy() {
                                    return;
                                }
                                view.clear_history(cx);
                            })),
                    ),
            );
        }

        content
    }
}

/// Translate the stored failure information into actionable UI alerts. Do not display any damaged items as empty results.
///
/// @author kongweiguang
pub(in crate::features::commands) fn history_unavailable_message(
    reason: CommandHistoryUnavailableReason,
) -> String {
    match reason {
        CommandHistoryUnavailableReason::UnsupportedSchemaVersion(version) => {
            super::super::command_message(
                format!("命令历史使用不支持的数据库版本 {version}，已保留原文件并停用历史功能。"),
                format!(
                    "Command history uses unsupported database version {version}. The original file was preserved and history is disabled."
                ),
            )
        }
        CommandHistoryUnavailableReason::CorruptDatabase => super::super::command_message(
            "命令历史数据库损坏，应用已保留原文件并停用历史功能。",
            "Command history database is corrupt. The original file was preserved and history is disabled.",
        ),
        CommandHistoryUnavailableReason::StorageUnavailable => super::super::command_message(
            "无法访问命令历史存储，其他终端操作仍可继续。",
            "Command history storage is unavailable; terminal operations can continue.",
        ),
        CommandHistoryUnavailableReason::BackupFailed => super::super::command_message(
            "命令历史安全备份失败，未启动迁移或改写，历史功能已停用。",
            "The command history backup failed. Migration was not started and history is disabled.",
        ),
        CommandHistoryUnavailableReason::StorageLockUnavailable => super::super::command_message(
            "无法取得命令历史存储锁，历史功能已停用。",
            "Could not acquire the command history storage lock; history is disabled.",
        ),
    }
}

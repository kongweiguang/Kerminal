//! Expand the center header, status bubbles, and global search filter toolbar.
//!
//! The fixed-size slots at the page header are used to carry directory updates, additional
//! operations, and cancellations of activities. Changes in status do not affect the position of the
//! toolbar and list; the toolbar can be reused with `ThemeTokens` and `UiMetrics` to ensure stable
//! alignment across different densities and scales.
//!
//! @author kongweiguang

use super::state::category_label;
use super::{ExtensionsEvent, ExtensionsPage};
use crate::theme::ThemeTokens;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        menu::{DropdownMenu as _, PopupMenuItem},
        popover::Popover,
        scroll::ScrollableElement as _,
        spinner::Spinner,
    },
    div,
    prelude::FluentBuilder as _,
    rems,
};
use kerminal_application::extensions::ExternalPluginStartupMode;
use std::collections::BTreeSet;

impl ExtensionsPage {
    /// The compact header only displays information related to objects, sources, and infrequent
    /// actions. The refresh and more menus utilize fixed slots, ensuring that toolbar elements and
    /// lists remain undisturbed during state changes or errors.
    ///
    /// @author kongweiguang
    pub(super) fn render_header(
        &self,
        show_activity: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pending_count = self
            .overview
            .as_ref()
            .map_or(0, |overview| overview.pending.len());
        let mode = self.service.startup_mode();
        let can_restart_normally = mode == ExternalPluginStartupMode::AutomaticSafeMode;
        let refresh_label = if let Some(error) = &self.catalog_error {
            crate::locale::text(
                format!("刷新目录失败：{error}。点击重试"),
                format!("Catalog refresh failed: {error}. Click to retry."),
            )
        } else {
            crate::locale::text("刷新目录", "Refresh catalog")
        };
        let refresh_button = if self.refreshing {
            let button = Button::new("extensions-refresh")
                .compact()
                .ghost()
                .w(theme.metrics.control_height)
                .h(theme.metrics.control_height)
                .child(Spinner::new().small().color(theme.muted));
            if self.can_cancel_catalog_refresh() {
                button
                    .accessibility_label(crate::locale::text(
                        "取消刷新目录",
                        "Cancel catalog refresh",
                    ))
                    .tooltip(crate::locale::text(
                        "取消刷新目录",
                        "Cancel catalog refresh",
                    ))
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.cancel_refresh();
                        cx.notify();
                    }))
            } else {
                button
                    .accessibility_label(crate::locale::text(
                        "正在读取市场目录",
                        "Loading marketplace catalog",
                    ))
                    .disabled(true)
            }
        } else {
            crate::ui_button::icon_button(
                "extensions-refresh",
                IconName::RefreshCw,
                refresh_label.clone(),
            )
            .compact()
            .w(theme.metrics.control_height)
            .h(theme.metrics.control_height)
            .text_color(if self.catalog_error.is_some() {
                theme.error
            } else {
                theme.foreground
            })
            .disabled(self.busy)
            .debug_selector(|| "extensions-refresh".into())
            .tooltip(refresh_label)
            .on_click(cx.listener(|page, _, _, cx| page.refresh(cx)))
        };

        let file_disabled = self.busy || self.overview.is_none() || self.state_error.is_some();
        let source_disabled = self.busy
            || self.writing
            || self.source_saving
            || self.inspecting
            || self.batch.is_some();
        let page_entity = cx.entity();
        let file_action = div()
            .debug_selector(|| "extensions-more".into())
            .child(
                crate::ui_button::icon_button(
                    "extensions-more",
                    IconName::Ellipsis,
                    crate::locale::text("更多操作", "More actions"),
                )
                .compact()
                .w(theme.metrics.control_height)
                .h(theme.metrics.control_height)
                .disabled(file_disabled && source_disabled)
                .tooltip(crate::locale::text("更多操作", "More actions"))
                .dropdown_menu(move |menu, _, _| {
                    let menu = crate::ui_popup::dropdown_menu(menu, theme);
                    let source_page = page_entity.clone();
                    let file_page = page_entity.clone();
                    menu.item(
                        PopupMenuItem::new(crate::locale::text("商店来源…", "Store source…"))
                            .disabled(source_disabled)
                            .on_click(move |_, window, app| {
                                source_page.update(app, |page, cx| {
                                    page.open_source_editor(window, cx);
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(crate::locale::text(
                            "从文件安装…",
                            "Install from file…",
                        ))
                        .disabled(file_disabled)
                        .on_click(move |_, _, app| {
                            file_page.update(app, |page, cx| page.choose_file(cx));
                        }),
                    )
                }),
            )
            .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .min_h(theme.metrics.control_height)
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .text_size(theme.text_heading)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(crate::locale::text("扩展", "Extensions")),
                    )
                    .when_some(self.render_startup_mode(mode, theme), |title, status| {
                        title.child(status)
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .when_some(
                        self.render_header_status_slot(theme, cx),
                        |actions, slot| actions.child(slot),
                    )
                    .when(
                        pending_count > 0 || self.restart_required || can_restart_normally,
                        |actions| {
                            let label = if can_restart_normally {
                                crate::locale::text("正常重启", "Restart normally")
                            } else {
                                crate::locale::text("立即重启", "Restart now")
                            };
                            actions.child(
                                div().debug_selector(|| "extensions-restart".into()).child(
                                    Button::new("extensions-restart")
                                        .h(theme.metrics.control_height)
                                        .label(label)
                                        .disabled(source_disabled)
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.emit(ExtensionsEvent::RestartRequested)
                                        })),
                                ),
                            )
                        },
                    )
                    .when(show_activity, |actions| {
                        actions.child(
                            div()
                                .h(theme.metrics.control_height)
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap / 2.)
                                .child(Spinner::new().small().color(theme.muted))
                                .child(
                                    crate::ui_button::icon_button(
                                        "extensions-activity-cancel",
                                        IconName::X,
                                        crate::locale::text(
                                            "取消当前操作",
                                            "Cancel the current operation",
                                        ),
                                    )
                                    .compact()
                                    .w(theme.metrics.control_height)
                                    .h(theme.metrics.control_height)
                                    .disabled(self.cancel.is_none())
                                    .tooltip(crate::locale::text(
                                        "取消当前操作",
                                        "Cancel the current operation",
                                    ))
                                    .on_click(cx.listener(
                                        |page, _, _, cx| {
                                            page.cancel();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        )
                    })
                    .child(refresh_button)
                    .child(file_action),
            )
            .into_any_element()
    }

    /// The header only indicates the source status; the subtitle does not refresh when the catalog
    /// fails or when the fallback version appears/dissappears, to avoid sudden changes in the
    /// height of the header and the position of the list below it.
    ///
    /// @author kongweiguang
    pub(super) fn header_status(&self) -> Option<SharedString> {
        if self.state_error.is_some() {
            Some(crate::locale::text(
                "已安装状态未确认",
                "Installed state unconfirmed",
            ))
        } else if self.overview.is_none() {
            Some(crate::locale::text(
                "正在读取已安装状态…",
                "Reading the installed state…",
            ))
        } else {
            None
        }
    }

    /// The toolbar only includes options for global search, directory classification, and batch updates. The metrics are obtained from `ThemeTokens` and `UiMetrics`.
    ///
    /// @author kongweiguang
    pub(super) fn render_toolbar(
        &self,
        categories: &BTreeSet<String>,
        update_count: usize,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let search_input = div()
            .debug_selector(|| "extensions-search".into())
            .flex_1()
            .min_w(rems(11.25))
            .child(gpui_kit::Styled::h(
                Input::new(&self.search)
                    .prefix(IconName::Search)
                    .cleanable(true)
                    .bg(theme.field_surface())
                    .border_color(theme.strong_border())
                    .rounded(theme.control_radius)
                    .font_weight(FontWeight::NORMAL)
                    .w_full(),
                theme.metrics.control_height,
            ));
        let mut toolbar = div()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap)
            .border_b_1()
            .border_color(theme.border)
            .child(search_input);
        let all_categories = crate::locale::text("全部分类", "All categories");
        let category_button_label = self.filter.category.as_ref().map_or_else(
            || all_categories.clone(),
            |category| category_label(category),
        );
        let categories: Vec<String> = categories.iter().cloned().collect();
        let page_entity = cx.entity();
        let menu_categories = categories.clone();
        let current = self.filter.category.clone();
        toolbar = toolbar.child(
            Button::new("extensions-category")
                .compact()
                .ghost()
                .h(theme.metrics.control_height)
                .icon(IconName::ListFilter)
                .label(category_button_label)
                .dropdown_caret(true)
                .when(self.filter.category.is_some(), |button| {
                    button
                        .bg(theme.surface_selected())
                        .text_color(theme.selected_foreground)
                })
                .dropdown_menu(move |menu, _, _| {
                    let menu = crate::ui_popup::dropdown_menu(menu, theme);
                    let all_page = page_entity.clone();
                    let mut menu = menu.item(
                        PopupMenuItem::new(all_categories.clone())
                            .checked(current.is_none())
                            .on_click(move |_, _, app| {
                                all_page.update(app, |page, cx| {
                                    page.filter.category = None;
                                    cx.notify();
                                });
                            }),
                    );
                    for category in &menu_categories {
                        let page = page_entity.clone();
                        let target = category.clone();
                        let checked = current.as_deref() == Some(category.as_str());
                        menu = menu.item(
                            PopupMenuItem::new(category_label(category))
                                .checked(checked)
                                .on_click(move |_, _, app| {
                                    let target = target.clone();
                                    page.update(app, |page, cx| {
                                        page.filter.category = Some(target.clone());
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                }),
        );
        let batch_disabled = update_count == 0
            || self.busy
            || self.offline
            || self.state_error.is_some()
            || self.overview.is_none()
            || self.catalog.is_none();
        let batch_tooltip = if self.overview.is_none() || self.state_error.is_some() {
            crate::locale::text(
                "已安装状态未确认，刷新状态后才能更新",
                "The installed state is unconfirmed; refresh it before updating",
            )
        } else if self.catalog.is_none() {
            crate::locale::text(
                "目录尚未读取，刷新目录后才能判断更新",
                "The catalog has not been read; refresh it to determine updates",
            )
        } else if self.offline {
            crate::locale::text(
                "离线时不能更新；刷新目录后重试",
                "Can’t update while offline; refresh the catalog and retry",
            )
        } else if update_count == 0 {
            crate::locale::text("没有可更新的扩展", "No updates available")
        } else {
            crate::locale::text(
                format!("更新全部 {update_count} 个可更新扩展"),
                format!("Update all {update_count} available extensions"),
            )
        };
        toolbar = toolbar.child(
            div()
                .debug_selector(|| "extensions-update-all".into())
                .child(
                    Button::new("extensions-update-all")
                        .compact()
                        .ghost()
                        .h(theme.metrics.control_height)
                        .label(crate::locale::text("全部更新", "Update all"))
                        .disabled(batch_disabled)
                        .tooltip(batch_tooltip)
                        .on_click(cx.listener(|page, _, _, cx| page.open_batch_update(cx))),
                ),
        );
        toolbar.into_any_element()
    }

    /// The reason for disabling the session is only when exceptional sessions occur, and it is independent of directory errors and persistent enabled status. This helps to avoid the disappearance of prompts during refreshes.
    ///
    /// @author kongweiguang
    fn render_startup_mode(
        &self,
        mode: ExternalPluginStartupMode,
        theme: ThemeTokens,
    ) -> Option<AnyElement> {
        let message = match mode {
            ExternalPluginStartupMode::Normal => return None,
            ExternalPluginStartupMode::AutomaticSafeMode => crate::locale::text(
                "安全模式下未加载外部插件。",
                "External plugins are paused in safe mode.",
            ),
            ExternalPluginStartupMode::ExplicitSafeMode => crate::locale::text(
                "安全模式下未加载外部插件。请退出后正常打开 Kerminal。",
                "External plugins are paused in safe mode. Quit and open Kerminal normally to load them.",
            ),
        };
        Some(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.warning)
                .child(message)
                .into_any_element(),
        )
    }

    /// Fixed-sized status icon slot on the right side of the page header: When loading `overview`,
    /// a spinner of the same size will be displayed. If there are any recoverable or critical
    /// statuses, fixed-sized icon buttons will be shown, along with details regarding the issue and
    /// methods to restore/disable the status. No longer allows additional subtitles to be inserted,
    /// thereby preventing the page from becoming unresponsive.
    ///
    /// @author kongweiguang
    fn render_header_status_slot(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.has_recoverable_status() {
            return Some(self.status_popover(self.status_trigger_label(), theme, cx));
        }
        if self.overview.is_none() {
            return Some(
                div()
                    .w(theme.metrics.control_height)
                    .h(theme.metrics.control_height)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().small().color(theme.muted))
                    .into_any_element(),
            );
        }
        None
    }

    /// There are no other visible methods for restoring the system to a normal state, and any attempts at recovery will fail. It’s necessary to include a clickable link at the top of the page to facilitate such recovery efforts.
    ///
    /// @author kongweiguang
    fn has_recoverable_status(&self) -> bool {
        self.state_error.is_some() || self.drop_in_error.is_some() || self.status.is_some()
    }

    /// The trigger text clearly indicates the most important issue at hand. Warning messages and error notifications are presented in different tones.
    ///
    /// @author kongweiguang
    fn status_trigger_label(&self) -> SharedString {
        if self.state_error.is_some() {
            self.header_status().unwrap_or_else(|| {
                crate::locale::text("已安装状态未确认", "Installed state unconfirmed")
            })
        } else if self.drop_in_error.is_some() {
            crate::locale::text("手动放入检查失败", "Drop-in inspection failed")
        } else if self.status_is_warning {
            crate::locale::text("操作结果需要注意", "Operation result needs attention")
        } else {
            crate::locale::text("操作未完成", "Operation incomplete")
        }
    }

    /// The popover only carries information related to status, drop-ins, and operation failures. Directory failures are independently handled by a fixed refresh button.
    ///
    /// @author kongweiguang
    pub(super) fn status_messages(&self) -> Vec<(SharedString, String)> {
        let mut messages: Vec<(SharedString, String)> = Vec::new();
        if let Some(error) = &self.state_error {
            messages.push((
                crate::locale::text("已安装状态", "Installed state"),
                error.clone(),
            ));
        }
        if let Some(error) = &self.drop_in_error {
            messages.push((
                crate::locale::text("手动放入检查", "Drop-in inspection"),
                error.clone(),
            ));
        }
        if let Some(error) = &self.status {
            let scope = self.feedback_entry.as_ref().map_or_else(
                || crate::locale::text("操作", "Operation"),
                |entry| {
                    crate::locale::text(
                        format!("操作 · {}", entry.id().as_str()),
                        format!("Operation · {}", entry.id().as_str()),
                    )
                },
            );
            messages.push((scope, error.clone()));
        }
        messages
    }

    /// Header popover status: The trigger uses a fixed-sized icon slot. Inside the bubble, buttons for retrying, refreshing, and clearing are provided depending on the situation.
    ///
    /// @author kongweiguang
    fn status_popover(
        &self,
        label: SharedString,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let messages = self.status_messages();
        let warning =
            self.status_is_warning && self.state_error.is_none() && self.drop_in_error.is_none();
        let tone = if warning { theme.warning } else { theme.error };
        let icon = if warning {
            IconName::TriangleAlert
        } else {
            IconName::CircleAlert
        };
        let updated = self.catalog.as_ref().and_then(|snapshot| {
            chrono::DateTime::from_timestamp(snapshot.fetched_at as i64, 0).map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
        });
        let retry_operation = self
            .state_error
            .is_none()
            .then(|| self.retry_operation.clone())
            .flatten();
        let retry_batch = self.retry_batch && self.state_error.is_none() && !self.offline;
        let has_retry = retry_operation.is_some()
            || retry_batch
            || self.state_error.is_some()
            || self.drop_in_error.is_some();
        let show_dismiss = self.status.is_some() || !has_retry;
        let busy = self.busy;
        let retry_label = if retry_operation.is_some() {
            crate::locale::text("重试操作", "Retry operation")
        } else if retry_batch {
            crate::locale::text("重试更新", "Retry update")
        } else {
            crate::locale::text("刷新状态", "Refresh state")
        };
        let page = cx.entity();
        Popover::new("extensions-status-popover")
            .auto_flip()
            .trigger(
                crate::ui_button::icon_button("extensions-status", icon, label.clone())
                    .compact()
                    .w(theme.metrics.control_height)
                    .h(theme.metrics.control_height)
                    .text_color(tone)
                    .debug_selector(|| "extensions-status".into())
                    .tooltip(label),
            )
            .content(move |_, _, popover_cx| {
                let popover_for_dismiss = popover_cx.entity().downgrade();
                let popover_for_retry = popover_cx.entity().downgrade();
                let mut content = div()
                    .w(rems(20.))
                    .max_h(rems(17.5))
                    .overflow_y_scrollbar()
                    .p(theme.metrics.panel_padding)
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .text_size(theme.text_sm)
                    .text_color(theme.foreground);
                for (scope, message) in &messages {
                    content = content.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(scope.clone()),
                            )
                            .child(div().text_color(tone).child(message.clone())),
                    );
                }
                if let Some(updated) = &updated {
                    content = content.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(crate::locale::text(
                                format!("上次更新 · {updated}"),
                                format!("Last updated · {updated}"),
                            )),
                    );
                }
                let page_for_dismiss = page.clone();
                let page_for_retry = page.clone();
                let retry_operation = retry_operation.clone();
                let retry_label = retry_label.clone();
                content.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .gap(theme.metrics.gap)
                        .when(show_dismiss, |actions| {
                            let popover = popover_for_dismiss.clone();
                            let page = page_for_dismiss.clone();
                            actions.child(
                                Button::new("extensions-status-dismiss")
                                    .compact()
                                    .ghost()
                                    .debug_selector(|| "extensions-status-dismiss".into())
                                    .accessibility_label(crate::locale::text("关闭", "Dismiss"))
                                    .label(crate::locale::text("关闭", "Dismiss"))
                                    .on_click(move |_, window, app| {
                                        page.update(app, |page, cx| page.clear_status(cx));
                                        if let Some(popover) = popover.upgrade() {
                                            popover
                                                .update(app, |state, cx| state.dismiss(window, cx));
                                        }
                                    }),
                            )
                        })
                        .when(has_retry, |actions| {
                            let popover = popover_for_retry.clone();
                            let page = page_for_retry.clone();
                            let retry_operation = retry_operation.clone();
                            let retry_label = retry_label.clone();
                            actions.child(
                                Button::new("extensions-status-retry")
                                    .compact()
                                    .ghost()
                                    .disabled(busy)
                                    .debug_selector(|| "extensions-status-retry".into())
                                    .accessibility_label(retry_label.clone())
                                    .label(retry_label)
                                    .on_click(move |_, window, app| {
                                        page.update(app, |page, cx| {
                                            if let Some(retry) = retry_operation.clone() {
                                                page.run_operation_with_feedback(
                                                    retry.operation,
                                                    retry.feedback,
                                                    cx,
                                                );
                                            } else if retry_batch {
                                                page.open_batch_update(cx);
                                            } else {
                                                page.activate(cx);
                                            }
                                        });
                                        if let Some(popover) = popover.upgrade() {
                                            popover
                                                .update(app, |state, cx| state.dismiss(window, cx));
                                        }
                                    }),
                            )
                        }),
                )
            })
            .into_any_element()
    }
}

//! The container details page (details / monitoring) features a structured monitoring panel that displays the original JSON data in a collapsible format.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, SharedString,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable, Icon,
        button::{Button, ButtonVariants},
        collapsible::Collapsible,
    },
    div,
    prelude::*,
};
use kerminal_core::model::operations::{
    ContainerAction, ContainerStats, ContainerStatus, ContainerTarget,
};

use crate::theme::ThemeTokens;

use super::super::super::{
    ContainerReadKind, DetailReadPhase, OperationsView,
    state::{ContainerMutationRequest, SectionPhase},
};
use super::{
    ContainerHostPage, HostContainerTab, can_run_host_container_action, container_actions_menu,
    container_cancel_button, container_read_error_row, container_status_group_label,
    header_icon_button, segmented_tab_button,
};

/// The tabs on the container details page and the snapshot are both bound to the target. The top bar and the segment tabs share a unified height and a single bottom line.
///
/// @author kongweiguang
pub(super) fn render_host_container(
    view: &mut OperationsView,
    target: ContainerTarget,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let ticket = view.container_action_ticket(Some(target.clone()));
    let container = view
        .containers
        .data()
        .and_then(|rows| rows.iter().find(|row| row.target == target))
        .cloned();
    let selected_tab = view.container_host.container_tab();
    let selected_tab_loading = match selected_tab {
        HostContainerTab::Details => view.container_inspect.phase() == DetailReadPhase::Loading,
        HostContainerTab::Stats => view.container_output.phase() == DetailReadPhase::Loading,
    };
    let back_ticket = ticket.clone();
    let back_target = target.clone();
    let back_origin = view.container_host.container_origin().cloned();
    let back_label = if back_origin.is_some() {
        crate::locale::text("返回 Compose 详情", "Back to Compose details")
    } else {
        crate::locale::text("返回容器列表", "Back to containers")
    };
    let mut header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .child(
            header_icon_button(
                "container-inspector-back",
                IconName::ArrowLeft,
                back_label.clone(),
                theme,
            )
            .tooltip(back_label)
            .debug_selector(|| "rr-container-back".to_owned())
            .on_click(cx.listener({
                let back_origin = back_origin.clone();
                move |view, _: &ClickEvent, _, cx| {
                    if !view.container_action_ticket_is_current(&back_ticket, Some(&back_target))
                        || !matches!(
                            view.container_host.page(),
                            ContainerHostPage::Container { target } if target == &back_target
                        )
                    {
                        return;
                    }
                    if let Some(project) = back_origin.clone() {
                        view.container_host.return_to_project(project);
                        view.restore_container_project_scroll();
                    } else {
                        view.back_to_container_list();
                    }
                    cx.notify();
                }
            })),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .truncate()
                        .text_size(theme.text_sm)
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(container.as_ref().map_or_else(
                            || target.container_id.clone(),
                            |container| container.name.clone(),
                        )),
                )
                .when_some(container.as_ref(), |this, container| {
                    this.child(
                        div()
                            .truncate()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(if container.ports.is_empty() {
                                container_status_group_label(container.status).to_string()
                            } else {
                                format!(
                                    "{} · {}",
                                    container_status_group_label(container.status),
                                    container.ports.join(", ")
                                )
                            }),
                    )
                }),
        );

    if let Some(container) = container.as_ref() {
        let can_enter = container.status == ContainerStatus::Running;
        let start_action = if can_enter {
            None
        } else if can_run_host_container_action(container.status, ContainerAction::Start) {
            Some(ContainerAction::Start)
        } else {
            None
        };
        if can_enter {
            let terminal_target = target.clone();
            let terminal_ticket = ticket.clone();
            let label = crate::locale::text("进入容器终端", "Open container terminal");
            header = header.child(
                header_icon_button(
                    "container-inspector-terminal",
                    IconName::Terminal,
                    label.clone(),
                    theme,
                )
                .secondary()
                .tooltip(label)
                .disabled(view.busy || view.container_write_scope_blocked())
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    if !view.container_action_ticket_is_current(
                        &terminal_ticket,
                        Some(&terminal_target),
                    ) {
                        return;
                    }
                    view.request_container_exec(terminal_target.clone(), &terminal_ticket, cx);
                })),
            );
        } else if let Some(action) = start_action {
            let start_target = target.clone();
            let start_ticket = ticket.clone();
            let label = crate::locale::text("启动容器", "Start container");
            header = header.child(
                header_icon_button(
                    "container-inspector-start",
                    IconName::Play,
                    label.clone(),
                    theme,
                )
                .secondary()
                .tooltip(label)
                .disabled(view.busy || view.container_write_scope_blocked())
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    if !view.container_action_ticket_is_current(&start_ticket, Some(&start_target))
                    {
                        return;
                    }
                    view.request_container_mutation(
                        ContainerMutationRequest {
                            target: start_target.clone(),
                            action,
                            force: false,
                        },
                        &start_ticket,
                        cx,
                    );
                })),
            );
        }
        let files_target = target.clone();
        let files_ticket = ticket.clone();
        let files_label = crate::locale::text("打开容器文件", "Open container files");
        header = header.child(
            header_icon_button(
                "container-inspector-files",
                IconName::FolderOpen,
                files_label.clone(),
                theme,
            )
            .tooltip(files_label)
            .disabled(view.busy || view.container_write_scope_blocked())
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view.container_action_ticket_is_current(&files_ticket, Some(&files_target)) {
                    return;
                }
                let path = view.container_default_files_path(&files_target);
                view.request_open_container_files(files_target.clone(), path, cx);
            })),
        );
        header = header.child(container_actions_menu(
            container,
            &ticket,
            view.busy
                || view.container_write_scope_blocked()
                || view.containers.phase() != SectionPhase::Ready,
            view.container_mutations.container_loading(&target),
            back_origin.as_ref(),
            true,
            theme,
            "container-inspector-more".to_owned(),
            cx,
        ));
        header = header.children(container_cancel_button(
            view,
            view.container_mutations.container_executing(&target),
            true,
            theme,
            "container-inspector-cancel".to_owned(),
            cx,
        ));
    }

    let mut tabs = crate::ui_surface::segmented_tab_bar(theme)
        .id("container-inspector-tabs")
        .flex_1();
    for (tab, label) in [
        (
            HostContainerTab::Details,
            crate::locale::text("详情", "Details"),
        ),
        (
            HostContainerTab::Stats,
            crate::locale::text("监控", "Stats"),
        ),
    ] {
        let tab_target = target.clone();
        let tab_ticket = ticket.clone();
        let selected = selected_tab == tab;
        tabs = tabs.child(
            segmented_tab_button(
                format!("container-inspector-tab-{tab:?}"),
                label,
                selected,
                theme,
            )
            .debug_selector(move || format!("rr-container-tab-{tab:?}"))
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view.container_action_ticket_is_current(&tab_ticket, Some(&tab_target)) {
                    return;
                }
                view.container_host.set_container_tab(tab);
                view.scroll_operations_to_top();
                view.request_container_read(
                    tab_target.clone(),
                    match tab {
                        HostContainerTab::Details => ContainerReadKind::Inspect,
                        HostContainerTab::Stats => ContainerReadKind::Stats,
                    },
                    &tab_ticket,
                    cx,
                );
            })),
        );
    }

    let refresh_target = target.clone();
    let refresh_ticket = ticket.clone();
    let list_ticket = view.container_action_ticket(None);
    let needs_list_refresh = view.container_write_scope_blocked() || container.is_none();
    let list_loading = view.containers.phase() == SectionPhase::Loading;
    let refresh_label = if needs_list_refresh {
        crate::locale::text("刷新容器列表", "Refresh container list")
    } else {
        crate::locale::text("刷新容器信息", "Refresh container info")
    };
    let refresh_button = header_icon_button(
        "container-inspector-refresh",
        IconName::RefreshCw,
        refresh_label.clone(),
        theme,
    )
    .debug_selector(|| "rr-container-refresh".to_owned())
    .tooltip(refresh_label)
    .loading(if needs_list_refresh {
        list_loading
    } else {
        selected_tab_loading
    })
    .loading_icon(IconName::RefreshCw)
    .disabled(if needs_list_refresh {
        view.busy || list_loading
    } else {
        container.is_none() || selected_tab_loading
    })
    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
        if view.container_write_scope_blocked()
            || !view
                .containers
                .data()
                .is_some_and(|rows| rows.iter().any(|row| row.target == refresh_target))
        {
            view.request_container_panel_refresh(view.runtime, &list_ticket, cx);
            return;
        }
        if !view.container_action_ticket_is_current(&refresh_ticket, Some(&refresh_target)) {
            return;
        }
        view.request_container_read(
            refresh_target.clone(),
            match view.container_host.container_tab() {
                HostContainerTab::Details => ContainerReadKind::Inspect,
                HostContainerTab::Stats => ContainerReadKind::Stats,
            },
            &refresh_ticket,
            cx,
        );
    }));

    let tabs_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .child(tabs)
        .child(refresh_button);

    let top_chrome = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .pb(theme.metrics.gap)
        .border_b_1()
        .border_color(theme.border)
        .child(header)
        .child(tabs_row);

    let mut body = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(top_chrome)
        .children(view.compact_operation_feedback(theme, cx));

    if container.is_none() {
        if view.containers.phase() != SectionPhase::Loading {
            let missing_ticket = ticket.clone();
            let missing_target = target.clone();
            let missing_origin = back_origin.clone();
            let return_label = if missing_origin.is_some() {
                crate::locale::text("返回 Compose 详情", "Back to Compose details")
            } else {
                crate::locale::text("返回容器列表", "Back to containers")
            };
            body = body.child(
                crate::ui_surface::panel_empty_state(
                    theme,
                    IconName::Container,
                    crate::locale::text("容器已不存在", "Container no longer exists"),
                    Some(crate::locale::text(
                        "所选容器已不在当前快照中，请返回列表刷新状态。",
                        "The selected container is no longer in the current snapshot. Return to the list and refresh.",
                    )),
                )
                .child(
                    Button::new("container-inspector-missing-back")
                        .compact()
                        .outline()
                        .icon(IconName::ArrowLeft)
                        .label(return_label)
                        .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                            if !view.container_action_ticket_is_current(
                                &missing_ticket,
                                Some(&missing_target),
                            ) {
                                return;
                            }
                            if let Some(project) = missing_origin.clone() {
                                view.container_host.return_to_project(project);
                                view.restore_container_project_scroll();
                            } else {
                                view.back_to_container_list();
                            }
                            cx.notify();
                        })),
                ),
            );
        }
    } else {
        match selected_tab {
            HostContainerTab::Details => {
                if let Some(message) = view.container_inspect.feedback() {
                    body = body.child(container_read_error_row(message, theme));
                }
                if let Some(details) = view
                    .container_inspect
                    .data()
                    .filter(|details| details.target == target)
                {
                    body = body.child(super::super::container_inspect(details, theme));
                } else if view.container_inspect.phase() == DetailReadPhase::Loading {
                    body = body.child(container_detail_loading_hint(theme));
                }
            }
            HostContainerTab::Stats => {
                if let Some(message) = view.container_output.feedback() {
                    body = body.child(container_read_error_row(message, theme));
                }
                let stats = view
                    .container_output
                    .data()
                    .and_then(|output| output.stats())
                    .filter(|stats| stats.target == target);
                if stats.is_some() || view.container_output.phase() == DetailReadPhase::Ready {
                    body = body.child(container_stats_panel(view, stats, theme, cx));
                } else if view.container_output.phase() == DetailReadPhase::Loading {
                    body = body.child(container_detail_loading_hint(theme));
                }
            }
        }
    }
    super::super::section_page(
        crate::locale::text("宿主容器", "Host containers"),
        body,
        theme,
        true,
        true,
    )
    .into_any_element()
}

/// When displaying container details or monitoring for the first time without a snapshot, a lightweight prompt will be shown. When refreshing existing data, no placeholder will be inserted.
///
/// @author kongweiguang
pub(super) fn container_detail_loading_hint(theme: ThemeTokens) -> AnyElement {
    div()
        .w_full()
        .py(theme.metrics.section_gap)
        .flex()
        .items_center()
        .justify_center()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(crate::locale::text(
            "正在读取容器数据…",
            "Loading container data…",
        ))
        .into_any_element()
}

/// The monitoring panel can be reused between the host details page and the container terminal read-only page. The original JSON data at the bottom is collapsed by default to avoid overshadowing the main content.
///
/// @author kongweiguang
pub(super) fn container_stats_panel(
    view: &OperationsView,
    stats: Option<&ContainerStats>,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let display = container_stats_display(stats);
    let mono_font = cx.theme().mono_font_family.clone();
    let memory_label = crate::locale::text("内存", "Memory");
    let network_label = crate::locale::text("网络", "Network");
    let raw_expanded = view.container_host.stats_raw_expanded();
    let raw_content: SharedString = if display.raw.trim().is_empty() {
        crate::locale::text("暂无 stats 数据。", "No stats data available.")
    } else {
        super::super::add_container_detail_soft_breaks(&format_container_stats_raw(&display.raw))
            .into()
    };

    let raw_section = div()
        .id("container-inspector-stats-raw")
        .debug_selector(|| "rr-container-stats-raw".to_owned())
        .w_full()
        .min_w_0()
        .rounded(theme.control_radius)
        .bg(theme.content_surface())
        .child(
            Collapsible::new()
                .open(raw_expanded)
                .w_full()
                .child(
                    Button::new("container-stats-raw-toggle")
                        .compact()
                        .ghost()
                        .w_full()
                        .h(theme.metrics.control_height)
                        .px_2()
                        .justify_start()
                        .rounded(theme.radius_sm)
                        .accessibility_label(crate::locale::text(
                            "展开或折叠原始统计 JSON",
                            "Toggle raw stats JSON",
                        ))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(Icon::new(if raw_expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                }))
                                .child(crate::locale::text("原始统计 JSON", "Raw stats JSON")),
                        )
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.container_host.toggle_stats_raw_expanded();
                            cx.notify();
                        })),
                )
                .content(
                    div()
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .pb_2()
                        .pt_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .text_size(theme.text_xs)
                        .font_family(mono_font.clone())
                        .whitespace_normal()
                        .text_color(theme.muted)
                        .child(raw_content),
                ),
        );

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(
            div()
                .w_full()
                .grid()
                .grid_cols(2)
                .gap(theme.metrics.gap)
                .child(container_stats_metric(
                    "CPU",
                    display.cpu_percent.clone(),
                    mono_font.clone(),
                    theme,
                ))
                .child(container_stats_metric(
                    memory_label,
                    display.memory_percent.clone(),
                    mono_font.clone(),
                    theme,
                ))
                .child(container_stats_metric(
                    "PIDs",
                    display.pids.clone(),
                    mono_font.clone(),
                    theme,
                ))
                .child(container_stats_metric(
                    network_label,
                    display.network_io.clone(),
                    mono_font,
                    theme,
                )),
        )
        .child(super::super::container_detail_row(
            crate::locale::text("内存使用", "Memory usage").to_string(),
            display.memory_usage,
            theme,
        ))
        .child(super::super::container_detail_row(
            crate::locale::text("磁盘 IO", "Block IO").to_string(),
            display.block_io,
            theme,
        ))
        .child(raw_section)
        .into_any_element()
}

/// Only the valid JSON strings are formatted in a readable manner. Any error messages remain intact, to prevent the diagnostic information from being misinterpreted or lost during parsing.
///
/// @author kongweiguang
pub(super) fn format_container_stats_raw(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|_| raw.to_owned())
}

/// Missing values in the “stats” column are represented by a horizontal line. This ensures that the order of indicators remains intact, while the original JSON data is not reversed during processing.
///
/// @author kongweiguang
pub(super) fn container_stats_display(stats: Option<&ContainerStats>) -> ContainerStatsDisplay {
    let value = |field: Option<&String>| field.cloned().unwrap_or_else(|| "-".to_owned());
    ContainerStatsDisplay {
        cpu_percent: value(stats.and_then(|stats| stats.cpu_percent.as_ref())),
        memory_percent: value(stats.and_then(|stats| stats.memory_percent.as_ref())),
        pids: value(stats.and_then(|stats| stats.pids.as_ref())),
        network_io: value(stats.and_then(|stats| stats.network_io.as_ref())),
        memory_usage: value(stats.and_then(|stats| stats.memory_usage.as_ref())),
        block_io: value(stats.and_then(|stats| stats.block_io.as_ref())),
        raw: stats.map_or_else(String::new, |stats| stats.raw.clone()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ContainerStatsDisplay {
    pub(super) cpu_percent: String,
    pub(super) memory_percent: String,
    pub(super) pids: String,
    pub(super) network_io: String,
    pub(super) memory_usage: String,
    pub(super) block_io: String,
    pub(super) raw: String,
}

/// The monitoring card uses neutral colors, rounded corners, and equal-width values for various elements. In narrow columns, long values are truncated to prevent the card from becoming too tall.
///
/// @author kongweiguang
fn container_stats_metric(
    label: impl Into<SharedString>,
    value: String,
    mono_font: SharedString,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_0p5()
        .px_2p5()
        .py_2()
        .rounded(theme.control_radius)
        .bg(theme.content_surface())
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label.into()),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(mono_font)
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(value),
        )
        .into_any_element()
}

//! Right rail: Read-only information page for container terminal labels (compact header, refresh and file opening entries, three-tabbed interface, and structured resource monitoring).
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, SharedString,
    assets::IconName,
    component::{ActiveTheme as _, Disableable, tooltip::Tooltip},
    div,
    prelude::*,
};
use kerminal_core::model::operations::ContainerTarget;

use crate::theme::ThemeTokens;

use super::super::super::{ContainerReadKind, DetailReadPhase, OperationsView};
use super::{
    container_read_error_row, container_runtime_label, copy_button,
    detail::{container_detail_loading_hint, container_stats_panel},
    header_icon_button, segmented_tab_button,
};

/// The read-only pages of the container terminal and the host details page share the same top bar and segmented tabs. The "Resources" tab directly uses the structured monitoring panel.
///
/// @author kongweiguang
pub(super) fn render_container_info(
    view: &mut OperationsView,
    target: &ContainerTarget,
    terminal_running: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let ticket = view.container_action_ticket(Some(target.clone()));
    let selected = view.container_info_tab;
    let selected_loading = match selected {
        ContainerReadKind::Inspect => view.container_inspect.phase() == DetailReadPhase::Loading,
        ContainerReadKind::Stats | ContainerReadKind::Logs => {
            view.container_output.phase() == DetailReadPhase::Loading
        }
    };

    let full_container_id = target.container_id.clone();
    let target_id_tooltip = crate::locale::text(
        format!("容器 ID：{full_container_id}"),
        format!("Container ID: {full_container_id}"),
    );
    let target_id_accessible = target_id_tooltip.clone();
    let visible_container_prefix = target.container_id.chars().take(12).collect::<String>();
    let short_id = if target.container_id.chars().count() > 12 {
        format!("{visible_container_prefix}…")
    } else {
        visible_container_prefix
    };
    let runtime_label = container_runtime_label(target.runtime);
    let inspect_name = view
        .container_inspect
        .data()
        .filter(|details| &details.target == target)
        .map(|details| details.name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let (title_text, subtitle_text): (SharedString, SharedString) = match inspect_name {
        Some(name) => (name.into(), format!("{short_id} · {runtime_label}").into()),
        None => (short_id.into(), runtime_label.into()),
    };

    let files_target = target.clone();
    let files_ticket = ticket.clone();
    let files_label = crate::locale::text("打开容器文件", "Open container files");
    let files_button = header_icon_button(
        "container-info-open-files",
        IconName::FolderOpen,
        files_label.clone(),
        theme,
    )
    .tooltip(files_label)
    .disabled(!view.container_read_allowed(target))
    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
        if !view.container_action_ticket_is_current(&files_ticket, Some(&files_target)) {
            return;
        }
        let path = view.container_default_files_path(&files_target);
        view.request_open_container_files(files_target.clone(), path, cx);
    }));

    let refresh_target = target.clone();
    let refresh_ticket = ticket.clone();
    let refresh_label = crate::locale::text("刷新容器信息", "Refresh container info");
    let refresh_button = header_icon_button(
        "container-info-refresh",
        IconName::RefreshCw,
        refresh_label.clone(),
        theme,
    )
    .tooltip(refresh_label)
    .loading(selected_loading)
    .loading_icon(IconName::RefreshCw)
    .disabled(selected_loading)
    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
        if !view.container_action_ticket_is_current(&refresh_ticket, Some(&refresh_target)) {
            return;
        }
        view.request_container_read(refresh_target.clone(), selected, &refresh_ticket, cx);
    }));

    let header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .child(
            div()
                .id("container-info-target-id")
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap_0p5()
                .aria_label(target_id_accessible)
                .tooltip(move |window, cx| {
                    Tooltip::new(target_id_tooltip.clone()).build(window, cx)
                })
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text_sm)
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title_text),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(subtitle_text),
                ),
        )
        .child(files_button)
        .child(refresh_button);

    let mut tabs = crate::ui_surface::segmented_tab_bar(theme)
        .id("container-info-tabs")
        .w_full();
    for (kind, zh, en, id) in [
        (ContainerReadKind::Inspect, "概览", "Overview", "overview"),
        (ContainerReadKind::Stats, "资源", "Resources", "resources"),
        (ContainerReadKind::Logs, "日志", "Logs", "logs"),
    ] {
        let target = target.clone();
        let ticket = ticket.clone();
        tabs = tabs.child(
            segmented_tab_button(
                format!("container-info-tab-{id}"),
                crate::locale::text(zh, en),
                selected == kind,
                theme,
            )
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view.container_action_ticket_is_current(&ticket, Some(&target)) {
                    return;
                }
                view.request_container_read(target.clone(), kind, &ticket, cx);
            })),
        );
    }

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
        .child(tabs);

    let mut body = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(top_chrome);

    if !terminal_running {
        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .p_2()
                .rounded(theme.radius_sm)
                .bg(theme.content_surface())
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "容器终端已结束；此页仍绑定原容器，可刷新查看最后状态。",
                    "The container terminal has ended. This page remains bound to the same container and can still be refreshed.",
                )),
        );
    }

    match selected {
        ContainerReadKind::Inspect => {
            if let Some(message) = view.container_inspect.feedback() {
                body = body.child(container_read_error_row(message, theme));
            }
            if let Some(details) = view
                .container_inspect
                .data()
                .filter(|details| &details.target == target)
            {
                let details = details.clone();
                body = body.child(super::super::container_inspect(&details, theme));
                let copy = format!("{}\n{}\n{}", details.name, details.id, details.image);
                body = body.child(div().w_full().flex().justify_end().child(copy_button(
                    copy,
                    "container-info-copy-overview",
                    crate::locale::text("复制容器概览", "Copy container overview"),
                )));
            } else if view.container_inspect.phase() == DetailReadPhase::Loading {
                body = body.child(container_detail_loading_hint(theme));
            }
        }
        ContainerReadKind::Stats => {
            if let Some(message) = view.container_output.feedback() {
                body = body.child(container_read_error_row(message, theme));
            }
            let stats = view
                .container_output
                .data()
                .and_then(|output| output.stats())
                .filter(|stats| &stats.target == target);
            if stats.is_some() || view.container_output.phase() == DetailReadPhase::Ready {
                body = body.child(container_stats_panel(view, stats, theme, cx));
            } else if view.container_output.phase() == DetailReadPhase::Loading {
                body = body.child(container_detail_loading_hint(theme));
            }
        }
        ContainerReadKind::Logs => {
            if let Some(message) = view.container_output.feedback() {
                body = body.child(container_read_error_row(message, theme));
            }
            let mono_font = cx.theme().mono_font_family.clone();
            if let Some(output) = view.container_output.data() {
                let output = output.display_text();
                let no_logs = output.trim().is_empty();
                if no_logs {
                    body = body.child(crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::ScrollText,
                        crate::locale::text("暂无日志", "No logs available"),
                        None,
                    ));
                } else {
                    body = body
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .p_2()
                                .rounded(theme.control_radius)
                                .bg(theme.content_surface())
                                .font_family(mono_font)
                                .text_size(theme.text_xs)
                                .text_color(theme.foreground)
                                .child(super::super::add_container_detail_soft_breaks(&output)),
                        )
                        .child(div().w_full().flex().justify_end().child(copy_button(
                            output,
                            "container-info-copy-output",
                            crate::locale::text("复制容器日志", "Copy container logs"),
                        )));
                }
            } else if view.container_output.phase() == DetailReadPhase::Loading {
                body = body.child(container_detail_loading_hint(theme));
            }
        }
    }

    super::super::section_page(
        crate::locale::text("容器信息", "Container info"),
        body,
        theme,
        true,
        true,
    )
    .into_any_element()
}

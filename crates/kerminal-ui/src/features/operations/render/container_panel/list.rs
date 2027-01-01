//! Host container list, grouped projections, search filtering, and unified container row rendering.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, InteractiveElement as _, IntoElement, SharedString,
    StatefulInteractiveElement as _,
    assets::IconName,
    component::{
        Disableable, Icon, Sizable as _,
        button::{Button, ButtonVariants},
        input::Input,
        menu::{DropdownMenu as _, PopupMenuItem},
        switch::Switch,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_core::model::operations::{
    ComposeProjectTarget, ContainerAction, ContainerRuntime, ContainerStatus, ContainerSummary,
};

use crate::{theme::ThemeTokens, ui_button::icon_button};

use super::super::super::{
    OperationsView,
    state::{
        ComposeYamlOrigin, ContainerMutationRequest, ContainerProjectGroup, ContainerStatusFilter,
        SectionPhase, filter_containers, group_container_projects_with_retained,
    },
};
use super::{
    CONTAINER_MENU_OFFSET, ComposeProjectTab, ContainerHostGroupMode, ContainerRowActivation,
    HostContainerTab, alternate_container_runtime, can_run_host_container_action,
    compose_actions_menu, container_actions_menu, container_cancel_button,
    container_group_mode_label, container_read_error_row, container_row_activation,
    container_runtime_label, container_status_color, container_status_group_label,
    header_icon_button,
};

/// The host list only displays data related to the current binding/runtime. The top bar and filters are arranged in a compact layout, without any green bars indicating jitter.
///
/// @author kongweiguang
pub(super) fn render_host_list(
    view: &mut OperationsView,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let ticket = view.container_action_ticket(None);
    let data_opacity = view.fixed_data_entrance_opacity();
    let busy = view.busy
        || view.container_write_scope_blocked()
        || view.containers.phase() != SectionPhase::Ready;
    let runtime = view.runtime;
    let include_stopped = view.container_host.include_stopped();
    let group_mode = view.container_host.group_mode();
    let rows = view.containers.data().cloned().unwrap_or_default();
    let status_filter = if include_stopped {
        ContainerStatusFilter::All
    } else {
        ContainerStatusFilter::Running
    };
    let filtered = filter_containers(&rows, &view.container_search, status_filter);
    let retained_projects = filter_compose_projects(
        &view.compose_projects,
        &view.container_search,
        include_stopped,
    );
    let groups = host_container_groups(filtered.clone(), &retained_projects, group_mode);
    let Some(inputs) = view.inputs.as_ref() else {
        return div().into_any_element();
    };
    let loading = matches!(
        view.containers.phase(),
        SectionPhase::NotLoaded | SectionPhase::Loading
    );
    let filter_active = !view.container_search.trim().is_empty() || !include_stopped;
    let summary = view.containers.data().map_or_else(String::new, |_| {
        container_summary(
            &rows,
            &view.compose_projects,
            filter_active.then_some(filtered.len()),
            false,
            false,
        )
    });
    let empty_result =
        view.containers.data().is_some() && filtered.is_empty() && retained_projects.is_empty();

    let runtime_entity = cx.entity().clone();
    let runtime_ticket = ticket.clone();
    let runtime_menu_theme = theme;
    let runtime_label = container_runtime_label(runtime);
    let runtime_select = Button::new("container-panel-runtime-select")
        .debug_selector(|| "rr-containers-runtime".to_owned())
        .compact()
        .dropdown_caret(true)
        .w_full()
        .h(theme.metrics.control_height)
        .accessibility_label(runtime_label)
        .child(container_selector_label(runtime_label, theme))
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::dropdown_menu(menu, runtime_menu_theme);
            for (option, label) in [
                (ContainerRuntime::Docker, "Docker"),
                (ContainerRuntime::Podman, "Podman"),
            ] {
                let entity = runtime_entity.clone();
                let ticket = runtime_ticket.clone();
                let selected = option == runtime;
                menu = menu.item(PopupMenuItem::new(label).checked(selected).on_click(
                    move |_, _, app| {
                        entity.update(app, |view, cx| {
                            view.request_container_panel_refresh(option, &ticket, cx);
                        });
                    },
                ));
            }
            menu
        })
        .offset(CONTAINER_MENU_OFFSET);

    let group_label = container_group_mode_label(group_mode);
    let group_ticket = ticket.clone();
    let group_entity = cx.entity().clone();
    let group_menu_theme = theme;
    let group_select = Button::new("container-panel-group-mode")
        .debug_selector(|| "rr-containers-group".to_owned())
        .compact()
        .dropdown_caret(true)
        .w_full()
        .h(theme.metrics.control_height)
        .accessibility_label(group_label.clone())
        .child(container_selector_label(group_label, theme))
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::dropdown_menu(menu, group_menu_theme);
            for mode in [
                ContainerHostGroupMode::Compose,
                ContainerHostGroupMode::Status,
                ContainerHostGroupMode::Flat,
            ] {
                let entity = group_entity.clone();
                let ticket = group_ticket.clone();
                let selected = mode == group_mode;
                menu = menu.item(
                    PopupMenuItem::new(container_group_mode_label(mode))
                        .checked(selected)
                        .on_click(move |_, _, app| {
                            entity.update(app, |view, cx| {
                                if view.container_action_ticket_is_current(&ticket, None) {
                                    view.container_host.set_group_mode(mode);
                                    cx.notify();
                                }
                            });
                        }),
                );
            }
            menu
        })
        .offset(CONTAINER_MENU_OFFSET);

    let host_name = view.host_target.as_ref().map_or_else(
        || crate::locale::text("本机终端", "Local terminal"),
        |host_id| {
            view.host_display_names
                .get(host_id)
                .cloned()
                .unwrap_or_else(|| host_id.as_str().into())
        },
    );
    let host_tooltip = host_name.clone();
    let summary_tooltip = summary.clone();
    let refresh_ticket = ticket.clone();
    let refresh_button = header_icon_button(
        "container-panel-refresh",
        IconName::RefreshCw,
        crate::locale::text("刷新容器列表", "Refresh containers"),
        theme,
    )
    .tooltip(crate::locale::text("刷新容器列表", "Refresh containers"))
    .debug_selector(|| "rr-containers-refresh".to_owned())
    .loading(loading)
    .loading_icon(IconName::RefreshCw)
    .disabled(loading || view.busy)
    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
        view.request_container_panel_refresh(runtime, &refresh_ticket, cx);
    }));

    let header_and_controls = div()
        .id("container-panel-header")
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .pb(theme.metrics.gap)
        .border_b_1()
        .border_color(theme.border)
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
                        .id(format!(
                            "container-panel-host-name-{}",
                            cx.entity_id().as_u64()
                        ))
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(theme.text_sm)
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .aria_label(host_name.clone())
                        .tooltip(move |window, cx| {
                            Tooltip::new(host_tooltip.clone()).build(window, cx)
                        })
                        .child(host_name),
                )
                .child(refresh_button),
        )
        .child(
            gpui_kit::Styled::h(
                Input::new(&inputs.container_search)
                    .prefix(IconName::Search)
                    .cleanable(true)
                    .w_full(),
                theme.metrics.control_height,
            )
            .text_size(theme.text_sm)
            .line_height(relative(1.5)),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .gap(theme.metrics.gap)
                .child(div().min_w_0().flex_1().child(runtime_select))
                .child(div().min_w_0().flex_1().child(group_select)),
        )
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
                        .id(format!(
                            "container-panel-summary-{}",
                            cx.entity_id().as_u64()
                        ))
                        .min_w_0()
                        .flex_1()
                        .min_h_4()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .truncate()
                        .when(!summary_tooltip.is_empty(), |row| {
                            row.tooltip(move |window, cx| {
                                Tooltip::new(summary_tooltip.clone()).build(window, cx)
                            })
                        })
                        .child(summary),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text("包含停止", "Stopped")),
                        )
                        .child(
                            Switch::new("container-include-stopped")
                                .small()
                                .checked(include_stopped)
                                .accessibility_label(crate::locale::text(
                                    "包含停止容器",
                                    "Include stopped containers",
                                ))
                                .disabled(busy)
                                .on_change(cx.listener(|view, enabled: &bool, _, cx| {
                                    view.set_host_container_include_stopped(*enabled, cx);
                                })),
                        ),
                ),
        );

    let mut body = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(header_and_controls)
        .children(view.compact_operation_feedback(theme, cx));

    if view.containers.data().is_none() {
        if let Some(error) = view.containers.error().map(str::to_owned) {
            body = body.child(render_host_read_error_state(
                &error, runtime, &ticket, view.busy, theme, cx,
            ));
        } else if view.containers.phase() == SectionPhase::Cancelled {
            body = body.child(render_host_cancelled_state(
                runtime, &ticket, view.busy, theme, cx,
            ));
        } else if loading {
            body = body.child(
                div()
                    .w_full()
                    .py(theme.metrics.section_gap)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "正在读取容器列表…",
                        "Loading containers…",
                    )),
            );
        }
        return super::super::section_page(
            crate::locale::text("宿主容器", "Host containers"),
            body,
            theme,
            true,
            true,
        )
        .into_any_element();
    }

    if let Some(error) = view.containers.error() {
        body = body.child(container_read_error_row(error, theme));
    }

    if empty_result && !loading {
        body = body.child(render_host_empty_state(
            filter_active,
            runtime,
            &ticket,
            view.busy,
            theme,
            cx,
        ));
        return super::super::section_page(
            crate::locale::text("宿主容器", "Host containers"),
            body,
            theme,
            true,
            true,
        )
        .into_any_element();
    }

    let mut container_list = div().w_full().min_w_0().flex().flex_col().gap_1p5();
    if group_mode == ContainerHostGroupMode::Compose {
        let project_groups = groups.iter().filter(|group| group.compose_group).count();
        if project_groups > 0 {
            container_list = container_list.child(container_section_heading(
                crate::locale::text("Compose 应用", "Compose projects"),
                crate::locale::text(
                    format!("{project_groups} 项"),
                    format!("{project_groups} projects"),
                ),
                IconName::Layers,
                theme,
            ));
        }
    }

    let standalone_count = groups
        .iter()
        .filter(|group| !group.compose_group)
        .map(|group| group.containers.len())
        .sum::<usize>();
    let default_all_title = crate::locale::text("全部容器", "All containers");
    let mut standalone_heading_added = false;
    for group in groups {
        if group.compose_group {
            if let Some(target) = group.target.as_ref() {
                let group_key = compose_project_element_key(target);
                let expanded = view.container_host.is_project_expanded(target);
                let project_target = target.clone();
                let expand_target = project_target.clone();
                let yaml_target = project_target.clone();
                let expand_ticket = ticket.clone();
                let yaml_ticket = ticket.clone();
                let running = group
                    .containers
                    .iter()
                    .filter(|item| item.status == ContainerStatus::Running)
                    .count();
                let project_status_color = if group
                    .containers
                    .iter()
                    .any(|item| item.status == ContainerStatus::Dead)
                {
                    theme.error
                } else if running > 0 {
                    theme.success
                } else {
                    theme.muted
                };
                let project_selected = view.container_host.is_project_selected(target);
                let toggle_selector = format!("rr-compose-toggle-{group_key}");
                let select_button = Button::new(format!("container-project-{group_key}"))
                    .compact()
                    .ghost()
                    .tab_stop(true)
                    .debug_selector(move || toggle_selector)
                    .accessibility_label(crate::locale::text(
                        format!(
                            "{} Compose 项目 {}",
                            if expanded { "折叠" } else { "展开" },
                            target.project
                        ),
                        format!(
                            "{} Compose project {}",
                            if expanded { "Collapse" } else { "Expand" },
                            target.project
                        ),
                    ))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            }))
                            .child(div().size_2().rounded_full().bg(project_status_color))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_left()
                                    .child(target.project.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(theme.radius_sm)
                                    .bg(theme.secondary)
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(format!("{running}/{}", group.containers.len())),
                            ),
                    )
                    .min_w_0()
                    .flex_1()
                    .text_color(theme.foreground)
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        if view.container_action_ticket_is_current(&expand_ticket, None) {
                            view.container_host
                                .toggle_project_expanded(expand_target.clone());
                            cx.notify();
                        }
                    }));
                let yaml_selector = format!("rr-compose-yaml-{group_key}");
                let yaml_button = icon_button(
                    format!("container-project-yaml-{group_key}"),
                    IconName::FileCode,
                    crate::locale::text("打开 Compose YAML", "Open Compose YAML"),
                )
                .rounded(theme.radius_sm)
                .tooltip(crate::locale::text(
                    "查看 Compose YAML",
                    "View Compose YAML",
                ))
                .debug_selector(move || yaml_selector)
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    if !view.container_action_ticket_is_current(&yaml_ticket, None) {
                        return;
                    }
                    view.leave_container_page_scroll();
                    view.container_host.select_project(yaml_target.clone());
                    view.set_compose_yaml_origin(ComposeYamlOrigin::List);
                    view.container_host.set_project_tab(ComposeProjectTab::Yaml);
                    super::super::compose_yaml::request_preview_for_selected_path(
                        view,
                        &yaml_target,
                        &yaml_ticket,
                        cx,
                    );
                    cx.notify();
                }));
                let project_row = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px(theme.metrics.gap)
                    .py_1p5()
                    .when(project_selected, |row| row.bg(theme.surface_selected()))
                    .when(!project_selected, |row| {
                        row.hover(|style| style.bg(theme.surface_hover()))
                    })
                    .child(select_button)
                    .child(yaml_button)
                    .child(compose_actions_menu(
                        target,
                        &ticket,
                        busy || !view.compose_mutation_allowed(target),
                        view.container_mutations.compose_loading(target),
                        false,
                        theme,
                        format!("container-project-more-{group_key}"),
                        cx,
                    ))
                    .children(container_cancel_button(
                        view,
                        view.container_mutations.compose_executing(target),
                        false,
                        theme,
                        format!("container-project-cancel-{group_key}"),
                        cx,
                    ));
                let mut project_card = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.content_surface())
                    .child(project_row);
                if expanded {
                    let mut project_containers = div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .border_t_1()
                        .border_color(theme.border)
                        .p_1();
                    for (index, container) in group.containers.into_iter().enumerate() {
                        if index > 0 {
                            project_containers = project_containers
                                .child(div().w_full().h(px(1.)).bg(theme.border.opacity(0.6)));
                        }
                        project_containers = project_containers.child(render_host_container_row(
                            view, container, true, None, busy, theme, cx,
                        ));
                    }
                    project_card = project_card.child(project_containers);
                }
                container_list = container_list.child(project_card);
            } else {
                container_list = container_list.child(container_group_heading(
                    group.project.as_deref().unwrap_or("Compose"),
                    &group.containers,
                    theme,
                ));
                for container in group.containers {
                    container_list = container_list.child(render_host_container_row(
                        view, container, true, None, busy, theme, cx,
                    ));
                }
            }
        } else if !group.containers.is_empty() {
            if group_mode != ContainerHostGroupMode::Compose {
                let title = group
                    .project
                    .as_deref()
                    .unwrap_or(default_all_title.as_ref());
                container_list =
                    container_list.child(container_group_heading(title, &group.containers, theme));
            } else if !standalone_heading_added && standalone_count > 0 {
                container_list = container_list.child(container_section_heading(
                    crate::locale::text("独立容器", "Standalone containers"),
                    crate::locale::text(
                        format!("{standalone_count} 个"),
                        format!("{standalone_count} containers"),
                    ),
                    IconName::Box,
                    theme,
                ));
                standalone_heading_added = true;
            }
            for container in group.containers {
                container_list = container_list.child(render_host_container_row(
                    view, container, false, None, busy, theme, cx,
                ));
            }
        }
    }

    body = body.child(container_list.when(data_opacity < 1.0, |list| list.opacity(data_opacity)));
    super::super::section_page(
        crate::locale::text("宿主容器", "Host containers"),
        body,
        theme,
        true,
        true,
    )
    .into_any_element()
}

/// Unify the "refresh/repeat + switch to another runtime" recovery button group, to avoid duplicate combinations of error states and empty states.
///
/// @author kongweiguang
fn render_host_runtime_recovery_actions(
    id_prefix: &'static str,
    primary_label: SharedString,
    runtime: ContainerRuntime,
    ticket: &super::super::super::container_panel::ContainerPanelActionTicket,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let other_runtime = alternate_container_runtime(runtime);
    let other_label = container_runtime_label(other_runtime);
    let retry_ticket = ticket.clone();
    let switch_ticket = ticket.clone();
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap)
        .child(
            Button::new(format!("{id_prefix}-retry"))
                .compact()
                .outline()
                .icon(IconName::RefreshCw)
                .label(primary_label)
                .disabled(busy)
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    view.request_container_panel_refresh(runtime, &retry_ticket, cx);
                })),
        )
        .child(
            Button::new(format!("{id_prefix}-switch-runtime"))
                .compact()
                .ghost()
                .label(crate::locale::text(
                    format!("切换至 {other_label}"),
                    format!("Switch to {other_label}"),
                ))
                .disabled(busy)
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    view.request_container_panel_refresh(other_runtime, &switch_ticket, cx);
                })),
        )
        .into_any_element()
}

/// When no snapshot is available and the read operation fails, the exact reason for the error will be displayed. Additionally, direct access to retry the operation or switch to another runtime for recovery is provided.
///
/// @author kongweiguang
fn render_host_read_error_state(
    error: &str,
    runtime: ContainerRuntime,
    ticket: &super::super::super::container_panel::ContainerPanelActionTicket,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    crate::ui_surface::panel_empty_state(
        theme,
        IconName::CircleAlert,
        crate::locale::text(
            format!("无法读取 {} 容器", container_runtime_label(runtime)),
            format!(
                "Unable to load {} containers",
                container_runtime_label(runtime)
            ),
        ),
        Some(super::super::add_container_detail_soft_breaks(error).into()),
    )
    .child(render_host_runtime_recovery_actions(
        "container-empty-error",
        crate::locale::text("重试", "Retry"),
        runtime,
        ticket,
        busy,
        theme,
        cx,
    ))
    .into_any_element()
}

/// When there is no snapshot and the query is canceled, a structured empty state that can be retried is displayed.
///
/// @author kongweiguang
fn render_host_cancelled_state(
    runtime: ContainerRuntime,
    ticket: &super::super::super::container_panel::ContainerPanelActionTicket,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let retry_ticket = ticket.clone();
    crate::ui_surface::panel_empty_state(
        theme,
        IconName::Container,
        crate::locale::text("容器读取已取消", "Container read cancelled"),
        Some(crate::locale::text(
            "可以重新读取当前运行时的容器列表。",
            "Retry loading containers for the current runtime.",
        )),
    )
    .child(
        Button::new("container-cancelled-retry")
            .compact()
            .outline()
            .icon(IconName::RefreshCw)
            .label(crate::locale::text("重试", "Retry"))
            .disabled(busy)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                view.request_container_panel_refresh(runtime, &retry_ticket, cx);
            })),
    )
    .into_any_element()
}

/// It is necessary to distinguish between two states: those with no matching filters, and those where there are indeed no containers available at runtime. In the latter case, it’s appropriate to clear the filters or refresh/rise the runtime entries accordingly.
///
/// @author kongweiguang
fn render_host_empty_state(
    filter_active: bool,
    runtime: ContainerRuntime,
    ticket: &super::super::super::container_panel::ContainerPanelActionTicket,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    if filter_active {
        return crate::ui_surface::panel_empty_state(
            theme,
            IconName::Search,
            crate::locale::text(
                "没有符合当前筛选的容器",
                "No containers match the current filters",
            ),
            Some(crate::locale::text(
                "可以清除搜索词并包含已停止容器以查看全部结果。",
                "Clear the search query and include stopped containers to show all items.",
            )),
        )
        .child(
            Button::new("container-empty-clear-filters")
                .compact()
                .outline()
                .icon(IconName::X)
                .label(crate::locale::text("清除筛选", "Clear filters"))
                .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                    view.clear_container_list_filters(window, cx);
                })),
        )
        .into_any_element();
    }

    crate::ui_surface::panel_empty_state(
        theme,
        IconName::Container,
        crate::locale::text("暂无容器", "No containers"),
        Some(crate::locale::text(
            format!(
                "当前 {} 运行时下未发现容器。",
                container_runtime_label(runtime)
            ),
            format!(
                "No containers were found for {}.",
                container_runtime_label(runtime)
            ),
        )),
    )
    .child(render_host_runtime_recovery_actions(
        "container-empty",
        crate::locale::text("刷新", "Refresh"),
        runtime,
        ticket,
        busy,
        theme,
        cx,
    ))
    .into_any_element()
}

/// The list may be reordered due to updates related to the status. The identity of each control should remain consistent, regardless of whether it moves along with the row numbers or not.
///
/// @author kongweiguang
pub(super) fn compose_project_element_key(target: &ComposeProjectTarget) -> String {
    format!(
        "{:?}",
        (
            target.host_id.as_ref().map(|host| host.as_str()),
            target.runtime,
            &target.project,
            &target.working_dir,
            &target.config_files,
        )
    )
}

/// Filter the retained Compose projects based on the search terms and stop/start options. It is possible to match the project name, working directory, and configuration paths.
///
/// @author kongweiguang
pub(super) fn filter_compose_projects(
    projects: &[ComposeProjectTarget],
    query: &str,
    include_stopped: bool,
) -> Vec<ComposeProjectTarget> {
    if !include_stopped {
        return Vec::new();
    }
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return projects.to_vec();
    }
    projects
        .iter()
        .filter(|project| {
            project.project.to_lowercase().contains(&query)
                || project.working_dir.to_lowercase().contains(&query)
                || project
                    .config_files
                    .iter()
                    .any(|path| path.to_lowercase().contains(&query))
        })
        .cloned()
        .collect()
}

/// Projections are grouped based on the Compose method, status, and tiling mode. Only when the Compose target is complete can it be displayed in the project details page.
///
/// @author kongweiguang
fn host_container_groups(
    containers: Vec<ContainerSummary>,
    retained_projects: &[ComposeProjectTarget],
    mode: ContainerHostGroupMode,
) -> Vec<ContainerProjectGroup> {
    match mode {
        ContainerHostGroupMode::Compose => {
            let mut groups = group_container_projects_with_retained(containers, retained_projects);
            groups.sort_by(|left, right| {
                let left_standalone = !left.compose_group;
                let right_standalone = !right.compose_group;
                left_standalone
                    .cmp(&right_standalone)
                    .then_with(|| {
                        let left_running = left
                            .containers
                            .iter()
                            .filter(|item| item.status == ContainerStatus::Running)
                            .count();
                        let right_running = right
                            .containers
                            .iter()
                            .filter(|item| item.status == ContainerStatus::Running)
                            .count();
                        right_running.cmp(&left_running)
                    })
                    .then_with(|| left.project.cmp(&right.project))
            });
            groups
        }
        ContainerHostGroupMode::Status => {
            let mut groups = Vec::new();
            for status in [
                ContainerStatus::Running,
                ContainerStatus::Exited,
                ContainerStatus::Paused,
                ContainerStatus::Restarting,
                ContainerStatus::Created,
                ContainerStatus::Dead,
                ContainerStatus::Unknown,
            ] {
                let group_containers = containers
                    .iter()
                    .filter(|item| item.status == status)
                    .cloned()
                    .collect::<Vec<_>>();
                if !group_containers.is_empty() {
                    groups.push(ContainerProjectGroup {
                        project: Some(container_status_group_label(status).to_string()),
                        compose_group: false,
                        target: None,
                        containers: group_containers,
                    });
                }
            }
            groups
        }
        ContainerHostGroupMode::Flat => {
            if containers.is_empty() {
                Vec::new()
            } else {
                vec![ContainerProjectGroup {
                    project: Some(crate::locale::text("全部容器", "All containers").to_string()),
                    compose_group: false,
                    target: None,
                    containers,
                }]
            }
        }
    }
}

/// The selector explicitly inherits the toolbar’s text scaling behavior, ensuring that the compacted button layout does not override the shared density and interface scaling settings.
///
/// @author kongweiguang
fn container_selector_label(label: impl Into<SharedString>, theme: ThemeTokens) -> AnyElement {
    let label: SharedString = label.into();
    div()
        .min_w_0()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_size(theme.text_sm)
        .line_height(relative(1.5))
        .font_weight(gpui_kit::FontWeight::NORMAL)
        .child(label)
        .into_any_element()
}

/// The top summary is always based on authoritative snapshots and calculated for retained Compose
/// projects, completely decoupled from the current list grouping method. When filters are applied,
/// the number of matches and the total number are indicated in the prefix, ensuring consistency
/// across all groups.
///
/// @author kongweiguang
pub(super) fn container_summary(
    rows: &[ContainerSummary],
    compose_projects: &[ComposeProjectTarget],
    matched_count: Option<usize>,
    loading: bool,
    failed: bool,
) -> String {
    if loading {
        return crate::locale::text("正在检查容器", "Checking containers").to_string();
    }
    if failed {
        return crate::locale::text("容器读取失败", "Container read failed").to_string();
    }
    let authoritative_groups =
        group_container_projects_with_retained(rows.to_vec(), compose_projects);
    let running = rows
        .iter()
        .filter(|item| item.status == ContainerStatus::Running)
        .count();
    let stopped = rows.len().saturating_sub(running);
    let projects = authoritative_groups
        .iter()
        .filter(|group| group.compose_group)
        .count();
    let standalone = authoritative_groups
        .iter()
        .filter(|group| !group.compose_group)
        .map(|group| group.containers.len())
        .sum::<usize>();
    let errors = rows
        .iter()
        .filter(|item| item.status == ContainerStatus::Dead)
        .count();

    let mut parts = Vec::new();
    if let Some(matched) = matched_count {
        parts.push(
            crate::locale::text(
                format!("匹配 {matched} / 共 {}", rows.len()),
                format!("{matched} / {} matched", rows.len()),
            )
            .to_string(),
        );
    }
    parts.push(format!(
        "{running} {}",
        crate::locale::text("运行", "running")
    ));
    parts.push(format!(
        "{stopped} {}",
        crate::locale::text("停止", "stopped")
    ));
    parts.push(format!("{projects} Compose"));
    parts.push(format!(
        "{standalone} {}",
        crate::locale::text("独立", "standalone")
    ));
    if errors > 0 {
        parts.push(format!(
            "{errors} {}",
            crate::locale::text("异常", "errors")
        ));
    }
    parts.join(" · ")
}

/// The Compose/independent container partition headers that store the fixed host list use a lightweight, frame-free layout to avoid creating double frames with the list cards.
///
/// @author kongweiguang
fn container_section_heading(
    title: SharedString,
    count: SharedString,
    icon: IconName,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_1()
        .pt_1()
        .pb_0p5()
        .child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(theme.text_xs)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.muted)
                .child(Icon::new(icon).size(theme.text_xs).text_color(theme.muted))
                .child(div().min_w_0().truncate().child(title)),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(count),
        )
        .into_any_element()
}

/// The title of each group/panel follows the hierarchical structure of lightweight scanning. Only the number of processes currently running and the total number of instances within that group are displayed.
///
/// @author kongweiguang
pub(super) fn container_group_heading(
    title: &str,
    containers: &[ContainerSummary],
    theme: ThemeTokens,
) -> AnyElement {
    let running = containers
        .iter()
        .filter(|item| item.status == ContainerStatus::Running)
        .count();
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_1()
        .pt_1()
        .pb_0p5()
        .text_size(theme.text_xs)
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted)
        .child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    Icon::new(IconName::Box)
                        .size(theme.text_xs)
                        .text_color(theme.muted),
                )
                .child(div().min_w_0().truncate().child(title.to_owned())),
        )
        .child(crate::locale::text(
            format!("{running}/{} 运行", containers.len()),
            format!("{running}/{} running", containers.len()),
        ))
        .into_any_element()
}

/// Calculate the main and subheadings for each container. For project containers, prioritize displaying the name of the Compose service in the subheading, to avoid duplicate container names.
///
/// @author kongweiguang
pub(super) fn container_row_titles(
    container: &ContainerSummary,
    compact: bool,
    project_detail: bool,
) -> (String, Option<String>) {
    let service = container
        .compose
        .as_ref()
        .and_then(|compose| compose.service.as_deref())
        .map(str::trim)
        .filter(|service| !service.is_empty());
    if project_detail {
        let primary = service.unwrap_or(&container.name).to_owned();
        let secondary = match service {
            Some(svc) if svc != container.name => {
                Some(format!("{} · {}", container.name, container.image))
            }
            _ => (!container.image.trim().is_empty()).then(|| container.image.clone()),
        };
        return (primary, secondary);
    }
    let primary = if compact {
        service.unwrap_or(&container.name).to_owned()
    } else {
        container.name.clone()
    };
    let secondary = if !container.ports.is_empty() {
        Some(container.ports.join(", "))
    } else if !container.image.trim().is_empty() {
        Some(container.image.clone())
    } else {
        None
    };
    (primary, secondary)
}

/// The container row integrates active actions (running → entering terminal / stopped → starting),
/// as well as additional menu options and cancel buttons. The list is consistent with the Compose
/// items. The redundant representation of colored dots and large capsules has been removed, and
/// semantic status indicators along with detailed Tooltips are retained.
///
/// @author kongweiguang
pub(super) fn render_host_container_row(
    view: &mut OperationsView,
    container: ContainerSummary,
    compact: bool,
    project_origin: Option<&ComposeProjectTarget>,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let target = container.target.clone();
    let ticket = view.container_action_ticket(Some(target.clone()));
    let selected = view.container_host.is_container_selected(&target);
    let pending = view.container_mutations.container_loading(&target);
    let row_id = target.container_id.clone();
    let project_origin = project_origin.cloned();
    let project_detail = project_origin.is_some();

    let (display_name, detail_subtitle) = container_row_titles(&container, compact, project_detail);
    let status_color = container_status_color(container.status, theme);
    let status_label = container_status_group_label(container.status);
    let secondary_line = match detail_subtitle {
        Some(detail) if !detail.trim().is_empty() => format!("{status_label} · {detail}"),
        _ => status_label.to_string(),
    };
    let row_tooltip: SharedString = {
        let mut lines = vec![format!("{} ({})", container.name, status_label)];
        if !container.image.trim().is_empty() {
            lines.push(container.image.clone());
        }
        if !container.ports.is_empty() {
            lines.push(container.ports.join(", "));
        }
        lines.join("\n").into()
    };

    let info_target = target.clone();
    let info_ticket = ticket.clone();
    let info_status = container.status;
    let info_project_detail = project_detail;
    let info_origin = project_origin.clone();
    let row_selector = format!("rr-container-row-{}", target.container_id);
    let accessibility_label = if !project_detail && container.status == ContainerStatus::Running {
        crate::locale::text(
            format!(
                "容器 {}，{}，单击或按空格查看详情，按 Enter 进入终端",
                container.name, status_label
            ),
            format!(
                "Container {}; {}; click or press Space for details; press Enter to open a terminal",
                container.name, status_label
            ),
        )
    } else {
        crate::locale::text(
            format!("容器 {}，{}，单击查看详情", container.name, status_label),
            format!(
                "Container {}; {}; click for details",
                container.name, status_label
            ),
        )
    };

    let info = Button::new(format!("container-row-{row_id}"))
        .compact()
        .ghost()
        .debug_selector(move || row_selector)
        .accessibility_label(accessibility_label)
        .tooltip(row_tooltip)
        .min_w_0()
        .flex_1()
        .h_auto()
        .min_h(theme.metrics.row_height)
        .p_0()
        .justify_start()
        .on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
            if !view.container_action_ticket_is_current(&info_ticket, Some(&info_target)) {
                return;
            }
            match container_row_activation(info_project_detail, event, info_status) {
                ContainerRowActivation::Inspect => view.open_host_container_inspector(
                    info_target.clone(),
                    if info_project_detail {
                        Some(HostContainerTab::Details)
                    } else {
                        None
                    },
                    info_origin.clone(),
                    cx,
                ),
                ContainerRowActivation::Enter => {
                    view.open_host_container_inspector(info_target.clone(), None, None, cx);
                    view.request_container_exec(info_target.clone(), &info_ticket, cx);
                }
            }
        }))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .gap_0p5()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size_2()
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(status_color),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(theme.text_sm)
                                .text_color(theme.foreground)
                                .child(display_name),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pl_4()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .truncate()
                        .child(secondary_line),
                ),
        );

    let is_nested_child = compact && !project_detail;
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .when(!is_nested_child, |row| {
            row.px(theme.metrics.gap)
                .py_1p5()
                .rounded(theme.control_radius)
                .border_1()
                .border_color(if selected {
                    theme.accent.opacity(0.45)
                } else {
                    theme.border
                })
        })
        .when(is_nested_child, |row| {
            row.px_2().py_1().rounded(theme.radius_sm)
        })
        .when(selected, |row| row.bg(theme.surface_selected()))
        .when(!selected, |row| {
            row.hover(|style| style.bg(theme.surface_hover()))
        })
        .child(info);

    let mut actions = div().flex_shrink_0().flex().items_center().gap_1();
    if container.status == ContainerStatus::Running {
        let terminal_target = target.clone();
        let terminal_ticket = ticket.clone();
        let label = crate::locale::text(
            format!("进入容器 {}", container.name),
            format!("Open terminal for {}", container.name),
        );
        actions = actions.child(
            icon_button(
                format!("container-enter-{row_id}"),
                IconName::Terminal,
                label.clone(),
            )
            .rounded(theme.radius_sm)
            .tooltip(label)
            .disabled(busy)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view
                    .container_action_ticket_is_current(&terminal_ticket, Some(&terminal_target))
                {
                    return;
                }
                view.container_host
                    .select_container_row(terminal_target.clone());
                view.request_container_exec(terminal_target.clone(), &terminal_ticket, cx);
            })),
        );
    } else {
        let can_start = can_run_host_container_action(container.status, ContainerAction::Start);
        let start_target = target.clone();
        let start_ticket = ticket.clone();
        let label = crate::locale::text(
            format!("启动容器 {}", container.name),
            format!("Start container {}", container.name),
        );
        actions = actions.child(
            icon_button(
                format!("container-start-{row_id}"),
                IconName::Play,
                label.clone(),
            )
            .rounded(theme.radius_sm)
            .tooltip(label)
            .disabled(busy || !can_start)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view.container_action_ticket_is_current(&start_ticket, Some(&start_target)) {
                    return;
                }
                view.container_host
                    .select_container_row(start_target.clone());
                view.request_container_mutation(
                    ContainerMutationRequest {
                        target: start_target.clone(),
                        action: ContainerAction::Start,
                        force: false,
                    },
                    &start_ticket,
                    cx,
                );
            })),
        );
    }
    actions = actions.child(container_actions_menu(
        &container,
        &ticket,
        busy,
        pending,
        project_origin.as_ref(),
        false,
        theme,
        format!("container-more-{row_id}"),
        cx,
    ));
    actions = actions.children(container_cancel_button(
        view,
        view.container_mutations.container_executing(&target),
        false,
        theme,
        format!("container-cancel-{row_id}"),
        cx,
    ));
    row = row.child(actions);
    row.into_any_element()
}

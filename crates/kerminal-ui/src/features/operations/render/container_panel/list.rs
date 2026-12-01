//! 宿主容器列表、分组投影、搜索筛选与统一容器行渲染。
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
use kerminal_domain::operations::{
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

/// 宿主列表只展示当前 binding/runtime 的数据；顶栏与筛选保持紧凑对齐且不插入绿条抖动。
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
    let inputs = view
        .inputs
        .as_ref()
        .expect("inputs initialized before render");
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
        .children(view.compact_operation_feedback(theme));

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

/// 无可用快照且读取失败时展示清晰错误原因，并提供重试与切换另一运行时的直接恢复入口。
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
    let other_runtime = alternate_container_runtime(runtime);
    let other_label = container_runtime_label(other_runtime);
    let retry_ticket = ticket.clone();
    let switch_ticket = ticket.clone();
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
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(theme.metrics.gap)
            .child(
                Button::new("container-empty-error-retry")
                    .compact()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(crate::locale::text("重试", "Retry"))
                    .disabled(busy)
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.request_container_panel_refresh(runtime, &retry_ticket, cx);
                    })),
            )
            .child(
                Button::new("container-empty-error-switch-runtime")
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
            ),
    )
    .into_any_element()
}

/// 尚无快照且查询被取消时展示可重试的结构化空态。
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

/// 区分无匹配筛选与运行时确实无容器两类空态，分别给出清除筛选或刷新/切运行时入口。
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

    let other_runtime = alternate_container_runtime(runtime);
    let other_label = container_runtime_label(other_runtime);
    let refresh_ticket = ticket.clone();
    let switch_ticket = ticket.clone();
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
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(theme.metrics.gap)
            .child(
                Button::new("container-empty-refresh")
                    .compact()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(crate::locale::text("刷新", "Refresh"))
                    .disabled(busy)
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.request_container_panel_refresh(runtime, &refresh_ticket, cx);
                    })),
            )
            .child(
                Button::new("container-empty-switch-runtime")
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
            ),
    )
    .into_any_element()
}

/// 列表可能因状态刷新重新排序，控件身份必须随完整项目而不是行序号移动。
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

/// 按搜索词与停止容器开关筛选已保留的 Compose 项目，支持匹配项目名、工作目录和配置路径。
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

/// 按 Compose、状态与平铺模式投影分组，完整 Compose target 才能进入项目详情。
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

/// 选择器显式继承工具栏文字尺度，避免 Kit 紧凑按钮覆盖共享密度和界面缩放。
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

/// 顶部摘要始终基于权威快照与已保留 Compose 项目计算，与当前列表分组方式彻底解耦。
/// 筛选生效时在前缀标明匹配数与总数，保持所有分组口径一致。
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

/// 固定宿主列表的 Compose/独立容器分区头采用轻量无框层级，避免与列表卡片形成双重套框。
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

/// 状态/平铺分组标题沿用轻量化扫描层级，只显示当前分组内的运行数和总数。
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

/// 计算容器行主副标题；项目容器优先显示 Compose service 名并在副标题去重，避免容器名重复出现。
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

/// 容器行统一主动作（运行中→进终端 / 已停止→启动）与更多菜单及取消按钮，列表与 Compose 项目保持一致。
/// 去掉彩色圆点+大胶囊重复表达，保留语义状态点 + 副行文字状态与完整 Tooltip。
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
    let accessibility_label = if project_detail {
        crate::locale::text(
            format!("容器 {}，{}，单击查看详情", container.name, status_label),
            format!(
                "Container {}; {}; click for details",
                container.name, status_label
            ),
        )
    } else if container.status == ContainerStatus::Running {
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

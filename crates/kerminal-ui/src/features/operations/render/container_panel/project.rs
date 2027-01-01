//! On the Compose project details page (including three tabs: Overview, Containers, YAML, as well as a section for metadata display).
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, SharedString,
    assets::IconName,
    component::{Disableable, button::Button, tooltip::Tooltip},
    div,
    prelude::*,
};
use kerminal_core::model::operations::{
    ComposeProjectTarget, ContainerRuntime, ContainerStatus, ContainerSummary,
};

use crate::theme::ThemeTokens;

use super::super::super::{
    OperationsView,
    state::{ComposeYamlOrigin, SectionPhase, group_container_projects_with_retained},
};
use super::{
    ComposeProjectTab, ContainerHostPage, compose_actions_menu, container_cancel_button,
    container_read_error_row, container_runtime_label, header_icon_button,
    list::render_host_container_row, segmented_tab_button,
};

/// The compose interface uses a unified three-section layout (Overview / Container / YAML). The return button allows users to revert to the previous state after navigating through the different sections.
///
/// @author kongweiguang
pub(super) fn render_host_project(
    view: &mut OperationsView,
    target: ComposeProjectTarget,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let ticket = view.container_action_ticket(None);
    let all_rows = view.containers.data().cloned().unwrap_or_default();
    let project_groups =
        group_container_projects_with_retained(all_rows, view.compose_projects.as_slice());
    let project = project_groups
        .into_iter()
        .find(|group| group.target.as_ref() == Some(&target));
    let empty_containers = Vec::new();
    let project_containers = project
        .as_ref()
        .map_or(empty_containers.as_slice(), |group| {
            group.containers.as_slice()
        });
    let display_metadata = compose_project_display_metadata(&target, project_containers);
    let project_counts = project.as_ref().map(|group| {
        (
            group
                .containers
                .iter()
                .filter(|container| container.status == ContainerStatus::Running)
                .count(),
            group.containers.len(),
        )
    });
    let selected_tab = view.container_host.project_tab();
    let yaml_selected = selected_tab == ComposeProjectTab::Yaml;
    let row_busy = view.busy
        || view.container_write_scope_blocked()
        || view.containers.phase() != SectionPhase::Ready;
    let primary_path = yaml_selected
        .then(|| view.compose_yaml.selected_path().map(str::to_owned))
        .flatten()
        .or_else(|| display_metadata.config_paths.first().cloned())
        .or_else(|| target.config_files.first().cloned())
        .or_else(|| (!target.working_dir.trim().is_empty()).then(|| target.working_dir.clone()))
        .unwrap_or_else(|| {
            crate::locale::text("未发现 Compose YAML 路径", "No Compose YAML path found")
                .to_string()
        });
    let primary_path_tooltip: SharedString = primary_path.clone().into();

    let back_ticket = ticket.clone();
    let back_target = target.clone();
    let back_label = if yaml_selected && view.compose_yaml_origin() != ComposeYamlOrigin::List {
        crate::locale::text("返回 Compose 详情", "Back to Compose details")
    } else {
        crate::locale::text("返回容器列表", "Back to containers")
    };
    let refresh_ticket = ticket.clone();
    let refresh_target = target.clone();
    let refreshing = if yaml_selected {
        view.compose_yaml.is_loading()
    } else {
        view.containers.phase() == SectionPhase::Loading
    };
    let refresh_label = if yaml_selected {
        crate::locale::text("刷新 Compose YAML", "Refresh Compose YAML")
    } else {
        crate::locale::text("刷新容器列表", "Refresh containers")
    };

    let header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .child(
            header_icon_button(
                "container-project-back",
                IconName::ArrowLeft,
                back_label.clone(),
                theme,
            )
            .tooltip(back_label)
            .debug_selector(|| "rr-compose-back".to_owned())
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if view.container_action_ticket_is_current(&back_ticket, None)
                    && matches!(view.container_host.page(), ContainerHostPage::ComposeProject { target } if target == &back_target)
                {
                    if view.container_host.project_tab() == ComposeProjectTab::Yaml {
                        view.return_from_compose_yaml(cx);
                    } else {
                        view.back_to_container_list();
                        cx.notify();
                    }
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
                .child({
                    let mut title = div().min_w_0().flex().items_center().gap_1p5().child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_sm)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(target.project.clone()),
                    );
                    if let Some((running, total)) = project_counts {
                        title = title.child(
                            div()
                                .flex_shrink_0()
                                .px_1p5()
                                .py_0p5()
                                .rounded(theme.radius_sm)
                                .bg(theme.secondary)
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(format!("{running}/{total}")),
                        );
                    }
                    title
                })
                .child(
                    div()
                        .id("container-project-primary-path")
                        .min_w_0()
                        .truncate()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .tooltip(move |window, cx| {
                            Tooltip::new(primary_path_tooltip.clone()).build(window, cx)
                        })
                        .child(primary_path),
                ),
        )
        .child(
            header_icon_button(
                "container-project-refresh",
                IconName::RefreshCw,
                refresh_label.clone(),
                theme,
            )
            .tooltip(refresh_label)
            .debug_selector(|| "rr-compose-refresh".to_owned())
            .loading(refreshing)
            .loading_icon(IconName::RefreshCw)
            .disabled(view.busy || refreshing)
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view.container_action_ticket_is_current(&refresh_ticket, None)
                    || !matches!(view.container_host.page(), ContainerHostPage::ComposeProject { target } if target == &refresh_target)
                {
                    return;
                }
                if view.container_host.project_tab() == ComposeProjectTab::Yaml {
                    super::super::compose_yaml::request_preview_for_selected_path(
                        view,
                        &refresh_target,
                        &refresh_ticket,
                        cx,
                    );
                } else {
                    view.request_container_panel_refresh(view.runtime, &refresh_ticket, cx);
                }
            })),
        )
        .child(compose_actions_menu(
            &target,
            &ticket,
            view.busy || !view.compose_mutation_allowed(&target),
            view.container_mutations.compose_loading(&target),
            true,
            theme,
            "container-project-inspector-more".to_owned(),
            cx,
        ))
        .children(container_cancel_button(
            view,
            view.container_mutations.compose_executing(&target),
            true,
            theme,
            "container-project-inspector-cancel".to_owned(),
            cx,
        ));

    let mut tabs = crate::ui_surface::segmented_tab_bar(theme)
        .id("container-project-tabs")
        .w_full();
    for (tab, label, id, selector) in [
        (
            ComposeProjectTab::Overview,
            crate::locale::text("概览", "Overview"),
            "overview",
            "rr-compose-tab-overview",
        ),
        (
            ComposeProjectTab::Containers,
            crate::locale::text("容器", "Containers"),
            "containers",
            "rr-compose-tab-containers",
        ),
        (
            ComposeProjectTab::Yaml,
            "YAML".into(),
            "yaml",
            "rr-compose-yaml",
        ),
    ] {
        let tab_ticket = ticket.clone();
        let tab_target = target.clone();
        tabs = tabs.child(
            segmented_tab_button(
                format!("container-project-tab-{id}"),
                label,
                selected_tab == tab,
                theme,
            )
            .debug_selector(move || selector.to_owned())
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if !view.container_action_ticket_is_current(&tab_ticket, None)
                    || !matches!(view.container_host.page(), ContainerHostPage::ComposeProject { target } if target == &tab_target)
                {
                    return;
                }
                if tab == ComposeProjectTab::Yaml {
                    if view.container_host.project_tab() != ComposeProjectTab::Yaml {
                        let origin = match view.container_host.project_tab() {
                            ComposeProjectTab::Containers => {
                                view.leave_container_page_scroll();
                                ComposeYamlOrigin::Containers
                            }
                            ComposeProjectTab::Overview | ComposeProjectTab::Yaml => {
                                view.scroll_operations_to_top();
                                view.clear_container_project_scroll();
                                ComposeYamlOrigin::Overview
                            }
                        };
                        view.set_compose_yaml_origin(origin);
                        view.container_host.set_project_tab(ComposeProjectTab::Yaml);
                    }
                    super::super::compose_yaml::request_preview_for_selected_path(
                        view,
                        &tab_target,
                        &tab_ticket,
                        cx,
                    );
                } else {
                    view.set_compose_yaml_origin(ComposeYamlOrigin::Overview);
                    view.container_host.set_project_tab(tab);
                    view.scroll_operations_to_top();
                    view.clear_container_project_scroll();
                }
                cx.notify();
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
        .when(view.compact_layout && yaml_selected, |body| {
            body.flex_1().min_h_0()
        })
        .child(top_chrome)
        .children(view.compact_operation_feedback(theme, cx));

    match (selected_tab, project) {
        (_, None) if view.containers.phase() == SectionPhase::Loading => {}
        (_, None) => {
            let missing_back_ticket = ticket.clone();
            let missing_back_target = target.clone();
            body = body.child(
                crate::ui_surface::panel_empty_state(
                    theme,
                    IconName::Layers,
                    crate::locale::text(
                        "Compose 项目已不存在",
                        "Compose project no longer exists",
                    ),
                    Some(crate::locale::text(
                        "该项目已不在当前容器快照中，请返回列表刷新。",
                        "This Compose project is no longer in the current snapshot. Return to the list and refresh.",
                    )),
                )
                .child(
                    Button::new("container-project-missing-back")
                        .compact()
                        .outline()
                        .icon(IconName::ArrowLeft)
                        .label(crate::locale::text("返回容器列表", "Back to containers"))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                            if view.container_action_ticket_is_current(&missing_back_ticket, None)
                                && matches!(view.container_host.page(), ContainerHostPage::ComposeProject { target } if target == &missing_back_target)
                            {
                                view.back_to_container_list();
                                cx.notify();
                            }
                        })),
                ),
            );
        }
        (ComposeProjectTab::Overview, Some(group)) => {
            body = body.child(render_project_overview(
                &target,
                &group.containers,
                &display_metadata,
                theme,
            ));
        }
        (ComposeProjectTab::Containers, Some(group)) => {
            if group.containers.is_empty() {
                body = body.child(crate::ui_surface::panel_empty_state(
                    theme,
                    IconName::Box,
                    crate::locale::text("该项目暂无容器", "No containers in this project"),
                    Some(crate::locale::text(
                        "可通过右上角菜单启动该 Compose 项目。",
                        "Use the project menu to start this Compose project.",
                    )),
                ));
            } else {
                let mut rows = div().w_full().min_w_0().flex().flex_col().gap_1p5();
                for container in group.containers {
                    rows = rows.child(render_host_container_row(
                        view,
                        container,
                        true,
                        Some(&target),
                        row_busy,
                        theme,
                        cx,
                    ));
                }
                body = body.child(rows);
            }
        }
        (ComposeProjectTab::Yaml, Some(_)) => {
            body = body.child(super::super::compose_yaml::render(
                view, &target, &ticket, theme, cx,
            ));
        }
    }
    super::super::section_page_with_fill(
        crate::locale::text("宿主容器", "Host containers"),
        body,
        theme,
        true,
        true,
        view.compact_layout && yaml_selected,
    )
    .into_any_element()
}

/// The project display metadata is independent of the overall execution goals of Compose. This ensures that the display process does not interfere with the execution process.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ComposeProjectDisplayMetadata {
    pub(super) runtime_family: &'static str,
    pub(super) config_paths: Vec<String>,
    pub(super) warnings: Vec<String>,
}

/// The information derived from tags and Compose paths should not contaminate the targets used for deduplication and execution.
///
/// @author kongweiguang
pub(super) fn compose_project_display_metadata(
    target: &ComposeProjectTarget,
    containers: &[ContainerSummary],
) -> ComposeProjectDisplayMetadata {
    let runtime_family = containers
        .first()
        .map(|container| {
            if container
                .labels
                .iter()
                .any(|(key, _)| key.starts_with("io.podman.compose."))
            {
                "podman"
            } else if container
                .labels
                .iter()
                .any(|(key, _)| key.starts_with("com.docker.compose."))
            {
                "docker"
            } else {
                match target.runtime {
                    ContainerRuntime::Docker => "docker",
                    ContainerRuntime::Podman => "podman",
                }
            }
        })
        .unwrap_or(match target.runtime {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Podman => "podman",
        });

    let mut config_paths = Vec::new();
    let mut path_sets = Vec::new();
    let mut working_dirs = Vec::new();
    let mut warnings = Vec::new();
    if containers.is_empty() {
        working_dirs.push(target.working_dir.clone());
        let paths = target
            .config_files
            .iter()
            .map(|path| resolve_project_compose_path(path, &target.working_dir))
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            path_sets.push(paths.join("\n"));
            config_paths.extend(paths);
        }
    } else {
        for container in containers {
            let compose = container.compose.as_ref();
            let working_dir = compose
                .and_then(|compose| compose.working_dir.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let Some(working_dir) = working_dir
                && !working_dirs.iter().any(|current| current == working_dir)
            {
                working_dirs.push(working_dir.to_owned());
            }
            let explicit_paths = compose
                .map(|compose| {
                    compose
                        .config_paths
                        .iter()
                        .map(|path| path.trim())
                        .filter(|path| !path.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let config_files = compose
                .map(|compose| {
                    compose
                        .config_files
                        .iter()
                        .map(|path| path.trim())
                        .filter(|path| !path.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if explicit_paths.is_empty()
                && working_dir.is_none()
                && config_files
                    .iter()
                    .any(|path| !is_absolute_compose_path(path))
            {
                push_project_warning(
                    &mut warnings,
                    crate::locale::text(
                        "Compose YAML 包含相对路径但缺少 workingDir",
                        "Compose YAML contains relative paths without workingDir",
                    )
                    .as_ref(),
                );
            }
            let paths = if explicit_paths.is_empty() {
                config_files
                    .iter()
                    .map(|path| resolve_project_compose_path(path, working_dir.unwrap_or_default()))
                    .collect::<Vec<_>>()
            } else {
                explicit_paths
            };
            if !paths.is_empty() {
                let path_set = paths.join("\n");
                if !path_sets.contains(&path_set) {
                    path_sets.push(path_set);
                }
                for path in paths {
                    if !config_paths.contains(&path) {
                        config_paths.push(path);
                    }
                }
            }
        }
    }

    if working_dirs.len() > 1 {
        push_project_warning(
            &mut warnings,
            crate::locale::text(
                "同一 Compose 项目存在多个 workingDir",
                "Multiple working directories detected for the same Compose project",
            )
            .as_ref(),
        );
    }
    if path_sets.len() > 1 {
        push_project_warning(
            &mut warnings,
            crate::locale::text(
                "同一 Compose 项目存在多组 Compose YAML 路径",
                "Multiple Compose YAML path sets detected for the same Compose project",
            )
            .as_ref(),
        );
    }
    if config_paths.is_empty() {
        push_project_warning(
            &mut warnings,
            crate::locale::text("未发现 Compose YAML 路径", "No Compose YAML path was found")
                .as_ref(),
        );
    }

    ComposeProjectDisplayMetadata {
        runtime_family,
        config_paths,
        warnings,
    }
}

/// The Compose path is constructed by concatenating the directories along with the same separator used in the remote working directory.
///
/// @author kongweiguang
fn resolve_project_compose_path(path: &str, working_dir: &str) -> String {
    if is_absolute_compose_path(path) || working_dir.trim().is_empty() {
        return path.to_owned();
    }
    let separator = if working_dir.contains('\\') {
        '\\'
    } else {
        '/'
    };
    let base = working_dir.trim_end_matches(['/', '\\']);
    let relative = path.trim_start_matches(['/', '\\']);
    format!("{base}{separator}{relative}")
}

/// The Compose path can be a remote POSIX or Windows absolute path. The absolute nature of the path is determined based on lexical analysis.
///
/// @author kongweiguang
fn is_absolute_compose_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with('\\')
        || path.as_bytes().get(1) == Some(&b':')
            && path
                .as_bytes()
                .get(2)
                .is_some_and(|separator| matches!(separator, b'/' | b'\\'))
}

/// Maintain a stable order for warnings and eliminate any duplicates, to prevent duplicate alerts from multiple containers.
///
/// @author kongweiguang
fn push_project_warning(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|current| current == warning) {
        warnings.push(warning.to_owned());
    }
}

/// The project overview page displays information such as the number of services, their operating status, working directories, and YAML paths.
///
/// @author kongweiguang
fn render_project_overview(
    target: &ComposeProjectTarget,
    containers: &[ContainerSummary],
    display_metadata: &ComposeProjectDisplayMetadata,
    theme: ThemeTokens,
) -> AnyElement {
    let mut services = Vec::new();
    for container in containers {
        let service = container
            .compose
            .as_ref()
            .and_then(|compose| compose.service.as_deref())
            .filter(|service| !service.trim().is_empty())
            .unwrap_or("other");
        if !services.contains(&service) {
            services.push(service);
        }
    }
    let running = containers
        .iter()
        .filter(|container| container.status == ContainerStatus::Running)
        .count();
    let errors = containers
        .iter()
        .filter(|container| container.status == ContainerStatus::Dead)
        .count();
    let mut body = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .text_size(theme.text_xs);
    body = body.child(
        div()
            .w_full()
            .flex()
            .gap_1p5()
            .child(project_metric(
                crate::locale::text("服务", "Services"),
                services.len().to_string(),
                theme,
            ))
            .child(project_metric(
                crate::locale::text("运行", "Running"),
                format!("{running}/{}", containers.len()),
                theme,
            ))
            .child(project_metric(
                crate::locale::text("异常", "Errors"),
                errors.to_string(),
                theme,
            )),
    );
    body = body
        .child(project_field(
            crate::locale::text("运行时", "Runtime"),
            &format!(
                "{} / {}",
                container_runtime_label(target.runtime),
                display_metadata.runtime_family
            ),
            theme,
        ))
        .child(project_field(
            crate::locale::text("工作目录", "Working directory"),
            &target.working_dir,
            theme,
        ))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("Compose YAML"),
                )
                .children(display_metadata.config_paths.iter().map(|path| {
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .child(super::super::add_container_detail_soft_breaks(path))
                })),
        );
    if !display_metadata.warnings.is_empty() {
        body = body.child(container_read_error_row(
            &display_metadata.warnings.join(" / "),
            theme,
        ));
    }
    body.into_any_element()
}

/// Project metrics are presented using the same background color, with labels and values arranged in a compact format. This ensures that comparisons between different projects are easy to make.
///
/// @author kongweiguang
fn project_metric(label: impl Into<SharedString>, value: String, theme: ThemeTokens) -> AnyElement {
    let label = label.into();
    div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap_0p5()
        .p_2()
        .rounded(theme.control_radius)
        .bg(theme.content_surface())
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(
            div()
                .truncate()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(value),
        )
        .into_any_element()
}

/// The details field is arranged in a single column, with soft breakpoints inserted between entries. This prevents long directory or configuration paths from overlapping the three columns of metrics.
///
/// @author kongweiguang
fn project_field(label: impl Into<SharedString>, value: &str, theme: ThemeTokens) -> AnyElement {
    let label = label.into();
    let display_value = if value.trim().is_empty() {
        "-".to_owned()
    } else {
        super::super::add_container_detail_soft_breaks(value)
    };
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(display_value),
        )
        .into_any_element()
}

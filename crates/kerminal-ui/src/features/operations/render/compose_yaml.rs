//! Configure the secondary toolbar, path selection, and editor layout for the read-only preview in the YAML page.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, Pixels, SharedString,
    assets::IconName,
    base::Selectable as _,
    component::{
        ActiveTheme as _, Disableable,
        button::{Button, ButtonVariants},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::operations::ComposeProjectTarget;

use crate::{theme::ThemeTokens, ui_button::icon_button};

use super::super::{
    OperationsView,
    compose_yaml::{compose_yaml_display_name, compose_yaml_metadata_items},
    container_panel::ContainerPanelActionTicket,
};
use super::container_panel::{ComposeProjectTab, ContainerHostPage};

/// The minimum readable height of the YAML preview box under the complete workbench (not the compact right rail).
const COMPOSE_YAML_DASHBOARD_MIN_HEIGHT: Pixels = px(220.);

/// Preview the YAML file on the project page. The secondary toolbar allows for switching between
/// multiple files, copying paths, and opening files using the central editor’s read-only mode.
/// Refreshing the page does not replace any existing content; a prompt indicating partial loading
/// is displayed instead of an empty box.
///
/// @author kongweiguang
pub(super) fn render(
    view: &mut OperationsView,
    project: &ComposeProjectTarget,
    ticket: &ContainerPanelActionTicket,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    view.compose_yaml.select_project(project);
    if project.config_files.is_empty() {
        return crate::ui_surface::panel_empty_state(
            theme,
            IconName::FileCode,
            crate::locale::text("未发现 Compose YAML 路径", "No Compose YAML path was found"),
            None,
        )
        .into_any_element();
    }

    let selected_path = view.compose_yaml.selected_path().map(str::to_owned);
    let preview = view.compose_yaml.preview().cloned();
    let error = view.compose_yaml.error().map(str::to_owned);
    let editor = view.compose_yaml.editor().cloned();
    let loading = view.compose_yaml.is_loading();
    let mono_font = cx.theme().mono_font_family.clone();

    let path_area = if project.config_files.len() > 1 {
        let mut path_picker = div()
            .id("compose-yaml-path-picker")
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .gap_1()
            .overflow_x_scroll();
        for path in &project.config_files {
            let path_for_action = path.clone();
            let path_for_tooltip: SharedString = path.clone().into();
            let file_name = compose_yaml_display_name(path).to_owned();
            let project_for_action = project.clone();
            let ticket_for_action = ticket.clone();
            let is_selected = selected_path.as_deref() == Some(path.as_str());
            path_picker = path_picker.child(
                Button::new(format!("compose-yaml-path:{path}"))
                    .compact()
                    .ghost()
                    .selected(is_selected)
                    .flex_shrink_0()
                    .rounded(theme.radius_sm)
                    .px_2()
                    .tooltip(path_for_tooltip)
                    .when(is_selected, |button| {
                        button
                            .bg(theme.surface_selected())
                            .text_color(theme.selected_foreground)
                    })
                    .when(!is_selected, |button| button.text_color(theme.muted))
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .font_weight(if is_selected {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .child(file_name),
                    )
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.request_compose_yaml_preview(
                            &project_for_action,
                            &path_for_action,
                            &ticket_for_action,
                            cx,
                        );
                    })),
            );
        }
        path_picker.into_any_element()
    } else {
        let path = selected_path
            .clone()
            .or_else(|| project.config_files.first().cloned())
            .unwrap_or_default();
        let tooltip: SharedString = path.clone().into();
        let file_name = compose_yaml_display_name(&path).to_owned();
        div()
            .id("compose-yaml-single-path")
            .min_w_0()
            .flex_1()
            .truncate()
            .font_family(mono_font)
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(file_name)
            .into_any_element()
    };

    let copy_ticket = ticket.clone();
    let copy_target = project.clone();
    let copy_label = crate::locale::text("复制 YAML 路径", "Copy YAML path");
    let copy_button = icon_button(
        "container-project-copy-yaml-path",
        IconName::Copy,
        copy_label.clone(),
    )
    .rounded(theme.radius_sm)
    .tooltip(copy_label)
    .debug_selector(|| "rr-compose-copy-yaml-path".to_owned())
    .disabled(selected_path.is_none())
    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
        if !view.container_action_ticket_is_current(&copy_ticket, None)
            || view.container_host.project_tab() != ComposeProjectTab::Yaml
            || !matches!(view.container_host.page(), ContainerHostPage::ComposeProject { target } if target == &copy_target)
        {
            return;
        }
        if let Some(path) = view.compose_yaml.selected_path() {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path.to_owned()));
        }
    }));

    let open_ticket = ticket.clone();
    let open_target = project.clone();
    let open_path = selected_path.clone();
    let open_label = crate::locale::text("在编辑器中打开（只读）", "Open in editor (read-only)");
    let open_editor_button = icon_button(
        "compose-yaml-open-editor",
        IconName::ExternalLink,
        open_label.clone(),
    )
    .rounded(theme.radius_sm)
    .tooltip(crate::locale::text(
        "在中央编辑器中只读查看",
        "View read-only in center editor",
    ))
    .disabled(open_path.is_none())
    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
        let Some(path) = open_path.clone() else {
            return;
        };
        if !view.container_action_ticket_is_current(&open_ticket, None)
            || view.container_host.project_tab() != ComposeProjectTab::Yaml
            || !matches!(view.container_host.page(), ContainerHostPage::ComposeProject { target } if target == &open_target)
        {
            return;
        }
        view.request_compose_config(
            open_target.host_id.clone(),
            path,
            (!open_target.working_dir.trim().is_empty()).then(|| open_target.working_dir.clone()),
            &open_ticket,
            cx,
        );
    }));

    let toolbar = div()
        .id("compose-yaml-toolbar")
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .child(path_area)
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1()
                .child(copy_button)
                .child(open_editor_button),
        );

    let editor_body = match (error, editor) {
        (Some(error), _) => yaml_error_message(
            &error,
            selected_path.as_deref(),
            project,
            ticket,
            loading,
            theme,
            cx,
        ),
        (None, Some(editor)) if preview.as_ref().is_some_and(|preview| !preview.binary) => div()
            .id("compose-yaml-editor-frame")
            .debug_selector(|| "rr-compose-yaml-editor-frame".to_owned())
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                gpui_kit::component::input::Editor::new(&editor)
                    .h_full()
                    .w_full()
                    .readonly(true)
                    .appearance(false)
                    .bordered(false)
                    .aria_label(crate::locale::text(
                        "Compose YAML 只读预览",
                        "Compose YAML read-only preview",
                    )),
            )
            .into_any_element(),
        (None, _) if loading => yaml_state_message(
            crate::locale::text("正在读取 Compose YAML…", "Loading Compose YAML…"),
            theme,
        ),
        (None, _) => yaml_state_message(
            crate::locale::text("暂无 Compose YAML 内容。", "No Compose YAML content."),
            theme,
        ),
    };

    let metadata = preview
        .as_ref()
        .map(compose_yaml_metadata_items)
        .unwrap_or_default();
    let footer = yaml_footer(
        preview.as_ref().is_some_and(|preview| preview.truncated),
        &metadata,
        theme,
    );

    div()
        .id("compose-yaml-preview")
        .w_full()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .when(!view.compact_layout, |body| {
            body.min_h(COMPOSE_YAML_DASHBOARD_MIN_HEIGHT)
        })
        .child(toolbar)
        .child(
            div()
                .id("compose-yaml-content")
                .w_full()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.code_surface())
                .child(editor_body),
        )
        .child(footer)
        .into_any_element()
}

/// Use a narrow-column layout with friendly centering to handle cases where the first page is read directly, without any prompts. This prevents empty boxes from appearing during the waiting period.
///
/// @author kongweiguang
fn yaml_state_message(message: impl Into<SharedString>, theme: ThemeTokens) -> AnyElement {
    div()
        .id("compose-yaml-state-message")
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p(theme.metrics.panel_padding)
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(message.into())
        .into_any_element()
}

/// The error message and binary status display the entire parsing path and the reasons for failure. A “Retry” button is also provided to allow retrying the operation in place, thereby helping to distinguish between cases where the file has been successfully cleaned up and those where there are connection issues.
///
/// @author kongweiguang
fn yaml_error_message(
    message: &str,
    selected_path: Option<&str>,
    project: &ComposeProjectTarget,
    ticket: &ContainerPanelActionTicket,
    loading: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> AnyElement {
    let retry_project = project.clone();
    let retry_ticket = ticket.clone();
    let mono_font = cx.theme().mono_font_family.clone();
    let is_missing_file =
        message.contains("不存在") || message.to_ascii_lowercase().contains("not found");
    let guidance = if is_missing_file {
        crate::locale::text(
            "Docker 标签记录的是容器创建时的 Compose 路径；若部署目录已清理、移动或来自其他挂载环境，主机上可能已不存在该文件。",
            "Docker labels record the Compose path from container creation. If that deploy directory was moved, cleaned up, or came from another mount namespace, the file may no longer exist on this host.",
        )
    } else {
        crate::locale::text(
            "请确认主机连接和文件路径有效，然后重试。",
            "Check the host connection and file path, then retry.",
        )
    };
    div()
        .id("compose-yaml-error-message")
        .size_full()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .items_start()
        .justify_center()
        .gap(theme.metrics.gap)
        .p(theme.metrics.panel_padding)
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child(crate::locale::text(
                    "无法预览 Compose YAML",
                    "Unable to preview Compose YAML",
                )),
        )
        .child(
            div()
                .min_w_0()
                .child(super::add_container_detail_soft_breaks(message)),
        )
        .when_some(
            selected_path.filter(|path| !path.trim().is_empty()),
            |col, path| {
                col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(theme.metrics.gap)
                        .py(theme.metrics.gap / 2.)
                        .rounded(theme.radius_sm)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.subtle_background())
                        .font_family(mono_font.clone())
                        .text_color(theme.foreground)
                        .child(super::add_container_detail_soft_breaks(path)),
                )
            },
        )
        .child(div().min_w_0().text_color(theme.muted).child(guidance))
        .child(
            Button::new("compose-yaml-error-retry")
                .compact()
                .outline()
                .icon(IconName::RefreshCw)
                .label(crate::locale::text("重试", "Retry"))
                .disabled(loading)
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    request_preview_for_selected_path(view, &retry_project, &retry_ticket, cx);
                })),
        )
        .into_any_element()
}

/// Metadata is displayed as lightweight text, rather than interactive controls. Clear prompts are provided when the data is truncated.
///
/// @author kongweiguang
fn yaml_footer(truncated: bool, metadata: &[String], theme: ThemeTokens) -> AnyElement {
    let mut footer = div()
        .id("compose-yaml-footer")
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap);
    if truncated {
        footer = footer.child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .text_size(theme.text_xs)
                .text_color(theme.warning)
                .child(crate::locale::text(
                    "文件超过预览上限，内容已截断。",
                    "The file exceeded the preview limit and was truncated.",
                )),
        );
    } else {
        footer = footer.child(div().min_w_0().flex_1());
    }
    let mut metadata_row = div()
        .id("compose-yaml-metadata")
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_1()
        .overflow_x_scroll();
    for (index, item) in metadata.iter().enumerate() {
        metadata_row = metadata_row.child(
            div()
                .id(format!("compose-yaml-metadata-{index}-{item}"))
                .flex_shrink_0()
                .px_1()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(item.clone()),
        );
    }
    footer.child(metadata_row).into_any_element()
}

/// All layouts are requested at the current project page for the selected path. The reused frozen items and ticket isolation late receipts are also processed accordingly.
///
/// @author kongweiguang
pub(super) fn request_preview_for_selected_path(
    view: &mut OperationsView,
    project: &ComposeProjectTarget,
    ticket: &ContainerPanelActionTicket,
    cx: &mut Context<OperationsView>,
) {
    view.compose_yaml.select_project(project);
    if let Some(path) = view
        .compose_yaml
        .selected_path()
        .map(str::to_owned)
        .or_else(|| project.config_files.first().cloned())
    {
        view.request_compose_yaml_preview(project, &path, ticket, cx);
    }
}

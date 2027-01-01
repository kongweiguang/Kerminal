//! File browser and GPUI for transfer tasks.
//!
//! @author kongweiguang

pub(super) mod browser;
mod host_picker;
mod transfers;
mod tree;

use std::time::Instant;

use gpui_kit::{
    AnyElement, ClickEvent, Context, ElementId, InteractiveElement as _, IntoElement, Render,
    SharedString, StatefulInteractiveElement as _, Window, canvas,
    component::{
        Disableable as _, Icon, IconName,
        button::{Button, ButtonVariants as _},
        resizable::{h_resizable, resizable_panel, v_resizable},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::files::{FileEndpoint, TransferStatus};

use crate::{locale, theme::ThemeTokens};

use super::{FilesPane, endpoint_name};

const FILES_WORKBENCH_MIN_COLUMN_WIDTH: f32 = 200.;
const FILES_WORKBENCH_STACK_THRESHOLD: f32 = FILES_WORKBENCH_MIN_COLUMN_WIDTH * 2. + 20.;

impl Render for FilesPane {
    /// The workspace selects a layout based on its own measured width; the compact right rail hides transmission operations when credible targets are missing, to prevent exposing records from other workspaces.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The name and permission input fields are created and synchronized within the prepare_*
        // event handlers as needed. The render function no longer writes to the sub-entity. For the
        // first mount, directory reading and transfer queue monitoring are still required to ensure
        // idempotence through a one-time approach.
        self.initialize(cx);
        self.watch_transfer_queue(cx);
        // Only the right rail that is actually visible requires data input. Hidden, central
        // workpaces and reduced animations are placed in place immediately, and only when an
        // animation is in progress is a request for the next frame made, to avoid unnecessary
        // rendering of cached panels or background windows.
        let now = Instant::now();
        let data_entrance_applies = self.compact_layout && !self.file_workspace_layout;
        if !self.active || !data_entrance_applies || cx.reduce_motion() {
            self.data_entrance.settle();
        }
        if self.active
            && data_entrance_applies
            && !cx.reduce_motion()
            && self.data_entrance.is_running(now)
        {
            window.request_animation_frame();
        }
        let data_opacity = if data_entrance_applies {
            self.data_entrance.opacity(now)
        } else {
            1.0
        };
        let theme = ThemeTokens::current(window, cx);
        let theme = if self.compact_layout {
            theme.for_tool_panel()
        } else {
            theme
        };
        let empty_target = [0, 1].map(|side| {
            self.host_picker.enabled
                && self.host_picker.target_unselected[side]
                && !self.compact_layout
        });
        let browser_area = if self.compact_layout {
            if !self.compact_target_is_available() {
                render_compact_no_terminal_target(theme)
            } else {
                div()
                    .id("files-browser-area-compact")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(browser::render_browser(
                        self,
                        1,
                        data_opacity,
                        window,
                        theme,
                        cx,
                    ))
                    .into_any_element()
            }
        } else if self.file_workspace_layout {
            div()
                .id("files-browser-area-workspace")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(browser::render_browser(self, 1, 1.0, window, theme, cx))
                .into_any_element()
        } else {
            let pane_id = cx.entity_id().as_u64();
            let orientation = window.use_keyed_state(
                format!("files-workbench-orientation-{pane_id}"),
                cx,
                |_, _| false,
            );
            let stacked = *orientation.read(cx);
            let measurement = canvas(
                move |bounds, _, app| {
                    let next = bounds.size.width < px(FILES_WORKBENCH_STACK_THRESHOLD);
                    if *orientation.read(app) != next {
                        app.defer(move |app| {
                            orientation.update(app, |stacked, cx| {
                                *stacked = next;
                                cx.notify();
                            });
                        });
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0();
            let split_id = format!(
                "files-workbench-split-{pane_id}-{}",
                if stacked { "vertical" } else { "horizontal" }
            );
            let minimum_extent = if stacked {
                px(160.)
            } else {
                px(FILES_WORKBENCH_MIN_COLUMN_WIDTH)
            };
            let left_side = if empty_target[0] {
                host_picker::render_empty_target(self, 0, theme, window, cx)
            } else {
                browser::render_browser(self, 0, 1.0, window, theme, cx).into_any_element()
            };
            let left_pane = resizable_panel()
                .size_range(minimum_extent..px(4_000.))
                .child(left_side);
            let right_side = if empty_target[1] {
                div()
                    .id("files-right-workbench")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(host_picker::render_empty_target(self, 1, theme, window, cx))
                    .into_any_element()
            } else {
                div()
                    .id("files-right-workbench")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(browser::render_browser(self, 1, 1.0, window, theme, cx))
                    .into_any_element()
            };
            let right_pane = resizable_panel()
                .size_range(minimum_extent..px(4_000.))
                .child(right_side);
            let split = if stacked {
                v_resizable(split_id).child(left_pane).child(right_pane)
            } else {
                h_resizable(split_id).child(left_pane).child(right_pane)
            };
            let area_padding = theme.metrics.gap / 2.;
            div()
                .id("files-browser-area-wide")
                .debug_selector(|| "files-browser-area-wide".to_owned())
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .px(area_padding)
                .py(area_padding)
                .relative()
                .overflow_hidden()
                .child(split)
                .child(measurement)
                .into_any_element()
        };
        let mut pane = div()
            .id("files-pane")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(if self.compact_layout {
                theme.tool_panel_surface
            } else {
                theme.materials.shell
            })
            .text_color(theme.foreground);
        // In the right rail, duplicate titles are omitted during browsing; the transmission interface retains a lightweight main column to accommodate both end summaries and full scan entries.
        let show_header = self.host_picker.enabled;
        if show_header {
            pane = pane.child(render_header(self, theme, cx));
        }
        pane = pane.child(browser_area);
        // The right rail only displays the current tasks and necessary recovery operations, without revealing any access points to cold storage. When there are no tasks, recovery items, or errors in the compact right rail, it hides the empty shells.
        if should_render_transfers(self) {
            pane = pane.child(transfers::render_transfers(self, theme, cx));
        }
        if let Some(details) = render_status_details(self, theme) {
            pane = pane.child(details);
        }
        if let Some(status) = render_status(self, theme, cx) {
            pane = pane.child(status);
        }
        pane
    }
}

/// The right rail hides empty transfer shells when there are no tasks, recovery items, or list
/// errors associated with the local target. This prevents them from taking up space during
/// browsing. For remote targets and dual-rail transfer consoles, the transfer area remains visible
/// so that you can always keep an eye on the tasks and statuses that are about to be processed.
///
/// @author kongweiguang
fn should_render_transfers(pane: &FilesPane) -> bool {
    if pane.file_workspace_layout {
        return false;
    }
    if !pane.compact_layout {
        return true;
    }
    if !pane.compact_target_is_available() {
        return false;
    }
    if matches!(pane.panels[1].endpoint, FileEndpoint::Local { .. }) {
        return !pane.transfer_rows.is_empty()
            || pane.queue.recovery_list_error.is_some()
            || pane
                .queue
                .is_clearing_for_origin(pane.transfer_origin.as_ref())
            || pane
                .transfer_recovery_rows
                .iter()
                .any(transfers::recovery_needs_attention);
    }
    true
}

/// The transfer console’s main panel allows for the reuse and sharing of `panel_header` geometry
/// data along with `text_sm` panel headers. This feature displays summaries for both ends of the
/// transmission process, as well as a one-click full refresh option. Only when the refresh is in
/// progress will it trigger rereading from the panel’s data source or from explicitly restored
/// lists. This prevents button flickering due to changes in the transfer range or background
/// progress updates.
///
/// @author kongweiguang
fn render_header(
    pane: &mut FilesPane,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> impl IntoElement {
    let workbench = pane.host_picker.enabled;
    let title = if workbench {
        locale::text("传输台", "Transfers")
    } else {
        locale::text("文件", "Files")
    };
    let pair_label = endpoint_pair_label(pane);
    let pair_tooltip = pair_label.clone();
    let mut header = crate::ui_surface::panel_header(theme)
        .w_full()
        .h(theme.metrics.control_height)
        .py_0()
        .bg(theme.materials.chrome)
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.accent)
                .text_size(theme.text_sm)
                .child(if workbench {
                    Icon::new(gpui_kit::assets::IconName::ArrowLeftRight)
                } else {
                    Icon::new(gpui_kit::assets::IconName::FolderOpen)
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(
            div()
                .id("files-workbench-endpoint-pair")
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .tooltip(move |window, cx| Tooltip::new(pair_tooltip.clone()).build(window, cx))
                .child(pair_label),
        );
    if workbench {
        let refreshing = pane.panels.iter().any(|panel| panel.loading)
            || (pane.queue.recovery_list_loading && pane.queue.recovery_list_error.is_some());
        header = header.child(
            icon_button(
                "files-workbench-refresh",
                IconName::RefreshCw,
                locale::text("刷新文件与传输", "Refresh files and transfers"),
                refreshing,
            )
            .loading(refreshing)
            .loading_icon(IconName::RefreshCw)
            .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| pane.refresh_workbench(cx))),
        );
    }
    header
}

/// When there is no trusted local machine or SSH pane in the right rail, it displays the boot menu instead of falling back to browsing the host's local directory.
///
/// @author kongweiguang
fn render_compact_no_terminal_target(theme: ThemeTokens) -> AnyElement {
    div()
        .id("files-no-current-terminal-target")
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .child(crate::ui_surface::panel_empty_state(
            theme,
            gpui_kit::assets::IconName::FolderOpen,
            locale::text(
                "当前终端没有可用的文件目标",
                "The current terminal has no available file target",
            ),
            Some(locale::text(
                "聚焦已就绪的本机或 SSH 终端即可浏览其文件。",
                "Focus a ready local or SSH terminal to browse its files.",
            )),
        ))
        .into_any_element()
}

/// Differentiate between errors and warnings/active notifications. Use clear error semantics and alert icons to distinguish between successful failures and validation failures.
///
/// @author kongweiguang
fn operation_status_visual(
    status: &str,
    has_directory_error: bool,
    theme: ThemeTokens,
) -> (IconName, gpui_kit::Hsla) {
    if has_directory_error {
        return (IconName::CircleAlert, theme.error);
    }
    let is_warning_or_progress = status.contains("已取消")
        || status.contains("cancelled")
        || status.contains("canceled")
        || status.contains("正在")
        || status.contains("Deleting")
        || status.contains("confirming")
        || status.contains("正在确认")
        || status.contains("部分");
    if is_warning_or_progress {
        (IconName::CircleAlert, theme.warning)
    } else {
        (IconName::CircleAlert, theme.error)
    }
}

/// Required feedback can be enabled or disabled at will. Normal successes are indicated through the
/// object’s status, with no additional footer information required. Errors are handled by retrying
/// immediately upon detection. Failures during list, tree view, or list refresh operations share
/// the same entry point.
///
/// @author kongweiguang
fn render_status(
    pane: &FilesPane,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> Option<AnyElement> {
    let status = pane.visible_operation_status()?.to_owned();
    let side = if pane.compact_layout {
        1
    } else {
        pane.active_side
    };
    // The retry mechanism only applies to directories that have not yet been displayed in the interface. If an internal error occurs, a second entry will not be created.
    let directory_retry = if pane.directory_error_is_inline() {
        None
    } else {
        pane.panels[side].directory_error.clone()
    };
    let (status_icon, status_color) =
        operation_status_visual(&status, directory_retry.is_some(), theme);
    let status_tooltip = status.clone();
    let show_details = pane.visible_operation_status().is_some_and(|status| {
        pane.status_details_expanded
            || status.len() > 36
            || status.contains('\n')
            || status.contains("未入队")
            || status.contains("Not queued")
            || status.contains("失败项")
            || status.contains("Failed items")
    });
    let expanded = pane.status_details_expanded;
    let details_button = show_details.then(|| {
        Button::new("files-status-details")
            .compact()
            .ghost()
            .label(if expanded {
                locale::text("收起", "Hide")
            } else {
                locale::text("详情", "Details")
            })
            .accessibility_label(if expanded {
                locale::text("收起完整操作详情", "Hide full operation details")
            } else {
                locale::text("展开完整操作详情", "Show full operation details")
            })
            .tab_stop(true)
            .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
                pane.status_details_expanded = !pane.status_details_expanded;
                cx.notify();
            }))
    });
    Some(
        div()
            .w_full()
            .min_h(theme.metrics.row_height)
            .flex_shrink_0()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap / 2.)
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_size(theme.text_xs)
            .text_color(status_color)
            .child(div().flex_shrink_0().child(status_icon))
            .child(
                div()
                    .id("files-operation-status-summary")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .tooltip(move |window, cx| {
                        Tooltip::new(status_tooltip.clone()).build(window, cx)
                    })
                    .child(status),
            )
            .children(details_button)
            .children(directory_retry.map(|error| {
                Button::new("files-retry-directory")
                    .compact()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .label(locale::text("重试", "Retry"))
                    .accessibility_label(locale::text(
                        "重新读取当前目录",
                        "Retry current directory",
                    ))
                    .tooltip(error)
                    .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                        pane.retry_panel_load(side, cx);
                    }))
            }))
            .children(pane.status.as_ref().map(|_| {
                Button::new("files-dismiss-status")
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label(locale::text("关闭操作提示", "Dismiss operation message"))
                    .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
                        pane.status = None;
                        pane.status_details_expanded = false;
                        cx.notify();
                    }))
            }))
            .into_any_element(),
    )
}

/// Place details of batch failures and cancellations in a bounded scrolling area, to avoid leaving
/// only truncated error summaries in the narrow sidebar status bar. The details and summaries use
/// the same source, and directory errors are not written repeatedly into the business feedback
/// status.
///
/// @author kongweiguang
fn render_status_details(pane: &FilesPane, theme: ThemeTokens) -> Option<AnyElement> {
    if !pane.status_details_expanded {
        return None;
    }
    let status = pane.visible_operation_status()?;
    Some(
        div()
            .id("files-status-details-panel")
            .w_full()
            .max_h(px(144.))
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .overflow_y_scroll()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.materials.panel)
            .text_size(theme.text_sm)
            .text_color(theme.foreground)
            .role(gpui_kit::Role::Region)
            .aria_label(locale::text("完整操作结果", "Full operation result"))
            .child(status.to_owned())
            .into_any_element(),
    )
}

/// The icon buttons for the file workspace are uniformly equipped with tooltips, accessible names, and compact clickable sizes.
///
/// @author kongweiguang
pub(super) fn icon_button(
    id: impl Into<ElementId>,
    icon: IconName,
    label: SharedString,
    disabled: bool,
) -> Button {
    icon_button_without_tooltip(id, icon, label.clone(), disabled).tooltip(label)
}

/// Reuse the common button semantics, and allow the caller to adjust the size based on the sharing density. This prevents unnecessary hardcoding of width and height values.
///
/// @author kongweiguang
pub(super) fn icon_button_without_tooltip(
    id: impl Into<ElementId>,
    icon: IconName,
    label: SharedString,
    disabled: bool,
) -> Button {
    crate::ui_button::icon_button(id, icon, label).disabled(disabled)
}

/// The icon for the complete kit shares the same path of construction as the compatible icons. It follows the same semantic rules as the shared lightweight “ghost” icon buttons.
///
/// @author kongweiguang
fn asset_icon_button(
    id: impl Into<ElementId>,
    icon: gpui_kit::assets::IconName,
    label: SharedString,
    disabled: bool,
) -> Button {
    crate::ui_button::icon_button(id, icon, label.clone())
        .disabled(disabled)
        .tooltip(label)
}

/// The top bar provides a brief description of the names of the selected endpoints on both sides. Unselected endpoints are clearly indicated, to prevent the total list from becoming too long due to the use of empty entries or meaningless data.
///
/// @author kongweiguang
fn endpoint_pair_label(pane: &FilesPane) -> String {
    format!(
        "{} ↔ {}",
        side_endpoint_label(pane, 0),
        side_endpoint_label(pane, 1)
    )
}

/// It will prioritize displaying the saved host-readable names. If no target is selected, it will clearly return "No selection" instead of leaving a placeholder for the internal local machine.
///
/// @author kongweiguang
fn side_endpoint_label(pane: &FilesPane, side: usize) -> String {
    if pane.host_picker.enabled && pane.host_picker.target_unselected[side] {
        return locale::text("未选择", "Not selected").to_string();
    }
    let endpoint = &pane.panels[side].endpoint;
    match endpoint {
        FileEndpoint::Local { .. } => locale::text("本机", "This device").to_string(),
        FileEndpoint::Remote { host_id, .. } => pane
            .host_picker
            .hosts
            .iter()
            .find(|host| &host.id == host_id)
            .map(|host| host.name.clone())
            .unwrap_or_else(|| pane.target_names.display(endpoint).compact),
        FileEndpoint::Container { .. } => pane.target_names.display(endpoint).compact,
    }
}

/// Unique short labels for representing the state of queues. The protocol status is not directly displayed on the interface.
///
/// @author kongweiguang
fn transfer_status(status: TransferStatus) -> gpui_kit::SharedString {
    match status {
        TransferStatus::Queued => locale::text("等待", "Queued"),
        TransferStatus::Connecting => locale::text("连接中", "Connecting"),
        TransferStatus::Transferring => locale::text("传输中", "Transferring"),
        TransferStatus::WaitingForRecovery => locale::text("等待恢复", "Waiting to recover"),
        TransferStatus::Committing => locale::text("提交中", "Committing"),
        TransferStatus::Cancelling => locale::text("取消中", "Cancelling"),
        TransferStatus::Succeeded => locale::text("已完成", "Completed"),
        TransferStatus::Unchanged => locale::text("无变更", "No changes"),
        TransferStatus::Skipped => locale::text("已跳过", "Skipped"),
        TransferStatus::Failed => locale::text("失败", "Failed"),
        TransferStatus::Cancelled => locale::text("已取消", "Cancelled"),
    }
}

/// The number of confirmed bytes is displayed in KiB units. For unknown total quantities, pseudo-progress percentages are not displayed.
///
/// @author kongweiguang
fn format_size(size: Option<u64>) -> String {
    match size {
        Some(bytes) if bytes >= 1024 * 1024 => {
            format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
        }
        Some(bytes) if bytes >= 1024 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        Some(bytes) => format!("{bytes} B"),
        None => String::new(),
    }
}

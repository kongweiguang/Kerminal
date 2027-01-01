//! Server information overview, resource details, process rankings, and status pages for zero-detonation events.
//!
//! @author kongweiguang

mod format;
mod plot;
mod resources;

pub(in crate::features::operations) use super::super::state::ServerNetworkFilter;
use super::super::state::{
    SectionPhase, ServerInfoMetricSample, ServerInfoPanel, network_rate_label,
};
use super::super::{OperationsView, ServerInfoRefreshInterval};
use super::localized_text;
use crate::theme::ThemeTokens;
pub(in crate::features::operations) use format::ServerProcessSort;
pub(super) use format::operations_target_label;
use format::{
    dynamic_rate_max, memory_pair, network_peak_label, percent, percentage_label,
    server_bytes_label, server_disk_percent, server_gpu_utilization, server_header_primary_title,
    server_header_status_tooltip, server_header_target_tooltip, server_load_pair_label,
    server_memory_percent, server_panel_control_state, server_refresh_disabled, server_root_disk,
    server_sampling_color, server_sampling_status, server_section_page, server_system_summary,
    server_timestamp_label, server_uptime_label, should_render_server_feedback,
};
use gpui_kit::{
    ClickEvent, Context, ElementId, IntoElement, SharedString,
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Selectable,
        button::{Button, ButtonVariants},
        collapsible::Collapsible,
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_core::model::operations::{ServerInfoSnapshot, ServerInfoTarget};
use plot::{
    SERVER_METRIC_PLOT_HEIGHT_PX, ServerHistoryPlotSpec, ServerMetricTileData, ServerPlotUnit,
    has_plottable_series, server_history_plot, server_metric_pair, server_metric_tile,
    server_percentage_meter,
};
use resources::server_resource_line;

const HEADER_STATUS_DOT_SIZE_PX: f32 = 7.0;

/// The server tab shares the same height as the filter segmentation button. This arrangement allows for smoother scaling of `px(4.0)` literals when the density changes.
///
/// @author kongweiguang
pub(super) fn server_segment_height(theme: ThemeTokens) -> gpui_kit::Pixels {
    theme.metrics.control_height - theme.metrics.gap * 0.5
}

/// The "Server Segmentation" tab and filtering buttons have been unified, eliminating the need for multiple copies of selected items, rounded corners, and font sizes.
///
/// @author kongweiguang
pub(super) fn server_segment_button(
    id: impl Into<ElementId>,
    label: SharedString,
    selected: bool,
    is_tab: bool,
    theme: ThemeTokens,
) -> Button {
    let button = Button::new(id)
        .compact()
        .ghost()
        .flex_1()
        .h(server_segment_height(theme))
        .rounded(theme.radius_sm)
        .text_size(theme.text_xs)
        .line_height(relative(1.4));
    let button = if is_tab {
        button.selected(selected)
    } else {
        button.toggled(selected)
    };
    button
        .when(selected, |button| {
            button
                .bg(theme.panel)
                .text_color(theme.foreground)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
        })
        .when(!selected, |button| button.text_color(theme.muted))
        .label(label)
}

impl OperationsView {
    /// The header in the right rail uses the same target and fixed height status bar as the full
    /// page. When there is already a snapshot, no additional feedback bar is mounted, thereby
    /// completely eliminating the Y-coordinate fluctuations during sampling refresh, failure, or
    /// cancellation.
    ///
    /// @author kongweiguang
    pub(super) fn render_server(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snapshot = self.server.data().cloned();
        let data_opacity = self.fixed_data_entrance_opacity();
        let show_empty_state = should_render_server_feedback(&self.server);
        let target = snapshot
            .as_ref()
            .map_or(&self.server_info_target, |snapshot| &snapshot.target);

        let mut body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.25)
            .child(self.render_server_header(snapshot.as_ref(), target, theme, cx));

        if show_empty_state {
            body = body.child(self.render_server_empty_state(theme, cx));
        } else if let Some(snapshot) = snapshot {
            let data = match self.server_info_panel {
                ServerInfoPanel::Overview => self
                    .render_server_overview(&snapshot, theme, cx)
                    .into_any_element(),
                ServerInfoPanel::Resources => self
                    .render_server_resources(&snapshot, theme, cx)
                    .into_any_element(),
                ServerInfoPanel::Processes => self
                    .render_server_processes(&snapshot, theme, cx)
                    .into_any_element(),
            };
            // Only the sampled text should be displayed; the page header, target status, tabs, and refresh controls should remain with their original brightness levels.
            body = body.child(
                div()
                    .w_full()
                    .when(data_opacity < 1.0, |data| data.opacity(data_opacity))
                    .child(data),
            );
        }

        server_section_page(
            body,
            theme,
            self.compact_layout,
            self.section_selection.is_fixed(),
        )
    }

    /// The compact header directly displays the host name/connection name (the tooltip provides
    /// additional information such as the endpoint and HostId). The status indicators, single-line
    /// status/time information, and refresh interval are all arranged horizontally at the same
    /// height. Background polling occurs silently, without any visual disturbances or disabling of
    /// the refresh mechanism. The tab uses shared segments for reuse.
    ///
    /// @author kongweiguang
    fn render_server_header(
        &self,
        snapshot: Option<&ServerInfoSnapshot>,
        target: &ServerInfoTarget,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let phase = self.server.phase();
        let target_available = self.operation_target_available();
        let background_refreshing = self.server_background_refreshing();
        let paused_after_failures = self.server_refresh_interval
            != ServerInfoRefreshInterval::Manual
            && super::super::actions::server_monitor_paused_after_failures(
                self.server_consecutive_failures,
            );
        let mono_font = cx.theme().mono_font_family.clone();

        let primary_title = server_header_primary_title(
            target,
            snapshot,
            &self.host_display_names,
            &self.host_subtitles,
            target_available,
        );
        let target_tooltip = server_header_target_tooltip(
            target,
            snapshot,
            &self.host_display_names,
            &self.host_subtitles,
            target_available,
        );
        let target_accessible_label = target_tooltip.clone();

        let sampling_status = if target_available {
            server_sampling_status(
                phase,
                self.server_refresh_interval,
                background_refreshing,
                paused_after_failures,
            )
        } else {
            crate::locale::text("当前目标不可用", "Target unavailable")
        };
        let status_indicator_color = if target_available {
            server_sampling_color(
                theme,
                phase,
                self.server_refresh_interval,
                background_refreshing,
                paused_after_failures,
            )
        } else {
            theme.monitor_error
        };
        let status_text_color =
            if !target_available || (phase == SectionPhase::Failed && !paused_after_failures) {
                theme.monitor_error
            } else {
                theme.muted
            };
        let sampled_at = snapshot.and_then(|snapshot| snapshot.sample_times.fast_at_unix_ms);
        let timestamp_text = sampled_at.map(|ts| server_timestamp_label(Some(ts)));
        let status_tooltip = server_header_status_tooltip(
            phase,
            self.server_refresh_interval,
            target_available,
            self.server.error(),
            sampled_at,
            background_refreshing,
            paused_after_failures,
        );

        let foreground_loading = phase == SectionPhase::Loading && !background_refreshing;
        let refresh = Button::new("operations-server-refresh")
            .compact()
            .ghost()
            .w(theme.metrics.control_height)
            .h(theme.metrics.control_height)
            .icon(IconName::RefreshCw)
            .loading_icon(IconName::RefreshCw)
            .loading(foreground_loading)
            .accessibility_label(crate::locale::text("刷新服务器信息", "Refresh server info"))
            .tooltip(crate::locale::text("刷新服务器信息", "Refresh server info"))
            .disabled(server_refresh_disabled(
                phase,
                target_available,
                background_refreshing,
            ))
            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.load_server(cx)));

        let title_row = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .id("operations-server-target-label")
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .tooltip(move |window, cx| {
                        Tooltip::new(target_tooltip.clone()).build(window, cx)
                    })
                    .aria_label(target_accessible_label)
                    .child(
                        Icon::new(IconName::Activity)
                            .text_color(theme.accent)
                            .size(theme.metrics.icon_size),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(theme.text_sm)
                            .line_height(relative(1.4))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .truncate()
                            .child(primary_title),
                    ),
            )
            .child(refresh);

        // Fixed-height single-line status slot: Failed, cancel, and refresh the status points and text in place with an offset of 0px from the Y coordinate of the text.
        let status_row = div()
            .w_full()
            .h(theme.metrics.control_height)
            .mt(theme.metrics.gap * 0.5)
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .id("operations-server-sampling-status")
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap * 0.75)
                    .tooltip(move |window, cx| {
                        Tooltip::new(status_tooltip.clone()).build(window, cx)
                    })
                    .child(
                        div()
                            .size(px(HEADER_STATUS_DOT_SIZE_PX))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(status_indicator_color),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_shrink_1()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .text_color(status_text_color)
                            .truncate()
                            .child(sampling_status),
                    )
                    .when_some(timestamp_text, |row, time| {
                        row.child(
                            div()
                                .id("operations-server-last-updated")
                                .flex_shrink_0()
                                .font_family(mono_font)
                                .text_size(theme.text_xs)
                                .line_height(relative(1.4))
                                .text_color(theme.muted)
                                .child(format!("· {time}")),
                        )
                    }),
            )
            .child(self.render_server_refresh_intervals(theme, cx));

        crate::ui_surface::panel_header(theme)
            .id("operations-server-header")
            .w_full()
            .flex_col()
            .items_stretch()
            .gap_0()
            .px_0()
            .pt_0()
            .pb(theme.metrics.gap * 1.25)
            .child(title_row)
            .child(status_row)
            .child(
                div()
                    .w_full()
                    .mt(theme.metrics.gap)
                    .flex()
                    .items_center()
                    .child(self.render_server_tabs(theme, cx)),
            )
    }

    /// When there is no snapshot, a shared `panel_empty_state` is used in the main text area to
    /// represent the first load, when the target is unavailable or a retry occurs. No raw text bar
    /// is displayed below the page header.
    ///
    /// @author kongweiguang
    fn render_server_empty_state(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let target_available = self.operation_target_available();
        let phase = self.server.phase();

        let (icon, title, detail, action_label) = if !target_available {
            (
                IconName::Activity,
                crate::locale::text("当前目标不可用", "Target unavailable"),
                Some(crate::locale::text(
                    "请选择 SSH 主机或切回有效终端以查看系统监控。",
                    "Select an SSH host or switch to an active terminal to monitor this target.",
                )),
                None,
            )
        } else {
            match phase {
                SectionPhase::Loading => (
                    IconName::Activity,
                    crate::locale::text("正在采集系统信息…", "Collecting system metrics…"),
                    Some(crate::locale::text(
                        "首次采样完成后将展示实时趋势与资源明细。",
                        "Live trends and resource details will appear after the first sample.",
                    )),
                    None,
                ),
                SectionPhase::Failed => {
                    let reason = self
                        .server
                        .error()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(|text| SharedString::from(text.to_owned()))
                        .unwrap_or_else(|| {
                            crate::locale::text(
                                "无法读取当前目标的系统监控数据。",
                                "Unable to collect system metrics for this target.",
                            )
                        });
                    (
                        IconName::CircleAlert,
                        crate::locale::text("采集系统信息失败", "Failed to load system metrics"),
                        Some(reason),
                        Some(crate::locale::text("重试", "Retry")),
                    )
                }
                SectionPhase::Cancelled => (
                    IconName::Activity,
                    crate::locale::text("采样已取消", "Sampling cancelled"),
                    Some(crate::locale::text(
                        "可以重新采集当前目标的系统监控数据。",
                        "You can retry collecting system metrics for this target.",
                    )),
                    Some(crate::locale::text("重试", "Retry")),
                ),
                SectionPhase::NotLoaded | SectionPhase::Ready => (
                    IconName::Activity,
                    crate::locale::text("尚未读取服务器信息", "Waiting for first sample"),
                    Some(crate::locale::text(
                        "点击下方按钮立即采集 CPU、内存、磁盘与网络状态。",
                        "Sample CPU, memory, disk, and network metrics now.",
                    )),
                    Some(crate::locale::text("立即采集", "Sample now")),
                ),
            }
        };

        let mut empty = crate::ui_surface::panel_empty_state(theme, icon, title, detail)
            .id("operations-server-empty-state")
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.tool_panel_border)
            .bg(theme.content_surface());

        if let Some(label) = action_label {
            empty = empty.child(
                Button::new("operations-server-empty-retry")
                    .compact()
                    .outline()
                    .h(theme.metrics.control_height)
                    .icon(IconName::RefreshCw)
                    .label(label)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.load_server(cx))),
            );
        }

        empty
    }

    /// On the overview page, there is a focus on 2×2 dynamic trend charts (for
    /// CPU/memory/downloads/upload), a summary of compact root disks and runtime, summary cards for
    /// GPUs/NPUs that are displayed as needed, as well as a system information card that is
    /// collapsed by default. A stable ID is retained for native acceptance purposes, with
    /// screenshots taken only after real data is available.
    ///
    /// @author kongweiguang
    fn render_server_overview(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let has_accelerators = !snapshot.gpus.is_empty() || !snapshot.npus.is_empty();

        div()
            .id("operations-server-overview-content")
            .debug_selector(|| "operations-server-overview-content".to_owned())
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(self.render_server_history(snapshot, theme, mono_font.clone()))
            .child(render_overview_storage_and_uptime(
                snapshot,
                theme,
                mono_font.clone(),
            ))
            .when(has_accelerators, |body| {
                body.child(self.render_overview_accelerators(snapshot, theme, mono_font.clone()))
            })
            .child(self.render_server_system_details(snapshot, theme, mono_font, cx))
    }

    /// 2×2 Core Dynamic Trend Grid: CPU (including Load 1m/5m), memory (including used/total
    /// amount), downstream and upstream traffic (including peak scale). Completely eliminates the
    /// placeholder charts with blank dashed lines for Disk/GPU metrics.
    ///
    /// @author kongweiguang
    fn render_server_history(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
    ) -> impl IntoElement {
        let fast = self.server_history.samples();
        let latest = fast.back().copied();
        let cpu_points = fast
            .iter()
            .map(|sample| ServerInfoMetricSample {
                sampled_at_unix_ms: sample.sampled_at_unix_ms,
                value: sample.cpu_percent,
            })
            .collect::<Vec<_>>();
        let memory_points = fast
            .iter()
            .map(|sample| ServerInfoMetricSample {
                sampled_at_unix_ms: sample.sampled_at_unix_ms,
                value: sample.memory_percent,
            })
            .collect::<Vec<_>>();
        let receive_points = fast
            .iter()
            .map(|sample| ServerInfoMetricSample {
                sampled_at_unix_ms: sample.sampled_at_unix_ms,
                value: sample.receive_bytes_per_second,
            })
            .collect::<Vec<_>>();
        let transmit_points = fast
            .iter()
            .map(|sample| ServerInfoMetricSample {
                sampled_at_unix_ms: sample.sampled_at_unix_ms,
                value: sample.transmit_bytes_per_second,
            })
            .collect::<Vec<_>>();

        let receive_plot_max = dynamic_rate_max(&receive_points).unwrap_or(1.0);
        let transmit_plot_max = dynamic_rate_max(&transmit_points).unwrap_or(1.0);
        let load_pair = server_load_pair_label(&snapshot.cpu.load_average);
        let mem_pair = memory_pair(snapshot.memory.used_bytes, snapshot.memory.total_bytes);
        let rx_peak = network_peak_label(&receive_points);
        let tx_peak = network_peak_label(&transmit_points);

        let cpu = server_metric_tile(
            ServerMetricTileData {
                id: "cpu",
                icon: IconName::Cpu,
                title: crate::locale::text("CPU", "CPU").to_string(),
                current: percentage_label(snapshot.cpu.usage_percent),
                sublabel_prefix: Some(crate::locale::text("负载", "Load").to_string()),
                sublabel_value: load_pair,
                sublabel_tooltip: None,
                unit: ServerPlotUnit::Percent,
                samples: cpu_points,
                minimum: 0.0,
                maximum: 100.0,
                accent: theme.accent,
            },
            theme,
            mono_font.clone(),
        );
        let memory = server_metric_tile(
            ServerMetricTileData {
                id: "memory",
                icon: IconName::MemoryStick,
                title: crate::locale::text("内存", "Memory").to_string(),
                current: percentage_label(server_memory_percent(&snapshot.memory)),
                sublabel_prefix: None,
                sublabel_value: mem_pair,
                sublabel_tooltip: None,
                unit: ServerPlotUnit::Percent,
                samples: memory_points,
                minimum: 0.0,
                maximum: 100.0,
                accent: theme.primary,
            },
            theme,
            mono_font.clone(),
        );
        let receive = server_metric_tile(
            ServerMetricTileData {
                id: "receive",
                icon: IconName::ArrowDown,
                title: crate::locale::text("下行", "Receive").to_string(),
                current: network_rate_label(
                    latest.and_then(|sample| sample.receive_bytes_per_second),
                ),
                sublabel_prefix: None,
                sublabel_value: rx_peak,
                sublabel_tooltip: None,
                unit: ServerPlotUnit::BytesPerSecond,
                samples: receive_points,
                minimum: 0.0,
                maximum: receive_plot_max,
                accent: theme.success,
            },
            theme,
            mono_font.clone(),
        );
        let transmit = server_metric_tile(
            ServerMetricTileData {
                id: "transmit",
                icon: IconName::ArrowUp,
                title: crate::locale::text("上行", "Transmit").to_string(),
                current: network_rate_label(
                    latest.and_then(|sample| sample.transmit_bytes_per_second),
                ),
                sublabel_prefix: None,
                sublabel_value: tx_peak,
                sublabel_tooltip: None,
                unit: ServerPlotUnit::BytesPerSecond,
                samples: transmit_points,
                minimum: 0.0,
                maximum: transmit_plot_max,
                accent: theme.warning,
            },
            theme,
            mono_font,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.tool_panel_border)
            .bg(theme.content_surface())
            .child(server_metric_pair(cpu, memory, theme, false))
            .child(server_metric_pair(receive, transmit, theme, true))
    }

    /// The summary of the acceleration card is dynamically displayed on the overview page only when a GPU or NPU device is detected. When there is historical data available, real-time curves will be shown.
    ///
    /// @author kongweiguang
    fn render_overview_accelerators(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
    ) -> impl IntoElement {
        let gpu_samples = self
            .server_history
            .gpu_samples()
            .iter()
            .copied()
            .collect::<Vec<_>>();
        let gpu_avg = server_gpu_utilization(
            &snapshot.gpu_probe_status,
            snapshot.sample_times.gpu_at_unix_ms,
            snapshot.gpus.iter().map(|gpu| gpu.utilization_percent),
        );
        let show_gpu_plot =
            !snapshot.gpus.is_empty() && has_plottable_series(&gpu_samples, 0.0, 100.0);

        let mut card = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap * 1.25)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.tool_panel_border)
            .bg(theme.content_surface());

        if !snapshot.gpus.is_empty() {
            let gpu_trailing = gpu_avg.map_or_else(
                || {
                    crate::locale::text(
                        format!("{} 张", snapshot.gpus.len()),
                        format!("{} GPUs", snapshot.gpus.len()),
                    )
                    .to_string()
                },
                |avg| percentage_label(Some(avg)),
            );
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(
                                Icon::new(IconName::Gpu)
                                    .size(theme.metrics.icon_size * 0.875)
                                    .text_color(theme.accent),
                            )
                            .child(localized_text("GPU", "GPU")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(gpu_trailing),
                    ),
            );
            if show_gpu_plot {
                card = card.child(server_history_plot(
                    ServerHistoryPlotSpec {
                        id: ElementId::from("operations-server-plot-overview-gpu"),
                        series_label: crate::locale::text("GPU", "GPU"),
                        unit: ServerPlotUnit::Percent,
                        samples: gpu_samples,
                        minimum: 0.0,
                        maximum: 100.0,
                        line: theme.accent,
                        height_px: SERVER_METRIC_PLOT_HEIGHT_PX,
                    },
                    theme,
                ));
            } else if gpu_avg.is_some() {
                card = card.child(server_percentage_meter(gpu_avg, theme));
            }
            for (index, gpu) in snapshot.gpus.iter().enumerate() {
                let model = gpu.model.as_deref().unwrap_or(&gpu.id).to_owned();
                let value = format!(
                    "{}{}",
                    memory_pair(gpu.memory_used_bytes, gpu.memory_total_bytes),
                    gpu.utilization_percent
                        .map_or_else(String::new, |value| format!(" · {}", percent(Some(value))),),
                );
                let is_last = index + 1 == snapshot.gpus.len() && snapshot.npus.is_empty();
                card = card.child(server_resource_line(
                    format!("overview-gpu-{index}"),
                    model,
                    value,
                    true,
                    is_last,
                    theme,
                    mono_font.clone(),
                ));
            }
        }

        if !snapshot.npus.is_empty() {
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .when(!snapshot.gpus.is_empty(), |row| {
                        row.pt(theme.metrics.gap * 0.5)
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(
                                Icon::new(IconName::CircuitBoard)
                                    .size(theme.metrics.icon_size * 0.875)
                                    .text_color(theme.accent),
                            )
                            .child(localized_text("NPU", "NPU")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .text_color(theme.muted)
                            .child(
                                crate::locale::text(
                                    format!("{} 张", snapshot.npus.len()),
                                    format!("{} NPUs", snapshot.npus.len()),
                                )
                                .to_string(),
                            ),
                    ),
            );
            for (index, npu) in snapshot.npus.iter().enumerate() {
                let model = npu.model.as_deref().unwrap_or(&npu.id).to_owned();
                let value = format!(
                    "HBM {} / {} · {}",
                    server_bytes_label(npu.hbm_used_bytes),
                    server_bytes_label(npu.hbm_total_bytes),
                    percent(npu.aicore_percent),
                );
                let is_last = index + 1 == snapshot.npus.len();
                card = card.child(server_resource_line(
                    format!("overview-npu-{index}"),
                    model,
                    value,
                    true,
                    is_last,
                    theme,
                    mono_font.clone(),
                ));
            }
        }

        card
    }

    /// The system static information card uses `Collapsible` for default folding. The title row
    /// displays a concise summary of the operating system. When expanded, the host name, operating
    /// system, architecture, and kernel are displayed. Values are truncated, and Tooltips are
    /// provided to prevent overflow in narrow columns.
    ///
    /// @author kongweiguang
    fn render_server_system_details(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let expanded = self.server_system_details_expanded;
        let summary = server_system_summary(snapshot);
        let summary_tooltip = SharedString::from(summary.clone());

        let trigger = div()
            .id("operations-server-system-details-toggle")
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .cursor_pointer()
            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                view.toggle_server_system_details_expanded(cx);
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap * 0.75)
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(theme.metrics.icon_size * 0.875)
                        .text_color(theme.muted),
                    )
                    .child(localized_text("系统信息", "System")),
            )
            .child(
                div()
                    .id("operations-server-system-summary")
                    .min_w_0()
                    .flex_1()
                    .text_right()
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.muted)
                    .truncate()
                    .tooltip(move |window, cx| {
                        Tooltip::new(summary_tooltip.clone()).build(window, cx)
                    })
                    .child(summary),
            );

        let details_content = div()
            .w_full()
            .mt(theme.metrics.gap)
            .pt(theme.metrics.gap * 0.5)
            .border_t_1()
            .border_color(theme.tool_panel_border)
            .flex()
            .flex_col()
            .child(server_resource_line(
                "sys-hostname",
                localized_text("主机名", "Hostname"),
                snapshot.hostname.as_deref().unwrap_or("—").to_owned(),
                false,
                false,
                theme,
                mono_font.clone(),
            ))
            .child(server_resource_line(
                "sys-os",
                localized_text("系统", "OS"),
                snapshot
                    .operating_system
                    .as_deref()
                    .unwrap_or("—")
                    .to_owned(),
                false,
                false,
                theme,
                mono_font.clone(),
            ))
            .child(server_resource_line(
                "sys-arch",
                localized_text("架构", "Architecture"),
                snapshot.architecture.as_deref().unwrap_or("—").to_owned(),
                true,
                false,
                theme,
                mono_font.clone(),
            ))
            .child(server_resource_line(
                "sys-kernel",
                crate::locale::text("内核", "Kernel").to_string(),
                snapshot.kernel.as_deref().unwrap_or("—").to_owned(),
                true,
                true,
                theme,
                mono_font,
            ));

        Collapsible::new()
            .open(expanded)
            .w_full()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap * 1.25)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.tool_panel_border)
            .bg(theme.content_surface())
            .child(trigger)
            .content(details_content)
    }

    /// Tab reuse and sharing `segmented_tab_bar` with rounded corners; temporary filtering/sorting mechanisms are cleared when pages are switched between.
    ///
    /// @author kongweiguang
    fn render_server_tabs(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = crate::ui_surface::segmented_tab_bar(theme).w_full();
        for (panel, zh, en, id) in [
            (ServerInfoPanel::Overview, "概览", "Overview", "overview"),
            (ServerInfoPanel::Resources, "资源", "Resources", "resources"),
            (ServerInfoPanel::Processes, "进程", "Processes", "processes"),
        ] {
            let selected = self.server_info_panel == panel;
            let button = server_segment_button(
                format!("operations-server-tab-{id}"),
                crate::locale::text(zh, en),
                selected,
                true,
                theme,
            )
            .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                if view.server_info_panel != panel {
                    let (network_filter, process_sort) = server_panel_control_state(
                        view.server_info_panel,
                        panel,
                        view.server_network_filter,
                        view.server_process_sort,
                    );
                    view.server_info_panel = panel;
                    view.server_network_filter = network_filter;
                    view.server_process_sort = process_sort;
                    cx.notify();
                }
            }));
            row = row.child(button);
        }
        row
    }

    /// The interval trigger scales automatically with the size of the interface, and remains at the same height as the status bar. The periodic updates are still handled by the original monitoring driver.
    ///
    /// @author kongweiguang
    fn render_server_refresh_intervals(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.server_refresh_interval;
        let (zh, en) = selected.label();
        let entity = cx.entity().clone();
        Button::new("operations-server-refresh-interval-picker")
            .debug_selector(|| "rr-system-interval".into())
            .compact()
            .ghost()
            .outline()
            .w(theme.metrics.control_height * 2.35)
            .flex_shrink_0()
            .h(theme.metrics.control_height)
            .dropdown_caret(true)
            .label(crate::locale::text(zh, en))
            .dropdown_menu(move |mut menu, _, _| {
                menu = crate::ui_popup::dropdown_menu(menu, theme);
                for interval in ServerInfoRefreshInterval::OPTIONS {
                    let (zh, en) = interval.label();
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(crate::locale::text(zh, en))
                            .checked(interval == selected)
                            .on_click(move |_, _, app| {
                                entity.update(app, |view, cx| {
                                    view.set_server_refresh_interval(interval, cx);
                                });
                            }),
                    );
                }
                menu
            })
            .offset(px(6.0))
            .into_any_element()
    }
}

/// The overview page displays a compact progress bar for the root disk usage (including used space/total capacity and color indicators), along with a summary card showing the running time.
///
/// @author kongweiguang
fn render_overview_storage_and_uptime(
    snapshot: &ServerInfoSnapshot,
    theme: ThemeTokens,
    mono_font: SharedString,
) -> impl IntoElement {
    let root_disk = server_root_disk(&snapshot.disks);
    let root_percent = root_disk.and_then(server_disk_percent);
    let root_title = root_disk.map_or_else(
        || localized_text("根磁盘", "Root disk"),
        |disk| format!("{} ({})", localized_text("根磁盘", "Root disk"), disk.mount),
    );
    let root_usage = root_disk.map_or_else(
        || "—".to_owned(),
        |disk| memory_pair(disk.used_bytes, disk.total_bytes),
    );
    let root_tooltip = SharedString::from(format!(
        "{root_title} · {} · {root_usage}",
        percentage_label(root_percent)
    ));
    let uptime_text = server_uptime_label(snapshot.uptime_seconds);

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.25)
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.tool_panel_border)
        .bg(theme.content_surface())
        .child(
            div()
                .id("operations-server-overview-root-disk")
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 0.75)
                .tooltip(move |window, cx| Tooltip::new(root_tooltip.clone()).build(window, cx))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap * 0.75)
                                .text_size(theme.text_xs)
                                .line_height(relative(1.4))
                                .text_color(theme.muted)
                                .child(
                                    Icon::new(IconName::HardDrive)
                                        .size(theme.metrics.icon_size * 0.875)
                                        .text_color(theme.accent),
                                )
                                .child(div().min_w_0().truncate().child(root_title)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap * 0.75)
                                .font_family(mono_font.clone())
                                .text_size(theme.text_xs)
                                .line_height(relative(1.4))
                                .child(div().text_right().text_color(theme.muted).child(root_usage))
                                .child(
                                    div()
                                        .text_right()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(percentage_label(root_percent)),
                                ),
                        ),
                )
                .child(server_percentage_meter(root_percent, theme)),
        )
        .child(
            div()
                .w_full()
                .pt(theme.metrics.gap)
                .border_t_1()
                .border_color(theme.tool_panel_border)
                .flex()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap * 0.75)
                        .text_size(theme.text_xs)
                        .line_height(relative(1.4))
                        .text_color(theme.muted)
                        .child(
                            Icon::new(IconName::Clock)
                                .size(theme.metrics.icon_size * 0.875)
                                .text_color(theme.muted),
                        )
                        .child(localized_text("运行时间", "Uptime")),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_right()
                        .font_family(mono_font)
                        .text_size(theme.text_xs)
                        .line_height(relative(1.4))
                        .text_color(theme.foreground)
                        .truncate()
                        .child(uptime_text),
                ),
        )
}

#[cfg(test)]
use super::super::state::{
    ServerDiskFilter, ServerNetworkRole, filtered_disks, filtered_network_rates,
    is_virtual_disk_filesystem, network_interface_role,
};
#[cfg(test)]
use format::{
    SERVER_PROCESS_DEFAULT_LIMIT, SERVER_PROCESS_EXPANDED_LIMIT, compare_server_processes,
    server_device_count_label, server_page_title, server_process_summary_label,
    server_processes_for_display, server_rate_label, server_ssh_endpoint_subtitle,
    server_target_label, server_target_subtitle,
};
#[cfg(test)]
use plot::{format_plot_sample_value, nearest_valid_sample_index};

#[cfg(test)]
#[path = "../../../../tests/unit/operations_render_server.rs"]
mod tests;

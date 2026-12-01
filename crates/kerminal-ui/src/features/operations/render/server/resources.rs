//! 服务器资源明细页与进程排行页的折叠披露和结构化呈现。
//!
//! @author kongweiguang

use super::super::super::OperationsView;
use super::super::super::state::{
    ServerDiskFilter, ServerInfoMetricSample, ServerNetworkFilter, filtered_disks,
    filtered_network_rates, network_interface_role,
};
use super::super::localized_text;
use super::format::{
    SERVER_NETWORK_DISPLAY_LIMIT, SERVER_PROCESS_DEFAULT_LIMIT, SERVER_PROCESS_EXPANDED_LIMIT,
    ServerProcessSort, memory_pair, network_role_label, numeric_list, percent, percentage_label,
    probe_sample_label, server_bytes_label, server_device_count_label, server_disk_percent,
    server_memory_percent, server_process_percent, server_process_summary_label,
    server_processes_for_display, server_rate_label,
};
use super::plot::{
    SERVER_RESOURCE_PLOT_HEIGHT_PX, ServerHistoryPlotSpec, ServerPlotUnit, has_plottable_series,
    server_history_plot, server_percentage_meter,
};
use crate::theme::ThemeTokens;
use gpui_kit::{
    ClickEvent, Context, ElementId, IntoElement, SharedString,
    assets::IconName,
    component::{
        ActiveTheme, Icon,
        button::{Button, ButtonVariants},
        collapsible::Collapsible,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_domain::operations::{ServerInfoProbeStatus, ServerInfoSnapshot};

const PROCESS_METRIC_COLUMN_WIDTH_PX: f32 = 64.0;

impl OperationsView {
    /// 资源页按“CPU → 内存 → 磁盘 → 网络 → GPU/NPU”分级排序；有 GPU/NPU 设备时前置展示，
    /// 无设备时沉底为单行摘要，CPU 核心与长网络列表支持原地折叠披露。
    ///
    /// @author kongweiguang
    pub(super) fn render_server_resources(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let cpu = self.render_cpu_resource_card(snapshot, theme, mono_font.clone(), cx);
        let memory = self.render_memory_resource_card(snapshot, theme, mono_font.clone());
        let disks = self.render_disk_resource_card(snapshot, theme, mono_font.clone(), cx);
        let network = self.render_network_resource_card(snapshot, theme, mono_font.clone(), cx);

        let has_gpus = !snapshot.gpus.is_empty();
        let has_npus = !snapshot.npus.is_empty();
        let active_gpu =
            has_gpus.then(|| self.render_active_gpu_card(snapshot, theme, mono_font.clone()));
        let active_npu =
            has_npus.then(|| render_active_npu_card(snapshot, theme, mono_font.clone()));
        let collapsed_accelerator_summary = (!has_gpus
            || (!has_npus && snapshot.npu_probe_status != ServerInfoProbeStatus::NotSampled))
            .then(|| render_collapsed_accelerator_summary(snapshot, has_gpus, has_npus, theme));

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(cpu)
            .child(memory)
            .children(active_gpu)
            .children(active_npu)
            .child(disks)
            .child(network)
            .children(collapsed_accelerator_summary)
    }

    /// 渲染 CPU 资源卡：总体水位、实时曲线、型号/核心/负载，以及默认折叠的各核心明细网格。
    ///
    /// @author kongweiguang
    fn render_cpu_resource_card(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let cpu_history = self
            .server_history
            .samples()
            .iter()
            .map(|sample| ServerInfoMetricSample {
                sampled_at_unix_ms: sample.sampled_at_unix_ms,
                value: sample.cpu_percent,
            })
            .collect::<Vec<_>>();

        let core_usages = snapshot
            .cpu
            .per_core_percent
            .iter()
            .filter_map(|usage| *usage)
            .filter(|usage| usage.is_finite())
            .collect::<Vec<_>>();
        let has_cores = !core_usages.is_empty();

        let mut cpu_body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(server_percentage_meter(snapshot.cpu.usage_percent, theme))
            .child(server_history_plot(
                ServerHistoryPlotSpec {
                    id: ElementId::from("operations-server-plot-resource-cpu"),
                    series_label: crate::locale::text("CPU", "CPU"),
                    unit: ServerPlotUnit::Percent,
                    samples: cpu_history,
                    minimum: 0.0,
                    maximum: 100.0,
                    line: theme.accent,
                    height_px: SERVER_RESOURCE_PLOT_HEIGHT_PX,
                },
                theme,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(server_resource_line(
                        "cpu-model",
                        localized_text("型号", "Model"),
                        snapshot.cpu.model.as_deref().unwrap_or("—").to_owned(),
                        false,
                        false,
                        theme,
                        mono_font.clone(),
                    ))
                    .child(server_resource_line(
                        "cpu-cores",
                        localized_text("核心", "Cores"),
                        if snapshot.cpu.per_core_percent.is_empty() {
                            "—".to_owned()
                        } else {
                            crate::locale::text(
                                format!("{} 核", snapshot.cpu.per_core_percent.len()),
                                format!("{} cores", snapshot.cpu.per_core_percent.len()),
                            )
                            .to_string()
                        },
                        true,
                        false,
                        theme,
                        mono_font.clone(),
                    ))
                    .child(server_resource_line(
                        "cpu-load",
                        crate::locale::text("负载", "Load").to_string(),
                        numeric_list(&snapshot.cpu.load_average),
                        true,
                        !has_cores,
                        theme,
                        mono_font.clone(),
                    )),
            );

        if has_cores {
            let expanded = self.server_cpu_cores_expanded;
            let trigger_label = crate::locale::text(
                format!("各核心明细 ({} 核)", core_usages.len()),
                format!("Per-core details ({} cores)", core_usages.len()),
            );
            let mut cores_grid = div()
                .w_full()
                .grid()
                .grid_cols(4)
                .gap_x(theme.metrics.gap * 1.25)
                .gap_y(theme.metrics.gap)
                .pt(theme.metrics.gap);
            for (index, usage) in core_usages.iter().copied().enumerate() {
                let clamped = usage.clamp(0.0, 100.0);
                cores_grid = cores_grid.child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap * 0.5)
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .font_family(mono_font.clone())
                                .text_size(theme.text_xs)
                                .line_height(relative(1.3))
                                .text_color(theme.muted)
                                .child(format!("C{index}"))
                                .child(
                                    div()
                                        .text_right()
                                        .text_color(theme.foreground)
                                        .child(format!("{}%", clamped.round())),
                                ),
                        )
                        .child(server_percentage_meter(Some(clamped), theme)),
                );
            }
            let collapsible = Collapsible::new()
                .open(expanded)
                .w_full()
                .child(
                    Button::new("operations-server-cpu-cores-toggle")
                        .compact()
                        .ghost()
                        .w_full()
                        .h(theme.metrics.control_height - px(4.0))
                        .px_0()
                        .justify_start()
                        .icon(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .label(trigger_label)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.toggle_server_cpu_cores_expanded(cx);
                        })),
                )
                .content(cores_grid);
            cpu_body = cpu_body.child(collapsible);
        }

        server_resource_card(
            IconName::Cpu,
            theme.accent,
            localized_text("CPU", "CPU"),
            percentage_label(snapshot.cpu.usage_percent),
            Some(mono_font),
            cpu_body,
            theme,
        )
    }

    /// 渲染内存资源卡：总体水位、实时曲线与可用/缓存/Swap 明细。
    ///
    /// @author kongweiguang
    fn render_memory_resource_card(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
    ) -> impl IntoElement {
        let memory_history = self
            .server_history
            .samples()
            .iter()
            .map(|sample| ServerInfoMetricSample {
                sampled_at_unix_ms: sample.sampled_at_unix_ms,
                value: sample.memory_percent,
            })
            .collect::<Vec<_>>();
        let body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(server_percentage_meter(
                server_memory_percent(&snapshot.memory),
                theme,
            ))
            .child(server_history_plot(
                ServerHistoryPlotSpec {
                    id: ElementId::from("operations-server-plot-resource-memory"),
                    series_label: crate::locale::text("内存", "Memory"),
                    unit: ServerPlotUnit::Percent,
                    samples: memory_history,
                    minimum: 0.0,
                    maximum: 100.0,
                    line: theme.primary,
                    height_px: SERVER_RESOURCE_PLOT_HEIGHT_PX,
                },
                theme,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(server_resource_line(
                        "mem-available",
                        localized_text("可用", "Available"),
                        server_bytes_label(snapshot.memory.available_bytes),
                        true,
                        false,
                        theme,
                        mono_font.clone(),
                    ))
                    .child(server_resource_line(
                        "mem-cached",
                        crate::locale::text("缓存", "Cached").to_string(),
                        server_bytes_label(snapshot.memory.cached_bytes),
                        true,
                        false,
                        theme,
                        mono_font.clone(),
                    ))
                    .child(server_resource_line(
                        "mem-swap",
                        "Swap".to_owned(),
                        memory_pair(
                            snapshot.memory.swap_used_bytes,
                            snapshot.memory.swap_total_bytes,
                        ),
                        true,
                        true,
                        theme,
                        mono_font.clone(),
                    )),
            );

        server_resource_card(
            IconName::MemoryStick,
            theme.primary,
            localized_text("内存", "Memory"),
            memory_pair(snapshot.memory.used_bytes, snapshot.memory.total_bytes),
            Some(mono_font),
            body,
            theme,
        )
    }

    /// 渲染磁盘/文件系统资源卡：接入“主要 / 全部”筛选过滤虚拟挂载，并展示水位进度条与等宽容量。
    ///
    /// @author kongweiguang
    fn render_disk_resource_card(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected_filter = self.server_disk_filter;
        let visible_disks = filtered_disks(&snapshot.disks, selected_filter);
        let total_disks = snapshot.disks.len();
        let primary_count = filtered_disks(&snapshot.disks, ServerDiskFilter::Primary).len();
        let show_filter = total_disks > primary_count;

        let mut disk_body = div().w_full().flex().flex_col().gap(theme.metrics.gap);
        if show_filter {
            let mut filter_bar = crate::ui_surface::segmented_tab_bar(theme).w_full();
            for (filter, zh, en, id) in [
                (ServerDiskFilter::Primary, "主要", "Primary", "primary"),
                (ServerDiskFilter::All, "全部", "All", "all"),
            ] {
                let is_selected = selected_filter == filter;
                let label = if filter == ServerDiskFilter::All {
                    crate::locale::text(
                        format!("{zh} ({total_disks})"),
                        format!("{en} ({total_disks})"),
                    )
                } else {
                    crate::locale::text(zh, en)
                };
                filter_bar = filter_bar.child(
                    Button::new(format!("operations-server-disk-filter-{id}"))
                        .compact()
                        .ghost()
                        .flex_1()
                        .h(theme.metrics.control_height - px(4.0))
                        .rounded(theme.radius_sm)
                        .text_size(theme.text_xs)
                        .line_height(relative(1.4))
                        .toggled(is_selected)
                        .when(is_selected, |button| {
                            button
                                .bg(theme.panel)
                                .text_color(theme.foreground)
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                        })
                        .when(!is_selected, |button| button.text_color(theme.muted))
                        .label(label)
                        .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                            view.set_server_disk_filter(filter, cx);
                        })),
                );
            }
            disk_body = disk_body.child(filter_bar);
        }

        if visible_disks.is_empty() {
            disk_body = disk_body.child(server_resource_empty_state(
                if snapshot.disk_probe_status == ServerInfoProbeStatus::Available {
                    localized_text("未发现可用挂载项", "No readable mounts found")
                } else {
                    probe_sample_label(
                        &snapshot.disk_probe_status,
                        snapshot.sample_times.slow_at_unix_ms,
                    )
                },
                theme,
            ));
        } else {
            let mut list = div().w_full().flex().flex_col();
            let count = visible_disks.len();
            for (index, disk) in visible_disks.into_iter().enumerate() {
                let pct = server_disk_percent(disk);
                let usage_text = memory_pair(disk.used_bytes, disk.total_bytes);
                let tooltip_text = SharedString::from(format!(
                    "{} ({}) · {} · {usage_text}",
                    disk.mount,
                    disk.filesystem,
                    percentage_label(pct)
                ));
                let row = div()
                    .id(("operations-server-disk-row", index))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap * 0.5)
                    .py(theme.metrics.gap)
                    .when(index + 1 < count, |row| {
                        row.border_b_1().border_color(theme.tool_panel_border)
                    })
                    .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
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
                                    .text_size(theme.text_xs)
                                    .line_height(relative(1.4))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(disk.mount.clone()),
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
                                    .child(
                                        div()
                                            .text_right()
                                            .text_color(theme.muted)
                                            .child(usage_text),
                                    )
                                    .child(
                                        div()
                                            .text_right()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(percentage_label(pct)),
                                    ),
                            ),
                    )
                    .child(server_percentage_meter(pct, theme));
                list = list.child(row);
            }
            disk_body = disk_body.child(list);
        }

        let trailing = if total_disks > 0 {
            crate::locale::text(format!("{total_disks} 项"), format!("{total_disks}")).to_string()
        } else {
            String::new()
        };
        server_resource_card(
            IconName::HardDrive,
            theme.accent,
            localized_text("文件系统", "Filesystems"),
            trailing,
            Some(mono_font),
            disk_body,
            theme,
        )
    }

    /// 渲染网络接口资源卡：沿用主要/全部/虚拟筛选，超过 6 项时由 `server_net_expanded` 控制折叠展开。
    ///
    /// @author kongweiguang
    fn render_network_resource_card(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected_filter = self.server_network_filter;
        let mut filter_control = crate::ui_surface::segmented_tab_bar(theme).w_full();
        for (filter, zh, en, id) in [
            (ServerNetworkFilter::Primary, "主要", "Primary", "primary"),
            (ServerNetworkFilter::All, "全部", "All", "all"),
            (ServerNetworkFilter::Virtual, "虚拟", "Virtual", "virtual"),
        ] {
            let is_selected = selected_filter == filter;
            let option = Button::new(format!("operations-server-network-filter-{id}"))
                .compact()
                .ghost()
                .flex_1()
                .h(theme.metrics.control_height - px(4.0))
                .rounded(theme.radius_sm)
                .text_size(theme.text_xs)
                .line_height(relative(1.4))
                .toggled(is_selected)
                .when(is_selected, |button| {
                    button
                        .bg(theme.panel)
                        .text_color(theme.foreground)
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                })
                .when(!is_selected, |button| button.text_color(theme.muted))
                .label(crate::locale::text(zh, en))
                .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                    view.server_network_filter = filter;
                    cx.notify();
                }));
            filter_control = filter_control.child(option);
        }

        let network_rates = filtered_network_rates(
            &snapshot.network_rates,
            &snapshot.network_counters,
            selected_filter,
        );
        let mut network_body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 0.5)
            .child(filter_control);

        if network_rates.is_empty() {
            network_body = network_body.child(server_resource_empty_state(
                if snapshot.network_probe_status == ServerInfoProbeStatus::Available {
                    if snapshot.network_rates.is_empty() {
                        localized_text("未发现网卡", "No interfaces found")
                    } else {
                        localized_text("当前筛选没有网卡", "No interfaces in this filter")
                    }
                } else {
                    probe_sample_label(
                        &snapshot.network_probe_status,
                        snapshot.sample_times.fast_at_unix_ms,
                    )
                },
                theme,
            ));
        } else {
            let total = network_rates.len();
            let expanded = self.server_net_expanded;
            let visible_count = if expanded {
                total
            } else {
                total.min(SERVER_NETWORK_DISPLAY_LIMIT)
            };
            let has_toggle = total > SERVER_NETWORK_DISPLAY_LIMIT;
            let mut list = div().w_full().flex().flex_col();
            for (index, rate) in network_rates.into_iter().take(visible_count).enumerate() {
                let role = network_interface_role(&rate.name);
                let reset_label = if rate.counter_reset {
                    localized_text(" · 计数器重置", " · counter reset")
                } else {
                    String::new()
                };
                let value = format!(
                    "↓ {} · ↑ {}{reset_label}",
                    server_rate_label(rate.rx_bytes_per_second),
                    server_rate_label(rate.tx_bytes_per_second),
                );
                let last_row = index + 1 == visible_count && !has_toggle;
                list = list.child(server_resource_line(
                    format!("net-{index}"),
                    format!("{} · {}", rate.name, network_role_label(role)),
                    value,
                    true,
                    last_row,
                    theme,
                    mono_font.clone(),
                ));
            }
            network_body = network_body.child(list);

            if has_toggle {
                let remaining = total.saturating_sub(SERVER_NETWORK_DISPLAY_LIMIT);
                let toggle_label = if expanded {
                    crate::locale::text("收起部分接口", "Show fewer interfaces")
                } else {
                    crate::locale::text(
                        format!("展开其余 {remaining} 个接口"),
                        format!("Show {remaining} more interfaces"),
                    )
                };
                network_body = network_body.child(
                    Button::new("operations-server-net-expand-toggle")
                        .compact()
                        .ghost()
                        .w_full()
                        .h(theme.metrics.control_height - px(4.0))
                        .px_0()
                        .justify_center()
                        .icon(if expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .label(toggle_label)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.toggle_server_net_expanded(cx);
                        })),
                );
            }
        }

        server_resource_card(
            IconName::Network,
            theme.success,
            localized_text("网络接口", "Network interfaces"),
            String::new(),
            None,
            network_body,
            theme,
        )
    }

    /// 仅在探测到 GPU 设备时前置渲染详细 GPU 资源卡；存在历史采样时同时绘出真实趋势曲线。
    ///
    /// @author kongweiguang
    fn render_active_gpu_card(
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
        let show_plot = has_plottable_series(&gpu_samples, 0.0, 100.0);

        let mut gpu_body = div().w_full().flex().flex_col().gap(theme.metrics.gap);
        if show_plot {
            gpu_body = gpu_body.child(server_history_plot(
                ServerHistoryPlotSpec {
                    id: ElementId::from("operations-server-plot-resource-gpu"),
                    series_label: crate::locale::text("GPU", "GPU"),
                    unit: ServerPlotUnit::Percent,
                    samples: gpu_samples,
                    minimum: 0.0,
                    maximum: 100.0,
                    line: theme.accent,
                    height_px: SERVER_RESOURCE_PLOT_HEIGHT_PX,
                },
                theme,
            ));
        }

        let count = snapshot.gpus.len();
        let mut list = div().w_full().flex().flex_col();
        for (index, gpu) in snapshot.gpus.iter().enumerate() {
            let model = gpu.model.as_deref().unwrap_or(&gpu.id).to_owned();
            let vram = memory_pair(gpu.memory_used_bytes, gpu.memory_total_bytes);
            let util_label = gpu.utilization_percent.map_or_else(
                || localized_text("仅静态识别", "Static only"),
                |value| percent(Some(value)),
            );
            let tooltip_text = SharedString::from(format!("{model} · {vram} · {util_label}"));
            let row = div()
                .id(("operations-server-gpu-row", index))
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 0.5)
                .py(theme.metrics.gap)
                .when(index + 1 < count, |row| {
                    row.border_b_1().border_color(theme.tool_panel_border)
                })
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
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
                                .text_size(theme.text_xs)
                                .line_height(relative(1.4))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(model),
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
                                .child(div().text_right().text_color(theme.muted).child(vram))
                                .child(
                                    div()
                                        .text_right()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(util_label),
                                ),
                        ),
                )
                .when(gpu.utilization_percent.is_some(), |row| {
                    row.child(server_percentage_meter(gpu.utilization_percent, theme))
                });
            list = list.child(row);
        }
        gpu_body = gpu_body.child(list);

        server_resource_card(
            IconName::Gpu,
            theme.accent,
            localized_text("GPU", "GPU"),
            server_device_count_label(
                snapshot.gpus.len(),
                "张显卡",
                "GPUs",
                &snapshot.gpu_probe_status,
                snapshot.sample_times.gpu_at_unix_ms,
            ),
            Some(mono_font),
            gpu_body,
            theme,
        )
    }

    /// 进程页先按当前选定列对全量进程排序再截断；默认 8 条，超过时允许展开至 25 条。
    ///
    /// @author kongweiguang
    pub(super) fn render_server_processes(
        &self,
        snapshot: &ServerInfoSnapshot,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let processes = server_processes_for_display(
            &snapshot.processes,
            self.server_process_sort,
            self.server_processes_expanded,
        );
        let mono_font = cx.theme().mono_font_family.clone();
        let displayed_count = processes.len();
        let total_candidates = snapshot.processes.len();
        let can_expand = total_candidates > SERVER_PROCESS_DEFAULT_LIMIT;

        let mut rows = div().w_full().flex().flex_col();
        if processes.is_empty() {
            rows = rows.child(server_resource_empty_state(
                if snapshot.process_probe_status == ServerInfoProbeStatus::Available {
                    localized_text("未返回进程排行", "No process data returned")
                } else {
                    probe_sample_label(
                        &snapshot.process_probe_status,
                        snapshot.sample_times.slow_at_unix_ms,
                    )
                },
                theme,
            ));
        } else {
            let cpu_selected = self.server_process_sort == ServerProcessSort::Cpu;
            let memory_selected = self.server_process_sort == ServerProcessSort::Memory;
            let cpu_label = if cpu_selected { "CPU ↓" } else { "CPU" };
            let mem_label = if memory_selected {
                crate::locale::text("内存 ↓", "Mem ↓")
            } else {
                crate::locale::text("内存", "Mem")
            };
            let cpu_sort = Button::new("operations-server-process-sort-cpu")
                .compact()
                .ghost()
                .w(px(PROCESS_METRIC_COLUMN_WIDTH_PX))
                .h(theme.metrics.control_height - px(8.0))
                .px_0()
                .justify_end()
                .text_size(theme.text_xs)
                .line_height(relative(1.35))
                .toggled(cpu_selected)
                .when(cpu_selected, |button| {
                    button
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                })
                .when(!cpu_selected, |button| button.text_color(theme.muted))
                .label(cpu_label)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.server_process_sort = ServerProcessSort::Cpu;
                    cx.notify();
                }));
            let memory_sort = Button::new("operations-server-process-sort-memory")
                .compact()
                .ghost()
                .w(px(PROCESS_METRIC_COLUMN_WIDTH_PX))
                .h(theme.metrics.control_height - px(8.0))
                .px_0()
                .justify_end()
                .text_size(theme.text_xs)
                .line_height(relative(1.35))
                .toggled(memory_selected)
                .when(memory_selected, |button| {
                    button
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                })
                .when(!memory_selected, |button| button.text_color(theme.muted))
                .label(mem_label)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.server_process_sort = ServerProcessSort::Memory;
                    cx.notify();
                }));

            rows = rows.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .pb(theme.metrics.gap * 0.75)
                    .border_b_1()
                    .border_color(theme.tool_panel_border)
                    .text_size(theme.text_xs)
                    .line_height(relative(1.35))
                    .text_color(theme.muted)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(localized_text("进程", "Process")),
                    )
                    .child(cpu_sort)
                    .child(memory_sort),
            );

            for (index, process) in processes.iter().enumerate() {
                let process_tooltip =
                    SharedString::from(format!("{} (PID {})", process.name, process.pid));
                let last_row = index + 1 == displayed_count && !can_expand;
                let row = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .py(theme.metrics.gap)
                    .when(!last_row, |row| {
                        row.border_b_1().border_color(theme.tool_panel_border)
                    })
                    .child(
                        div()
                            .id(("operations-server-process-name", process.pid as usize))
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_0()
                            .tooltip(move |window, cx| {
                                Tooltip::new(process_tooltip.clone()).build(window, cx)
                            })
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .line_height(relative(1.4))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(process.name.clone()),
                            )
                            .child(
                                div()
                                    .text_color(theme.muted)
                                    .font_family(mono_font.clone())
                                    .text_size(theme.text_xs)
                                    .line_height(relative(1.3))
                                    .child(format!("PID {}", process.pid)),
                            ),
                    )
                    .child(
                        div()
                            .w(px(PROCESS_METRIC_COLUMN_WIDTH_PX))
                            .flex_shrink_0()
                            .text_right()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .font_family(mono_font.clone())
                            .text_color(if cpu_selected {
                                theme.foreground
                            } else {
                                theme.muted
                            })
                            .child(server_process_percent(process.cpu_percent)),
                    )
                    .child(
                        div()
                            .w(px(PROCESS_METRIC_COLUMN_WIDTH_PX))
                            .flex_shrink_0()
                            .text_right()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .font_family(mono_font.clone())
                            .text_color(if memory_selected {
                                theme.foreground
                            } else {
                                theme.muted
                            })
                            .child(server_bytes_label(process.memory_bytes)),
                    );
                rows = rows.child(row);
            }

            if can_expand {
                let expanded = self.server_processes_expanded;
                let max_visible = total_candidates.min(SERVER_PROCESS_EXPANDED_LIMIT);
                let remaining = max_visible.saturating_sub(SERVER_PROCESS_DEFAULT_LIMIT);
                let toggle_label = if expanded {
                    crate::locale::text("收起至前 8 条", "Show top 8")
                } else {
                    crate::locale::text(
                        format!("展开其余 {remaining} 个进程"),
                        format!("Show {remaining} more processes"),
                    )
                };
                rows = rows.child(
                    Button::new("operations-server-processes-expand-toggle")
                        .compact()
                        .ghost()
                        .w_full()
                        .h(theme.metrics.control_height - px(4.0))
                        .px_0()
                        .justify_center()
                        .icon(if expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .label(toggle_label)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.toggle_server_processes_expanded(cx);
                        })),
                );
            }
        }

        let summary = server_process_summary_label(
            snapshot.process_count,
            snapshot.running_process_count,
            crate::locale::current_language(),
        );
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(server_resource_card(
                IconName::Activity,
                theme.accent,
                localized_text("进程", "Processes"),
                summary,
                Some(mono_font),
                rows,
                theme,
            ))
    }
}

/// 仅在探测到 NPU 设备时前置渲染加速卡明细，使用语义字号与等宽数值对齐。
///
/// @author kongweiguang
fn render_active_npu_card(
    snapshot: &ServerInfoSnapshot,
    theme: ThemeTokens,
    mono_font: SharedString,
) -> impl IntoElement {
    let mut npu_body = div().w_full().flex().flex_col();
    let count = snapshot.npus.len();
    for (index, npu) in snapshot.npus.iter().enumerate() {
        let mut health_detail = npu
            .health
            .clone()
            .unwrap_or_else(|| localized_text("状态未知", "Unknown state"));
        if let Some(temperature) = npu.temperature_celsius {
            health_detail.push_str(&format!(" · {temperature:.0}°C"));
        }
        if let Some(power) = npu.power_watts {
            health_detail.push_str(&format!(" · {power:.1} W"));
        }
        let mut row = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 0.5)
            .py(theme.metrics.gap)
            .when(index + 1 < count, |row| {
                row.border_b_1().border_color(theme.tool_panel_border)
            })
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
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .truncate()
                            .child(npu.model.as_deref().unwrap_or(&npu.id).to_owned()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .text_color(theme.muted)
                            .child(format!("NPU {}", npu.id)),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .font_family(mono_font.clone())
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.muted)
                    .child(format!(
                        "HBM {} / {} · AICore {}",
                        server_bytes_label(npu.hbm_used_bytes),
                        server_bytes_label(npu.hbm_total_bytes),
                        percent(npu.aicore_percent),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.muted)
                    .child(health_detail),
            );
        if let Some(bus_id) = &npu.bus_id {
            row = row.child(
                div()
                    .w_full()
                    .font_family(mono_font.clone())
                    .text_size(theme.text_xs)
                    .line_height(relative(1.3))
                    .text_color(theme.muted)
                    .truncate()
                    .child(bus_id.clone()),
            );
        }
        npu_body = npu_body.child(row);
    }

    server_resource_card(
        IconName::CircuitBoard,
        theme.accent,
        localized_text("NPU", "NPU"),
        server_device_count_label(
            snapshot.npus.len(),
            "张加速卡",
            "accelerators",
            &snapshot.npu_probe_status,
            snapshot.sample_times.npu_at_unix_ms,
        ),
        Some(mono_font),
        npu_body,
        theme,
    )
}

/// 无 GPU/NPU 设备时沉底渲染为单行静默摘要，不以高空卡占用资源页首屏空间。
///
/// @author kongweiguang
fn render_collapsed_accelerator_summary(
    snapshot: &ServerInfoSnapshot,
    has_gpus: bool,
    has_npus: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    let show_npu = !has_npus && snapshot.npu_probe_status != ServerInfoProbeStatus::NotSampled;
    let title = match (!has_gpus, show_npu) {
        (true, true) => localized_text("GPU / NPU", "GPU / NPU"),
        (true, false) => localized_text("GPU", "GPU"),
        (false, true) => localized_text("NPU", "NPU"),
        (false, false) => localized_text("GPU", "GPU"),
    };
    let status = if !has_gpus {
        if snapshot.gpu_probe_status == ServerInfoProbeStatus::Available {
            localized_text("未发现可监控设备", "No monitorable device")
        } else {
            probe_sample_label(
                &snapshot.gpu_probe_status,
                snapshot.sample_times.gpu_at_unix_ms,
            )
        }
    } else if snapshot.npu_probe_status == ServerInfoProbeStatus::Available {
        localized_text("未发现可监控 NPU", "No monitorable NPU")
    } else {
        probe_sample_label(
            &snapshot.npu_probe_status,
            snapshot.sample_times.npu_at_unix_ms,
        )
    };
    let tooltip = SharedString::from(format!("{title} · {status}"));
    div()
        .id("operations-server-accelerator-summary")
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.tool_panel_border)
        .bg(theme.content_surface())
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .text_size(theme.text_xs)
                .line_height(relative(1.4))
                .text_color(theme.muted)
                .child(
                    Icon::new(if !has_gpus {
                        IconName::Gpu
                    } else {
                        IconName::CircuitBoard
                    })
                    .size(theme.metrics.icon_size * 0.875)
                    .text_color(theme.muted),
                )
                .child(title),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .text_right()
                .text_size(theme.text_xs)
                .line_height(relative(1.4))
                .text_color(theme.muted)
                .truncate()
                .child(status),
        )
}

/// 资源卡共享单层轻边框、语义图标色与等宽右对齐尾值，不重复套框或叠阴影。
///
/// @author kongweiguang
pub(super) fn server_resource_card(
    icon: IconName,
    icon_color: gpui_kit::Hsla,
    title: String,
    trailing: String,
    trailing_mono_font: Option<SharedString>,
    body: impl IntoElement,
    theme: ThemeTokens,
) -> impl IntoElement {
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
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap)
                .pb(theme.metrics.gap)
                .border_b_1()
                .border_color(theme.tool_panel_border)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .text_size(theme.text_xs)
                        .line_height(relative(1.4))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(
                            Icon::new(icon)
                                .size(theme.metrics.icon_size)
                                .text_color(icon_color),
                        )
                        .child(div().min_w_0().truncate().child(title)),
                )
                .when(!trailing.is_empty(), |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .text_right()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .when_some(trailing_mono_font, |value, font| value.font_family(font))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .truncate()
                            .child(trailing),
                    )
                }),
        )
        .child(body)
}

/// 信息行让标签保持自然宽度、值列弹性右对齐截断并附 Tooltip，末行不绘制多余底边线。
///
/// @author kongweiguang
pub(super) fn server_resource_line(
    id: impl Into<SharedString>,
    label: String,
    value: String,
    mono_value: bool,
    last_row: bool,
    theme: ThemeTokens,
    mono_font: SharedString,
) -> impl IntoElement {
    let tooltip_text = SharedString::from(value.clone());
    let row_id = id.into();
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .py(theme.metrics.gap * 0.75)
        .line_height(relative(1.4))
        .when(!last_row, |row| {
            row.border_b_1().border_color(theme.tool_panel_border)
        })
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "operations-server-resource-val-{row_id}"
                )))
                .min_w_0()
                .flex_1()
                .text_right()
                .text_size(theme.text_xs)
                .when(mono_value, |el| el.font_family(mono_font))
                .text_color(theme.foreground)
                .truncate()
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .child(value),
        )
}

/// 空状态保留采样结果或失败原因，不把“尚未返回”误画成零值。
///
/// @author kongweiguang
fn server_resource_empty_state(message: String, theme: ThemeTokens) -> impl IntoElement {
    div()
        .w_full()
        .py(theme.metrics.gap * 1.25)
        .text_size(theme.text_xs)
        .line_height(relative(1.4))
        .text_color(theme.muted)
        .child(message)
}

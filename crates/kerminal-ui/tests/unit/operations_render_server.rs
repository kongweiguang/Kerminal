//! Regression testing for server operation trends projection, zero-dropping feedback, disk filtering, and full process sorting.
//!
//! @author kongweiguang

use super::super::super::ServerInfoRefreshInterval;
use super::super::super::state::{
    SectionPhase, SectionState, ServerInfoMetricSample, ServerInfoPanel,
};
use super::super::is_fixed_compact_operations_panel;
use super::{
    SERVER_METRIC_PLOT_HEIGHT_PX, SERVER_PROCESS_DEFAULT_LIMIT, SERVER_PROCESS_EXPANDED_LIMIT,
    ServerDiskFilter, ServerNetworkFilter, ServerNetworkRole, ServerPlotUnit, ServerProcessSort,
    compare_server_processes, dynamic_rate_max, filtered_disks, filtered_network_rates,
    format_plot_sample_value, has_plottable_series, is_virtual_disk_filesystem,
    nearest_valid_sample_index, network_interface_role, network_peak_label,
    operations_target_label, percentage_label, server_bytes_label, server_device_count_label,
    server_disk_percent, server_gpu_utilization, server_header_primary_title,
    server_header_status_tooltip, server_load_pair_label, server_page_title,
    server_panel_control_state, server_process_summary_label, server_processes_for_display,
    server_rate_label, server_refresh_disabled, server_root_disk, server_sampling_status,
    server_ssh_endpoint_subtitle, server_target_label, server_target_subtitle,
    server_timestamp_label, server_uptime_label, should_render_server_feedback,
};
use crate::locale::UiLanguage;
use kerminal_core::model::identity::HostId;
use kerminal_core::model::operations::{
    ContainerRuntime, DiskSnapshot, NetworkRateSnapshot, ProcessSnapshot, ServerInfoProbeFailure,
    ServerInfoProbeStatus, ServerInfoTarget,
};
use std::collections::HashMap;

/// It is only used in this test file to revert to the stable HostId when the default name is not available.
///
/// @author kongweiguang
fn preferred_host_display_name<'a>(
    host_id: &'a HostId,
    names: &'a HashMap<HostId, gpui_kit::SharedString>,
) -> &'a str {
    names
        .get(host_id)
        .map(gpui_kit::SharedString::as_ref)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| host_id.as_str())
}

/// The fixed narrow column layout retains the header and text content in a flat format. The complete workbench still maintains its independent blocks and cards.
///
/// @author kongweiguang
#[test]
fn fixed_compact_operation_page_flattens_its_nested_surface() {
    assert!(is_fixed_compact_operations_panel(true, true));
    assert!(!is_fixed_compact_operations_panel(true, false));
    assert!(!is_fixed_compact_operations_panel(false, true));
}

/// The server’s header always retains the latest block information. If there are no targets or explicit front-end collection processes in place, the refresh button can be disabled. However, background polling will still occur silently, allowing the refresh button to be used when needed.
///
/// @author kongweiguang
#[test]
fn server_refresh_control_is_available_and_disabled_only_for_unsafe_states() {
    assert!(!server_refresh_disabled(SectionPhase::Ready, true, false));
    assert!(!server_refresh_disabled(SectionPhase::Ready, true, true));
    assert!(!server_refresh_disabled(SectionPhase::Loading, true, true));
    assert!(server_refresh_disabled(SectionPhase::Ready, false, false));
    assert!(server_refresh_disabled(SectionPhase::Loading, true, false));
}

/// The page title changes depending on the specific target type. This ensures that terms like “local”, “SSH”, and “container” are not grouped together under the same general category of pages.
///
/// @author kongweiguang
#[test]
fn server_page_title_tracks_local_ssh_and_container_targets() {
    let local = ServerInfoTarget::Local;
    let ssh_host_id = HostId::new();
    let ssh = ServerInfoTarget::Ssh {
        host_id: ssh_host_id.clone(),
    };
    let container = ServerInfoTarget::Container {
        host_id: Some(ssh_host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-123".to_owned(),
    };

    let local_title = server_page_title(&local).to_string();
    let ssh_title = server_page_title(&ssh).to_string();
    let container_title = server_page_title(&container).to_string();
    assert!(["本机服务器", "Local server"].contains(&local_title.as_str()));
    assert!(["远程服务器", "Remote server"].contains(&ssh_title.as_str()));
    assert!(["容器服务器", "Container server"].contains(&container_title.as_str()));
}

/// The main title at the top of each page directly displays the name of the saved connection or endpoint. No longer do these entries occupy the first line with more general titles like “Remote Server”.
///
/// @author kongweiguang
#[test]
fn header_primary_title_prefers_saved_connection_name_over_generic_type() {
    let host_id = HostId::new();
    let target = ServerInfoTarget::Ssh {
        host_id: host_id.clone(),
    };
    let mut names = HashMap::new();
    names.insert(host_id.clone(), "prod-api-01".into());
    let mut subtitles = HashMap::new();
    subtitles.insert(host_id.clone(), "root@10.0.0.10:22 · SSH".into());

    assert_eq!(
        server_header_primary_title(&target, None, &names, &subtitles, true).as_ref(),
        "prod-api-01"
    );

    names.clear();
    assert_eq!(
        server_header_primary_title(&target, None, &names, &subtitles, true).as_ref(),
        "root@10.0.0.10:22"
    );
}

/// The title remains unchanged, and only the directory is missing or empty. In such cases, the fallback protocol and stable ID are used.
///
/// @author kongweiguang
#[test]
fn operations_target_uses_saved_display_name_and_keeps_host_id_as_fallback() {
    let host_id = HostId::new();
    let target = ServerInfoTarget::Ssh {
        host_id: host_id.clone(),
    };
    let mut names = HashMap::new();
    names.insert(host_id.clone(), "r41 (隔离)".into());

    let display_name = preferred_host_display_name(&host_id, &names);
    assert_eq!(display_name, "r41 (隔离)");
    assert_eq!(operations_target_label(&host_id, &names), "r41 (隔离)");
    assert_eq!(
        server_target_label(&target, Some(display_name)),
        "r41 (隔离)"
    );
    assert_eq!(
        server_target_label(&target, None),
        format!("SSH · {}", host_id.as_str())
    );

    names.insert(host_id.clone(), "   ".into());
    assert_eq!(
        preferred_host_display_name(&host_id, &names),
        host_id.as_str()
    );
    assert_eq!(
        operations_target_label(&host_id, &names),
        format!("SSH · {}", host_id.as_str())
    );

    names.insert(host_id.clone(), "SSH · r41 隔离".into());
    assert_eq!(operations_target_label(&host_id, &names), "SSH · r41 隔离");
    assert_eq!(
        server_target_label(&target, Some("SSH · r41 隔离")),
        "SSH · r41 隔离"
    );
    let container = ServerInfoTarget::Container {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-1234567890".to_owned(),
    };
    assert_eq!(
        server_target_label(&container, Some("r41 (隔离)")),
        "r41 (隔离) · Docker · container-1234567890"
    );
}

/// Uptime is presented in concise terms, and since its duration is unknown, it remains empty. Therefore, it’s not possible to determine the meaning of “startup time”.
///
/// @author kongweiguang
#[test]
fn uptime_label_keeps_unknown_and_compact_duration_semantics() {
    assert_eq!(server_uptime_label(None), "—");
    assert!(["45 秒", "45s"].contains(&server_uptime_label(Some(45)).as_str()));
    assert!(["1 天 1 小时", "1d 1h"].contains(&server_uptime_label(Some(90_061)).as_str()));
}

/// Manual refresh, periodic sampling, background silent refresh, failure/cancelation and continuous failure circuit breaker pause states are clearly distinguished from each other. Background polling does not display the message “collecting data”.
///
/// @author kongweiguang
#[test]
fn server_sampling_status_respects_manual_periodic_and_background_modes() {
    let manual = server_sampling_status(
        SectionPhase::Ready,
        ServerInfoRefreshInterval::Manual,
        false,
        false,
    );
    let periodic = server_sampling_status(
        SectionPhase::Ready,
        ServerInfoRefreshInterval::ThreeSeconds,
        false,
        false,
    );
    let background = server_sampling_status(
        SectionPhase::Loading,
        ServerInfoRefreshInterval::ThreeSeconds,
        true,
        false,
    );
    assert!(["自动采集已暂停", "Automatic sampling paused"].contains(&manual.to_string().as_str()));
    assert!(["实时采集中", "Live sampling"].contains(&periodic.to_string().as_str()));
    assert!(["实时采集中", "Live sampling"].contains(&background.to_string().as_str()));

    let failed = server_sampling_status(
        SectionPhase::Failed,
        ServerInfoRefreshInterval::Manual,
        false,
        false,
    );
    assert!(["采样失败", "Sampling failed"].contains(&failed.to_string().as_str()));

    let paused = server_sampling_status(
        SectionPhase::Failed,
        ServerInfoRefreshInterval::ThreeSeconds,
        false,
        true,
    );
    assert!(["连续失败已暂停", "Paused after failures"].contains(&paused.to_string().as_str()));

    let cancelled = server_sampling_status(
        SectionPhase::Cancelled,
        ServerInfoRefreshInterval::Manual,
        false,
        false,
    );
    assert!(["已取消", "Cancelled"].contains(&cancelled.to_string().as_str()));

    let waiting = server_sampling_status(
        SectionPhase::NotLoaded,
        ServerInfoRefreshInterval::Manual,
        false,
        false,
    );
    assert!(["等待首次采样", "Waiting for first sample"].contains(&waiting.to_string().as_str()));

    let failed_tip = server_header_status_tooltip(
        SectionPhase::Failed,
        ServerInfoRefreshInterval::ThreeSeconds,
        true,
        Some("ssh timeout"),
        Some(1_700_000_000_000),
        false,
        false,
    );
    assert!(failed_tip.contains("ssh timeout"));

    let paused_tip = server_header_status_tooltip(
        SectionPhase::Failed,
        ServerInfoRefreshInterval::ThreeSeconds,
        true,
        Some("ssh timeout"),
        Some(1_700_000_000_000),
        false,
        true,
    );
    assert!(paused_tip.contains("ssh timeout"));
    assert!(paused_tip.contains("暂停") || paused_tip.contains("paused"));
}

/// Only after leaving the resource/progress page can the default values be restored. Operations performed on the same page do not discard the selections made by the user.
///
/// @author kongweiguang
#[test]
fn leaving_server_pages_resets_only_the_departing_panel_control() {
    let (network_filter, process_sort) = server_panel_control_state(
        ServerInfoPanel::Resources,
        ServerInfoPanel::Overview,
        ServerNetworkFilter::All,
        ServerProcessSort::Memory,
    );
    assert_eq!(network_filter, ServerNetworkFilter::Primary);
    assert_eq!(process_sort, ServerProcessSort::Memory);

    let (network_filter, process_sort) = server_panel_control_state(
        ServerInfoPanel::Processes,
        ServerInfoPanel::Resources,
        ServerNetworkFilter::Virtual,
        ServerProcessSort::Memory,
    );
    assert_eq!(network_filter, ServerNetworkFilter::Virtual);
    assert_eq!(process_sort, ServerProcessSort::Cpu);

    let (network_filter, process_sort) = server_panel_control_state(
        ServerInfoPanel::Resources,
        ServerInfoPanel::Resources,
        ServerNetworkFilter::Virtual,
        ServerProcessSort::Memory,
    );
    assert_eq!(network_filter, ServerNetworkFilter::Virtual);
    assert_eq!(process_sort, ServerProcessSort::Memory);
}

/// Use explicit language to verify the count projections of the main branch, and include English descriptions in the documentation. This helps prevent issues related to globally shared locales during concurrent operations.
///
/// @author kongweiguang
#[test]
fn process_summary_matches_the_main_count_projection() {
    assert_eq!(
        server_process_summary_label(None, None, UiLanguage::ZhCn),
        "-"
    );
    assert_eq!(
        server_process_summary_label(Some(15), None, UiLanguage::ZhCn),
        "15 个"
    );
    assert_eq!(
        server_process_summary_label(Some(15), None, UiLanguage::EnUs),
        "15"
    );
    assert_eq!(
        server_process_summary_label(Some(15), Some(14), UiLanguage::ZhCn),
        "15 个 / 运行 14"
    );
    assert_eq!(
        server_process_summary_label(Some(15), Some(14), UiLanguage::EnUs),
        "15 total / 14 running"
    );
}

/// The time display shows the local absolute time, and any missing or unrepresentable millisecond values are safely fallbacked.
///
/// @author kongweiguang
#[test]
fn server_timestamp_label_is_absolute_and_rejects_out_of_range_values() {
    assert_eq!(server_timestamp_label(None), "-");
    assert_eq!(server_timestamp_label(Some(u64::MAX)), "-");
    let label = server_timestamp_label(Some(1_700_000_000_000));
    assert_eq!(label.len(), 8);
    assert_eq!(&label[2..3], ":");
    assert_eq!(&label[5..6], ":");
}

/// Remote subtitles are displayed first, followed by endpoint metadata. Containers are also assigned their runtime information and unique IDs.
///
/// @author kongweiguang
#[test]
fn target_subtitle_prefers_endpoint_metadata_and_keeps_safe_fallbacks() {
    let host_id = HostId::new();
    let mut subtitles = HashMap::new();
    subtitles.insert(host_id.clone(), "root@192.0.2.1:22 · SSH".into());
    let target = ServerInfoTarget::Ssh {
        host_id: host_id.clone(),
    };
    assert_eq!(
        server_target_subtitle(&target, &subtitles, "Saved host"),
        "root@192.0.2.1:22"
    );
    assert_eq!(
        server_ssh_endpoint_subtitle("root@192.0.2.1:22 · SFTP"),
        "root@192.0.2.1:22 · SFTP"
    );
    assert_eq!(
        server_ssh_endpoint_subtitle("root@192.0.2.1:22 · SSH"),
        "root@192.0.2.1:22"
    );

    let container = ServerInfoTarget::Container {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-123".to_owned(),
    };
    assert_eq!(
        server_target_subtitle(&container, &subtitles, "Container host"),
        "root@192.0.2.1:22 · SSH · Docker · container-123"
    );
    assert_eq!(
        server_target_subtitle(&container, &HashMap::new(), "Container host"),
        "Container host"
    );
}

/// The number of devices is only rendered when the sampling is successful; failures or unsampled cases cannot be misinterpreted as zero cards.
///
/// @author kongweiguang
#[test]
fn device_count_remains_unknown_until_probe_completes() {
    let ready = server_device_count_label(
        0,
        "张",
        "devices",
        &ServerInfoProbeStatus::Available,
        Some(1_700_000_000_000),
    );
    assert!(["0 张", "0 devices"].contains(&ready.as_str()));

    let unknown =
        server_device_count_label(0, "张", "devices", &ServerInfoProbeStatus::NotSampled, None);
    assert!(["未采样", "Not sampled"].contains(&unknown.as_str()));
}

/// Role filtering is executed after the overall interface ranking. The Primary retains all physical network cards; if there are no physical network cards, the first non-loopback interface will be used as a fallback option.
///
/// @author kongweiguang
#[test]
fn network_filters_keep_physical_and_virtual_roles_distinct() {
    let rates = [
        network_rate("lo"),
        network_rate("eth2"),
        network_rate("docker0"),
        network_rate("ens18"),
        network_rate("tun0"),
        network_rate("veth123"),
    ];
    let counters = Vec::new();

    assert_eq!(network_interface_role("eth2"), ServerNetworkRole::Physical);
    assert_eq!(network_interface_role("docker0"), ServerNetworkRole::Bridge);
    assert_eq!(network_interface_role("tun0"), ServerNetworkRole::Tunnel);
    assert_eq!(
        network_interface_role("veth123"),
        ServerNetworkRole::Virtual
    );
    assert_eq!(network_interface_role("lo"), ServerNetworkRole::Loopback);
    assert_eq!(
        filtered_network_rates(&rates, &counters, ServerNetworkFilter::Primary)
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        ["eth2", "ens18"]
    );
    assert_eq!(
        filtered_network_rates(&rates, &counters, ServerNetworkFilter::All)
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        ["lo", "eth2", "docker0", "ens18", "tun0", "veth123"]
    );
    assert_eq!(
        filtered_network_rates(&rates, &counters, ServerNetworkFilter::Virtual)
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        ["docker0", "tun0", "veth123"]
    );

    let fallback = [network_rate("lo"), network_rate("docker0")];
    assert_eq!(
        filtered_network_rates(&fallback, &counters, ServerNetworkFilter::Primary)
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        ["docker0"]
    );
}

/// The disk filtering defaults to filtering tmpfs/devtmpfs/overlay/squashfs/loop, and reverts to the original list when all are mounted as virtual disks.
///
/// @author kongweiguang
#[test]
fn disk_filter_hides_virtual_filesystems_in_primary_mode_and_shows_all_in_all_mode() {
    assert!(is_virtual_disk_filesystem("tmpfs", "/run"));
    assert!(is_virtual_disk_filesystem("devtmpfs", "/dev"));
    assert!(is_virtual_disk_filesystem(
        "overlay",
        "/var/lib/docker/overlay2"
    ));
    assert!(is_virtual_disk_filesystem("squashfs", "/snap/core22/1"));
    assert!(is_virtual_disk_filesystem("/dev/loop0", "/snap/lxd/1"));
    assert!(!is_virtual_disk_filesystem("/dev/nvme0n1p2", "/"));

    let disks = [
        disk_with_fs("/dev/nvme0n1p2", "/", 40, 100, 60),
        disk_with_fs("tmpfs", "/run", 1, 10, 9),
        disk_with_fs("overlay", "/var/lib/docker/overlay2/abc", 5, 100, 95),
        disk_with_fs("/dev/sdb1", "/data", 20, 200, 180),
        disk_with_fs("/dev/loop1", "/snap/core/1", 1, 1, 0),
    ];

    let primary = filtered_disks(&disks, ServerDiskFilter::Primary);
    assert_eq!(
        primary
            .iter()
            .map(|item| item.mount.as_str())
            .collect::<Vec<_>>(),
        ["/", "/data"]
    );

    let all = filtered_disks(&disks, ServerDiskFilter::All);
    assert_eq!(all.len(), 5);

    let only_virtual = [disk_with_fs("tmpfs", "/run", 1, 10, 9)];
    assert_eq!(
        filtered_disks(&only_virtual, ServerDiskFilter::Primary)
            .iter()
            .map(|item| item.mount.as_str())
            .collect::<Vec<_>>(),
        ["/run"]
    );
}

/// Both sorting methods in the process table place missing values at the end. If two processes have the same CPU usage, then stability is determined based on memory usage and PID.
///
/// @author kongweiguang
#[test]
fn process_sorting_is_descending_stable_and_keeps_unknowns_last() {
    let processes = vec![
        process(31, None, None),
        process(21, Some(115.0), Some(14 * 1024 * 1024 * 1024)),
        process(22, Some(115.0), Some(13 * 1024 * 1024 * 1024)),
        process(11, Some(3.0), Some(15 * 1024 * 1024 * 1024)),
    ];

    let mut by_cpu = processes.clone();
    by_cpu.sort_by(|left, right| compare_server_processes(left, right, ServerProcessSort::Cpu));
    assert_eq!(
        by_cpu.iter().map(|process| process.pid).collect::<Vec<_>>(),
        [21, 22, 11, 31]
    );

    let mut by_memory = processes;
    by_memory
        .sort_by(|left, right| compare_server_processes(left, right, ServerProcessSort::Memory));
    assert_eq!(
        by_memory
            .iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>(),
        [11, 21, 22, 31]
    );
    assert!(server_bytes_label(None) == "—");
    assert_eq!(server_bytes_label(Some(1024 * 1024 * 1024)), "1.0 GB");
}

/// Sorting by memory usage requires sorting all processes first, before any cuts are performed.
/// Processes with high memory consumption but low CPU utilization cannot be discarded prematurely.
/// By default, 8 processes are displayed; up to 25 processes can be displayed when the list is
/// expanded.
///
/// @author kongweiguang
#[test]
fn process_memory_sort_ranks_full_snapshot_before_truncating_and_respects_expand_limit() {
    let mut processes = (1..=30)
        .map(|pid| process(pid, Some((100 - pid) as f64), Some(pid as u64 * 1024)))
        .collect::<Vec<_>>();
    // It has the lowest CPU usage among all processes, but also consumes the most memory. Therefore, it must be ranked first in terms of memory usage.
    processes.push(process(99, Some(0.1), Some(8 * 1024 * 1024 * 1024)));

    let collapsed = server_processes_for_display(&processes, ServerProcessSort::Memory, false);
    assert_eq!(collapsed.len(), SERVER_PROCESS_DEFAULT_LIMIT);
    assert_eq!(collapsed[0].pid, 99);
    assert_eq!(collapsed[1].pid, 30);

    let expanded = server_processes_for_display(&processes, ServerProcessSort::Memory, true);
    assert_eq!(expanded.len(), SERVER_PROCESS_EXPANDED_LIMIT);
    assert_eq!(expanded[0].pid, 99);
}

/// The system information only considers the POSIX/Windows root path as the root partition, and ignores any invalid or contradictory capacity percentages.
///
/// @author kongweiguang
#[test]
fn root_partition_uses_only_a_real_root_mount_and_valid_capacity() {
    let disks = [disk("/data", 20, 100, 20), disk("/", 35, 100, 57)];
    assert_eq!(
        server_root_disk(&disks).map(|disk| disk.mount.as_str()),
        Some("/")
    );
    assert_eq!(server_disk_percent(&disks[1]), Some(35.0));
    assert_eq!(server_root_disk(&[disk("/data", 20, 100, 20)]), None);
    assert_eq!(server_disk_percent(&disk("/", 110, 100, 0)), None);
}

/// The 2×2 trend chart uses a height of 36px to display gradient effects, a 50% reference line, and hover-related animations.
///
/// @author kongweiguang
#[test]
fn overview_metric_plot_height_supports_area_and_hover() {
    assert_eq!(SERVER_METRIC_PLOT_HEIGHT_PX, 36.0);
}

/// The chart can be used to determine critical points, hover over the nearest points for accurate identification, and skip empty/broken points while maintaining accuracy around peak values.
///
/// @author kongweiguang
#[test]
fn timeline_plot_handles_empty_gaps_hover_hit_testing_and_peak_labels() {
    assert!(!has_plottable_series(&[], 0.0, 100.0));
    assert!(!has_plottable_series(
        &[sample_at(1_000, Some(10.0))],
        0.0,
        100.0
    ));
    assert!(!has_plottable_series(
        &[sample_at(1_000, None), sample_at(2_000, Some(150.0))],
        0.0,
        100.0
    ));

    let samples = [
        sample_at(1_000, Some(20.0)),
        sample_at(2_000, None),
        sample_at(3_000, Some(80.0)),
    ];
    assert!(has_plottable_series(&samples, 0.0, 100.0));
    // If the mouse pointer is placed at 0.25, it will hit index 0; if it is placed at 0.75, it will skip index 1 and hit index 2 instead.
    assert_eq!(
        nearest_valid_sample_index(&samples, 0.25, 0.0, 100.0),
        Some(0)
    );
    assert_eq!(
        nearest_valid_sample_index(&samples, 0.75, 0.0, 100.0),
        Some(2)
    );
    assert_eq!(nearest_valid_sample_index(&[], 0.5, 0.0, 100.0), None);

    assert_eq!(
        format_plot_sample_value(42.5, ServerPlotUnit::Percent),
        "42.5%"
    );
    assert_eq!(
        format_plot_sample_value(1_572_864.0, ServerPlotUnit::BytesPerSecond),
        "1.5 MB/s"
    );
    assert_eq!(network_peak_label(&[]), "—");
    assert!(
        ["峰值 1.5 MB/s", "Peak 1.5 MB/s"]
            .contains(&network_peak_label(&[sample_at(1_000, Some(1_572_864.0))]).as_str())
    );
    assert_eq!(server_load_pair_label(&[]), "—");
    assert_eq!(server_load_pair_label(&[1.25, 0.8, 0.4]), "1.25 / 0.80");
}

/// The empty baseline of the network row uses placeholders during sampling, and the capacity level is displayed in KB to TB labels that are consistent across all levels.
///
/// @author kongweiguang
#[test]
fn server_rate_labels_match_main_sampling_and_units() {
    assert_eq!(
        server_rate_label(None),
        crate::locale::text("采样中", "Sampling…").to_string()
    );
    assert_eq!(server_rate_label(Some(1_536.0)), "1.5 KB/s");
    assert_eq!(server_rate_label(Some(1_572_864.0)), "1.5 MB/s");
    assert_eq!(server_rate_label(Some(1_610_612_736.0)), "1.5 GB/s");
    assert_eq!(server_rate_label(Some(1_649_267_441_664.0)), "1.5 TB/s");
    assert_eq!(server_rate_label(Some(f64::NAN)), "—");
}

/// The current value of the GPU only accepts valid snapshot readings with a specified time stamp.
///
/// @author kongweiguang
#[test]
fn overview_metric_grid_and_gpu_projection_keep_real_data_constraints() {
    let current = server_gpu_utilization(
        &ServerInfoProbeStatus::Available,
        Some(1_700_000_000_000),
        [Some(2.0), Some(4.0), None, Some(110.0), Some(f64::NAN)].into_iter(),
    );
    assert_eq!(current, Some(3.0));
    assert_eq!(
        server_gpu_utilization(
            &ServerInfoProbeStatus::NotSampled,
            Some(1_700_000_000_000),
            [Some(2.0)].into_iter(),
        ),
        None
    );
    assert_eq!(
        server_gpu_utilization(
            &ServerInfoProbeStatus::Available,
            None,
            [Some(2.0)].into_iter(),
        ),
        None
    );
    assert_eq!(
        server_gpu_utilization(
            &ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::TimedOut),
            Some(1_700_000_000_000),
            [Some(2.0)].into_iter(),
        ),
        None
    );
    assert_eq!(
        server_gpu_utilization(
            &ServerInfoProbeStatus::Available,
            Some(1_700_000_000_000),
            [None, Some(110.0), Some(f64::INFINITY)].into_iter(),
        ),
        None
    );
}

/// After a snapshot is created, regardless of whether it is in the ready state, refreshing,
/// background polling, canceled, or failed, no feedback bar will be inserted between the header and
/// the main content. This ensures that the main content remains at a height of 0px, while the old
/// snapshot and any errors are still displayed in their original positions in the header status
/// bar.
///
/// @author kongweiguang
#[test]
fn server_refresh_never_inserts_body_feedback_once_snapshot_exists() {
    let mut state = SectionState::<u64>::new();
    assert!(should_render_server_feedback(&state));

    let initial = state.begin(1);
    assert!(should_render_server_feedback(&state));
    assert!(state.complete(&initial, Ok(42)));
    assert!(!should_render_server_feedback(&state));

    let bg_refresh = state.begin_background(1);
    assert!(!should_render_server_feedback(&state));
    assert!(state.is_background_loading());
    assert!(state.complete(&bg_refresh, Ok(43)));
    assert!(!should_render_server_feedback(&state));

    let refresh = state.begin(1);
    assert!(!should_render_server_feedback(&state));
    assert!(state.cancel(&refresh));
    assert!(!should_render_server_feedback(&state));
    assert_eq!(state.phase(), SectionPhase::Cancelled);
    assert_eq!(state.data(), Some(&43));

    let refresh = state.begin(1);
    assert!(!should_render_server_feedback(&state));
    assert!(state.complete(&refresh, Err("sample failed".to_owned())));
    assert!(!should_render_server_feedback(&state));
    assert_eq!(state.phase(), SectionPhase::Failed);
    assert_eq!(state.data(), Some(&43));
    assert_eq!(state.error(), Some("sample failed"));
}

/// Only true and non-negative finite rates can generate measurable quantities; the underlying security mapping system must not attempt to substitute for actual observations.
///
/// @author kongweiguang
#[test]
fn missing_or_invalid_rates_have_unknown_range() {
    let samples = [
        sample(None),
        sample(Some(-1.0)),
        sample(Some(f64::NAN)),
        sample(Some(f64::INFINITY)),
    ];

    assert_eq!(dynamic_rate_max(&[]), None);
    assert_eq!(dynamic_rate_max(&samples), None);
}

/// The boundaries or the limits of these percentages remain unknown. This helps to prevent trend labels from mislabeling bad samples as valid readings.
///
/// @author kongweiguang
#[test]
fn invalid_percentages_remain_unknown() {
    for value in [
        None,
        Some(-0.1),
        Some(100.1),
        Some(f64::NAN),
        Some(f64::INFINITY),
    ] {
        assert_eq!(percentage_label(value), "—");
    }
    assert_eq!(percentage_label(Some(42.0)), "42.0%");
}

/// All-zero traffic is still a valid observation and uses a minimum safe range for `PlotElement` rendering.
///
/// @author kongweiguang
#[test]
fn valid_zero_rate_uses_minimum_plot_range() {
    assert_eq!(dynamic_rate_max(&[sample(Some(0.0))]), Some(1.0));
}

/// Only the rate fields required for this test need to be created. Keep in mind that the naming conventions remain unaffected by the traffic values.
///
/// @author kongweiguang
fn network_rate(name: &str) -> NetworkRateSnapshot {
    NetworkRateSnapshot {
        name: name.to_owned(),
        rx_bytes_per_second: None,
        tx_bytes_per_second: None,
        counter_reset: false,
    }
}

/// Create a complete process sample for optional fields, ensuring a fixed order of CPU/memory allocation and PID fallback.
///
/// @author kongweiguang
fn process(pid: u32, cpu_percent: Option<f64>, memory_bytes: Option<u64>) -> ProcessSnapshot {
    ProcessSnapshot {
        pid,
        name: format!("process-{pid}"),
        cpu_percent,
        memory_percent: None,
        memory_bytes,
    }
}

/// The root mount capacity fixture explicitly provides used/available values, which are used for the regression of conflicting boundaries.
///
/// @author kongweiguang
fn disk(mount: &str, used_bytes: u64, total_bytes: u64, available_bytes: u64) -> DiskSnapshot {
    disk_with_fs("fixture", mount, used_bytes, total_bytes, available_bytes)
}

/// Create a disk snapshot with the specified file system type for testing purposes in virtual/real volume filtering.
///
/// @author kongweiguang
fn disk_with_fs(
    filesystem: &str,
    mount: &str,
    used_bytes: u64,
    total_bytes: u64,
    available_bytes: u64,
) -> DiskSnapshot {
    DiskSnapshot {
        filesystem: filesystem.to_owned(),
        mount: mount.to_owned(),
        used_bytes: Some(used_bytes),
        total_bytes: Some(total_bytes),
        available_bytes: Some(available_bytes),
    }
}

/// Create individual time series points, ensuring that the test inputs only cover those rate-related observations.
///
/// @author kongweiguang
fn sample(value: Option<f64>) -> ServerInfoMetricSample {
    sample_at(1, value)
}

/// This function creates a single time series point with a specified timestamp, which is used for trend analysis and hover hit testing.
///
/// @author kongweiguang
fn sample_at(sampled_at_unix_ms: u64, value: Option<f64>) -> ServerInfoMetricSample {
    ServerInfoMetricSample {
        sampled_at_unix_ms,
        value,
    }
}

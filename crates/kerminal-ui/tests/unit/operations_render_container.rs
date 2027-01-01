//! A pure function regression test for the text layout on the right rail of the fixed container.
//!
//! @author kongweiguang

use super::super::add_container_detail_soft_breaks;
use super::{
    ComposeProjectDisplayMetadata, ContainerRowActivation, ContainerStatsDisplay,
    compose_project_display_metadata, compose_project_element_key, container_row_activation,
    container_row_titles, container_stats_display, container_summary, filter_compose_projects,
    format_container_stats_raw,
};
use gpui_kit::{ClickEvent, KeyboardButton, KeyboardClickEvent, MouseClickEvent};
use kerminal_core::model::{
    identity::HostId,
    operations::{
        ComposeMetadata, ComposeProjectTarget, ContainerRuntime, ContainerStats, ContainerStatus,
        ContainerSummary, ContainerTarget,
    },
};

/// It provides a stable and complete container target for testing purposes, without deriving identities from project names.
///
/// @author kongweiguang
fn container_target() -> ContainerTarget {
    ContainerTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Docker,
        container_id: "container-123".to_owned(),
    }
}

/// Long images and paths only add zero-width breakpoints; the actual line breaking is handled by the available width, and the original values remain unchanged after copying.
///
/// @author kongweiguang
#[test]
fn container_detail_soft_breaks_preserve_long_ascii_values() {
    let original = "registry.example.com/team-with-a-long-name/container-image:release-2026";
    let display = add_container_detail_soft_breaks(original);

    assert_eq!(display.replace('\u{200b}', ""), original);
    assert!(display.contains('\u{200b}'));
    assert!(!display.contains('\n'));
}

/// Long Unicode values do not depend on English delimiters, and soft breaks are provided at the grapheme boundaries of combined characters.
///
/// @author kongweiguang
#[test]
fn container_detail_soft_breaks_keep_unicode_graphemes_intact() {
    let original = "e\u{301}".repeat(25);
    let display = add_container_detail_soft_breaks(&original);

    assert_eq!(display.replace('\u{200b}', ""), original);
    assert!(display.contains('\u{200b}'));
    assert!(!display.contains('\n'));
    assert!(
        display
            .split('\u{200b}')
            .all(|chunk| chunk.ends_with('\u{301}'))
    );
}

/// Use the actual ClickEvent to distinguish between Enter keys and spacebar inputs, thereby preventing keyboard shortcuts from overriding standard interaction mechanisms.
///
/// @author kongweiguang
#[test]
fn host_container_row_distinguishes_enter_from_space() {
    let mouse = ClickEvent::Mouse(MouseClickEvent::default());
    let enter = ClickEvent::Keyboard(KeyboardClickEvent {
        button: KeyboardButton::Enter,
        ..Default::default()
    });
    let space = ClickEvent::Keyboard(KeyboardClickEvent {
        button: KeyboardButton::Space,
        ..Default::default()
    });
    assert_eq!(
        container_row_activation(false, &mouse, ContainerStatus::Running),
        ContainerRowActivation::Inspect
    );
    assert_eq!(
        container_row_activation(false, &enter, ContainerStatus::Running),
        ContainerRowActivation::Enter
    );
    assert_eq!(
        container_row_activation(false, &space, ContainerStatus::Running),
        ContainerRowActivation::Inspect
    );
    for event in [&mouse, &enter, &space] {
        assert_eq!(
            container_row_activation(false, event, ContainerStatus::Exited),
            ContainerRowActivation::Inspect
        );
    }
}

/// Regardless of the activation key used, the container names within the Compose project can be accessed via the details page. Operations are performed through separate buttons.
///
/// @author kongweiguang
#[test]
fn compose_container_row_activation_opens_details() {
    for button in [KeyboardButton::Enter, KeyboardButton::Space] {
        let event = ClickEvent::Keyboard(KeyboardClickEvent {
            button,
            ..Default::default()
        });
        assert_eq!(
            container_row_activation(true, &event, ContainerStatus::Running),
            ContainerRowActivation::Inspect
        );
    }
}

/// The monitoring interface displays read-only structured data, while keeping the original JSON format intact. It does not rely on any localized summaries for reverse parsing.
///
/// @author kongweiguang
#[test]
fn container_stats_display_keeps_typed_metrics_and_raw_json() {
    let stats = ContainerStats {
        target: container_target(),
        cpu_percent: Some("12.5%".to_owned()),
        memory_percent: Some("31.0%".to_owned()),
        memory_usage: Some("120 MiB / 1 GiB".to_owned()),
        network_io: Some("1.2 MB / 3.4 MB".to_owned()),
        block_io: Some("5 MB / 6 MB".to_owned()),
        pids: Some("8".to_owned()),
        raw: "{\"cpu_stats\":{}}".to_owned(),
    };

    assert_eq!(
        container_stats_display(Some(&stats)),
        ContainerStatsDisplay {
            cpu_percent: "12.5%".to_owned(),
            memory_percent: "31.0%".to_owned(),
            pids: "8".to_owned(),
            network_io: "1.2 MB / 3.4 MB".to_owned(),
            memory_usage: "120 MiB / 1 GiB".to_owned(),
            block_io: "5 MB / 6 MB".to_owned(),
            raw: "{\"cpu_stats\":{}}".to_owned(),
        }
    );
}

/// Missing monitoring fields are displayed as a unified placeholder, preventing empty strings from being misinterpreted as zero values.
///
/// @author kongweiguang
#[test]
fn container_stats_display_marks_missing_metrics_without_losing_raw_data() {
    let stats = ContainerStats {
        target: container_target(),
        cpu_percent: None,
        memory_percent: None,
        memory_usage: None,
        network_io: None,
        block_io: None,
        pids: None,
        raw: "raw".to_owned(),
    };

    let display = container_stats_display(Some(&stats));

    assert_eq!(display.cpu_percent, "-");
    assert_eq!(display.memory_percent, "-");
    assert_eq!(display.pids, "-");
    assert_eq!(display.network_io, "-");
    assert_eq!(display.memory_usage, "-");
    assert_eq!(display.block_io, "-");
    assert_eq!(display.raw, "raw");
}

/// The placeholder for the main element is still being rendered, along with empty original data when the monitoring results have not been received yet.
///
/// @author kongweiguang
#[test]
fn container_stats_display_has_stable_empty_state_before_first_response() {
    let display = container_stats_display(None);

    assert_eq!(display.cpu_percent, "-");
    assert_eq!(display.memory_percent, "-");
    assert_eq!(display.pids, "-");
    assert_eq!(display.network_io, "-");
    assert_eq!(display.memory_usage, "-");
    assert_eq!(display.block_io, "-");
    assert!(display.raw.is_empty());
}

/// JSON format allows for horizontal alignment of elements, but it is necessary to maintain all fields and avoid truncating long IDs. Deserialization checks ensure that the output preserves the original semantics.
///
/// @author kongweiguang
#[test]
fn container_stats_json_is_multiline_and_preserves_complete_values() {
    let original = serde_json::json!({
        "Container": "a".repeat(128),
        "CPUPerc": "12.5%",
        "nested": { "samples": [1, 2, 3], "名称": "容器统计" }
    });
    let raw = serde_json::to_string(&original).expect("serialize sample");
    let formatted = format_container_stats_raw(&raw);

    assert!(formatted.lines().count() > 5);
    assert!(formatted.contains(&"a".repeat(128)));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&formatted).expect("valid pretty JSON"),
        original
    );
}

/// For non-JSON diagnostic messages, the text should be preserved exactly as it is. It’s important to avoid filling those messages with empty characters due to formatting errors, as this could lead to loss of valuable recovery information.
///
/// @author kongweiguang
#[test]
fn container_stats_non_json_keeps_complete_diagnostic() {
    for raw in [
        "",
        "runtime returned no sample\nretry later",
        "{\"partial\":",
    ] {
        assert_eq!(format_container_stats_raw(raw), raw);
    }
}

/// The empty Compose projects still use the full target resolution notation along with YAML paths, and the runtime family is displayed consistently.
///
/// @author kongweiguang
#[test]
fn compose_project_display_resolves_paths_for_retained_empty_projects() {
    let target = ComposeProjectTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Podman,
        project: "web".to_owned(),
        working_dir: "/srv/web".to_owned(),
        config_files: vec!["compose.yaml".to_owned()],
    };

    let metadata = compose_project_display_metadata(&target, &[]);

    assert_eq!(
        metadata,
        ComposeProjectDisplayMetadata {
            runtime_family: "podman",
            config_paths: vec!["/srv/web/compose.yaml".to_owned()],
            warnings: Vec::new(),
        }
    );
}

/// Even after the reordering of projects with the same name, the menus and focus areas remain intact. It is not possible to reuse the controls from one directory with those from another directory.
///
/// @author kongweiguang
#[test]
fn compose_project_controls_use_full_stable_identity() {
    let first = ComposeProjectTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Docker,
        project: "web".to_owned(),
        working_dir: "/srv/one".to_owned(),
        config_files: vec!["compose.yaml".to_owned()],
    };
    let mut second = first.clone();
    second.working_dir = "/srv/two".to_owned();
    assert_eq!(
        compose_project_element_key(&first),
        compose_project_element_key(&first.clone())
    );
    assert_ne!(
        compose_project_element_key(&first),
        compose_project_element_key(&second)
    );
}

/// When each Compose container lacks the workingDir property, a warning is generated. Relative paths that are not resolved are not disguised as absolute paths.
///
/// @author kongweiguang
#[test]
fn compose_project_display_warns_for_relative_yaml_without_working_directory() {
    let target = ComposeProjectTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Docker,
        project: "web".to_owned(),
        working_dir: "/stale/target/fallback".to_owned(),
        config_files: vec!["fallback.yaml".to_owned()],
    };
    let container = ContainerSummary {
        target: container_target(),
        short_id: "container".to_owned(),
        name: "web-1".to_owned(),
        image: "nginx:latest".to_owned(),
        status: ContainerStatus::Running,
        status_text: "running".to_owned(),
        ports: Vec::new(),
        labels: vec![("io.podman.compose.project".to_owned(), "web".to_owned())],
        compose: Some(ComposeMetadata {
            project: Some("web".to_owned()),
            config_files: vec!["compose.yaml".to_owned()],
            ..ComposeMetadata::default()
        }),
    };

    let metadata = compose_project_display_metadata(&target, &[container]);

    assert_eq!(metadata.runtime_family, "podman");
    assert_eq!(metadata.config_paths, vec!["compose.yaml".to_owned()]);
    assert_eq!(
        metadata.warnings,
        vec![
            crate::locale::text(
                "Compose YAML 包含相对路径但缺少 workingDir",
                "Compose YAML contains relative paths without workingDir",
            )
            .to_string()
        ]
    );
}

/// The summary statistics are directly based on the authoritative container snapshots and Compose projects. They do not decrease to 0 Composes when grouped by Status/Flat categories.
///
/// @author kongweiguang
#[test]
fn container_summary_counts_compose_projects_independent_of_grouping_and_tracks_matches() {
    let host_id = HostId::new();
    let compose_container = ContainerSummary {
        target: ContainerTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: "c-compose".to_owned(),
        },
        short_id: "c-compose".to_owned(),
        name: "web-nginx-1".to_owned(),
        image: "nginx:latest".to_owned(),
        status: ContainerStatus::Running,
        status_text: "Up 1m".to_owned(),
        ports: Vec::new(),
        labels: Vec::new(),
        compose: Some(ComposeMetadata {
            project: Some("web".to_owned()),
            service: Some("nginx".to_owned()),
            working_dir: Some("/srv/web".to_owned()),
            config_files: vec!["/srv/web/compose.yaml".to_owned()],
            config_paths: Vec::new(),
            ..ComposeMetadata::default()
        }),
    };
    let standalone_container = ContainerSummary {
        target: ContainerTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: "c-standalone".to_owned(),
        },
        short_id: "c-standalone".to_owned(),
        name: "redis".to_owned(),
        image: "redis:7".to_owned(),
        status: ContainerStatus::Exited,
        status_text: "Exited (0)".to_owned(),
        ports: Vec::new(),
        labels: Vec::new(),
        compose: None,
    };
    let retained_project = ComposeProjectTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        project: "worker".to_owned(),
        working_dir: "/srv/worker".to_owned(),
        config_files: vec!["/srv/worker/compose.yaml".to_owned()],
    };

    let full_summary = container_summary(
        &[compose_container.clone(), standalone_container.clone()],
        std::slice::from_ref(&retained_project),
        None,
        false,
        false,
    );
    assert!(full_summary.contains("2 Compose"));
    assert!(full_summary.contains(&format!("1 {}", crate::locale::text("独立", "standalone"))));
    assert!(full_summary.contains(&format!("1 {}", crate::locale::text("运行", "running"))));
    assert!(full_summary.contains(&format!("1 {}", crate::locale::text("停止", "stopped"))));

    let filtered_summary = container_summary(
        &[compose_container, standalone_container],
        std::slice::from_ref(&retained_project),
        Some(1),
        false,
        false,
    );
    assert!(
        filtered_summary
            .starts_with(crate::locale::text("匹配 1 / 共 2", "1 / 2 matched").as_ref())
    );
    assert!(filtered_summary.contains("2 Compose"));
}

/// The search results will only include items that have been reserved for Compose projects. These items will retain their names, working directories, and configuration file paths. When the container is stopped, empty items will be hidden.
///
/// @author kongweiguang
#[test]
fn filter_compose_projects_matches_name_dir_and_config_paths() {
    let host_id = HostId::new();
    let projects = vec![
        ComposeProjectTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            project: "billing".to_owned(),
            working_dir: "/srv/apps/billing".to_owned(),
            config_files: vec!["/srv/apps/billing/docker-compose.yml".to_owned()],
        },
        ComposeProjectTarget {
            host_id: Some(host_id),
            runtime: ContainerRuntime::Docker,
            project: "analytics".to_owned(),
            working_dir: "/opt/metrics".to_owned(),
            config_files: vec!["/opt/metrics/override.yaml".to_owned()],
        },
    ];

    assert_eq!(filter_compose_projects(&projects, "BILL", true).len(), 1);
    assert_eq!(filter_compose_projects(&projects, "metrics", true).len(), 1);
    assert_eq!(
        filter_compose_projects(&projects, "override.yaml", true).len(),
        1
    );
    assert!(filter_compose_projects(&projects, "billing", false).is_empty());
}

/// The Compose tool displays the service names in row-based format, and ensures that duplicate container names are avoided by using unique titles for each container.
///
/// @author kongweiguang
#[test]
fn project_detail_container_row_titles_prefer_service_without_duplicating_name() {
    let mut container = ContainerSummary {
        target: container_target(),
        short_id: "abc123".to_owned(),
        name: "web-api-1".to_owned(),
        image: "ghcr.io/acme/api:1.0".to_owned(),
        status: ContainerStatus::Running,
        status_text: "Up".to_owned(),
        ports: Vec::new(),
        labels: Vec::new(),
        compose: Some(ComposeMetadata {
            project: Some("web".to_owned()),
            service: Some("api".to_owned()),
            ..ComposeMetadata::default()
        }),
    };

    assert_eq!(
        container_row_titles(&container, true, true),
        (
            "api".to_owned(),
            Some("web-api-1 · ghcr.io/acme/api:1.0".to_owned())
        )
    );

    container.compose.as_mut().unwrap().service = Some("web-api-1".to_owned());
    assert_eq!(
        container_row_titles(&container, true, true),
        (
            "web-api-1".to_owned(),
            Some("ghcr.io/acme/api:1.0".to_owned())
        )
    );

    container.compose = None;
    assert_eq!(
        container_row_titles(&container, true, true),
        (
            "web-api-1".to_owned(),
            Some("ghcr.io/acme/api:1.0".to_owned())
        )
    );
}

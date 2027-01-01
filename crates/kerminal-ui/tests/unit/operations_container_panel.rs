//! Testing the read-only range of the fixed container panel, as well as the asynchronous notification functionality.
//!
//! @author kongweiguang

use super::super::render::container_panel::{
    ComposeProjectTab, ContainerHostGroupMode, ContainerHostPage, ContainerHostPresentation,
    HostContainerTab,
};
use super::{
    ContainerPanelContext, ContainerPanelUnavailableReason, host_context_matches_target,
    same_container_info_identity, same_read_context_scope,
};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{HostId, PaneId, SessionId, TabId},
    operations::{ComposeProjectTarget, ContainerRuntime, ContainerTarget},
    sessions::SessionOwner,
};

/// A fixed and consistent UI owner is required, enabling the read request range testing to dynamically change the execution boundary, target, and binding parameters.
fn binding() -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 7,
    }
}

/// The host context of the File Tab only includes a stable workspace identity, and does not require session binding.
fn workspace_host_context(tab_id: TabId, host_id: HostId) -> ContainerPanelContext {
    ContainerPanelContext::WorkspaceHost { tab_id, host_id }
}

/// The wording for the unavailable state should remain consistent with that of the main state, without implying any additional switching or reconnection operations.
///
/// @author kongweiguang
#[test]
fn unavailable_reason_labels_describe_state_without_extra_actions() {
    assert_eq!(
        ContainerPanelUnavailableReason::NoTerminal.label(),
        (
            "当前没有可用于容器管理的 SSH 主机。",
            "No SSH host is available for container management."
        )
    );
    assert_eq!(
        ContainerPanelUnavailableReason::TerminalEnded.label(),
        (
            "当前 SSH 主机连接已结束。",
            "The SSH host connection has ended."
        )
    );
    assert_eq!(
        ContainerPanelUnavailableReason::TargetMismatch.label(),
        (
            "当前终端与容器 SSH 主机不匹配。",
            "The active terminal does not match the container SSH host."
        )
    );
    assert_eq!(
        ContainerPanelUnavailableReason::UnsupportedProtocol.label(),
        (
            "容器仅支持 SSH 主机上的 Docker 和 Podman。",
            "Containers are supported only on SSH hosts using Docker and Podman."
        )
    );
}

/// When the running status of a terminal changes, only the prompt is refreshed. The read operations for the same container during transit should still be completed, and snapshots should be retained.
#[test]
fn terminal_running_edge_keeps_same_read_scope() {
    let target = ContainerTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Podman,
        container_id: "container-123".to_owned(),
    };
    let running = ContainerPanelContext::ContainerInfo {
        binding: binding(),
        target: target.clone(),
        terminal_running: true,
    };
    let ended = ContainerPanelContext::ContainerInfo {
        binding: match &running {
            ContainerPanelContext::ContainerInfo { binding, .. } => binding.clone(),
            _ => unreachable!(),
        },
        target: target.clone(),
        terminal_running: false,
    };

    assert!(same_container_info_identity(&running, &ended));
    assert!(same_read_context_scope(Some(&ended), Some(&running)));
    assert!(!same_read_context_scope(Some(&running), None));
}

/// The Runtime and the host must both hit the current host context simultaneously, to prevent old rows from being sent to a new runtime.
#[test]
fn host_context_matches_only_bound_host_and_runtime() {
    let host_id = HostId::new();
    let context = ContainerPanelContext::Host {
        binding: binding(),
        host_id: Some(host_id.clone()),
    };
    let target = ContainerTarget {
        host_id: Some(host_id.clone()),
        runtime: ContainerRuntime::Docker,
        container_id: "container-456".to_owned(),
    };

    assert!(host_context_matches_target(
        &context,
        Some(&host_id),
        ContainerRuntime::Docker,
        &target,
    ));
    assert!(!host_context_matches_target(
        &context,
        Some(&host_id),
        ContainerRuntime::Podman,
        &target,
    ));
    assert!(!host_context_matches_target(
        &context,
        None,
        ContainerRuntime::Docker,
        &target,
    ));
}

/// The read-only results can be reused across files of the same host, either through the Tab key or at the boundary between terminals and files. However, results from different hosts cannot be shared with each other.
#[test]
fn workspace_host_reuses_reads_by_host_without_weakening_write_identity() {
    let host_id = HostId::new();
    let first = workspace_host_context(TabId::new(), host_id.clone());
    let second = workspace_host_context(TabId::new(), host_id.clone());
    let other_host = workspace_host_context(TabId::new(), HostId::new());
    let terminal = ContainerPanelContext::Host {
        binding: binding(),
        host_id: Some(host_id.clone()),
    };

    assert!(same_read_context_scope(Some(&first), Some(&second)));
    assert!(same_read_context_scope(Some(&terminal), Some(&first)));
    assert!(!same_read_context_scope(Some(&first), Some(&other_host)));
    assert_ne!(first, second);
}

/// The WorkspaceHost only accepts container targets that belong to the same host and have the same runtime. The accuracy of the tab is verified separately by the operation ticket.
#[test]
fn workspace_host_matches_only_its_host_and_runtime() {
    let host_id = HostId::new();
    let context = workspace_host_context(TabId::new(), host_id.clone());
    let target = ContainerTarget {
        host_id: Some(host_id.clone()),
        runtime: ContainerRuntime::Docker,
        container_id: "container-789".into(),
    };

    assert!(host_context_matches_target(
        &context,
        Some(&host_id),
        ContainerRuntime::Docker,
        &target,
    ));
    assert!(!host_context_matches_target(
        &context,
        Some(&HostId::new()),
        ContainerRuntime::Docker,
        &target,
    ));
    assert!(!host_context_matches_target(
        &context,
        Some(&host_id),
        ContainerRuntime::Podman,
        &target,
    ));
}

/// Create a complete Compose identity for the group projection, ensuring that tests do not rely on project-specific display names to determine targets.
///
/// @author kongweiguang
fn compose_target(
    host_id: Option<HostId>,
    project: &str,
    working_dir: &str,
) -> ComposeProjectTarget {
    ComposeProjectTarget {
        host_id,
        runtime: ContainerRuntime::Docker,
        project: project.to_owned(),
        working_dir: working_dir.to_owned(),
        config_files: vec![format!("{working_dir}/compose.yaml")],
    }
}

/// The new panel maintains the same Compose group as the main panel, and also includes the default values for the stop containers. Please note that all fields are initially empty.
///
/// @author kongweiguang
#[test]
fn host_presentation_starts_with_main_defaults() {
    let presentation = ContainerHostPresentation::default();

    assert!(presentation.include_stopped());
    assert_eq!(presentation.group_mode(), ContainerHostGroupMode::Compose);
    assert_eq!(presentation.page(), &ContainerHostPage::List);
}

/// Every time you select the “Compose” item from the list, you are redirected back to the Overview page. This behavior is consistent with the navigation structure of the main project page.
///
/// @author kongweiguang
#[test]
fn selecting_a_project_resets_its_tab_to_overview() {
    let first = compose_target(Some(HostId::new()), "web", "/srv/web");
    let second = compose_target(first.host_id.clone(), "web", "/srv/other-web");
    let mut presentation = ContainerHostPresentation::default();

    presentation.select_project(first.clone());
    presentation.set_project_tab(ComposeProjectTab::Yaml);
    presentation.select_project(first.clone());
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::ComposeProject {
            target: first.clone()
        }
    );

    presentation.select_project(second.clone());
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::ComposeProject { target: second }
    );
    assert_eq!(presentation.project_tab(), ComposeProjectTab::Overview);
    presentation.set_project_tab(ComposeProjectTab::Yaml);
    presentation.navigate_to_list();
    presentation.select_project(first.clone());
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::ComposeProject { target: first }
    );
    assert_eq!(presentation.project_tab(), ComposeProjectTab::Overview);
}

/// The entry for the regular container does not cover the current tab. The detailed information of the old target is stored separately, within the request-target section.
///
/// @author kongweiguang
#[test]
fn container_navigation_keeps_tab_without_an_override() {
    let host_id = Some(HostId::new());
    let first = ContainerTarget {
        host_id: host_id.clone(),
        runtime: ContainerRuntime::Docker,
        container_id: "container-a".to_owned(),
    };
    let second = ContainerTarget {
        host_id,
        runtime: ContainerRuntime::Docker,
        container_id: "container-b".to_owned(),
    };
    let mut presentation = ContainerHostPresentation::default();

    presentation.select_container_for_inspection(first.clone(), None);
    presentation.set_container_tab(HostContainerTab::Stats);
    presentation.select_container_for_inspection(first.clone(), None);
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::Container { target: first }
    );

    presentation.select_container_for_inspection(second.clone(), None);
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::Container { target: second }
    );
    assert_eq!(presentation.container_tab(), HostContainerTab::Stats);
}

/// When entering the Inspector from the container list, “Details” is displayed by default. You can switch between “Details” and “Stats” using the corresponding tabs in the Inspector interface.
///
/// @author kongweiguang
#[test]
fn container_inspection_starts_on_details_and_switches_to_stats_in_place() {
    let target = ContainerTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Docker,
        container_id: "container-a".to_owned(),
    };
    let mut presentation = ContainerHostPresentation::default();

    presentation.set_container_tab(HostContainerTab::Stats);
    presentation.select_container_for_inspection(target.clone(), Some(HostContainerTab::Details));
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::Container {
            target: target.clone()
        }
    );
    assert_eq!(presentation.container_tab(), HostContainerTab::Details);

    presentation.set_container_tab(HostContainerTab::Stats);
    assert_eq!(presentation.container_tab(), HostContainerTab::Stats);
}

/// Menu options such as logging, setting, and lifecycle operations only update the selected items; they do not replace the current list page.
///
/// @author kongweiguang
#[test]
fn row_action_selection_does_not_leave_the_current_list_page() {
    let target = ContainerTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Docker,
        container_id: "container-a".to_owned(),
    };
    let mut presentation = ContainerHostPresentation::default();

    presentation.select_container_row(target.clone());

    assert_eq!(presentation.page(), &ContainerHostPage::List);
    assert!(presentation.is_container_selected(&target));
}

/// If the host or runtime changes, only details and expanded groups will be cleared. Filtering preferences is retained according to the useState lifecycle of the main component.
///
/// @author kongweiguang
#[test]
fn target_reset_clears_navigation_but_preserves_list_preferences() {
    let host_id = HostId::new();
    let first = compose_target(Some(host_id.clone()), "web", "/srv/web");
    let other_host = HostId::new();
    let mut presentation = ContainerHostPresentation::default();

    assert!(presentation.reset_for_target(Some(&host_id), ContainerRuntime::Docker));
    assert!(!presentation.reset_for_target(Some(&host_id), ContainerRuntime::Docker));
    presentation.set_include_stopped(false);
    presentation.set_group_mode(ContainerHostGroupMode::Status);
    presentation.toggle_project_expanded(first.clone());
    presentation.select_project(first.clone());
    presentation.set_project_tab(ComposeProjectTab::Yaml);
    presentation.select_container_for_inspection(
        ContainerTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: "container-a".to_owned(),
        },
        None,
    );
    presentation.set_container_tab(HostContainerTab::Stats);

    assert!(presentation.reset_for_target(Some(&host_id), ContainerRuntime::Podman));
    assert_eq!(presentation.page(), &ContainerHostPage::List);
    assert!(!presentation.is_project_expanded(&first));
    assert!(!presentation.include_stopped());
    assert_eq!(presentation.group_mode(), ContainerHostGroupMode::Status);
    assert_eq!(presentation.project_tab(), ComposeProjectTab::Overview);
    assert_eq!(presentation.container_tab(), HostContainerTab::Details);

    presentation.select_project(first.clone());
    presentation.toggle_project_expanded(first.clone());
    assert!(presentation.reset_for_target(Some(&other_host), ContainerRuntime::Podman));
    assert_eq!(presentation.page(), &ContainerHostPage::List);
    assert!(!presentation.is_project_expanded(&first));
    assert!(!presentation.include_stopped());
    assert_eq!(presentation.group_mode(), ContainerHostGroupMode::Status);
}

/// Grouping allows for the distinction of projects with the same name based on their full targets. It also supports reversible folding of groups.
///
/// @author kongweiguang
#[test]
fn expanded_projects_use_complete_target_identity() {
    let host_id = Some(HostId::new());
    let first = compose_target(host_id.clone(), "web", "/srv/one");
    let second = compose_target(host_id, "web", "/srv/two");
    let mut presentation = ContainerHostPresentation::default();

    presentation.toggle_project_expanded(first.clone());
    assert!(presentation.is_project_expanded(&first));
    assert!(!presentation.is_project_expanded(&second));
    presentation.toggle_project_expanded(first.clone());
    assert!(!presentation.is_project_expanded(&first));
}

/// After navigating to the Container tab, it is necessary to restore the highlighting of the Container tab, the selected project, and the container row.
///
/// @author kongweiguang
#[test]
fn project_container_back_restores_project_tab_and_selection() {
    let host_id = HostId::new();
    let project = compose_target(Some(host_id.clone()), "web", "/srv/web");
    let container = ContainerTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-a".to_owned(),
    };
    let mut presentation = ContainerHostPresentation::default();

    presentation.select_project(project.clone());
    presentation.set_project_tab(ComposeProjectTab::Containers);
    presentation.select_container_in_project(
        container.clone(),
        project.clone(),
        Some(HostContainerTab::Details),
    );

    assert_eq!(
        presentation.page(),
        &ContainerHostPage::Container {
            target: container.clone()
        }
    );
    assert_eq!(presentation.container_origin(), Some(&project));
    assert!(presentation.is_project_selected(&project));
    assert_eq!(presentation.project_tab(), ComposeProjectTab::Containers);

    presentation.return_to_project(project.clone());

    assert_eq!(
        presentation.page(),
        &ContainerHostPage::ComposeProject {
            target: project.clone()
        }
    );
    assert_eq!(presentation.project_tab(), ComposeProjectTab::Containers);
    assert!(presentation.is_project_selected(&project));
    assert!(presentation.is_container_selected(&container));
    assert_eq!(presentation.container_origin(), None);

    presentation.navigate_to_list();
    assert_eq!(presentation.page(), &ContainerHostPage::List);
    assert_eq!(presentation.container_origin(), None);
}

/// When entering a container via a list, the source of the item is not inherited. Instead, the system returns to the list instead of navigating back to the last opened item.
///
/// @author kongweiguang
#[test]
fn list_container_entry_clears_project_origin() {
    let host_id = HostId::new();
    let project = compose_target(Some(host_id.clone()), "web", "/srv/web");
    let container = ContainerTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-b".to_owned(),
    };
    let mut presentation = ContainerHostPresentation::default();

    presentation.select_project(project.clone());
    presentation.set_project_tab(ComposeProjectTab::Containers);
    presentation.select_container_for_inspection(container.clone(), Some(HostContainerTab::Stats));

    assert_eq!(
        presentation.page(),
        &ContainerHostPage::Container {
            target: container.clone()
        }
    );
    assert_eq!(presentation.container_origin(), None);
    assert!(!presentation.is_project_selected(&project));
    assert_eq!(presentation.container_tab(), HostContainerTab::Stats);
}

/// The operations on the project page still retain the selected project, to prevent the project from being highlighted incorrectly due to log/terminal interfaces.
///
/// @author kongweiguang
#[test]
fn project_page_row_action_keeps_project_selection() {
    let host_id = HostId::new();
    let project = compose_target(Some(host_id.clone()), "web", "/srv/web");
    let container = ContainerTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-c".to_owned(),
    };
    let mut presentation = ContainerHostPresentation::default();

    presentation.select_project(project.clone());
    presentation.select_container_row(container.clone());

    assert!(presentation.is_project_selected(&project));
    assert!(presentation.is_container_selected(&container));
    assert_eq!(
        presentation.page(),
        &ContainerHostPage::ComposeProject { target: project }
    );
}

//! Testing the loading lifecycle of independent operation and maintenance blocks, as well as the expiration notifications.
//!
//! @author kongweiguang

use super::{
    ContainerStatusFilter, DirtyOperationTargets, LatestRequestState, SectionPhase,
    SectionSelection, SectionState, ServerInfoHistory, ServerNetworkFilter,
    TMUX_DEFERRED_FEEDBACK_CAPACITY, TmuxKilledDetailGuard, TmuxMutationFeedback,
    TmuxMutationIdentity, defer_tmux_feedback, filter_containers, filtered_network_rates,
    group_container_projects, group_container_projects_with_retained, network_rate_label,
    take_deferred_tmux_feedback, time_series_position, tmux_confirmation_session_matches,
};
use crate::features::operations::{
    ActiveOperationsPaneTarget, ContainerOutputKind, ContainerOutputTarget, DetailReadPhase,
    DetailReadState, OperationsSection, OperationsView, TmuxAttachTarget,
    TmuxAttachTerminalBinding, TmuxDetachIntent, TmuxDetailState, TmuxSnapshot,
    ToolRailOperationTarget, forward_form_can_save, forward_unavailable_hint,
    plan_tmux_attach_transition, resolve_forward_add_host, resolve_forward_form_host,
    resolve_ports_panel_target, resolve_tool_rail_operation_target,
    tmux_attach_binding_matches_target, tmux_detach_intent_can_send,
    tmux_detach_intent_matches_current,
};
use kerminal_core::model::{
    files::ContainerRuntime,
    identity::{HostId, PaneId, SessionId, TabId},
    operations::{
        ComposeMetadata, ComposeProjectTarget, ContainerRuntime as OperationsContainerRuntime,
        ContainerStatus, ContainerSummary, ContainerTarget, CpuSnapshot, DiskSnapshot, GpuSnapshot,
        MemorySnapshot, NetworkCounterSnapshot, NetworkRateSnapshot, ServerInfoProbeFailure,
        ServerInfoProbeStatus, ServerInfoSampleTimes, ServerInfoSnapshot, ServerInfoTarget,
        TmuxSession, TmuxTarget,
    },
    sessions::SessionOwner,
};
use kerminal_core::operations::TmuxCapability;
use kerminal_core::sessions::UiSessionBinding;
use std::collections::VecDeque;

/// Refreshing can update active information, but it cannot consider sessions that have been exited, recreated, renamed, or other socket-related changes as old confirmation objects.
/// @author kongweiguang
#[test]
fn tmux_confirmation_rejects_replaced_sessions_but_keeps_activity_updates() {
    let expected = TmuxSession {
        id: "$1".into(),
        name: "work".into(),
        attached: false,
        clients: 0,
        windows: 1,
        current_path: None,
        created_at: Some(100),
        activity_at: Some(100),
        target_ref: "ssh-fixture:default".into(),
    };
    let activity_update = TmuxSession {
        attached: true,
        clients: 2,
        windows: 3,
        current_path: Some("/tmp".into()),
        activity_at: Some(200),
        ..expected.clone()
    };
    assert!(tmux_confirmation_session_matches(
        &expected,
        Some(&activity_update)
    ));
    assert!(!tmux_confirmation_session_matches(&expected, None));
    for replacement in [
        TmuxSession {
            id: "$2".into(),
            ..expected.clone()
        },
        TmuxSession {
            name: "renamed".into(),
            ..expected.clone()
        },
        TmuxSession {
            created_at: Some(101),
            ..expected.clone()
        },
        TmuxSession {
            created_at: None,
            ..expected.clone()
        },
        TmuxSession {
            target_ref: "other-socket".into(),
            ..expected.clone()
        },
    ] {
        assert!(!tmux_confirmation_session_matches(
            &expected,
            Some(&replacement)
        ));
    }
}

/// When the kill operation is successful but the pane is suppressed during the state notification,
/// only the frozen target/generation and the stable session identity remain consistent, and then
/// the old details are cleared. This test verifies that the production gate is cleared; the
/// complete asynchronous notification is covered by the memory command port of
/// operations_tmux_binding.
///
/// @author kongweiguang
#[test]
fn confirmed_kill_detail_cleanup_requires_frozen_identity_and_success() {
    let target = TmuxTarget {
        host_id: Some(HostId::new()),
        socket_name: Some("work".to_owned()),
        ..TmuxTarget::default()
    };
    let details = TmuxDetailState {
        session_id: Some("$1".to_owned()),
        session_name: Some("work".to_owned()),
        windows: Some(Vec::new()),
        generation: 7,
        ..TmuxDetailState::default()
    };
    let session = TmuxSession {
        id: "$1".into(),
        name: "work".into(),
        attached: false,
        clients: 0,
        windows: 1,
        current_path: None,
        created_at: Some(100),
        activity_at: Some(100),
        target_ref: "ssh-fixture:work".into(),
    };
    let guard = TmuxKilledDetailGuard::freeze(&target, 5, &details, Some(&session))
        .expect("complete identity should freeze cleanup guard");
    let listed = TmuxSession {
        attached: true,
        clients: 2,
        activity_at: Some(200),
        ..session.clone()
    };

    // The list refresh only updates descriptions such as attached/clients, does not reload the
    // details of windows/panes, nor advances the generation of details. Even if the tmux server
    // restarts within the same second and uses up the identity fields, what is cleared here can
    // only be the old details from the time of submission. The details of new sessions only appear
    // after re-selection or reloading of windows/spill pane. All such actions increment the
    // generation of details and are blocked by the gate. Individual capture reads do not increment
    // the generation, but old receipts will still be rejected after being cleared.
    assert!(guard.can_clear(true, &target, 5, &details, std::slice::from_ref(&listed)));
    assert!(!guard.can_clear(false, &target, 5, &details, std::slice::from_ref(&listed)));

    // After switching to another profile or advancing to another generation, the old details no longer apply to the current query.
    let other_target = TmuxTarget {
        profile_id: Some("beta".to_owned()),
        ..target.clone()
    };
    assert!(!guard.can_clear(
        true,
        &other_target,
        5,
        &details,
        std::slice::from_ref(&listed)
    ));
    assert!(!guard.can_clear(true, &target, 6, &details, std::slice::from_ref(&listed)));

    // When a user quickly selects any session, the relevant generation will be incremented. Even if the same ID is selected, it must still be retained.
    let reselected_same_id = TmuxDetailState {
        session_id: Some("$1".to_owned()),
        generation: 8,
        ..TmuxDetailState::default()
    };
    assert!(!guard.can_clear(
        true,
        &target,
        5,
        &reselected_same_id,
        std::slice::from_ref(&listed)
    ));
    let selected_other = TmuxDetailState {
        session_id: Some("$2".to_owned()),
        generation: 7,
        ..TmuxDetailState::default()
    };
    assert!(!guard.can_clear(
        true,
        &target,
        5,
        &selected_other,
        std::slice::from_ref(&listed)
    ));

    // If the session no longer exists in the list, or if a session with the same ID has been recreated, then it cannot be cleared anymore.
    assert!(!guard.can_clear(true, &target, 5, &details, &[]));
    let rebuilt = TmuxSession {
        created_at: Some(101),
        ..session.clone()
    };
    assert!(!guard.can_clear(true, &target, 5, &details, &[rebuilt]));

    // When the creation time is missing, it becomes impossible to cross-refresh and verify identity. During the freezing phase, any attempts at cleanup will be abandoned.
    let unknown_identity = TmuxSession {
        created_at: None,
        ..session
    };
    assert!(TmuxKilledDetailGuard::freeze(&target, 5, &details, Some(&unknown_identity)).is_none());
    assert!(
        TmuxKilledDetailGuard::freeze(&target, 5, &selected_other, Some(&unknown_identity))
            .is_none()
    );
}

/// Only when the real `list_sessions` is successful (including an empty list) will the dirty state
/// after writing be cleared. Probe-only snapshots cannot be used to reserve verification
/// opportunities. This test verifies the production judgment predicate of `load_tmux` and the dirty
/// state transition, without pretending to be a complete asynchronous read test.
///
/// @author kongweiguang
#[test]
fn tmux_dirty_is_consumed_only_by_an_actual_session_list() {
    let target = TmuxTarget {
        host_id: Some(HostId::new()),
        ..TmuxTarget::default()
    };
    let snapshot = |available: bool| TmuxSnapshot {
        capability: TmuxCapability {
            target_ref: "ssh-fixture:work".to_owned(),
            available,
            version: available.then(|| "tmux 3.4".to_owned()),
            reason: (!available).then(|| "tmux unavailable".to_owned()),
        },
        sessions: Vec::new(),
    };

    let probe_only = snapshot(false);
    assert!(!OperationsView::tmux_snapshot_confirms_refresh(&probe_only));
    let empty_list = snapshot(true);
    assert!(OperationsView::tmux_snapshot_confirms_refresh(&empty_list));

    let mut dirty = DirtyOperationTargets::default();
    dirty.mark_tmux_dirty(target.clone());
    if OperationsView::tmux_snapshot_confirms_refresh(&probe_only) {
        dirty.tmux_refreshed(&target);
    }
    assert!(dirty.tmux_is_dirty(&target));
    if OperationsView::tmux_snapshot_confirms_refresh(&empty_list) {
        dirty.tmux_refreshed(&target);
    }
    assert!(!dirty.tmux_is_dirty(&target));
}

/// After the Compose operation is completed, if there are no container rows remaining, the target will still be preserved intact. It will not be merged with projects that have the same name but are located in different directories.
#[test]
fn retained_compose_project_stays_visible_without_live_containers() {
    let first = ComposeProjectTarget {
        host_id: None,
        runtime: OperationsContainerRuntime::Docker,
        project: "fixture".to_owned(),
        working_dir: "/srv/one".to_owned(),
        config_files: vec!["compose.yml".to_owned()],
    };
    let mut second = first.clone();
    second.working_dir = "/srv/two".to_owned();
    let groups = group_container_projects_with_retained(
        Vec::new(),
        &[first.clone(), second.clone(), first.clone()],
    );
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].target, Some(first));
    assert_eq!(groups[1].target, Some(second));
    assert!(
        groups
            .iter()
            .all(|group| group.containers.is_empty() && group.compose_group)
    );
}

/// The ToolRail panel fixes its own layout; changes in the navigation of other panels cannot alter its content.
#[test]
fn fixed_panel_sections_are_independent_from_each_other_and_dashboard() {
    let mut tmux_panel = SectionSelection::fixed(OperationsSection::Tmux);
    let ports_panel = SectionSelection::fixed(OperationsSection::PortForwards);
    let mut dashboard = SectionSelection::dashboard();

    assert!(!tmux_panel.select(OperationsSection::Containers));
    assert_eq!(tmux_panel.active(), OperationsSection::Tmux);
    assert_eq!(tmux_panel.refresh_scope(), Some(OperationsSection::Tmux));
    assert!(!tmux_panel.watches_forwards());
    assert_eq!(ports_panel.active(), OperationsSection::PortForwards);
    assert_eq!(
        ports_panel.refresh_scope(),
        Some(OperationsSection::PortForwards)
    );
    assert!(ports_panel.watches_forwards());

    assert!(dashboard.select(OperationsSection::Containers));
    assert_eq!(dashboard.active(), OperationsSection::Containers);
    assert_eq!(dashboard.refresh_scope(), None);
    assert!(dashboard.watches_forwards());
    assert_eq!(tmux_panel.active(), OperationsSection::Tmux);
    assert_eq!(ports_panel.active(), OperationsSection::PortForwards);
}

/// If the attempt fails, it cannot be disguised as an empty list. Moreover, when the retry fails, the old successful snapshot should still be retained and marked accordingly.
#[test]
fn section_failure_preserves_last_success_without_claiming_ready() {
    let mut section = SectionState::new();
    assert_eq!(section.phase(), SectionPhase::NotLoaded);
    assert!(section.data().is_none());

    let initial = section.begin(1);
    assert!(section.complete(&initial, Ok(vec!["container-1"])));
    assert_eq!(section.phase(), SectionPhase::Ready);
    assert_eq!(section.data(), Some(&vec!["container-1"]));

    let retry = section.begin(1);
    assert_eq!(section.phase(), SectionPhase::Loading);
    assert!(section.complete(&retry, Err("runtime unavailable".to_owned())));
    assert_eq!(section.phase(), SectionPhase::Failed);
    assert_eq!(section.error(), Some("runtime unavailable"));
    assert_eq!(section.data(), Some(&vec!["container-1"]));
}

/// Even if old requests for the same section are returned later than new requests, they cannot overwrite the latest successful snapshots.
#[test]
fn older_request_result_is_ignored_after_a_retry() {
    let mut section = SectionState::new();
    let old = section.begin(4);
    let latest = section.begin(4);

    assert!(!section.complete(&old, Ok("stale")));
    assert_eq!(section.phase(), SectionPhase::Loading);
    assert!(section.complete(&latest, Ok("fresh")));
    assert_eq!(section.data(), Some(&"fresh"));
}

/// The new details query will cancel the old request, and only the last selection will be allowed to modify the shared output panel.
#[test]
fn latest_request_cancels_older_ticket_and_accepts_only_current_receipt() {
    let mut requests = LatestRequestState::default();
    let old = requests.begin();
    let old_cancellation = old.cancellation.clone();
    let latest = requests.begin();

    assert!(old_cancellation.is_cancelled());
    assert!(!requests.is_current(&old));
    assert!(requests.is_current(&latest));
    assert!(requests.complete(&latest));
    assert!(!requests.is_current(&latest));
}

/// After the executor cancels the current query, the block exits the loading process, and the data that has been successfully read is retained.
#[test]
fn cancelling_current_section_request_preserves_snapshot_and_leaves_loading() {
    let mut section = SectionState::new();
    let loaded = section.begin(1);
    assert!(section.complete(&loaded, Ok(vec!["snapshot"])));
    let pending = section.begin(1);

    assert!(section.cancel(&pending));
    assert_eq!(section.phase(), SectionPhase::Cancelled);
    assert_eq!(section.data(), Some(&vec!["snapshot"]));
    assert!(!section.is_current(&pending));
}

/// The target switch will cancel any unfinished requests, clear the old target snapshots, and reject any late acknowledgments from the old targets.
#[test]
fn target_reset_cancels_pending_request_and_rejects_late_result() {
    let mut section = SectionState::new();
    let old = section.begin(11);
    let cancellation = old.cancellation.clone();

    section.reset(12);

    assert!(cancellation.is_cancelled());
    assert_eq!(section.phase(), SectionPhase::NotLoaded);
    assert!(section.data().is_none());
    assert!(!section.complete(&old, Ok("old target")));
}

/// Only when there is no pane, can the host be selected for borrowing; Local, SSH, and unavailable panes all maintain their own target semantics.
///
/// @author kongweiguang
#[test]
fn selected_host_fallback_requires_absent_pane_context() {
    let selected = HostId::new();
    let active_host = HostId::new();
    assert_eq!(
        resolve_tool_rail_operation_target(
            ActiveOperationsPaneTarget::Absent,
            Some(selected.clone()),
        ),
        ToolRailOperationTarget::Ssh { host_id: selected },
    );
    assert_eq!(
        resolve_tool_rail_operation_target(
            ActiveOperationsPaneTarget::Local,
            Some(active_host.clone()),
        ),
        ToolRailOperationTarget::Local,
    );
    assert_eq!(
        resolve_tool_rail_operation_target(
            ActiveOperationsPaneTarget::Ssh(active_host.clone()),
            Some(HostId::new()),
        ),
        ToolRailOperationTarget::Ssh {
            host_id: active_host
        },
    );
    assert_eq!(
        resolve_tool_rail_operation_target(
            ActiveOperationsPaneTarget::Unavailable,
            Some(HostId::new()),
        ),
        ToolRailOperationTarget::Unavailable,
    );
    assert_eq!(
        resolve_tool_rail_operation_target(ActiveOperationsPaneTarget::Absent, None),
        ToolRailOperationTarget::Unavailable,
    );
}

/// The "Add" option is only used for complete pages without fixed tool targets. The "Fixed Local/Unavailable" option does not fall back on hosts.
///
/// @author kongweiguang
#[test]
fn forward_add_target_requires_an_explicit_ssh_target() {
    let selected = HostId::parse("selected-host").unwrap();
    let fixed = HostId::parse("fixed-host").unwrap();
    let fixed_ssh = ToolRailOperationTarget::Ssh {
        host_id: fixed.clone(),
    };

    assert_eq!(
        resolve_forward_add_host(None, Some(&selected)),
        Some(selected.clone())
    );
    assert_eq!(
        resolve_forward_add_host(Some(&fixed_ssh), Some(&selected)),
        Some(fixed)
    );
    assert_eq!(
        resolve_forward_add_host(Some(&ToolRailOperationTarget::Local), Some(&selected)),
        None
    );
    assert_eq!(
        resolve_forward_add_host(Some(&ToolRailOperationTarget::Unavailable), Some(&selected)),
        None
    );
}

/// Even if the container pane has an SSH host, it only displays dedicated instructions. You cannot use the sidebar to select the host and create a tunnel.
///
/// @author kongweiguang
#[test]
fn container_forwarding_context_shows_hint_without_host_fallback() {
    let container_host = HostId::parse("container-host").unwrap();
    let selected_host = HostId::parse("selected-host").unwrap();
    let container_target = ContainerTarget {
        host_id: Some(container_host.clone()),
        runtime: OperationsContainerRuntime::Docker,
        container_id: "container-1".to_owned(),
    };
    let target = resolve_ports_panel_target(
        ToolRailOperationTarget::Ssh {
            host_id: container_host,
        },
        Some(&container_target),
    );

    assert_eq!(target, ToolRailOperationTarget::Unavailable);
    assert_eq!(
        forward_unavailable_hint(Some(&container_target)).0,
        "当前容器目标不支持直接创建 SSH 隧道。请切回宿主 SSH 主机管理端口转发。"
    );
    assert_eq!(
        resolve_forward_add_host(Some(&target), Some(&selected_host)),
        None
    );
}

/// Add the HostId that remains frozen when the application is opened for continuous use. Edit to prioritize binding the original definition, and keep no target if there is no snapshot available.
///
/// @author kongweiguang
#[test]
fn forward_form_uses_frozen_add_host_and_original_edit_host() {
    let frozen = HostId::parse("host-a").unwrap();
    let selected_after_open = HostId::parse("host-b").unwrap();

    let add_target = resolve_forward_form_host(None, Some(&frozen));
    assert_eq!(add_target, Some(frozen.clone()));
    assert_ne!(add_target.as_ref(), Some(&selected_after_open));
    assert_eq!(
        resolve_forward_form_host(Some(&selected_after_open), Some(&frozen)),
        Some(selected_after_open)
    );
    assert_eq!(resolve_forward_form_host(None, None), None);
}

/// If the host is not frozen or the form is closed, submission will be disabled. The missing snapshots will not be compensated by the newly selected targets.
///
/// @author kongweiguang
#[test]
fn forward_form_save_requires_open_form_and_frozen_host() {
    let host = HostId::parse("host-a").unwrap();

    assert!(forward_form_can_save(true, Some(&host)));
    assert!(!forward_form_can_save(true, None));
    assert!(!forward_form_can_save(false, Some(&host)));
}

/// The same-generation strategy rejects late receipt notices sent before the switch of the selected host.
///
/// @author kongweiguang
#[test]
fn selected_host_switch_rejects_late_server_result() {
    let mut server = SectionState::new();
    let host_a_request = server.begin(41);
    let cancellation = host_a_request.cancellation.clone();
    server.reset(42);

    assert!(cancellation.is_cancelled());
    assert!(!server.complete(&host_a_request, Ok("host A snapshot")));
    let host_b_request = server.begin(42);
    assert!(server.complete(&host_b_request, Ok("host B snapshot")));
    assert_eq!(server.data(), Some(&"host B snapshot"));
}

/// The selected SSH host only allows queries using tmux; the attach operation requires that there exists a valid pane target binding match.
///
/// @author kongweiguang
#[test]
fn selected_host_tmux_query_does_not_enable_unbound_attach() {
    let host_a = HostId::new();
    let query_target = kerminal_core::model::operations::TmuxTarget {
        host_id: Some(host_a.clone()),
        ..kerminal_core::model::operations::TmuxTarget::default()
    };
    let matching = TmuxAttachTarget::Ssh { host_id: host_a };
    let mismatching = TmuxAttachTarget::Ssh {
        host_id: HostId::new(),
    };

    assert!(!tmux_attach_binding_matches_target(None, &query_target));
    assert!(!tmux_attach_binding_matches_target(
        Some(&mismatching),
        &query_target,
    ));
    assert!(tmux_attach_binding_matches_target(
        Some(&matching),
        &query_target,
    ));
}

/// Construct a fixed panel that can distinguish between the pane owner and the tmux host/profile identity, for use in switching between boundaries during regression.
///
/// The TabId is provided by the caller. This ensures that in the same scenario, only the pane,
/// session, and owner generation are changed between A and B. This prevents the misinterpretation
/// of “switching tabs” as “switching panes within the same tab”, thereby avoiding relaxation of the
/// owner assertion.
///
/// @author kongweiguang
fn tmux_attach_binding_fixture(
    tab_id: TabId,
    host_id: Option<HostId>,
    profile_id: Option<&str>,
    pane_id: PaneId,
) -> TmuxAttachTerminalBinding {
    TmuxAttachTerminalBinding {
        pane_id: pane_id.clone(),
        target: host_id.map_or_else(
            || TmuxAttachTarget::Local {
                profile_id: profile_id.map(str::to_owned),
            },
            |host_id| TmuxAttachTarget::Ssh { host_id },
        ),
        binding: UiSessionBinding {
            session_id: SessionId::new(),
            owner: SessionOwner::Ui { tab_id, pane_id },
            session_generation: 4,
        },
        working_directory: None,
    }
}

/// Create a real UI owner for the pure identity comparison test, ensuring that both the pane and the reconnection generation participate in the full equality verification.
///
/// @author kongweiguang
fn tmux_detach_intent_fixture() -> (TmuxDetachIntent, TmuxTarget, TmuxAttachTerminalBinding) {
    let host_id = HostId::new();
    let pane_id = PaneId::new();
    let terminal = TmuxAttachTerminalBinding {
        pane_id: pane_id.clone(),
        target: TmuxAttachTarget::Ssh {
            host_id: host_id.clone(),
        },
        binding: UiSessionBinding {
            session_id: SessionId::new(),
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id,
            },
            session_generation: 4,
        },
        working_directory: Some("/srv/app".to_owned()),
    };
    let target = TmuxTarget {
        host_id: Some(host_id),
        socket_name: Some("work".to_owned()),
        ..TmuxTarget::default()
    };
    let intent = TmuxDetachIntent {
        target: target.clone(),
        terminal: terminal.clone(),
    };
    (intent, target, terminal)
}

/// The Header Detach process does not depend on previous Attach or Session Snapshots. However, it still binds the tmux target to the pane owner/generation.
///
/// @author kongweiguang
#[test]
fn tmux_detach_intent_rejects_stale_target_and_terminal_binding() {
    let (intent, target, terminal) = tmux_detach_intent_fixture();
    assert!(tmux_detach_intent_matches_current(
        &intent, &target, &terminal
    ));
    assert!(tmux_detach_intent_can_send(
        &intent, &target, &terminal, false, false
    ));
    assert!(!tmux_detach_intent_can_send(
        &intent, &target, &terminal, true, false
    ));
    assert!(!tmux_detach_intent_can_send(
        &intent, &target, &terminal, false, true
    ));

    let other_socket = TmuxTarget {
        socket_name: Some("other".to_owned()),
        ..target.clone()
    };
    assert!(!tmux_detach_intent_matches_current(
        &intent,
        &other_socket,
        &terminal
    ));

    let mut reconnected_terminal = terminal.clone();
    reconnected_terminal.binding.session_generation += 1;
    assert!(!tmux_detach_intent_matches_current(
        &intent,
        &target,
        &reconnected_terminal,
    ));

    let mut changed_working_directory = terminal.clone();
    changed_working_directory.working_directory = Some("/srv/other".to_owned());
    assert!(tmux_detach_intent_matches_current(
        &intent,
        &target,
        &changed_working_directory,
    ));

    let mut other_pane = terminal.clone();
    other_pane.pane_id = PaneId::new();
    assert!(!tmux_detach_intent_matches_current(
        &intent,
        &target,
        &other_pane
    ));
}

/// For the same host, changing only the pane that contains the attachment owner allows the use of the same data queried by tmux and already loaded into memory.
///
/// @author kongweiguang
#[test]
fn tmux_attach_owner_switch_on_same_ssh_host_keeps_query_data() {
    let tab_id = TabId::new();
    let host_id = HostId::new();
    let previous =
        tmux_attach_binding_fixture(tab_id.clone(), Some(host_id.clone()), None, PaneId::new());
    let next = tmux_attach_binding_fixture(tab_id, Some(host_id), None, PaneId::new());
    let previous_target = previous.target.to_tmux_target();
    let next_target = next.target.to_tmux_target();
    assert_eq!(previous_target, next_target);

    let transition = plan_tmux_attach_transition(
        Some(&previous),
        Some(&next),
        &previous_target,
        &next_target,
        true,
        SectionPhase::Ready,
        true,
    );
    assert!(transition.owner_changed);
    // The `owner_changed` event drives the increment of the view generation in the setter, freezes
    // the confirmation process for cleanup, and cancels the `detach` operation. Here, it is
    // required that `reset_reads/load_sessions` be set to false, ensuring that the setter makes
    // consistent reuse decisions. The actual retention of the list and details is handled by the
    // real setter in the `operations_tmux_binding`.
    assert!(!transition.reset_reads);
    assert!(!transition.load_sessions);

    // When the SSH query indicates that the target is still valid and the attach binding has just been obtained, there should be no need to discard the host-level list or reread it.
    let transition = plan_tmux_attach_transition(
        None,
        Some(&next),
        &next_target,
        &next_target,
        true,
        SectionPhase::Ready,
        true,
    );
    assert!(transition.owner_changed);
    assert!(!transition.reset_reads);
    assert!(!transition.load_sessions);

    // The working directory only affects the input during the “attach” operation, and has no impact on the tmux identity query. Changes to the working directory belonging to the same owner should not trigger a reread of the session.
    let mut changed_working_directory = next.clone();
    changed_working_directory.working_directory = Some("/srv/other".to_owned());
    let transition = plan_tmux_attach_transition(
        Some(&next),
        Some(&changed_working_directory),
        &next_target,
        &next_target,
        true,
        SectionPhase::Ready,
        true,
    );
    assert!(!transition.owner_changed);
    assert!(!transition.reset_reads);
    assert!(!transition.load_sessions);
}

/// The tmux list and details are reset only when there is a change in the host/profile identity. Once the new target is available, it will be displayed accordingly.
///
/// @author kongweiguang
#[test]
fn tmux_attach_target_change_resets_and_reads_current_target() {
    let tab_id = TabId::new();
    let previous =
        tmux_attach_binding_fixture(tab_id.clone(), Some(HostId::new()), None, PaneId::new());
    let next = tmux_attach_binding_fixture(tab_id, Some(HostId::new()), None, PaneId::new());
    let previous_target = previous.target.to_tmux_target();
    let next_target = next.target.to_tmux_target();
    assert_ne!(previous_target, next_target);

    let transition = plan_tmux_attach_transition(
        Some(&previous),
        Some(&next),
        &previous_target,
        &next_target,
        true,
        SectionPhase::Ready,
        true,
    );
    assert!(transition.owner_changed);
    assert!(transition.reset_reads);
    assert!(transition.load_sessions);

    let tab_id = TabId::new();
    let previous = tmux_attach_binding_fixture(tab_id.clone(), None, Some("alpha"), PaneId::new());
    let next = tmux_attach_binding_fixture(tab_id, None, Some("beta"), PaneId::new());
    let previous_target = previous.target.to_tmux_target();
    let next_target = next.target.to_tmux_target();
    assert_ne!(previous_target, next_target);
    let transition = plan_tmux_attach_transition(
        Some(&previous),
        Some(&next),
        &previous_target,
        &next_target,
        true,
        SectionPhase::Ready,
        true,
    );
    assert!(transition.owner_changed);
    assert!(transition.reset_reads);
    assert!(transition.load_sessions);
}

/// When a target becomes invalid, the old queries and related details should be discarded. The data of these invalid targets cannot be reused for future queries.
///
/// @author kongweiguang
#[test]
fn tmux_attach_invalid_target_resets_without_refetch() {
    let previous =
        tmux_attach_binding_fixture(TabId::new(), Some(HostId::new()), None, PaneId::new());
    let target = previous.target.to_tmux_target();
    let transition = plan_tmux_attach_transition(
        Some(&previous),
        None,
        &target,
        &target,
        false,
        SectionPhase::Ready,
        true,
    );
    assert!(transition.owner_changed);
    assert!(transition.reset_reads);
    assert!(!transition.load_sessions);
}

/// When the panel is hidden or not initialized yet, only the reset operation needs to be performed. Once it becomes visible again, reading from the beginning is still allowed.
///
/// @author kongweiguang
#[test]
fn tmux_attach_target_change_waits_for_activation_and_initial_load() {
    let tab_id = TabId::new();
    let host_id = HostId::new();
    let previous =
        tmux_attach_binding_fixture(tab_id.clone(), Some(host_id.clone()), None, PaneId::new());
    let next = tmux_attach_binding_fixture(tab_id.clone(), Some(host_id), None, PaneId::new());
    let previous_target = previous.target.to_tmux_target();
    let next_target = next.target.to_tmux_target();
    assert_eq!(previous_target, next_target);

    let other_previous =
        tmux_attach_binding_fixture(tab_id.clone(), Some(HostId::new()), None, PaneId::new());
    let other_next = tmux_attach_binding_fixture(tab_id, Some(HostId::new()), None, PaneId::new());
    let other_previous_target = other_previous.target.to_tmux_target();
    let other_next_target = other_next.target.to_tmux_target();
    assert_ne!(other_previous_target, other_next_target);

    let hidden = plan_tmux_attach_transition(
        Some(&other_previous),
        Some(&other_next),
        &other_previous_target,
        &other_next_target,
        true,
        SectionPhase::Ready,
        false,
    );
    assert!(hidden.owner_changed);
    assert!(hidden.reset_reads);
    assert!(!hidden.load_sessions);

    let same_target_not_loaded = plan_tmux_attach_transition(
        Some(&previous),
        Some(&next),
        &previous_target,
        &next_target,
        true,
        SectionPhase::NotLoaded,
        true,
    );
    assert!(same_target_not_loaded.owner_changed);
    assert!(!same_target_not_loaded.reset_reads);
    assert!(same_target_not_loaded.load_sessions);
}

/// When the target is reading, successful, failing, or canceling, do not request the same pane again. Keep the snapshot for user operation.
///
/// @author kongweiguang
#[test]
fn tmux_attach_same_target_keeps_inflight_and_retryable_reads() {
    let tab_id = TabId::new();
    let host_id = HostId::new();
    let previous =
        tmux_attach_binding_fixture(tab_id.clone(), Some(host_id.clone()), None, PaneId::new());
    let next = tmux_attach_binding_fixture(tab_id, Some(host_id), None, PaneId::new());
    let target = previous.target.to_tmux_target();
    assert_eq!(target, next.target.to_tmux_target());

    // For failed/cancelled operations, the current state remains unchanged. Panels are not
    // automatically retried to avoid repeated remote reads when the user has not given any
    // confirmation. If a recovery is necessary, it can only be done by explicitly refreshing the
    // data.
    for phase in [
        SectionPhase::Loading,
        SectionPhase::Ready,
        SectionPhase::Failed,
        SectionPhase::Cancelled,
    ] {
        let transition = plan_tmux_attach_transition(
            Some(&previous),
            Some(&next),
            &target,
            &target,
            true,
            phase,
            true,
        );
        assert!(transition.owner_changed);
        assert!(!transition.reset_reads, "phase {phase:?}");
        assert!(!transition.load_sessions, "phase {phase:?}");
    }
}

/// When the panel is turned off, the section will cancel any ongoing reading tasks.
#[test]
fn dropping_section_cancels_pending_request() {
    let mut section = SectionState::<()>::new();
    let ticket = section.begin(1);
    let cancellation = ticket.cancellation.clone();

    drop(section);

    assert!(cancellation.is_cancelled());
}

/// Each ToolRail instance holds its own refresh tickets. Closing one panel does not cancel the reading of another panel.
#[test]
fn panel_refresh_cancellation_is_scoped_to_its_own_section_state() {
    let mut left_panel = SectionState::<u8>::new();
    let mut bottom_panel = SectionState::<u8>::new();
    let left_ticket = left_panel.begin(1);
    let bottom_ticket = bottom_panel.begin(1);

    left_panel.reset(2);

    assert!(left_ticket.cancellation.is_cancelled());
    assert!(!bottom_ticket.cancellation.is_cancelled());
    assert!(bottom_panel.complete(&bottom_ticket, Ok(7)));
    assert_eq!(bottom_panel.data(), Some(&7));
}

/// For old targets, the delayed container receipts only indicate the original host/runtime situation. Only after a successful read operation after the switchback can any residual issues be cleared.
#[test]
fn stale_container_mutation_marks_original_target_until_authoritative_refresh() {
    let old_host = Some(HostId::new());
    let current_host = Some(HostId::new());
    let mut dirty = DirtyOperationTargets::default();

    assert!(!dirty.container_mutation_completed(
        old_host.clone(),
        ContainerRuntime::Docker,
        &current_host,
        ContainerRuntime::Docker,
    ));
    assert!(
        dirty
            .containers
            .contains(&(old_host.clone(), ContainerRuntime::Docker))
    );
    assert!(
        !dirty
            .containers
            .contains(&(current_host.clone(), ContainerRuntime::Docker))
    );

    assert!(dirty.container_mutation_completed(
        old_host.clone(),
        ContainerRuntime::Docker,
        &old_host,
        ContainerRuntime::Docker,
    ));
    assert!(
        dirty
            .containers
            .contains(&(old_host.clone(), ContainerRuntime::Docker))
    );
    dirty.container_refreshed(&old_host, ContainerRuntime::Docker);
    assert!(
        !dirty
            .containers
            .contains(&(old_host.clone(), ContainerRuntime::Docker))
    );
}

/// The tmux reply is refreshed whenever the target is queried completely. The “dirty” state only keeps track of the unconfirmed status of the current target; it will be reset to the correct state by the target itself.
///
/// Changes to the same target pane only affect state rewriting; old data written to the old target is not cached. Reverting to the previous state requires resetting the system, otherwise it will result in dirty states.
///
/// @author kongweiguang
#[test]
fn tmux_mutation_decision_scopes_refresh_and_dirty_to_full_target() {
    let host = HostId::new();
    let ssh_target = TmuxTarget {
        host_id: Some(host.clone()),
        ..TmuxTarget::default()
    };
    let mut dirty = DirtyOperationTargets::default();

    let same_view = dirty.tmux_mutation_completed(ssh_target.clone(), &ssh_target, 3, 3);
    assert!(same_view.refresh_current_target);
    assert!(same_view.update_current_view);
    assert!(dirty.tmux_is_dirty(&ssh_target));
    dirty.tmux_refreshed(&ssh_target);
    assert!(!dirty.tmux_is_dirty(&ssh_target));

    // When switching between queries, the list can still be refreshed. However, the confirmation/status information from the old panel cannot be written back to the new panel.
    let changed_pane = dirty.tmux_mutation_completed(ssh_target.clone(), &ssh_target, 3, 4);
    assert!(changed_pane.refresh_current_target);
    assert!(!changed_pane.update_current_view);
    dirty.tmux_refreshed(&ssh_target);

    let alpha = TmuxTarget {
        profile_id: Some("alpha".to_owned()),
        ..TmuxTarget::default()
    };
    let beta = TmuxTarget {
        profile_id: Some("beta".to_owned()),
        ..TmuxTarget::default()
    };
    assert_ne!(alpha, beta);

    // When the delayed receipt for the local profile “alpha” reaches “beta”, it cannot trigger any
    // refresh or modification of the “beta” view. In the bounded state, the “alpha” profile does
    // not retain any historical data regarding “dirty” states. When returning to the previous
    // state, this information is reset to unconfirmed by the target profile.
    let late_alpha = dirty.tmux_mutation_completed(alpha.clone(), &beta, 3, 3);
    assert!(!late_alpha.refresh_current_target);
    assert!(!late_alpha.update_current_view);
    assert!(!dirty.tmux_is_dirty(&alpha));
    assert!(!dirty.tmux_is_dirty(&beta));

    // The beta version was successfully read. Only the dirty states related to the beta version have been cleared. Unchecked changes related to the alpha version cannot be processed yet.
    dirty.tmux_refreshed(&beta);
    assert!(!dirty.tmux_is_dirty(&alpha));
    assert!(!dirty.tmux_is_dirty(&beta));

    // Returning to the alpha state represents a new reset of objectives. All unconfirmed actions are retained, and opportunities for retrying can be preserved if they are unsuccessful or unavailable.
    dirty.mark_tmux_dirty(alpha.clone());
    let returned = dirty.tmux_mutation_completed(alpha.clone(), &alpha, 3, 7);
    assert!(returned.refresh_current_target);
    assert!(!returned.update_current_view);
    // In case of failure, retrying will not trigger the tmux_refreshed function; the “dirty” status is retained until the same target is successfully accessed, thereby preventing failures from being considered as already resolved.
    assert!(dirty.tmux_is_dirty(&alpha));
    dirty.tmux_refreshed(&alpha);
    assert!(!dirty.tmux_is_dirty(&alpha));

    // Although they share the same host and profile, their sockets are different. Therefore, they still represent separate query targets. They cannot be refreshed together, nor can any of them be used to clean up dirty data.
    let socket_a = TmuxTarget {
        host_id: Some(host.clone()),
        socket_name: Some("a".to_owned()),
        ..TmuxTarget::default()
    };
    let socket_b = TmuxTarget {
        host_id: Some(host),
        socket_name: Some("b".to_owned()),
        ..TmuxTarget::default()
    };
    let other_socket = dirty.tmux_mutation_completed(socket_a.clone(), &socket_b, 1, 1);
    assert!(!other_socket.refresh_current_target);
    assert!(!other_socket.update_current_view);
    assert!(!dirty.tmux_is_dirty(&socket_a));
    assert!(!dirty.tmux_is_dirty(&socket_b));
    dirty.tmux_refreshed(&socket_b);
    assert!(!dirty.tmux_is_dirty(&socket_a));

    // The current target is overwritten only once, with only one unconfirmed target being retained. After switching targets, the old markers are covered by the new target. The state has a fixed upper limit.
    for _ in 0..100 {
        dirty.mark_tmux_dirty(socket_a.clone());
    }
    assert!(dirty.tmux_is_dirty(&socket_a));
    dirty.mark_tmux_dirty(alpha.clone());
    assert!(dirty.tmux_is_dirty(&alpha));
    assert!(!dirty.tmux_is_dirty(&socket_a));
}

/// In the state module, it retains the regression of private targets, allowing for late successes without binding historical data or additional samples. This prevents exposing the getter mechanism during testing.
///
/// @author kongweiguang
#[test]
fn stale_server_success_does_not_pollute_history() {
    let mut section = SectionState::new();
    let stale_ticket = section.begin(7);
    let current_ticket = section.begin(7);
    let mut history = ServerInfoHistory::default();
    let stale_snapshot = server_snapshot(ServerInfoTarget::Local, 100);

    assert!(!history.complete_if_current(&mut section, &stale_ticket, stale_snapshot));
    assert!(history.samples().is_empty());
    assert_eq!(history.target, None);
    assert!(section.is_current(&current_ticket));
    assert_eq!(section.phase(), SectionPhase::Loading);
}

/// Historical monitoring data is re-sorted based on actual time intervals. The oldest records are eliminated when the bounded capacity is exceeded.
#[test]
fn server_history_deduplicates_and_bounds_fast_samples() {
    let mut history = ServerInfoHistory::default();
    for sample_time in 1..=65 {
        assert!(history.record(&server_snapshot(ServerInfoTarget::Local, sample_time)));
    }
    assert!(!history.record(&server_snapshot(ServerInfoTarget::Local, 65)));
    assert_eq!(history.samples().len(), 60);
    assert_eq!(history.samples().front().unwrap().sampled_at_unix_ms, 6);
    assert_eq!(history.samples().back().unwrap().sampled_at_unix_ms, 65);
}

/// The main version is first ranked based on its effective rate, and then the results are filtered. For devices with the same traffic consumption, they will still be included in the list of collected results.
///
/// @author kongweiguang
#[test]
fn network_interfaces_rank_sampled_rates_before_filtering() {
    let rates = vec![
        network_rate("lo", Some(0.5), Some(0.5)),
        network_rate("enp0s1", Some(2.0), Some(3.0)),
        network_rate("enp0s2", Some(40.0), Some(10.0)),
        network_rate("enp0s3", Some(20.0), Some(30.0)),
        network_rate("docker0", Some(100.0), Some(100.0)),
    ];
    let counters = Vec::new();

    let all = filtered_network_rates(&rates, &counters, ServerNetworkFilter::All);
    assert_eq!(
        all.iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        vec!["docker0", "enp0s2", "enp0s3", "enp0s1", "lo"]
    );

    let primary = filtered_network_rates(&rates, &counters, ServerNetworkFilter::Primary);
    assert_eq!(
        primary
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        vec!["enp0s2", "enp0s3", "enp0s1"]
    );

    let virtual_rates = filtered_network_rates(&rates, &counters, ServerNetworkFilter::Virtual);
    assert_eq!(
        virtual_rates
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        vec!["docker0"]
    );
}

/// When the first rate sample is missing, the ranking is based on the current sending and receiving counts. Then, a Primary fallback target is selected from the non-loop interfaces.
///
/// @author kongweiguang
#[test]
fn network_interfaces_rank_counters_before_primary_fallback() {
    let rates = vec![
        network_rate("lo", None, None),
        network_rate("docker0", None, None),
        network_rate("tun0", None, None),
        network_rate("cni0", None, None),
    ];
    let counters = vec![
        NetworkCounterSnapshot {
            name: "lo".to_owned(),
            rx_bytes: 1_000,
            tx_bytes: 0,
        },
        NetworkCounterSnapshot {
            name: "docker0".to_owned(),
            rx_bytes: 100,
            tx_bytes: 0,
        },
        NetworkCounterSnapshot {
            name: "tun0".to_owned(),
            rx_bytes: 101,
            tx_bytes: 0,
        },
        NetworkCounterSnapshot {
            name: "cni0".to_owned(),
            rx_bytes: 10,
            tx_bytes: 0,
        },
    ];

    let all = filtered_network_rates(&rates, &counters, ServerNetworkFilter::All);
    assert_eq!(
        all.iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        vec!["lo", "tun0", "docker0", "cni0"]
    );
    let primary = filtered_network_rates(&rates, &counters, ServerNetworkFilter::Primary);
    assert_eq!(
        primary
            .iter()
            .map(|rate| rate.name.as_str())
            .collect::<Vec<_>>(),
        vec!["tun0"]
    );
}

/// The overview of historical data only includes information related to the Primary interface. For directions where data is missing, breakpoints are retained. In cases where no physical interface exists, the interface with the highest traffic among all interfaces will be used instead of the loopback interface.
///
/// @author kongweiguang
#[test]
fn server_history_keeps_primary_network_rate_gaps_without_cross_role_fallback() {
    let mut history = ServerInfoHistory::default();
    let mut primary = server_snapshot(ServerInfoTarget::Local, 100);
    primary.network_rates = vec![
        network_rate("lo", Some(1_000.0), Some(1_000.0)),
        network_rate("enp0s1", Some(100.0), None),
        network_rate("enp0s2", None, Some(200.0)),
        network_rate("docker0", Some(500.0), Some(700.0)),
    ];
    assert!(history.record(&primary));
    let sample = history.samples().back().unwrap();
    assert_eq!(sample.receive_bytes_per_second, Some(100.0));
    assert_eq!(sample.transmit_bytes_per_second, Some(200.0));

    let mut partial = server_snapshot(ServerInfoTarget::Local, 200);
    partial.network_rates = vec![
        network_rate("lo", Some(1.0), Some(2.0)),
        network_rate("enp0s1", None, Some(7.0)),
        network_rate("docker0", Some(50.0), Some(60.0)),
    ];
    assert!(history.record(&partial));
    let sample = history.samples().back().unwrap();
    assert_eq!(sample.receive_bytes_per_second, None);
    assert_eq!(sample.transmit_bytes_per_second, Some(7.0));

    let mut virtual_only = server_snapshot(ServerInfoTarget::Local, 300);
    virtual_only.network_rates = vec![
        network_rate("lo", Some(1.0), Some(2.0)),
        network_rate("docker0", Some(20.0), Some(30.0)),
        network_rate("tun0", Some(40.0), Some(50.0)),
    ];
    assert!(history.record(&virtual_only));
    let sample = history.samples().back().unwrap();
    assert_eq!(sample.receive_bytes_per_second, Some(40.0));
    assert_eq!(sample.transmit_bytes_per_second, Some(50.0));
}

/// When switching targets, the old host’s curve is not displayed to the new container. As a result, there will be no sample points during periods when the service is not available.
#[test]
fn server_history_resets_on_target_change_and_requires_fast_sample_time() {
    let mut history = ServerInfoHistory::default();
    assert!(history.record(&server_snapshot(ServerInfoTarget::Local, 10)));

    let container = ServerInfoTarget::Container {
        host_id: None,
        runtime: OperationsContainerRuntime::Podman,
        container_id: "container-a".to_owned(),
    };
    let mut unsampled_container = server_snapshot(container.clone(), 15);
    unsampled_container.sample_times.fast_at_unix_ms = None;
    assert!(!history.record(&unsampled_container));
    assert!(history.samples().is_empty());

    assert!(history.record(&server_snapshot(container.clone(), 20)));
    assert_eq!(history.samples().len(), 1);
    assert_eq!(history.samples().front().unwrap().sampled_at_unix_ms, 20);

    let mut unsampled = server_snapshot(container.clone(), 30);
    unsampled.sample_times.fast_at_unix_ms = None;
    assert!(!history.record(&unsampled));
    assert_eq!(history.samples().len(), 1);
}

/// The search function takes into account both the container’s identity and the Compose name. For status filtering, only those containers belonging to a specific domain are considered.
#[test]
fn container_search_and_status_filters_use_real_summary_fields() {
    let mut api = container_summary("api", "a1", ContainerStatus::Running, Some("shop"));
    api.target.runtime = ContainerRuntime::Docker;
    api.image = "node:24".to_owned();
    api.ports.push("8080:80/tcp".to_owned());
    let compose = api.compose.as_mut().unwrap();
    compose.service = Some("web".to_owned());
    compose.working_dir = Some("/srv/shop".to_owned());
    compose.config_paths = vec!["/srv/shop/compose.yaml".to_owned()];

    let rows = vec![
        api,
        container_summary("worker", "b2", ContainerStatus::Exited, Some("shop")),
        container_summary("cache", "c3", ContainerStatus::Running, None),
    ];

    let running = filter_containers(&rows, "", ContainerStatusFilter::Running);
    assert_eq!(
        running
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["api", "cache"]
    );
    let project = filter_containers(&rows, "SHOP", ContainerStatusFilter::All);
    assert_eq!(
        project
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["api", "worker"]
    );
    let identity = filter_containers(&rows, "c3", ContainerStatusFilter::All);
    assert_eq!(
        identity
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["cache"]
    );

    for query in [
        "node:24",
        "web",
        "8080:80/tcp",
        "/srv/shop",
        "compose.yaml",
        "docker",
    ] {
        let matches = filter_containers(&rows, query, ContainerStatusFilter::All);
        assert_eq!(
            matches
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["api"],
            "query {query:?} should match the container's searchable metadata"
        );
    }
}

/// Containers are grouped by project. Individual containers remain in separate groups, and their order remains stable.
#[test]
fn container_projects_group_without_merging_standalone_entries() {
    let groups = group_container_projects(vec![
        container_summary("api", "a1", ContainerStatus::Running, Some("shop")),
        container_summary("cache", "c3", ContainerStatus::Running, None),
        container_summary("worker", "b2", ContainerStatus::Exited, Some("shop")),
        container_summary("db", "d4", ContainerStatus::Running, Some("warehouse")),
    ]);

    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].project.as_deref(), Some("shop"));
    assert_eq!(groups[0].containers.len(), 2);
    assert_eq!(groups[1].project, None);
    assert_eq!(groups[1].containers[0].name, "cache");
    assert_eq!(groups[2].project.as_deref(), Some("warehouse"));
}

/// The compose group keys are matched field by field to determine the execution target. Different hosts, runtimes, directories, or configuration orders for the same item will not be merged together.
///
/// @author kongweiguang
#[test]
fn compose_groups_preserve_the_exact_ordered_execution_target() {
    let mut first = container_summary("api", "a1", ContainerStatus::Running, Some("shop"));
    first.compose.as_mut().unwrap().working_dir = Some("/srv/shop".to_owned());
    first.compose.as_mut().unwrap().config_files =
        vec!["compose.yml".to_owned(), "override.yml".to_owned()];
    let mut same_target = first.clone();
    same_target.name = "worker".to_owned();
    same_target.short_id = "b2".to_owned();
    same_target.target.container_id = "b2-full".to_owned();
    same_target.compose.as_mut().unwrap().service = Some("worker".to_owned());

    let mut other_directory = first.clone();
    other_directory.name = "db".to_owned();
    other_directory.short_id = "c3".to_owned();
    other_directory.target.container_id = "c3-full".to_owned();
    other_directory.compose.as_mut().unwrap().working_dir = Some("/srv/other-shop".to_owned());

    let mut reversed_config_order = first.clone();
    reversed_config_order.name = "cache".to_owned();
    reversed_config_order.short_id = "d4".to_owned();
    reversed_config_order.target.container_id = "d4-full".to_owned();
    reversed_config_order
        .compose
        .as_mut()
        .unwrap()
        .config_files
        .reverse();

    let mut other_host = first.clone();
    other_host.name = "remote".to_owned();
    other_host.short_id = "e5".to_owned();
    other_host.target.container_id = "e5-full".to_owned();
    other_host.target.host_id = Some(HostId::new());

    let mut other_runtime = first.clone();
    other_runtime.name = "podman".to_owned();
    other_runtime.short_id = "f6".to_owned();
    other_runtime.target.container_id = "f6-full".to_owned();
    other_runtime.target.runtime = OperationsContainerRuntime::Docker;

    let groups = group_container_projects(vec![
        first,
        same_target,
        other_directory,
        reversed_config_order,
        other_host,
        other_runtime,
    ]);

    assert_eq!(groups.len(), 5);
    assert_eq!(groups[0].containers.len(), 2);
    assert_eq!(
        groups[0].target,
        Some(ComposeProjectTarget {
            host_id: None,
            runtime: OperationsContainerRuntime::Podman,
            project: "shop".to_owned(),
            working_dir: "/srv/shop".to_owned(),
            config_files: vec!["compose.yml".to_owned(), "override.yml".to_owned()],
        })
    );
    assert_eq!(groups[1].containers[0].name, "db");
    assert_eq!(groups[2].containers[0].name, "cache");
    assert!(groups[3].target.as_ref().unwrap().host_id.is_some());
    assert_eq!(
        groups[4].target.as_ref().unwrap().runtime,
        OperationsContainerRuntime::Docker
    );
}

/// When the Compose metadata lacks information about the configuration file identity, it should be displayed separately. Objectives that cannot be proven to be identical should not be attempted to combine into one operation.
///
/// @author kongweiguang
#[test]
fn compose_rows_without_complete_targets_are_not_merged() {
    let mut first = container_summary("api", "a1", ContainerStatus::Running, Some("shop"));
    first.compose.as_mut().unwrap().config_files.clear();
    let mut second = first.clone();
    second.name = "worker".to_owned();
    second.short_id = "b2".to_owned();
    second.target.container_id = "b2-full".to_owned();

    let groups = group_container_projects(vec![first, second]);
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|group| group.target.is_none()));
    assert!(groups.iter().all(|group| group.containers.len() == 1));
}

/// Time is represented in real millisecond intervals. The percentage values range from 0 to 100, without any scaling based on window extremes.
///
/// @author kongweiguang
#[test]
fn metric_plot_uses_real_time_and_absolute_percentage_scale() {
    assert_eq!(
        time_series_position(150, 25.0, 100, 200, 0.0, 100.0),
        Some((0.5, 0.75))
    );
    assert_eq!(
        time_series_position(150, 50.0, 100, 200, 0.0, 100.0),
        Some((0.5, 0.5))
    );
    assert_eq!(time_series_position(150, 50.0, 100, 200, 1.0, 1.0), None);
    assert_eq!(time_series_position(150, -1.0, 100, 200, 0.0, 100.0), None);
    assert_eq!(time_series_position(150, 101.0, 100, 200, 0.0, 100.0), None);
}

/// The network bandwidth is displayed using the same KB/MB unit as used for the main data. If no differential baseline has been established, it will be indicated as “Sampling”.
///
/// @author kongweiguang
#[test]
fn network_rate_labels_keep_units_and_unknown_state() {
    assert_eq!(network_rate_label(Some(512.0)), "512 B/s");
    assert_eq!(network_rate_label(Some(1536.0)), "1.5 KB/s");
    assert_eq!(network_rate_label(Some(1_572_864.0)), "1.5 MB/s");
    assert_eq!(network_rate_label(Some(1_610_612_736.0)), "1.5 GB/s");
    assert_eq!(network_rate_label(Some(1_649_267_441_664.0)), "1.5 TB/s");
    assert_eq!(
        network_rate_label(None),
        crate::locale::text("采样中", "Sampling…").to_string()
    );
    assert_eq!(network_rate_label(Some(f64::NAN)), "—");
}

/// The slow curve only adds new level of acknowledgments and retains the actual breakpoints when
/// the probe is unavailable. The test directly accesses the private states that are visible to
/// sub-modules, preventing accessors used for testing from accessing the production API.
#[test]
fn server_history_keeps_slow_tiers_independent_and_gaps_missing_reads() {
    let mut history = ServerInfoHistory::default();
    let mut first = server_snapshot(ServerInfoTarget::Local, 100);
    first.sample_times.slow_at_unix_ms = Some(80);
    first.sample_times.gpu_at_unix_ms = Some(70);
    first.disk_probe_status = ServerInfoProbeStatus::Available;
    first.disks.push(DiskSnapshot {
        filesystem: "/dev/test".to_owned(),
        mount: "/".to_owned(),
        total_bytes: Some(100),
        used_bytes: Some(40),
        available_bytes: Some(60),
    });
    first.gpu_probe_status = ServerInfoProbeStatus::Available;
    first.gpus = vec![
        gpu_snapshot("gpu-0", Some(30.0)),
        gpu_snapshot("gpu-1", Some(70.0)),
    ];
    assert!(history.record(&first));
    assert_eq!(history.disk_mount.as_deref(), Some("/"));
    assert_eq!(history.disk_samples.back().unwrap().value, Some(40.0));
    assert_eq!(history.gpu_samples.back().unwrap().value, Some(50.0));

    let mut fast_only = server_snapshot(ServerInfoTarget::Local, 200);
    fast_only.sample_times.slow_at_unix_ms = Some(80);
    fast_only.sample_times.gpu_at_unix_ms = Some(70);
    assert!(history.record(&fast_only));
    assert_eq!(history.disk_samples.len(), 1);
    assert_eq!(history.gpu_samples.len(), 1);

    let mut missing = server_snapshot(ServerInfoTarget::Local, 300);
    missing.sample_times.slow_at_unix_ms = Some(280);
    missing.sample_times.gpu_at_unix_ms = Some(270);
    missing.disk_probe_status =
        ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::PermissionDenied);
    missing.gpu_probe_status = ServerInfoProbeStatus::Unavailable(ServerInfoProbeFailure::NotFound);
    assert!(history.record(&missing));
    assert_eq!(history.disk_samples.back().unwrap().value, None);
    assert_eq!(history.gpu_samples.back().unwrap().value, None);
}

/// The percentage of out-of-bounds situations should not be set to 0 or 100. Such points in the
/// trend graph should be represented as gaps. The test will directly access the private states that
/// are visible to the submodules, thereby preventing any accessors used in testing from having
/// direct access to production APIs.
///
/// @author kongweiguang
#[test]
fn server_history_rejects_out_of_range_percentage_samples() {
    let mut snapshot = server_snapshot(ServerInfoTarget::Local, 100);
    snapshot.cpu.usage_percent = Some(101.0);
    snapshot.sample_times.slow_at_unix_ms = Some(100);
    snapshot.disk_probe_status = ServerInfoProbeStatus::Available;
    snapshot.disks.push(DiskSnapshot {
        filesystem: "/dev/test".to_owned(),
        mount: "/".to_owned(),
        total_bytes: Some(100),
        used_bytes: Some(101),
        available_bytes: Some(0),
    });
    snapshot.sample_times.gpu_at_unix_ms = Some(100);
    snapshot.gpu_probe_status = ServerInfoProbeStatus::Available;
    snapshot.gpus = vec![gpu_snapshot("gpu-0", Some(-1.0))];

    let mut history = ServerInfoHistory::default();
    assert!(history.record(&snapshot));
    assert_eq!(history.samples().back().unwrap().cpu_percent, None);
    assert_eq!(history.disk_samples.back().unwrap().value, None);
    assert_eq!(history.gpu_samples.back().unwrap().value, None);
}

/// Provide minimal data samples that include actual hierarchical timestamps, thereby facilitating the monitoring of historical data.
///
/// @author kongweiguang
fn server_snapshot(target: ServerInfoTarget, sampled_at_unix_ms: u64) -> ServerInfoSnapshot {
    ServerInfoSnapshot {
        target,
        captured_at_unix_ms: sampled_at_unix_ms,
        sample_times: ServerInfoSampleTimes {
            fast_at_unix_ms: Some(sampled_at_unix_ms),
            ..ServerInfoSampleTimes::default()
        },
        uptime_seconds: None,
        hostname: None,
        operating_system: None,
        architecture: None,
        kernel: None,
        cpu: CpuSnapshot {
            usage_percent: Some(sampled_at_unix_ms as f64),
            ..CpuSnapshot::default()
        },
        memory: MemorySnapshot {
            used_bytes: Some(50),
            total_bytes: Some(100),
            ..MemorySnapshot::default()
        },
        disks: Vec::new(),
        network_counters: Vec::new(),
        network_rates: Vec::new(),
        process_count: None,
        running_process_count: None,
        processes: Vec::new(),
        disk_probe_status: ServerInfoProbeStatus::NotSampled,
        network_probe_status: ServerInfoProbeStatus::NotSampled,
        process_probe_status: ServerInfoProbeStatus::NotSampled,
        gpu_probe_status: ServerInfoProbeStatus::NotSampled,
        gpus: Vec::new(),
        npu_probe_status: ServerInfoProbeStatus::NotSampled,
        npus: Vec::new(),
    }
}

/// Create device samples with realistic utilization rates for use in historical aggregation tests.
fn gpu_snapshot(id: &str, utilization_percent: Option<f64>) -> GpuSnapshot {
    GpuSnapshot {
        id: id.to_owned(),
        model: None,
        vendor: None,
        driver_version: None,
        utilization_percent,
        memory_total_bytes: None,
        memory_used_bytes: None,
        temperature_celsius: None,
        power_watts: None,
    }
}

/// Construct individual interface readings for the network history regression, and allow independent simulation of missing transmissions.
///
/// @author kongweiguang
fn network_rate(
    name: &str,
    rx_bytes_per_second: Option<f64>,
    tx_bytes_per_second: Option<f64>,
) -> NetworkRateSnapshot {
    NetworkRateSnapshot {
        name: name.to_owned(),
        rx_bytes_per_second,
        tx_bytes_per_second,
        counter_reset: false,
    }
}

/// Construct summaries that include all required target fields for filtering and grouping tests, ensuring that the group identities can be accurately asserted.
///
/// @author kongweiguang
fn container_summary(
    name: &str,
    short_id: &str,
    status: ContainerStatus,
    project: Option<&str>,
) -> ContainerSummary {
    ContainerSummary {
        target: ContainerTarget {
            host_id: None,
            runtime: ContainerRuntime::Podman,
            container_id: format!("{short_id}-full"),
        },
        short_id: short_id.to_owned(),
        name: name.to_owned(),
        image: "alpine:latest".to_owned(),
        status,
        status_text: match status {
            ContainerStatus::Running => "Up".to_owned(),
            ContainerStatus::Exited => "Exited".to_owned(),
            _ => "Other".to_owned(),
        },
        ports: Vec::new(),
        labels: Vec::new(),
        compose: project.map(|project| ComposeMetadata {
            project: Some(project.to_owned()),
            service: Some(name.to_owned()),
            working_dir: Some(format!("/work/{project}")),
            config_files: vec![format!("{project}.yaml")],
            ..ComposeMetadata::default()
        }),
    }
}

/// After the read of target details is canceled, the successfully saved snapshot will be retained, and the user can return to the loading state when they explicitly retry.
///
/// @author kongweiguang
#[test]
fn detail_read_cancel_preserves_snapshot_and_same_target_retry() {
    let mut detail = DetailReadState::<&str, &str>::default();
    detail.begin("container-a");
    assert!(detail.complete(&"container-a", Ok("last success")));
    assert_eq!(detail.phase(), DetailReadPhase::Ready);
    assert_eq!(detail.data(), Some(&"last success"));

    detail.begin("container-a");
    assert!(detail.cancel("hidden".to_owned()));
    assert_eq!(detail.phase(), DetailReadPhase::Cancelled);
    assert_eq!(detail.feedback(), Some("hidden"));
    assert_eq!(detail.data(), Some(&"last success"));
    assert!(!detail.complete(&"container-a", Ok("late result")));
    assert!(!detail.cancel("not loading".to_owned()));

    detail.begin("container-a");
    assert_eq!(detail.phase(), DetailReadPhase::Loading);
    assert_eq!(detail.data(), Some(&"last success"));
    assert!(detail.complete(&"container-a", Err("temporary failure".to_owned())));
    assert_eq!(detail.phase(), DetailReadPhase::Failed);
    assert_eq!(detail.data(), Some(&"last success"));
}
/// Logs and stats are different reading targets. When the query type is switched within the same container, error snapshots will not be displayed.
///
/// @author kongweiguang
#[test]
fn container_output_kind_change_clears_previous_snapshot() {
    let target = ContainerTarget {
        host_id: None,
        runtime: ContainerRuntime::Docker,
        container_id: "container-a".to_owned(),
    };
    let logs = ContainerOutputTarget {
        target: target.clone(),
        kind: ContainerOutputKind::Logs,
    };
    let stats = ContainerOutputTarget {
        target,
        kind: ContainerOutputKind::Stats,
    };
    let mut detail = DetailReadState::<ContainerOutputTarget, String>::default();

    detail.begin(logs.clone());
    assert!(detail.complete(&logs, Ok("log snapshot".to_owned())));
    detail.begin(stats.clone());

    assert_eq!(detail.data(), None);
    assert_eq!(detail.phase(), DetailReadPhase::Loading);
    assert!(detail.complete(&stats, Ok("stats snapshot".to_owned())));
    assert_eq!(detail.data().map(String::as_str), Some("stats snapshot"));
}
/// After the target details are switched, any old projections should be discarded. The old receipts cannot be used to fill in the display area of the new target.
///
/// @author kongweiguang
#[test]
fn detail_read_target_change_clears_snapshot_and_rejects_stale_receipt() {
    let mut detail = DetailReadState::<&str, &str>::default();
    detail.begin("container-a");
    assert!(detail.complete(&"container-a", Ok("old target")));
    detail.begin("container-b");

    assert_eq!(detail.data(), None);
    assert!(!detail.complete(&"container-a", Ok("stale")));
    assert_eq!(detail.phase(), DetailReadPhase::Loading);
    assert!(detail.complete(&"container-b", Err("read failed".to_owned())));
    assert_eq!(detail.phase(), DetailReadPhase::Failed);
    assert_eq!(detail.feedback(), Some("read failed"));
}

/// When the panel is hidden, the actual tmux tasks are canceled, the loading process ends, and any existing results are retained for future reentrancy viewing.
///
/// @author kongweiguang
#[test]
fn tmux_detail_hide_cancels_only_pending_reads_and_preserves_snapshots() {
    use tokio_util::sync::CancellationToken;

    let list_cancellation = CancellationToken::new();
    let mut detail = TmuxDetailState {
        session_id: Some("$1".to_owned()),
        windows: Some(Vec::new()),
        windows_loading: true,
        panes: Some(Vec::new()),
        capture: Some(kerminal_core::model::operations::TmuxPaneCapture {
            pane_id: "%1".to_owned(),
            text: "last capture".to_owned(),
            captured_lines: 1,
            truncated: false,
        }),
        capture_loading: true,
        cancellation: Some(list_cancellation.clone()),
        ..TmuxDetailState::default()
    };
    let capture_ticket = detail.capture_request.begin();
    let capture_cancellation = capture_ticket.cancellation.clone();

    detail.cancel_pending_reads();

    assert!(list_cancellation.is_cancelled());
    assert!(capture_cancellation.is_cancelled());
    assert!(!detail.windows_loading);
    assert!(!detail.panes_loading);
    assert!(!detail.capture_loading);
    assert!(detail.windows_error.is_some());
    assert!(detail.capture_error.is_some());
    assert_eq!(detail.windows, Some(Vec::new()));
    assert_eq!(detail.panes, Some(Vec::new()));
    assert_eq!(
        detail.capture.as_ref().map(|capture| capture.text.as_str()),
        Some("last capture")
    );
}

/// When reading the details of a completed tmux session, it should be hidden without any changes. This includes completing the snapshot creation or generating a cancel prompt.
///
/// @author kongweiguang
#[test]
fn tmux_detail_hide_leaves_completed_snapshot_unchanged() {
    let mut detail = TmuxDetailState {
        session_id: Some("$1".to_owned()),
        windows: Some(Vec::new()),
        panes: Some(Vec::new()),
        capture: Some(kerminal_core::model::operations::TmuxPaneCapture {
            pane_id: "%1".to_owned(),
            text: "complete".to_owned(),
            captured_lines: 1,
            truncated: false,
        }),
        ..TmuxDetailState::default()
    };
    let completed = detail.capture_request.begin();
    let completed_cancellation = completed.cancellation.clone();
    assert!(detail.capture_request.complete(&completed));

    detail.cancel_pending_reads();

    assert!(!detail.windows_loading);
    assert!(!detail.panes_loading);
    assert!(!detail.capture_loading);
    assert_eq!(detail.windows_error, None);
    assert_eq!(detail.panes_error, None);
    assert_eq!(detail.capture_error, None);
    assert!(!completed_cancellation.is_cancelled());
    assert_eq!(
        detail.capture.as_ref().map(|capture| capture.text.as_str()),
        Some("complete")
    );
}

/// The retainer is temporarily stored based on the complete target and operation identity. If the
/// same target is attempted again, any old notifications will be overwritten. The capacity is
/// fixed, and historical data is not accumulated. Only those notifications related to the matching
/// targets are processed; failures or unknown results of other targets will not be affected.
///
/// @author kongweiguang
#[test]
fn deferred_tmux_feedback_is_bounded_identity_scoped_and_consumed_once() {
    let target_a = TmuxTarget {
        host_id: Some(HostId::new()),
        ..TmuxTarget::default()
    };
    let target_b = TmuxTarget {
        host_id: Some(HostId::new()),
        ..TmuxTarget::default()
    };
    let mut queue = VecDeque::new();
    let mut losses = 0usize;

    defer_tmux_feedback(
        &mut queue,
        &mut losses,
        TmuxMutationFeedback {
            target: target_a.clone(),
            identity: TmuxMutationIdentity::Kill {
                session_id: "$1".to_owned(),
            },
            message: "first".to_owned(),
        },
    );
    // The retries for the same targets and operations will overwrite the old messages. No
    // conflicting notifications will be displayed. The old results that are overwritten still need
    // to be counted as explicitly lost; they cannot disappear silently.
    defer_tmux_feedback(
        &mut queue,
        &mut losses,
        TmuxMutationFeedback {
            target: target_a.clone(),
            identity: TmuxMutationIdentity::Kill {
                session_id: "$1".to_owned(),
            },
            message: "retry".to_owned(),
        },
    );
    assert_eq!(losses, 1);
    defer_tmux_feedback(
        &mut queue,
        &mut losses,
        TmuxMutationFeedback {
            target: target_b.clone(),
            identity: TmuxMutationIdentity::Detach {
                session_id: "$2".to_owned(),
            },
            message: "other".to_owned(),
        },
    );
    assert_eq!(losses, 1);
    assert_eq!(queue.len(), 2);

    // The consumption only affects A. The failure of B will be handled when B returns.
    assert_eq!(
        take_deferred_tmux_feedback(&mut queue, &target_a).as_deref(),
        Some("retry")
    );
    assert_eq!(queue.len(), 1);
    assert!(take_deferred_tmux_feedback(&mut queue, &target_a).is_none());

    // Different operation identities retain their own data; the capacity limit is determined by
    // removing the oldest entry in the FIFO. The removed entries are considered explicitly lost.
    // Before the cycle starts, there is still one Detach entry in the queue that will be removed
    // before any new entries are added. Only by considering the “overflow count for this round”
    // would this never-before-seen result be overlooked. Therefore, the lost increments must
    // include it.
    let before = losses;
    let queued_before = queue.len();
    assert_eq!(queued_before, 1, "target B entry must still be queued");
    let inserted = TMUX_DEFERRED_FEEDBACK_CAPACITY + 3;
    for index in 0..inserted {
        defer_tmux_feedback(
            &mut queue,
            &mut losses,
            TmuxMutationFeedback {
                target: target_a.clone(),
                identity: TmuxMutationIdentity::Rename {
                    session_id: format!("${index}"),
                },
                message: format!("rename {index}"),
            },
        );
    }
    assert_eq!(queue.len(), TMUX_DEFERRED_FEEDBACK_CAPACITY);
    // Both the existing entries marked as “B” and the additional entries inserted in this round will be counted as lost.
    let evicted = queued_before + inserted - TMUX_DEFERRED_FEEDBACK_CAPACITY;
    assert_eq!(
        losses - before,
        evicted,
        "pre-existing and overflowing entries are both counted as lost"
    );
    assert!(
        queue.iter().all(|entry| entry.target == target_a),
        "oldest entry (target B) is evicted first once capacity is exceeded"
    );
    let consumed = take_deferred_tmux_feedback(&mut queue, &target_a).expect("queued renames");
    // The eliminated entries are not part of this round of renaming. Therefore, the starting point for this round of renaming is “Number of Eliminated Entries – Total Number of Entries”.
    let first_kept = evicted - queued_before;
    let expected = (first_kept..inserted)
        .map(|index| format!("rename {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        consumed, expected,
        "FIFO keeps exactly the newest entries in arrival order"
    );
    assert!(queue.is_empty());

    // The number of lost messages is only counted, and the lost messages themselves are not saved.
    // The system only reports the number and reasons for the loss, without fabricating the source
    // of the loss. The assertion can handle both Chinese and English texts, and no locale settings
    // are required.
    let notice = super::tmux_feedback_loss_notice(3);
    assert!(notice.contains('3'));
    assert!(notice.contains("未展示") || notice.contains("were not shown"));
    assert!(!notice.contains("rename 0"));
    assert!(!notice.contains("retry"));
}

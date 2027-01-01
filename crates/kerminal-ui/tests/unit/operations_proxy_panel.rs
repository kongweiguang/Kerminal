//! Selection, binding of SOCKS proxies, and implementation of retry prevention mechanisms during communication.
//!
//! @author kongweiguang

use super::*;
use kerminal_core::model::{
    connections::RemoteShellDialect,
    identity::{AgentSessionId, HostId, PaneId, SessionId, TabId},
    operations::{
        ForwardEndpoint, PortForward, PortForwardConfig, ProxyApplicationOutcome, ProxyApplyScope,
        ProxyProtocol,
    },
    sessions::SessionOwner,
};

/// Use a short, stable ID to create isolated test hosts, thereby avoiding reliance on actual configuration during testing.
fn host(value: &str) -> HostId {
    HostId::parse(value).expect("test host id is valid")
}

/// Construct a snapshot of the minimum port forwarding configuration, explicitly controlling the protocol, status, and proxy endpoint.
fn forward_snapshot(
    id: &str,
    host_id: HostId,
    kind: ForwardKind,
    state: ForwardState,
    proxy_url: Option<&str>,
) -> PortForwardSnapshot {
    let actual_bind = ForwardEndpoint::new("127.0.0.1", 1080).expect("valid endpoint");
    PortForwardSnapshot {
        forward: PortForward {
            id: id.to_owned(),
            config: PortForwardConfig {
                host_id,
                name: format!("forward-{id}"),
                kind,
                bind: actual_bind.clone(),
                destination: None,
                proxy_protocol: Some(ProxyProtocol::Socks5),
                remote_access_scope: None,
                proxy_apply_scope: ProxyApplyScope::None,
            },
            state,
        },
        actual_bind,
        proxy_url: proxy_url.map(str::to_owned),
        proxy_application: ProxyApplicationOutcome::not_applied(
            ProxyApplyScope::None,
            proxy_url.is_some(),
        ),
        failure_code: None,
    }
}

/// Create a UI session for the user, with a fixed generation number to facilitate verification of late receipt filtering.
fn ui_session(host_id: HostId, dialect: RemoteShellDialect) -> ProxyCurrentSession {
    ProxyCurrentSession {
        host_id,
        binding: UiSessionBinding {
            session_id: SessionId::new(),
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id: PaneId::new(),
            },
            session_generation: 4,
        },
        availability: ProxyCurrentAvailability::Ready,
        application: ProxyCurrentApplication::NotApplied,
        shell_dialect: dialect,
    }
}

/// The test data is assembled into a single “host projection” format. By default, the status of Future remains unmodifiable.
fn projection(host_id: HostId, forwards: Vec<PortForwardSnapshot>) -> ProxyPanelProjection {
    ProxyPanelProjection {
        host_id: Some(host_id),
        forwards,
        current_session: None,
        future: ProxyFutureProjection::Unavailable { host_id: None },
    }
}

/// Only dynamic SOCKS forwarding capabilities that are connected to specific hosts or Active instances can be selected as application targets.
#[test]
fn only_active_same_host_dynamic_socks_forward_is_selectable() {
    let current_host = host("host-a");
    let forwards = vec![
        forward_snapshot(
            "active-dynamic",
            current_host.clone(),
            ForwardKind::Dynamic,
            ForwardState::Active,
            Some("socks5h://127.0.0.1:1080"),
        ),
        forward_snapshot(
            "stopped-dynamic",
            current_host.clone(),
            ForwardKind::Dynamic,
            ForwardState::Stopped,
            Some("socks5h://127.0.0.1:1081"),
        ),
        forward_snapshot(
            "regular-forward",
            current_host.clone(),
            ForwardKind::Local,
            ForwardState::Active,
            Some("socks5h://127.0.0.1:1082"),
        ),
        forward_snapshot(
            "other-host",
            host("host-b"),
            ForwardKind::Dynamic,
            ForwardState::Active,
            Some("socks5h://127.0.0.1:1083"),
        ),
        forward_snapshot(
            "missing-endpoint",
            current_host.clone(),
            ForwardKind::RemoteDynamic,
            ForwardState::Active,
            None,
        ),
    ];
    let view = projection(current_host, forwards);

    let eligible = eligible_socks_forwards(&view);
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].forward.id, "active-dynamic");
}

/// The Current Apply must carry the UI Owner Binding information associated with the host. It is not allowed to use Agent/MCP sessions for this purpose.
#[test]
fn current_apply_requires_same_host_ui_binding_and_ready_session() {
    let current_host = host("host-a");
    let forward = forward_snapshot(
        "active-dynamic",
        current_host.clone(),
        ForwardKind::Dynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:1080"),
    );
    let mut view = projection(current_host.clone(), vec![forward]);
    let session = ui_session(current_host.clone(), RemoteShellDialect::Posix);
    let expected_session = session.binding.session_id.clone();
    view.current_session = Some(session);
    let panel = ProxyApplicationPanel::new(view);

    assert_eq!(
        panel
            .current_binding()
            .expect("same-host UI session is eligible")
            .session_id,
        expected_session
    );
}

/// When the host, owner, or readiness in the snapshot does not match during synchronization, generating an Apply binding is rejected.
#[test]
fn current_apply_rejects_other_host_and_non_ui_owner() {
    let current_host = host("host-a");
    let forward = forward_snapshot(
        "active-dynamic",
        current_host.clone(),
        ForwardKind::Dynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:1080"),
    );
    let mut different_host = projection(current_host.clone(), vec![forward.clone()]);
    different_host.current_session = Some(ui_session(host("host-b"), RemoteShellDialect::Posix));
    assert_eq!(
        ProxyApplicationPanel::new(different_host).current_binding(),
        Err(ProxyUnavailableReason::UnsupportedTarget)
    );

    let mut non_ui = projection(current_host.clone(), vec![forward]);
    let mut session = ui_session(current_host, RemoteShellDialect::Posix);
    session.binding.owner = SessionOwner::Agent {
        agent_session_id: AgentSessionId::new(),
    };
    non_ui.current_session = Some(session);
    assert_eq!(
        ProxyApplicationPanel::new(non_ui).current_binding(),
        Err(ProxyUnavailableReason::UnsupportedTarget)
    );
}

/// The unknown shell dialect is not considered to be POSIX-compliant. Therefore, the script needs to be reviewed by someone with legitimate authority before it can be used.
#[test]
fn unknown_shell_dialect_does_not_enable_profile_script_generation() {
    let current_host = host("host-a");
    let forward = forward_snapshot(
        "active-dynamic",
        current_host.clone(),
        ForwardKind::Dynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:1080"),
    );
    let mut view = projection(current_host.clone(), vec![forward]);
    view.current_session = Some(ui_session(current_host, RemoteShellDialect::Unknown));

    let panel = ProxyApplicationPanel::new(view);
    assert!(!panel.profile_script_supported());
}

/// The unknown `current apply` result locks the entry for automatic retransmission. It is necessary for the Root to provide an explicit read-back after the refresh operation.
#[test]
fn unknown_current_outcome_blocks_another_apply() {
    let current_host = host("host-a");
    let forward = forward_snapshot(
        "active-dynamic",
        current_host.clone(),
        ForwardKind::Dynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:1080"),
    );
    let mut view = projection(current_host.clone(), vec![forward]);
    let mut session = ui_session(current_host, RemoteShellDialect::Posix);
    session.application = ProxyCurrentApplication::OutcomeUnknown;
    view.current_session = Some(session);

    assert_eq!(
        ProxyApplicationPanel::new(view).current_binding(),
        Err(ProxyUnavailableReason::OutcomeUnknown)
    );
}

/// Request to keep the same target value for each field. Only one pending operation is allowed in the panel; repeated submissions will not result in a second proxy injection attempt.
///
/// @author kongweiguang
#[test]
fn only_one_proxy_operation_can_be_pending() {
    let mut panel = ProxyApplicationPanel::new(ProxyPanelProjection::default());
    let first = panel.begin_operation(ProxyOperationRequest {
        kind: ProxyOperationKind::ApplyCurrent,
        host_id: Some(host("host-a")),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: None,
        expected_revision: None,
        desired_future_forward: None,
        cancellable: true,
    });
    assert_eq!(first, Some(1));
    assert_eq!(
        panel.begin_operation(ProxyOperationRequest {
            kind: ProxyOperationKind::ApplyCurrent,
            host_id: Some(host("host-a")),
            forward_name: "forward-a".to_owned(),
            forward_id: Some("forward-a".to_owned()),
            binding: None,
            expected_revision: None,
            desired_future_forward: None,
            cancellable: true,
        }),
        None
    );
}

/// The CAS revision for the “Future Policy” is passed as it is; selecting the same “forward” option once again indicates an explicit closure of the process.
#[test]
fn future_toggle_clears_same_forward_with_current_revision() {
    let host_id = host("host-a");
    let state = ProxyFutureProjection::Ready {
        host_id: host_id.clone(),
        forward_id: Some("forward-a".to_owned()),
        revision: 7,
    };
    assert_eq!(
        desired_future_target(&host_id, "forward-a", &state),
        Ok((7, None))
    );
}

/// In future policies, when switching to another forwarding method, only the selected ID should be set. The current forwarding range should not be automatically determined.
#[test]
fn future_toggle_selects_other_forward_without_changing_revision() {
    let host_id = host("host-a");
    let state = ProxyFutureProjection::Ready {
        host_id: host_id.clone(),
        forward_id: Some("forward-a".to_owned()),
        revision: 3,
    };
    assert_eq!(
        desired_future_target(&host_id, "forward-b", &state),
        Ok((3, Some("forward-b".to_owned())))
    );
}

/// Neither the read-back of unknown policies nor that of other hosts is allowed to be used for constructing CAS writes to the target.
#[test]
fn future_toggle_rejects_unknown_or_other_host_state() {
    let host_id = host("host-a");
    assert_eq!(
        desired_future_target(
            &host_id,
            "forward-a",
            &ProxyFutureProjection::OutcomeUnknown {
                host_id: host_id.clone(),
            },
        ),
        Err(ProxyUnavailableReason::OutcomeUnknown)
    );
    assert_eq!(
        desired_future_target(
            &host_id,
            "forward-a",
            &ProxyFutureProjection::Ready {
                host_id: host("host-b"),
                forward_id: None,
                revision: 0,
            },
        ),
        Err(ProxyUnavailableReason::FutureIntegrationUnavailable)
    );
}

/// The late arrival receipt must match the values of forward, session ID, and generation in order to be considered a valid result.
#[test]
fn current_result_requires_exact_forward_and_session_generation() {
    let current = ui_session(host("host-a"), RemoteShellDialect::Posix);
    let pending = PendingProxyOperation {
        request_id: 1,
        kind: ProxyOperationKind::ApplyCurrent,
        host_id: Some(host("host-a")),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: Some(current.binding.clone()),
        expected_revision: None,
        desired_future_forward: None,
        cancellable: true,
    };
    let make_result = |forward_id: &str, session_generation| ProxyCurrentOperationResult {
        forward_id: forward_id.to_owned(),
        session_id: current.binding.session_id.clone(),
        session_generation,
        outcome: ProxyCurrentResultOutcome::Applied,
        history: None,
    };

    assert!(pending_current_result_matches(
        &pending,
        &make_result("forward-a", current.binding.session_generation)
    ));
    assert!(!pending_current_result_matches(
        &pending,
        &make_result("forward-b", current.binding.session_generation)
    ));
    assert!(!pending_current_result_matches(
        &pending,
        &make_result("forward-a", current.binding.session_generation + 1)
    ));
}

/// The "Restore" confirmation message should not be mistakenly marked as successful by the "Apply" operation. Any discrepancies in the reverse order of operations should also be considered unknown.
#[test]
fn current_result_success_kind_must_match_requested_action() {
    let pending = PendingProxyOperation {
        request_id: 1,
        kind: ProxyOperationKind::RestoreCurrent,
        host_id: Some(host("host-a")),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: None,
        expected_revision: None,
        desired_future_forward: None,
        cancellable: true,
    };
    assert!(!current_result_kind_matches(
        &pending,
        &ProxyCurrentResultOutcome::Applied
    ));
    assert!(current_result_kind_matches(
        &pending,
        &ProxyCurrentResultOutcome::Restored
    ));
}

/// The general unknown errors also prevent the Apply/Restore process from proceeding, thereby avoiding retries when the Root fails to generate a valid response.
#[test]
fn unknown_application_error_locks_the_original_target() {
    let host_id = host("host-a");
    let forward = forward_snapshot(
        "forward-a",
        host_id.clone(),
        ForwardKind::Dynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:1080"),
    );
    let mut snapshot = projection(host_id.clone(), vec![forward]);
    let current = ui_session(host_id.clone(), RemoteShellDialect::Posix);
    snapshot.current_session = Some(current.clone());
    let mut panel = ProxyApplicationPanel::new(snapshot);
    let pending = PendingProxyOperation {
        request_id: 1,
        kind: ProxyOperationKind::ApplyCurrent,
        host_id: Some(host_id),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: Some(current.binding),
        expected_revision: None,
        desired_future_forward: None,
        cancellable: true,
    };

    panel.mark_operation_outcome_unknown(&pending);
    assert_eq!(
        panel
            .projection
            .current_session
            .as_ref()
            .map(|session| session.application),
        Some(ProxyCurrentApplication::OutcomeUnknown)
    );
    assert_eq!(
        panel.current_binding(),
        Err(ProxyUnavailableReason::OutcomeUnknown)
    );
}

/// The general unknown results of future writes will be marked as pending read-back for the host, and the same policy cannot be submitted again.
#[test]
fn unknown_future_error_requires_policy_readback() {
    let host_id = host("host-a");
    let mut panel = ProxyApplicationPanel::new(projection(host_id.clone(), Vec::new()));
    panel.projection.future = ProxyFutureProjection::Ready {
        host_id: host_id.clone(),
        forward_id: None,
        revision: 4,
    };
    let pending = PendingProxyOperation {
        request_id: 2,
        kind: ProxyOperationKind::SetFuture,
        host_id: Some(host_id.clone()),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: None,
        expected_revision: Some(4),
        desired_future_forward: Some(Some("forward-a".to_owned())),
        cancellable: false,
    };

    panel.mark_operation_outcome_unknown(&pending);
    assert_eq!(
        desired_future_target(&host_id, "forward-a", &panel.projection.future),
        Err(ProxyUnavailableReason::OutcomeUnknown)
    );
}

/// The results of the future operation must correspond to the expected host, with the CAS value increasing by one at a time, and the request target being accurately identified. Any other responses cannot indicate successful completion of the operation.
#[test]
fn future_result_requires_matching_host_revision_and_target() {
    let target_host = host("host-a");
    let pending = PendingProxyOperation {
        request_id: 3,
        kind: ProxyOperationKind::SetFuture,
        host_id: Some(target_host.clone()),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: None,
        expected_revision: Some(8),
        desired_future_forward: Some(Some("forward-a".to_owned())),
        cancellable: false,
    };

    assert!(future_result_matches(
        &pending,
        &target_host,
        Some("forward-a"),
        9
    ));
    assert!(!future_result_matches(
        &pending,
        &host("host-b"),
        Some("forward-a"),
        9
    ));
    assert!(!future_result_matches(
        &pending,
        &target_host,
        Some("forward-b"),
        9
    ));
    assert!(!future_result_matches(
        &pending,
        &target_host,
        Some("forward-a"),
        10
    ));
}

/// The stopped tunnels can still be restored to their original state. Only the entry points of the requested tunnels are disabled during the process; it is not possible to change the entry points or targets of these tunnels.
///
/// @author kongweiguang
#[test]
fn recovery_action_survives_stopped_forward_and_busy_state() {
    let host_id = host("host-a");
    let mut snapshot = projection(host_id.clone(), Vec::new());
    let mut current = ui_session(host_id.clone(), RemoteShellDialect::Posix);
    current.application = ProxyCurrentApplication::Applied;
    snapshot.current_session = Some(current.clone());
    let mut panel = ProxyApplicationPanel::new(snapshot);
    panel.recovery_forward_id = Some("forward-a".to_owned());
    assert!(panel.action_state_for_forward("forward-a").restore_current);
    assert!(!panel.action_state_for_forward("forward-b").restore_current);

    panel.pending = Some(PendingProxyOperation {
        request_id: 1,
        kind: ProxyOperationKind::RestoreCurrent,
        host_id: Some(host_id),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: Some(current.binding),
        expected_revision: None,
        desired_future_forward: None,
        cancellable: true,
    });
    let state = panel.action_state_for_forward("forward-a");
    assert!(state.busy && state.restore_current);
    assert!(!state.reconcile_current);
    panel
        .projection
        .current_session
        .as_mut()
        .unwrap()
        .application = ProxyCurrentApplication::OutcomeUnknown;
    let state = panel.action_state_for_forward("forward-a");
    assert!(state.busy && state.reconcile_current);
    assert!(!state.restore_current);
}

/// When the same terminal and host are refreshed, the restore entry and future policies are retained. However, the operations are disabled before the read-back process is completed.
///
/// @author kongweiguang
#[test]
fn same_target_refresh_keeps_proxy_actions_in_place_and_disabled() {
    let host_id = host("host-a");
    let forward = forward_snapshot(
        "forward-a",
        host_id.clone(),
        ForwardKind::RemoteDynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:18080"),
    );
    let mut snapshot = projection(host_id.clone(), vec![forward]);
    let mut current = ui_session(host_id.clone(), RemoteShellDialect::Posix);
    current.application = ProxyCurrentApplication::Applied;
    snapshot.current_session = Some(current.clone());
    snapshot.future = ProxyFutureProjection::Ready {
        host_id: host_id.clone(),
        forward_id: Some("forward-a".into()),
        revision: 3,
    };
    let mut panel = ProxyApplicationPanel::new(snapshot);
    panel.recovery_forward_id = Some("forward-a".into());

    panel.begin_current_refresh_state(&host_id, Some(&current.binding));
    panel.begin_future_refresh_state(&host_id);
    let state = panel.action_state_for_forward("forward-a");
    assert_eq!(panel.current_session(), Some(&current));
    assert_eq!(panel.current_recovery_forward_id(), Some("forward-a"));
    assert!(state.restore_current && state.future_active && state.busy);
    assert!(!state.current_enabled && !state.future_enabled);
    assert!(
        panel
            .begin_operation(ProxyOperationRequest {
                kind: ProxyOperationKind::RestoreCurrent,
                host_id: Some(host_id),
                forward_name: "forward-a".into(),
                forward_id: Some("forward-a".into()),
                binding: Some(current.binding),
                expected_revision: None,
                desired_future_forward: None,
                cancellable: true,
            })
            .is_none()
    );
}

/// There are no confirmed bindings of the same generation, and the old snapshot is discarded immediately when switching hosts, to avoid using the old results for the new target.
///
/// @author kongweiguang
#[test]
fn refresh_discards_unverified_terminal_and_other_host_policy() {
    let host_id = host("host-a");
    let mut snapshot = projection(host_id.clone(), Vec::new());
    let current = ui_session(host_id.clone(), RemoteShellDialect::Posix);
    snapshot.current_session = Some(current.clone());
    snapshot.future = ProxyFutureProjection::Ready {
        host_id,
        forward_id: Some("forward-a".into()),
        revision: 3,
    };
    let mut panel = ProxyApplicationPanel::new(snapshot);
    panel.recovery_forward_id = Some("forward-a".into());
    let changed = UiSessionBinding {
        session_generation: current.binding.session_generation + 1,
        ..current.binding
    };
    panel.begin_current_refresh_state(&host("host-a"), Some(&changed));
    panel.begin_future_refresh_state(&host("host-b"));
    assert!(panel.current_session().is_none());
    assert!(panel.current_recovery_forward_id().is_none());
    assert!(
        matches!(panel.projection.future, ProxyFutureProjection::Loading { host_id: ref value } if value == &host("host-b"))
    );
}

/// Read-back failure in the same generation results in retaining the original transaction, but the status is marked as unknown. When it is impossible to prove the binding relationship between generations, the recovery entry cannot be retained.
///
/// @author kongweiguang
#[test]
fn failed_current_readback_preserves_only_the_verified_transaction() {
    let host_id = host("host-a");
    let mut snapshot = projection(host_id.clone(), Vec::new());
    let mut current = ui_session(host_id.clone(), RemoteShellDialect::Posix);
    current.application = ProxyCurrentApplication::Applied;
    snapshot.current_session = Some(current.clone());
    let mut panel = ProxyApplicationPanel::new(snapshot);
    panel.recovery_forward_id = Some("forward-a".into());
    panel.begin_current_refresh_state(&host_id, Some(&current.binding));
    panel.finish_failed_current_refresh_state(&host_id, Some(&current.binding));
    assert_eq!(
        panel.current_session().map(|session| session.application),
        Some(ProxyCurrentApplication::OutcomeUnknown)
    );
    assert_eq!(panel.current_recovery_forward_id(), Some("forward-a"));
    let state = panel.action_state_for_forward("forward-a");
    assert!(state.reconcile_current && !state.restore_current && !state.busy);

    panel.begin_current_refresh_state(&host_id, Some(&current.binding));
    let next_binding = UiSessionBinding {
        session_generation: current.binding.session_generation + 1,
        ..current.binding
    };
    panel.finish_failed_current_refresh_state(&host_id, Some(&next_binding));
    assert!(panel.current_session().is_none());
    assert!(panel.current_recovery_forward_id().is_none());
}

/// The policy read-back failed. The last checked state is retained, but no data can be written or claimed to be confirmed until the read-back is successful.
///
/// @author kongweiguang
#[test]
fn failed_future_readback_keeps_known_check_but_blocks_policy_writes() {
    let host_id = host("host-a");
    let forward = forward_snapshot(
        "forward-a",
        host_id.clone(),
        ForwardKind::RemoteDynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:18080"),
    );
    let mut snapshot = projection(host_id.clone(), vec![forward]);
    snapshot.current_session = Some(ui_session(host_id.clone(), RemoteShellDialect::Posix));
    snapshot.future = ProxyFutureProjection::Ready {
        host_id: host_id.clone(),
        forward_id: Some("forward-a".into()),
        revision: 3,
    };
    let mut panel = ProxyApplicationPanel::new(snapshot);
    panel.begin_future_refresh_state(&host_id);
    panel.finish_failed_future_refresh_state(&host_id);
    let state = panel.action_state_for_forward("forward-a");
    assert!(state.future_active && !state.future_enabled && state.current_enabled);
    assert!(
        panel
            .begin_operation(ProxyOperationRequest {
                kind: ProxyOperationKind::SetFuture,
                host_id: Some(host_id.clone()),
                forward_name: "forward-a".into(),
                forward_id: Some("forward-a".into()),
                binding: None,
                expected_revision: Some(3),
                desired_future_forward: Some(None),
                cancellable: false,
            })
            .is_none()
    );
    panel.set_future_projection_state(ProxyFutureProjection::Ready {
        host_id,
        forward_id: Some("forward-a".into()),
        revision: 4,
    });
    assert!(panel.action_state_for_forward("forward-a").future_enabled);
}

/// Failed proxy attempts and unconfirmed actions require a prompt. If the action is confirmed or actively canceled, no duplicate message will be generated.
///
/// @author kongweiguang
#[test]
fn only_proxy_failures_are_promoted_to_toasts() {
    assert!(
        proxy_status_error(&ProxyOperationStatus::NotApplied(
            ProxyUnavailableReason::PromptNotReady
        ))
        .is_some()
    );
    assert!(proxy_status_error(&ProxyOperationStatus::OutcomeUnknown).is_some());
    assert!(proxy_status_error(&ProxyOperationStatus::Failed("error".into())).is_some());
    assert!(proxy_status_error(&ProxyOperationStatus::Applied).is_none());
    assert!(proxy_status_error(&ProxyOperationStatus::Cancelled).is_none());
}

/// The right rail has now applied the current terminal and Shell dialect scripts, as well as the cancelable in-transit status. This information is used for rendering in the right rail.
///
/// @author kongweiguang
#[test]
fn action_state_projects_current_applied_profile_script_and_cancellable_status() {
    let host_id = host("host-a");
    let forward = forward_snapshot(
        "forward-a",
        host_id.clone(),
        ForwardKind::RemoteDynamic,
        ForwardState::Active,
        Some("socks5h://127.0.0.1:1080"),
    );
    let mut snapshot = projection(host_id.clone(), vec![forward]);
    let mut current = ui_session(host_id.clone(), RemoteShellDialect::Posix);
    current.application = ProxyCurrentApplication::Applied;
    current.availability = ProxyCurrentAvailability::PromptNotReady;
    snapshot.current_session = Some(current.clone());
    let mut panel = ProxyApplicationPanel::new(snapshot);
    panel.recovery_forward_id = Some("forward-a".to_owned());

    let state = panel.action_state_for_forward("forward-a");
    assert!(state.current_applied);
    assert!(!state.restore_current);
    assert!(state.profile_script_enabled);
    assert!(!state.can_cancel);
    assert!(!state.cancel_requested);

    panel.pending = Some(PendingProxyOperation {
        request_id: 9,
        kind: ProxyOperationKind::ApplyCurrent,
        host_id: Some(host_id),
        forward_name: "forward-a".to_owned(),
        forward_id: Some("forward-a".to_owned()),
        binding: Some(current.binding),
        expected_revision: None,
        desired_future_forward: None,
        cancellable: true,
    });
    let busy_state = panel.action_state_for_forward("forward-a");
    assert!(busy_state.busy);
    assert!(busy_state.can_cancel);
    assert!(!busy_state.profile_script_enabled);
    assert!(!busy_state.cancel_requested);

    panel.last_status = Some(ProxyOperationStatus::CancelRequested);
    let cancelling_state = panel.action_state_for_forward("forward-a");
    assert!(cancelling_state.cancel_requested);
}

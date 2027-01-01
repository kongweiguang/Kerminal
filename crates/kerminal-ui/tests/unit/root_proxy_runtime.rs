//! Test the isolation of cancel operations related to SOCKS proxies from late requests in the Root runtime.
//!
//! @author kongweiguang

use super::*;
use gpui_kit::EntityId;
use kerminal_core::model::identity::{PaneId, TabId};

/// When the user cancels before the application executor has been assigned a token, subsequent registrations must immediately receive the canceled token.
#[test]
fn cancellation_before_token_registration_is_forwarded() {
    let slot = CancellationSlot::default();
    let token = CancellationToken::new();

    slot.cancel();
    slot.install(token.clone());

    assert!(slot.is_cancelled());
    assert!(token.is_cancelled());
}

/// The new generation replaces the old generation and cancels the old token. The old receipt cannot be used for the current request anymore.
#[test]
fn replacing_current_read_invalidates_and_cancels_previous_ticket() {
    let mut runtime = ProxyRuntime::default();
    let old_slot = CancellationSlot::default();
    let panel_id = EntityId::from(7);
    let old_ticket = runtime.begin(
        ProxyTaskKey::CurrentRead(panel_id),
        None,
        Some(old_slot.clone()),
    );
    let current_ticket = runtime.begin(
        ProxyTaskKey::CurrentRead(panel_id),
        None,
        Some(CancellationSlot::default()),
    );

    assert!(old_slot.is_cancelled());
    assert!(!runtime.is_current(&old_ticket));
    assert!(runtime.is_current(&current_ticket));
}

/// When the target changes, the old operation is canceled, but the ticket remains intact so that the final receipt can be consumed, and the original panel’s busy status is cleared.
#[test]
fn stale_current_operation_keeps_its_result_owner_after_cancellation() {
    let host_id = HostId::parse("host-a").expect("valid test host");
    let session_id = SessionId::new();
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let old_scope = ProxyCurrentScope {
        selected_host_id: Some(host_id.clone()),
        host_id: host_id.clone(),
        forward_id: Some("forward-old".to_owned()),
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
    };
    let new_scope = ProxyCurrentScope {
        forward_id: Some("forward-new".to_owned()),
        ..old_scope.clone()
    };
    let slot = CancellationSlot::default();
    let mut runtime = ProxyRuntime::default();
    let panel_id = EntityId::from(9);
    let ticket = runtime.begin(
        ProxyTaskKey::PanelRequest(panel_id, 12),
        Some(old_scope),
        Some(slot.clone()),
    );

    runtime.cancel_stale_current(panel_id, Some(&new_scope));

    assert!(slot.is_cancelled());
    assert!(runtime.is_current(&ticket));
    runtime.finish(&ticket);
    assert!(!runtime.is_current(&ticket));
}

/// The same request ID cannot be used in both panels, to ensure that the results for each port are displayed separately on the maintenance page.
#[test]
fn panel_request_generation_is_scoped_to_entity() {
    let mut runtime = ProxyRuntime::default();
    let primary_panel = EntityId::from(21);
    let ports_panel = EntityId::from(22);
    let primary = runtime.begin(ProxyTaskKey::PanelRequest(primary_panel, 3), None, None);
    let ports = runtime.begin(ProxyTaskKey::PanelRequest(ports_panel, 3), None, None);

    assert!(runtime.is_current(&primary));
    assert!(runtime.is_current(&ports));
    runtime.finish(&ports);
    assert!(runtime.is_current(&primary));
    assert!(!runtime.is_current(&ports));
}

/// Even if two panels choose different forwarding methods, they must still share the authoritative read-back and receipt from the original terminal.
///
/// @author kongweiguang
#[test]
fn two_panels_share_one_terminal_probe_and_receive_the_same_receipt() {
    let host_id = HostId::parse("host-shared").unwrap();
    let scope = ProxyCurrentScope {
        selected_host_id: None,
        host_id: host_id.clone(),
        forward_id: None,
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
    };
    let ports_scope = ProxyCurrentScope {
        selected_host_id: Some(host_id),
        forward_id: Some("forward-a".into()),
        ..scope.clone()
    };
    let mut runtime = ProxyRuntime::default();
    let main = EntityId::from(71);
    let ports = EntityId::from(72);
    let (ticket, _) = runtime
        .begin_or_join_current_read(main, scope.clone())
        .unwrap();
    assert!(
        runtime
            .begin_or_join_current_read(ports, ports_scope.clone())
            .is_none()
    );
    assert_eq!(runtime.active.len(), 1);
    let completed = runtime.finish_current_read(&ticket).unwrap();
    assert_eq!(completed.waiters.get(&main), Some(&scope));
    assert_eq!(completed.waiters.get(&ports), Some(&ports_scope));
    assert!(runtime.active.is_empty());
}

/// The main panel with no selection cannot execute probes on the Ports panel or start another probe for the same terminal during a read-back operation.
///
/// @author kongweiguang
#[test]
fn terminal_operation_blocks_other_panel_even_when_selection_differs() {
    let host_id = HostId::parse("host-shared").unwrap();
    let scope = ProxyCurrentScope {
        selected_host_id: Some(host_id.clone()),
        host_id,
        forward_id: Some("forward-a".into()),
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
    };
    let main_scope = ProxyCurrentScope {
        selected_host_id: None,
        forward_id: None,
        ..scope.clone()
    };
    let mut runtime = ProxyRuntime::default();
    let ticket = runtime.begin(
        ProxyTaskKey::PanelRequest(EntityId::from(73), 1),
        Some(scope),
        Some(CancellationSlot::default()),
    );
    assert!(runtime.has_current_operation(&main_scope));
    runtime.finish(&ticket);
    assert!(!runtime.has_current_operation(&main_scope));
}

/// Only the running state observations within the same UI session can retain the old snapshot; disconnections, switching, and unknown situations will immediately erase the snapshot.
///
/// @author kongweiguang
#[test]
fn refresh_retention_requires_running_observed_binding() {
    let host_id = HostId::parse("host-a").unwrap();
    let scope = ProxyCurrentScope {
        selected_host_id: Some(host_id.clone()),
        host_id,
        forward_id: Some("forward-a".into()),
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
    };
    let binding = UiSessionBinding {
        session_id: scope.session_id.clone(),
        owner: scope.owner.clone(),
        session_generation: 5,
    };
    assert_eq!(
        trusted_proxy_refresh_binding(&scope, Some((binding.clone(), SessionLifecycle::Running))),
        Some(binding.clone())
    );
    assert!(
        trusted_proxy_refresh_binding(&scope, Some((binding.clone(), SessionLifecycle::Exited)))
            .is_none()
    );
    assert!(trusted_proxy_refresh_binding(&scope, None).is_none());
    let different = UiSessionBinding {
        session_id: SessionId::new(),
        ..binding
    };
    assert!(
        trusted_proxy_refresh_binding(&scope, Some((different, SessionLifecycle::Running)))
            .is_none()
    );
}

/// Even after the read-back is completed, reconnecting may still alter the generation process. Therefore, it is necessary to re-verify the service status again.
///
/// @author kongweiguang
#[test]
fn refresh_readback_rejects_reconnect_and_new_generation() {
    let binding = UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 5,
    };
    assert!(proxy_readback_matches_observation(&binding, None, false));
    assert!(!proxy_readback_matches_observation(&binding, None, true));
    assert!(!proxy_readback_matches_observation(
        &binding,
        Some((binding.clone(), SessionLifecycle::Exited)),
        false
    ));
    let changed = UiSessionBinding {
        session_generation: 6,
        ..binding.clone()
    };
    assert!(!proxy_readback_matches_observation(
        &binding,
        Some((changed, SessionLifecycle::Running)),
        false
    ));
    assert!(proxy_readback_matches_observation(
        &binding,
        Some((binding.clone(), SessionLifecycle::Running)),
        false
    ));
}

/// The probes that are canceled after the observer leaves must be cleaned up first. Re-entering the same terminal cannot be done concurrently with old read-back operations.
///
/// @author kongweiguang
#[test]
fn returning_panel_waits_for_cancelled_probe_to_release_its_reservation() {
    let host_id = HostId::parse("host-shared").unwrap();
    let scope = ProxyCurrentScope {
        selected_host_id: Some(host_id.clone()),
        host_id,
        forward_id: Some("forward-a".into()),
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
    };
    let mut runtime = ProxyRuntime::default();
    let panel = EntityId::from(74);
    let (ticket, cancellation) = runtime
        .begin_or_join_current_read(panel, scope.clone())
        .unwrap();
    runtime.cancel_stale_current(panel, None);
    runtime.cancel_unobserved_current_read();
    assert!(cancellation.is_cancelled());
    assert!(runtime.begin_or_join_current_read(panel, scope).is_none());
    let completed = runtime.finish_current_read(&ticket).unwrap();
    assert!(completed.cancellation.is_cancelled());
    assert_eq!(completed.waiters.len(), 1);
}

/// When switching between panels, only the own request is canceled. The same session operations on another panel are still received by the original owner.
#[test]
fn stale_selection_cancels_only_its_panel_request() {
    let host_id = HostId::parse("host-a").expect("valid test host");
    let session_id = SessionId::new();
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let scope = ProxyCurrentScope {
        selected_host_id: Some(host_id.clone()),
        host_id: host_id.clone(),
        forward_id: Some("forward-a".to_owned()),
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
    };
    let changed_scope = ProxyCurrentScope {
        forward_id: Some("forward-b".to_owned()),
        ..scope.clone()
    };
    let primary_id = EntityId::from(31);
    let ports_id = EntityId::from(32);
    let primary_slot = CancellationSlot::default();
    let ports_slot = CancellationSlot::default();
    let mut runtime = ProxyRuntime::default();
    let primary = runtime.begin(
        ProxyTaskKey::PanelRequest(primary_id, 8),
        Some(scope.clone()),
        Some(primary_slot.clone()),
    );
    let ports = runtime.begin(
        ProxyTaskKey::PanelRequest(ports_id, 8),
        Some(scope),
        Some(ports_slot.clone()),
    );

    runtime.cancel_stale_current(primary_id, Some(&changed_scope));

    assert!(primary_slot.is_cancelled());
    assert!(!ports_slot.is_cancelled());
    assert!(runtime.is_current(&primary));
    assert!(runtime.is_current(&ports));
}

/// Only the original forward and complete UI binding that are confirmed by read-back are allowed for recovery and verification with Unknown.
///
/// @author kongweiguang
#[test]
fn current_proxy_recovery_requires_exact_original_transaction_and_generation() {
    let host_id = HostId::parse("host-recovery").expect("valid test host");
    let binding = UiSessionBinding {
        session_id: SessionId::parse("session-recovery").expect("valid test session"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-recovery").expect("valid test tab"),
            pane_id: PaneId::parse("pane-recovery").expect("valid test pane"),
        },
        session_generation: 42,
    };
    let current = ProxyCurrentSession {
        host_id,
        binding: binding.clone(),
        availability: ProxyCurrentAvailability::Ready,
        application: ProxyCurrentApplication::OutcomeUnknown,
        shell_dialect: RemoteShellDialect::Posix,
    };

    assert!(current_recovery_request_matches(
        Some("original-forward"),
        &current,
        "original-forward",
        &binding,
        ProxyCurrentApplication::OutcomeUnknown,
    ));
    assert!(!current_recovery_request_matches(
        Some("original-forward"),
        &current,
        "another-forward",
        &binding,
        ProxyCurrentApplication::OutcomeUnknown,
    ));

    let wrong_generation = UiSessionBinding {
        session_generation: binding.session_generation + 1,
        ..binding.clone()
    };
    assert!(!current_recovery_request_matches(
        Some("original-forward"),
        &current,
        "original-forward",
        &wrong_generation,
        ProxyCurrentApplication::OutcomeUnknown,
    ));
    assert!(!current_recovery_request_matches(
        Some("original-forward"),
        &current,
        "original-forward",
        &binding,
        ProxyCurrentApplication::Applied,
    ));
}

/// Read-back with the same value cannot cover up a CAS failure; only when the target and version of the original host match will no error be reported.
///
/// @author kongweiguang
#[test]
fn future_proxy_feedback_checks_write_and_readback_independently() {
    let host_id = HostId::parse("host-a").unwrap();
    let request = FutureProxyApplyRequest {
        host_id: host_id.clone(),
        expected_revision: 4,
        forward_id: Some("forward-a".into()),
    };
    let state = FutureProxyApplyState {
        host_id,
        revision: 5,
        forward_id: Some("forward-a".into()),
    };
    assert!(
        future_operation_error(&Ok((Ok(state.clone()), Ok(state.clone()))), &request).is_none()
    );
    assert!(
        future_operation_error(
            &Ok((Err(AppError::conflict("policy changed")), Ok(state.clone()))),
            &request
        )
        .is_some()
    );
    let mut changed = state.clone();
    changed.revision = 6;
    assert!(future_operation_error(&Ok((Ok(state.clone()), Ok(changed))), &request).is_some());
    assert!(
        future_operation_error(
            &Ok((Ok(state), Err(AppError::timeout("readback")))),
            &request
        )
        .is_some()
    );
}

/// Only restoring some variables will not prevent false alarms from being triggered by the agent’s tracking system, even though the variables have been cleared.
///
/// @author kongweiguang
#[test]
fn partial_proxy_restore_is_reported_even_after_readback_clears_tracking() {
    let result = TerminalProxyApplyResult {
        forward_id: "forward-a".into(),
        session_id: SessionId::new(),
        session_generation: 1,
        outcome: TerminalProxyApplyOutcome::PartiallyRestored,
        history_recorded: None,
        history_skip_reason: None,
        history_error_code: None,
    };
    assert!(matches!(
        current_operation_status(
            true,
            &Ok(result),
            ProxyCurrentApplication::NotApplied,
            false
        ),
        ProxyOperationStatus::Failed(_)
    ));
}

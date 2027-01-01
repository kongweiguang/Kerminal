//! Testing the pure state and identity mapping of the Root split pane render adapter.
//!
//! @author kongweiguang

use crate::features::workspace_controller::WorkspaceResourceOperation;
use kerminal_application::{sessions::UiSessionBinding, workspace::WorkspaceSessionTab};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
    workspace::{SplitDirection, TerminalLayoutNode},
};

use super::super::session_reconnect::SessionActionProjection;
use super::{
    PaneSessionActionKind, PaneSurfaceState, ProjectionIndex, ProjectionLookupError,
    RuntimePanePhase, WorkspacePaneProjection, WorkspacePaneSessionActionEvent,
    candidate_retry_pane, classify_surface_state, close_operation_blocks_retry_or_measurement,
    close_operation_targets_pane, pane_session_action_projection, pane_surface_state,
    validated_pane_session_action, workspace_pane_is_closing, workspace_pane_projection_status,
    workspace_pane_status_banner,
};

/// Use domain constructors for test IDs to avoid introducing another set of identity formats through test fixtures.
fn pane_id() -> PaneId {
    PaneId::new()
}

/// “CloseFailed” – The original error message or retry instructions are retained. Only those cases where the closing process is still ongoing will display a notification indicating that the operation has been overwritten.
///
/// @author kongweiguang
#[test]
fn close_failed_keeps_failure_banner_and_retry_status() {
    let phase = Some(RuntimePanePhase::CloseFailed);
    let failure: gpui_kit::SharedString = "recorded cleanup failure".into();
    let projected = workspace_pane_projection_status(phase, Some(failure.clone()));

    assert!(!workspace_pane_is_closing(phase));
    assert_eq!(
        workspace_pane_status_banner(projected, false),
        Some(failure)
    );
    assert!(workspace_pane_projection_status(phase, None).is_some());
    assert!(workspace_pane_is_closing(Some(RuntimePanePhase::Closing)));
}

/// The layout consists of two stable leaves, specifically to verify that the projection order is independent of the layout order.
fn two_pane_layout(first: PaneId, second: PaneId) -> TerminalLayoutNode {
    TerminalLayoutNode::Split {
        id: "test-root-split".to_owned(),
        direction: SplitDirection::Horizontal,
        children: vec![
            TerminalLayoutNode::Pane { pane_id: first },
            TerminalLayoutNode::Pane { pane_id: second },
        ],
        sizes: None,
    }
}

/// The identity test explicitly allows split pane, but hides the group broadcast by default. This prevents mapping verification from relying on directories or broadcasting during operation.
///
/// @author kongweiguang
fn projection(pane_id: PaneId, session_id: SessionId) -> WorkspacePaneProjection {
    WorkspacePaneProjection {
        pane_id,
        title: "Terminal".into(),
        session_id: Some(session_id),
        target: None,
        snapshot: None,
        status: None,
        is_closing: false,
        split_candidate_cancelable: false,
        close_operation_pending: false,
        close_operation_failure: None,
        split_enabled: true,
        session_action: None,
        session_disconnected: false,
        broadcast: Default::default(),
        recording: Default::default(),
    }
}

/// Before the first display, there is no session; after parsing, the target or snapshot is in a normal state. The real projection path of the Root should not turn Pending information into Failed.
///
/// @author kongweiguang
#[test]
fn unadmitted_persisted_pending_projection_reaches_restoring_probe_surface() {
    let mut pending = projection(pane_id(), SessionId::new());
    pending.session_id = None;
    pending.status = workspace_pane_projection_status(Some(RuntimePanePhase::RestorePending), None);

    assert!(pending.target.is_none());
    assert!(pending.snapshot.is_none());
    assert!(pending.status.is_none());
    assert_eq!(pane_surface_state(&pending), PaneSurfaceState::Restoring);
}

/// Only the information for Pending cases is removed; actual failures still display visible errors, preventing false recovery cycles.
///
/// @author kongweiguang
#[test]
fn failed_restore_projection_keeps_error_surface_and_recorded_message() {
    let mut failed = projection(pane_id(), SessionId::new());
    failed.session_id = None;
    failed.status = workspace_pane_projection_status(Some(RuntimePanePhase::RestoreFailed), None);
    assert!(failed.status.is_some());
    assert_eq!(pane_surface_state(&failed), PaneSurfaceState::Failed);

    let error: gpui_kit::SharedString = "recorded restore error".into();
    failed.status = workspace_pane_projection_status(
        Some(RuntimePanePhase::RestoreFailed),
        Some(error.clone()),
    );
    assert_eq!(failed.status, Some(error));
    assert_eq!(pane_surface_state(&failed), PaneSurfaceState::Failed);
}

/// When no target binding exists for the local candidate, the startup still requires an explicit retry mechanism to be implemented.
///
/// @author kongweiguang
#[test]
fn failed_candidate_has_retry_target_without_a_session_target() {
    let candidate_pane = pane_id();
    let mut failed = projection(candidate_pane.clone(), SessionId::new());
    failed.session_id = None;
    failed.status = Some("open failed".into());

    assert!(failed.target.is_none());
    assert_eq!(
        candidate_retry_pane(&failed, &candidate_pane),
        Some(candidate_pane.clone())
    );
    assert_eq!(candidate_retry_pane(&failed, &pane_id()), None);

    failed.is_closing = true;
    assert_eq!(candidate_retry_pane(&failed, &candidate_pane), None);

    failed.is_closing = false;
    failed.close_operation_pending = true;
    assert_eq!(pane_surface_state(&failed), PaneSurfaceState::Failed);
    assert_eq!(candidate_retry_pane(&failed, &candidate_pane), None);
}

/// The same probe must be intercepted on both the normal failure panel and the candidate measurement path, to avoid exposing retry/probe mechanisms in both branches.
///
/// @author kongweiguang
#[test]
fn close_owned_failure_blocks_both_retry_and_candidate_measurement_paths() {
    let candidate_pane = pane_id();
    let mut failed = projection(candidate_pane.clone(), SessionId::new());
    failed.session_id = None;
    failed.status = Some("restore failed".into());
    failed.close_operation_pending = true;

    assert_eq!(pane_surface_state(&failed), PaneSurfaceState::Failed);
    assert!(close_operation_blocks_retry_or_measurement(&failed, false));
    assert!(close_operation_blocks_retry_or_measurement(&failed, true));
    assert_eq!(candidate_retry_pane(&failed, &candidate_pane), None);

    failed.close_operation_pending = false;
    assert!(!close_operation_blocks_retry_or_measurement(&failed, false));
    assert!(!close_operation_blocks_retry_or_measurement(&failed, true));
    assert_eq!(
        candidate_retry_pane(&failed, &candidate_pane),
        Some(candidate_pane)
    );
}

/// Both “Pane Close” and “Batch Tab Close” functions disable retry mechanisms, but this does not affect the access points of other panes.
///
/// @author kongweiguang
#[test]
fn pending_close_projection_matches_only_its_resource_targets() {
    let closing_pane = pane_id();
    let unrelated_pane = pane_id();
    let close_pane = WorkspaceResourceOperation::ClosePane {
        operation_id: "close-pane".to_owned(),
        tab_id: TabId::new(),
        pane_id: closing_pane.clone(),
    };
    assert!(close_operation_targets_pane(
        Some(&close_pane),
        &closing_pane
    ));
    assert!(!close_operation_targets_pane(
        Some(&close_pane),
        &unrelated_pane
    ));
    assert!(!close_operation_targets_pane(None, &closing_pane));

    let tab_id = TabId::new();
    let close_tab = WorkspaceResourceOperation::CloseTab {
        operation_id: "close-tab".to_owned(),
        tab_id: tab_id.clone(),
        tab: Box::new(WorkspaceSessionTab::SftpTransfer {
            id: tab_id,
            tab_group_id: None,
            title: "Files".to_owned(),
            machine_id: "local".to_owned(),
            left_host_id: None,
            locked_left_host_id: None,
            right_host_id: None,
            external_launch_id: None,
            initial_left_path: None,
            initial_right_path: None,
            initial_right_selection: None,
        }),
        pane_ids: vec![closing_pane.clone()],
    };
    assert!(close_operation_targets_pane(
        Some(&close_tab),
        &closing_pane
    ));
    assert!(!close_operation_targets_pane(
        Some(&close_tab),
        &unrelated_pane
    ));
}

/// The disordered projection still maps accurately based on PaneId. If necessary, the sessions of other panes will not be used as default values.
///
/// @author kongweiguang
#[test]
fn projection_lookup_uses_stable_pane_identity_not_list_order() {
    let first_pane = pane_id();
    let second_pane = pane_id();
    let first_session = SessionId::new();
    let second_session = SessionId::new();
    let layout = two_pane_layout(first_pane.clone(), second_pane.clone());
    let index = ProjectionIndex::build(
        &layout,
        &first_pane,
        vec![
            projection(second_pane.clone(), second_session.clone()),
            projection(first_pane.clone(), first_session.clone()),
        ],
    );

    let Ok(first) = index.lookup(&first_pane) else {
        panic!("第一 pane 应绑定到自身投影");
    };
    let Ok(second) = index.lookup(&second_pane) else {
        panic!("第二 pane 应绑定到自身投影");
    };
    assert_eq!(first.session_id, Some(first_session));
    assert_eq!(second.session_id, Some(second_session));
    assert!(!index.has_issues());
}

/// The projection of the duplicate pane was completely rejected. It is recommended to avoid using either of these sessions, to prevent potential issues with terminal wiring.
///
/// @author kongweiguang
#[test]
fn duplicate_projection_is_not_rendered_as_either_session() {
    let first_pane = pane_id();
    let second_pane = pane_id();
    let layout = two_pane_layout(first_pane.clone(), second_pane.clone());
    let index = ProjectionIndex::build(
        &layout,
        &first_pane,
        vec![
            projection(first_pane.clone(), SessionId::new()),
            projection(first_pane.clone(), SessionId::new()),
            projection(second_pane.clone(), SessionId::new()),
        ],
    );

    assert!(matches!(
        index.lookup(&first_pane),
        Err(ProjectionLookupError::Duplicate)
    ));
    assert!(index.lookup(&second_pane).is_ok());
    assert!(index.has_issues());
}

/// Missing, duplicate, extra projections, or out-of-bounds focal points can all be marked. The root state will not be overwritten with the default silent value.
///
/// @author kongweiguang
#[test]
fn projection_index_reports_incomplete_and_unexpected_state() {
    let first_pane = pane_id();
    let second_pane = pane_id();
    let unexpected_pane = pane_id();
    let missing_focus = pane_id();
    let layout = two_pane_layout(first_pane.clone(), second_pane.clone());
    let index = ProjectionIndex::build(
        &layout,
        &missing_focus,
        vec![
            projection(first_pane.clone(), SessionId::new()),
            projection(unexpected_pane.clone(), SessionId::new()),
        ],
    );

    assert!(index.has_issues());
    assert!(index.lookup(&first_pane).is_ok());
    assert!(matches!(
        index.lookup(&second_pane),
        Err(ProjectionLookupError::Missing)
    ));
}

/// The snapshot must be consistent with the session of that pane; data from other sessions that arrive later will always remain hidden.
#[test]
fn surface_state_requires_matching_session_snapshot() {
    let session = SessionId::new();
    let other_session = SessionId::new();

    assert_eq!(
        classify_surface_state(Some(&session), Some(&session), false, false),
        PaneSurfaceState::Ready
    );
    assert_eq!(
        classify_surface_state(Some(&session), Some(&other_session), false, false),
        PaneSurfaceState::SnapshotSessionMismatch
    );
    assert_eq!(
        classify_surface_state(Some(&session), None, false, false),
        PaneSurfaceState::Restoring
    );
    assert_eq!(
        classify_surface_state(None, None, true, false),
        PaneSurfaceState::Failed
    );
    assert_eq!(
        classify_surface_state(Some(&session), Some(&other_session), false, true),
        PaneSurfaceState::SnapshotSessionMismatch
    );
    assert_eq!(
        classify_surface_state(Some(&session), Some(&session), false, true),
        PaneSurfaceState::Closing
    );
}

/// Automatic connections cannot be clicked; manual connections can be canceled. All states share the same title bar slots.
///
/// @author kongweiguang
#[test]
fn session_actions_share_one_header_slot() {
    let pane_id = pane_id();
    let binding = UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: pane_id.clone(),
        },
        session_generation: 3,
    };
    let mut pane = projection(pane_id, binding.session_id.clone());
    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: false,
        attempt_id: None,
        cancelling: false,
        auto_reconnecting: false,
        attempt: 0,
        max_attempts: 0,
        last_error: None,
    });

    let reconnect = pane_session_action_projection(&pane).expect("stable pane action");
    assert_eq!(reconnect.kind, PaneSessionActionKind::Reconnect);
    assert!(reconnect.enabled);
    assert!(!reconnect.busy);
    assert_eq!(reconnect.attempt_id, None);

    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: true,
        attempt_id: None,
        cancelling: false,
        auto_reconnecting: false,
        attempt: 0,
        max_attempts: 0,
        last_error: None,
    });
    let starting = pane_session_action_projection(&pane).expect("non-cancellable starting action");
    assert_eq!(starting.kind, PaneSessionActionKind::Reconnect);
    assert!(starting.busy);
    assert!(!starting.enabled);

    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: true,
        attempt_id: None,
        cancelling: false,
        auto_reconnecting: true,
        attempt: 2,
        max_attempts: 8,
        last_error: Some("远端连接中断".to_owned()),
    });
    let auto_cancel = pane_session_action_projection(&pane).expect("auto reconnect action");
    assert_eq!(auto_cancel.kind, PaneSessionActionKind::CancelReconnect);
    assert!(auto_cancel.busy);
    assert!(auto_cancel.enabled);
    assert!(auto_cancel.auto_reconnecting);
    assert_eq!(auto_cancel.attempt, 2);
    assert_eq!(auto_cancel.max_attempts, 8);
    assert_eq!(auto_cancel.attempt_id, None);

    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: true,
        attempt_id: Some(7),
        cancelling: false,
        auto_reconnecting: false,
        attempt: 0,
        max_attempts: 0,
        last_error: None,
    });
    let cancel = pane_session_action_projection(&pane).expect("connecting pane action");
    assert_eq!(cancel.kind, PaneSessionActionKind::CancelReconnect);
    assert!(cancel.enabled);
    assert!(cancel.busy);
    assert_eq!(cancel.attempt_id, Some(7));

    pane.session_action = Some(SessionActionProjection {
        binding,
        busy: true,
        attempt_id: Some(7),
        cancelling: true,
        auto_reconnecting: false,
        attempt: 0,
        max_attempts: 0,
        last_error: None,
    });
    let cancelling = pane_session_action_projection(&pane).expect("cancelling pane action");
    assert_eq!(cancelling.kind, PaneSessionActionKind::CancelReconnect);
    assert!(!cancelling.enabled);
}

/// The top-bar receipt must match the current action and attempt. Old connections or cancellations cannot affect the state of new sessions.
///
/// @author kongweiguang
#[test]
fn stale_header_session_actions_are_rejected() {
    let pane_id = pane_id();
    let binding = UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: pane_id.clone(),
        },
        session_generation: 4,
    };
    let mut pane = projection(pane_id.clone(), binding.session_id.clone());
    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: false,
        attempt_id: None,
        cancelling: false,
        auto_reconnecting: false,
        attempt: 0,
        max_attempts: 0,
        last_error: None,
    });
    let stable_reconnect = WorkspacePaneSessionActionEvent {
        pane_id: pane_id.clone(),
        binding: binding.clone(),
        kind: PaneSessionActionKind::Reconnect,
        attempt_id: None,
    };
    assert_eq!(
        validated_pane_session_action(&pane, &stable_reconnect),
        Some(PaneSessionActionKind::Reconnect)
    );

    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: true,
        attempt_id: Some(9),
        cancelling: false,
        auto_reconnecting: false,
        attempt: 0,
        max_attempts: 0,
        last_error: None,
    });

    let late_reconnect = WorkspacePaneSessionActionEvent {
        pane_id: pane_id.clone(),
        binding: binding.clone(),
        kind: PaneSessionActionKind::Reconnect,
        attempt_id: None,
    };
    assert_eq!(validated_pane_session_action(&pane, &late_reconnect), None);

    let stale_cancel = WorkspacePaneSessionActionEvent {
        pane_id: pane_id.clone(),
        binding: binding.clone(),
        kind: PaneSessionActionKind::CancelReconnect,
        attempt_id: Some(8),
    };
    assert_eq!(validated_pane_session_action(&pane, &stale_cancel), None);

    let current_cancel = WorkspacePaneSessionActionEvent {
        pane_id: pane_id.clone(),
        binding: binding.clone(),
        kind: PaneSessionActionKind::CancelReconnect,
        attempt_id: Some(9),
    };
    assert_eq!(
        validated_pane_session_action(&pane, &current_cancel),
        Some(PaneSessionActionKind::CancelReconnect)
    );

    // During the automatic reconnection in the background, cancels can be performed without an attempt_id, but old manual attempt_ids are not allowed.
    pane.session_action = Some(SessionActionProjection {
        binding: binding.clone(),
        busy: true,
        attempt_id: None,
        cancelling: false,
        auto_reconnecting: true,
        attempt: 3,
        max_attempts: 8,
        last_error: None,
    });
    assert_eq!(validated_pane_session_action(&pane, &current_cancel), None);
    let auto_cancel = WorkspacePaneSessionActionEvent {
        pane_id,
        binding,
        kind: PaneSessionActionKind::CancelReconnect,
        attempt_id: None,
    };
    assert_eq!(
        validated_pane_session_action(&pane, &auto_cancel),
        Some(PaneSessionActionKind::CancelReconnect)
    );
}

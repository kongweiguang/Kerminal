//! The mapping between the pane/session of Workspace Runtime and the closed state of the contract.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, sync::Arc};

use gpui_kit::SharedString;
use kerminal_application::{
    sessions::UiSessionBinding,
    workspace::{
        WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePaneMode,
        WorkspaceSessionPane, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::{LocalSessionTarget, SessionOwner, SessionTarget, TerminalSize},
    workspace::{SplitDirection, TerminalLayoutNode},
};
use kerminal_terminal::snapshot::{
    RenderSnapshot, TerminalCursor, TerminalCursorShape, TerminalModes, TerminalPalette,
    TerminalRow,
};

use crate::{
    features::workspace_controller::{WorkspaceController, WorkspacePersistenceState},
    root::{
        workspace_runtime::{
            OrphanCleanupInput, RuntimePanePhase, WorkspaceRuntime, WorkspaceRuntimeError,
        },
        workspace_transient::without_transient_resources,
    },
};

fn pane(id: PaneId) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id,
        title: "shell".to_owned(),
        machine_id: "local".to_owned(),
        mode: WorkspacePaneMode::Local,
        target: Some(WorkspaceTargetRef::Local { profile_id: None }),
        remote_host_id: None,
        container_id: None,
        profile_id: None,
        shell: None,
        args: None,
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Online,
        latency_ms: None,
        local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
        output_history: None,
    }
}

fn snapshot(pane: WorkspaceSessionPane, tab_id: TabId) -> WorkspaceSessionSnapshot {
    WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane.id.clone()),
        selected_machine_id: None,
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id,
            tab_group_id: None,
            title: "Local".to_owned(),
            machine_id: "local".to_owned(),
            layout: TerminalLayoutNode::pane(pane.id.clone()),
        }],
        terminal_panes: vec![pane],
        tab_groups: BTreeMap::new(),
    }
}

fn local_target() -> SessionTarget {
    SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("configured-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    })
}

/// Submissions with the same SessionId must be rejected, as they contain outdated tracking information. Instead, the new engine should be allowed to re-establish the directory baseline from a more recent version.
///
/// @author kongweiguang
#[test]
fn session_snapshot_reset_preserves_frame_but_rejects_old_directory_receipts() {
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let size = TerminalSize::default();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), TabId::new())).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), size)
        .unwrap();
    assert!(!runtime.pane_directory_is_current(&pane_id));
    let mut old = render_snapshot(session_id.clone(), size, 0, 100);
    old.current_working_directory = Some(Arc::from("/old-process"));
    runtime
        .accept_initial_snapshot(&pane_id, &session_id, old.clone())
        .unwrap();
    assert!(runtime.pane_directory_is_current(&pane_id));
    let (_, old_token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert!(
        runtime
            .invalidate_session_snapshot(&pane_id, &session_id)
            .unwrap()
    );
    let state = runtime.pane(&pane_id).unwrap();
    assert_eq!(state.snapshot.as_ref().unwrap().revision, 100);
    assert!(state.current_working_directory.is_none());
    assert!(!runtime.pane_directory_is_current(&pane_id));
    let (_, new_token, request) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert_eq!(request.since_revision, None);
    assert!(
        !runtime
            .accept_snapshot(&pane_id, &session_id, old_token, old)
            .unwrap()
    );
    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, old_token, false, true)
            .unwrap()
    );
    assert!(!runtime.pane_directory_is_current(&pane_id));
    let mut current = render_snapshot(session_id.clone(), size, 0, 1);
    current.current_working_directory = Some(Arc::from("/new-process"));
    assert!(
        runtime
            .accept_snapshot(&pane_id, &session_id, new_token, current)
            .unwrap()
    );
    assert!(runtime.pane_directory_is_current(&pane_id));
    assert_eq!(
        runtime
            .pane(&pane_id)
            .unwrap()
            .current_working_directory
            .as_deref(),
        Some("/new-process")
    );
}

/// Even after a failure or cancellation, valid snapshots of the same generation can still be unlocked from the gate. Without OSC7, daily resizing/scrolling should not cause accidental lockouts in split pane mode.
///
/// @author kongweiguang
#[test]
fn session_snapshot_recovery_accepts_unknown_directory_and_survives_viewport_changes() {
    let pane_id = PaneId::new();
    let session_id = SessionId::new();
    let size = TerminalSize::default();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), TabId::new())).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), size)
        .unwrap();
    runtime
        .accept_initial_snapshot(
            &pane_id,
            &session_id,
            render_snapshot(session_id.clone(), size, 0, 4),
        )
        .unwrap();
    assert!(
        !runtime
            .invalidate_session_snapshot(&pane_id, &SessionId::new())
            .unwrap()
    );
    assert!(runtime.pane_directory_is_current(&pane_id));
    for _cancel_or_failure in ["cancel", "failure"] {
        runtime
            .invalidate_session_snapshot(&pane_id, &session_id)
            .unwrap();
        assert!(!runtime.pane_directory_is_current(&pane_id));
        let (_, token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
        assert!(
            runtime
                .accept_snapshot(
                    &pane_id,
                    &session_id,
                    token,
                    render_snapshot(session_id.clone(), size, 0, 4)
                )
                .unwrap()
        );
        runtime
            .finish_snapshot_request(&pane_id, &session_id, token, true, true)
            .unwrap();
        assert!(runtime.pane_directory_is_current(&pane_id));
    }
    runtime
        .invalidate_snapshot_for_viewport_change(&pane_id, &session_id)
        .unwrap();
    assert!(runtime.pane_directory_is_current(&pane_id));
    runtime
        .complete_resize(
            &pane_id,
            &session_id,
            TerminalSize::new(90, 30, 0, 0).unwrap(),
            true,
        )
        .unwrap();
    assert!(runtime.pane_directory_is_current(&pane_id));
}

/// Construct lightweight snapshots with fixed coordinates that do not contain directory signals. Explicitly set metadata for each directory to avoid implicit sharing states.
///
/// @author kongweiguang
fn render_snapshot(
    session_id: SessionId,
    size: TerminalSize,
    scrollback_offset: usize,
    revision: u64,
) -> RenderSnapshot {
    RenderSnapshot {
        session_id,
        revision,
        size,
        scrollback_offset,
        scroll_origin: 0,
        grid_epoch: 0,
        history_size: scrollback_offset,
        title: None,
        current_working_directory: None,
        cursor: TerminalCursor {
            row: 0,
            column: 0,
            shape: TerminalCursorShape::Block,
            style_from_terminal: false,
            blink_from_terminal: false,
            blinking: false,
            visible: false,
        },
        cursor_cell: None,
        modes: TerminalModes::default(),
        palette: TerminalPalette::default(),
        rows: Arc::from(Vec::<TerminalRow>::new()),
        dirty_rows: Arc::from(Vec::<u16>::new()),
        selection: None,
        search_matches: Arc::from([]),
        prompt_markers: Default::default(),
    }
}

/// The v3 panel is initially displayed as a list of items pending restoration. The SessionId will be assigned only after it is confirmed that the corresponding applications have indeed been created properly.
///
/// @author kongweiguang
#[test]
fn restore_projection_keeps_pending_pane_without_fallback_session() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id.clone()))
        .expect("valid v3 snapshot");

    assert_eq!(runtime.session_for_pane(&pane_id), None);
    assert_eq!(runtime.panes().count(), 1);
    assert_eq!(
        runtime.panes().next().unwrap().1.phase,
        RuntimePanePhase::RestorePending
    );
    let (runtime_pane_id, runtime_pane) = runtime.panes().next().unwrap();
    assert_eq!(runtime_pane_id, &pane_id);
    assert_eq!(runtime_pane.tab_id, tab_id);
    assert_eq!(runtime_pane.persisted, persisted);

    let session_id = SessionId::new();
    let size = TerminalSize::new(100, 30, 1000, 600).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), size)
        .expect("actual session creation binds the pane");
    assert_eq!(runtime.session_for_pane(&pane_id), Some(&session_id));
    assert_eq!(runtime.pane_for_session(&session_id), Some(&pane_id));
    assert_eq!(runtime.panes().next().unwrap().1.size, size);
    assert_eq!(
        runtime.panes().next().unwrap().1.phase,
        RuntimePanePhase::Ready
    );
}

/// An error occurred during creation. The PaneId/target remains unchanged, and attempts to retry the same action are allowed. No alternative session will be generated.
#[test]
fn restore_failure_remains_retryable_and_duplicate_session_is_rejected() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id))
        .expect("valid v3 snapshot");
    runtime.mark_restore_failed(&pane_id).unwrap();
    assert_eq!(runtime.session_for_pane(&pane_id), None);
    assert_eq!(
        runtime.panes().next().unwrap().1.phase,
        RuntimePanePhase::RestoreFailed
    );

    let session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();
    assert_eq!(
        runtime.install_session(
            &pane_id,
            session_id,
            local_target(),
            TerminalSize::default()
        ),
        Err(WorkspaceRuntimeError::DuplicateSession)
    );
}

/// Only when the failure is precise can the system re-enter the initial measurement phase. Goals that are rejected during execution, as well as those from other stages and remaining sessions, cannot be re-entered.
///
/// @author kongweiguang
#[test]
fn failed_split_rearm_requires_exact_owner_and_empty_restore_failure() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id.clone()))
        .expect("valid v3 snapshot");
    runtime.mark_restore_failed(&pane_id).unwrap();
    runtime
        .set_restore_target(&pane_id, local_target())
        .unwrap();
    runtime
        .set_status(
            &pane_id,
            Some(SharedString::from("previous restore failed")),
        )
        .unwrap();

    let foreign_tab = TabId::new();
    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&foreign_tab, &persisted),
        Err(WorkspaceRuntimeError::PaneNotRestorable)
    );
    let mut foreign_host = persisted.clone();
    foreign_host.remote_host_id = Some(HostId::new());
    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&tab_id, &foreign_host),
        Err(WorkspaceRuntimeError::PaneNotRestorable),
        "host metadata is part of the pane owner identity"
    );
    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&tab_id, &persisted),
        Ok(())
    );
    let pane = runtime.pane(&pane_id).unwrap();
    assert_eq!(pane.phase, RuntimePanePhase::RestorePending);
    assert_eq!(pane.session_id, None);
    assert_eq!(pane.status, None);
    assert_eq!(pane.persisted, persisted);
    assert!(pane.target.is_some(), "retry preserves the resolved target");

    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&tab_id, &persisted),
        Err(WorkspaceRuntimeError::PaneNotRestorable),
        "a duplicate retry cannot reuse the failed-state transition"
    );
}

/// It is not allowed to modify the running retry phase during the non-failure stage, when the active session or pane ID does not match expectations.
///
/// @author kongweiguang
#[test]
fn failed_split_rearm_rejects_other_phase_session_and_pane_identity() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id.clone()))
        .expect("valid v3 snapshot");

    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&tab_id, &persisted),
        Err(WorkspaceRuntimeError::PaneNotRestorable),
        "RestorePending is not a failed retry"
    );
    let mut foreign_pane = persisted.clone();
    foreign_pane.id = PaneId::new();
    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&tab_id, &foreign_pane),
        Err(WorkspaceRuntimeError::PaneMissing)
    );

    runtime.mark_restore_failed(&pane_id).unwrap();
    let pane = runtime.panes.get_mut(&pane_id).unwrap();
    pane.session_id = Some(SessionId::new());
    assert_eq!(
        runtime.rearm_failed_split_for_measurement(&tab_id, &persisted),
        Err(WorkspaceRuntimeError::PaneNotRestorable),
        "a failed phase with a residual session is not safe to restart"
    );
    assert_eq!(
        runtime.pane(&pane_id).unwrap().phase,
        RuntimePanePhase::RestoreFailed
    );
}

/// The cancellation request is currently in progress. Resources that have failed can be retried. Only after the cancellation is successful will any remaining mappings be deleted.
#[test]
fn close_failure_retains_session_and_close_success_removes_it() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id))
        .expect("valid v3 snapshot");
    let session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();
    assert_eq!(runtime.begin_close(&pane_id), Ok(session_id.clone()));
    assert!(
        !runtime
            .mark_close_failed(&pane_id, &SessionId::new())
            .unwrap()
    );
    assert!(runtime.mark_close_failed(&pane_id, &session_id).unwrap());
    assert_eq!(runtime.session_for_pane(&pane_id), Some(&session_id));
    assert_eq!(
        runtime.panes().next().unwrap().1.phase,
        RuntimePanePhase::CloseFailed
    );

    runtime.begin_close(&pane_id).unwrap();
    assert!(
        runtime
            .remove_closed_session(&pane_id, &session_id)
            .unwrap()
    );
    assert_eq!(runtime.session_for_pane(&pane_id), None);
    assert!(runtime.panes().next().is_none());
}

/// CloseFailed history remains readable only under the naturally retired exact binding and a fresh snapshot token.
///
/// @author kongweiguang
#[test]
fn close_failed_history_requires_exact_retired_binding_and_rejects_preclose_snapshot() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id.clone()))
            .expect("valid workspace snapshot");
    let session_id = SessionId::new();
    let size = TerminalSize::new(80, 24, 0, 0).expect("valid grid");
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), size)
        .expect("install live session");
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id,
            pane_id: pane_id.clone(),
        },
        session_generation: 9,
    };
    assert!(runtime.retire_history_binding(&pane_id, binding.clone()));

    let (_, old_token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    runtime.begin_close(&pane_id).unwrap();
    assert!(!runtime.close_failed_history_binding_matches(&pane_id, &binding));
    assert!(runtime.mark_close_failed(&pane_id, &session_id).unwrap());
    assert!(runtime.close_failed_history_binding_matches(&pane_id, &binding));
    let mut wrong_generation = binding.clone();
    wrong_generation.session_generation += 1;
    assert!(!runtime.close_failed_history_binding_matches(&pane_id, &wrong_generation));

    let (_, token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert_ne!(
        old_token, token,
        "close invalidates the earlier snapshot generation"
    );
    assert!(
        !runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                old_token,
                render_snapshot(session_id.clone(), size, 0, 2),
            )
            .unwrap()
    );
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                token,
                render_snapshot(session_id.clone(), size, 0, 3),
            )
            .unwrap()
    );

    runtime
        .finish_snapshot_request(&pane_id, &session_id, token, true, false)
        .unwrap();
    let view_resize = TerminalSize::new(80, 25, 0, 0).expect("valid history view grid");
    assert!(
        runtime
            .history_view_resize_needs_enqueue(&pane_id, view_resize)
            .expect("exact retired ticket admits history-only grid changes")
    );
    runtime
        .mark_history_view_resize_pending(&pane_id, view_resize)
        .expect("history resize tracks a separate view ACK");
    assert!(
        runtime
            .complete_history_view_resize(&pane_id, &session_id, view_resize, true)
            .expect("history view ACK is accepted after close failure")
    );
    assert_eq!(runtime.pane(&pane_id).unwrap().view_size, view_resize);
    assert!(runtime.snapshot_needs_refresh(&pane_id));
    assert!(runtime.resize_needs_enqueue(&pane_id, view_resize).is_err());
}

/// CloseFailed without a naturally retired exact view ticket remains inaccessible to snapshots and history resize.
///
/// @author kongweiguang
#[test]
fn close_failed_without_retired_ticket_rejects_history_view_operations() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id)).unwrap();
    let session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();
    runtime.begin_close(&pane_id).unwrap();
    assert!(runtime.mark_close_failed(&pane_id, &session_id).unwrap());

    assert!(!runtime.snapshot_needs_refresh(&pane_id));
    assert!(runtime.begin_snapshot(&pane_id).is_err());
    assert!(
        runtime
            .history_view_resize_needs_enqueue(&pane_id, TerminalSize::default())
            .is_err()
    );
    assert!(
        runtime
            .mark_history_view_resize_pending(&pane_id, TerminalSize::default())
            .is_err()
    );
}

/// The same session cannot be bound to multiple panes simultaneously, to avoid accidental duplication of input data.
#[test]
fn duplicate_pane_id_and_duplicate_session_binding_are_rejected() {
    let first_pane = PaneId::new();
    let first_tab = TabId::new();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(first_pane.clone()), first_tab))
            .expect("valid v3 snapshot");
    assert_eq!(
        runtime.register_pending_pane(TabId::new(), pane(first_pane.clone())),
        Err(WorkspaceRuntimeError::DuplicatePane)
    );
    let second_pane = PaneId::new();
    runtime
        .register_pending_pane(TabId::new(), pane(second_pane.clone()))
        .unwrap();
    let session_id = SessionId::new();
    runtime
        .install_session(
            &first_pane,
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();
    assert_eq!(
        runtime.install_session(
            &second_pane,
            session_id,
            local_target(),
            TerminalSize::default()
        ),
        Err(WorkspaceRuntimeError::DuplicateSession)
    );
}

/// The directory and the accepted snapshots share the same origin; the resize does not cause a fallback, and different sessions or late generations cannot contaminate it or affect the persistent target.
///
/// @author kongweiguang
#[test]
fn live_directory_tracks_only_accepted_session_snapshots_and_survives_resize() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id)).unwrap();
    let session_id = SessionId::new();
    let size = TerminalSize::default();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), size)
        .unwrap();
    let mut initial = render_snapshot(session_id.clone(), size, 0, 1);
    initial.current_working_directory = Some(Arc::from("/home/验收 a"));
    assert!(
        runtime
            .accept_initial_snapshot(&pane_id, &session_id, initial)
            .unwrap()
    );
    let resized = TerminalSize::new(100, 30, 1000, 600).unwrap();
    runtime
        .complete_resize(&pane_id, &session_id, resized, true)
        .unwrap();
    let pane = runtime.pane(&pane_id).unwrap();
    assert_eq!(
        pane.snapshot.as_ref().map(|snapshot| snapshot.size),
        Some(size)
    );
    assert_eq!(
        pane.current_working_directory.as_deref(),
        Some("/home/验收 a")
    );
    assert_eq!(pane.persisted, persisted);

    let (_, token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    let mut foreign = render_snapshot(SessionId::new(), resized, 0, 2);
    foreign.current_working_directory = Some(Arc::from("/foreign"));
    assert!(
        !runtime
            .accept_snapshot(&pane_id, &session_id, token, foreign)
            .unwrap()
    );
    let mut latest = render_snapshot(session_id.clone(), resized, 0, 2);
    latest.current_working_directory = Some(Arc::from("/home/next"));
    assert!(
        runtime
            .accept_snapshot(&pane_id, &session_id, token, latest)
            .unwrap()
    );
    let mut stale = render_snapshot(session_id.clone(), resized, 0, 1);
    stale.current_working_directory = Some(Arc::from("/stale"));
    assert!(
        !runtime
            .accept_snapshot(&pane_id, &session_id, token, stale)
            .unwrap()
    );
    let pane = runtime.pane(&pane_id).unwrap();
    assert_eq!(
        pane.current_working_directory.as_deref(),
        Some("/home/next")
    );
    assert_eq!(pane.persisted, persisted);
}

/// Failed to resize. Confirm the grid and allow retrying. If successful, keep the last frame until the new grid snapshot passes the generation and size verification.
#[test]
fn resize_size_changes_only_after_ack_and_failed_size_can_retry() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id))
        .expect("valid v3 snapshot");
    let session_id = SessionId::new();
    let confirmed = TerminalSize::new(80, 24, 800, 480).unwrap();
    let requested = TerminalSize::new(100, 30, 1000, 600).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), confirmed)
        .unwrap();
    assert!(
        runtime
            .accept_initial_snapshot(
                &pane_id,
                &session_id,
                render_snapshot(session_id.clone(), confirmed, 3, 1),
            )
            .unwrap()
    );

    assert!(runtime.resize_needs_enqueue(&pane_id, requested).unwrap());
    runtime.mark_resize_pending(&pane_id, requested).unwrap();
    assert!(!runtime.resize_needs_enqueue(&pane_id, requested).unwrap());
    assert!(
        runtime
            .complete_resize(&pane_id, &session_id, requested, false)
            .unwrap()
    );
    let pane = runtime.pane(&pane_id).unwrap();
    assert_eq!(pane.size, confirmed);
    assert_eq!(pane.pending_resize, None);
    assert_eq!(
        pane.snapshot.as_ref().map(|snapshot| snapshot.size),
        Some(confirmed)
    );
    assert!(runtime.resize_needs_enqueue(&pane_id, requested).unwrap());

    runtime.mark_resize_pending(&pane_id, requested).unwrap();
    assert!(
        runtime
            .complete_resize(&pane_id, &session_id, requested, true)
            .unwrap()
    );
    let pane = runtime.pane(&pane_id).unwrap();
    assert_eq!(pane.size, requested);
    assert_eq!(pane.pending_resize, None);
    assert_eq!(
        pane.snapshot.as_ref().map(|snapshot| snapshot.size),
        Some(confirmed)
    );

    let (_, token, request) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert_eq!(request.since_revision, Some(1));
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                token,
                render_snapshot(session_id.clone(), requested, 3, 2),
            )
            .unwrap()
    );
    assert_eq!(
        runtime
            .pane(&pane_id)
            .unwrap()
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.size),
        Some(requested)
    );
}

/// The Exited history only updates the grid displayed in the engine view. It is not recommended to proceed with PTY confirmation of dimensions or persisting the data in any form.
///
/// @author kongweiguang
#[test]
fn history_view_resize_reflows_snapshot_grid_without_claiming_transport_ack() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id))
        .expect("valid v3 snapshot");
    let session_id = SessionId::new();
    let confirmed = TerminalSize::new(80, 24, 800, 480).unwrap();
    let historical = TerminalSize::new(120, 36, 1200, 720).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), confirmed)
        .unwrap();
    runtime.mark_resize_pending(&pane_id, historical).unwrap();
    assert!(
        runtime
            .clear_pending_transport_resize_after_exit(&pane_id, &session_id)
            .unwrap()
    );
    assert_eq!(runtime.pane(&pane_id).unwrap().pending_resize, None);
    assert_eq!(runtime.pane(&pane_id).unwrap().size, confirmed);
    assert!(
        runtime
            .accept_initial_snapshot(
                &pane_id,
                &session_id,
                render_snapshot(session_id.clone(), confirmed, 0, 1),
            )
            .unwrap()
    );

    assert!(
        runtime
            .history_view_resize_needs_enqueue(&pane_id, historical)
            .unwrap()
    );
    runtime
        .mark_history_view_resize_pending(&pane_id, historical)
        .unwrap();
    assert!(
        runtime
            .reset_pending_history_view_resize_after_queue_cancel(
                &pane_id,
                &session_id,
                Some(confirmed),
            )
            .unwrap()
    );
    assert_eq!(
        runtime.pane(&pane_id).unwrap().pending_history_view_resize,
        Some(confirmed)
    );
    assert!(
        runtime
            .reset_pending_history_view_resize_after_queue_cancel(&pane_id, &session_id, None)
            .unwrap()
    );
    assert_eq!(
        runtime.pane(&pane_id).unwrap().pending_history_view_resize,
        None
    );

    assert!(
        runtime
            .history_view_resize_needs_enqueue(&pane_id, historical)
            .unwrap()
    );
    runtime
        .mark_history_view_resize_pending(&pane_id, historical)
        .unwrap();
    assert!(
        runtime
            .complete_history_view_resize(&pane_id, &session_id, historical, false)
            .unwrap()
    );
    let pane_state = runtime.pane(&pane_id).unwrap();
    assert_eq!(pane_state.size, confirmed);
    assert_eq!(pane_state.view_size, confirmed);
    assert_eq!(pane_state.pending_history_view_resize, None);
    assert!(
        runtime
            .history_view_resize_needs_enqueue(&pane_id, historical)
            .unwrap()
    );

    runtime
        .mark_history_view_resize_pending(&pane_id, historical)
        .unwrap();
    assert!(
        runtime
            .complete_history_view_resize(&pane_id, &session_id, historical, true)
            .unwrap()
    );
    let pane_state = runtime.pane(&pane_id).unwrap();
    assert_eq!(pane_state.size, confirmed);
    assert_eq!(pane_state.view_size, historical);
    assert_eq!(pane_state.pending_history_view_resize, None);
    assert!(pane_state.snapshot.is_none());
    assert_eq!(pane_state.persisted, persisted);

    let (_, token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                token,
                render_snapshot(session_id.clone(), historical, 0, 2),
            )
            .unwrap()
    );
}

/// The notification is only merged into a single read operation later. After the scrolling generation becomes invalid, the old viewport receipts cannot overwrite the new position of the engine.
///
/// @author kongweiguang
#[test]
fn snapshot_requests_are_single_flight_and_viewport_changes_reject_stale_frames() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id))
        .expect("valid v3 snapshot");
    let session_id = SessionId::new();
    let size = TerminalSize::new(80, 24, 800, 480).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), size)
        .unwrap();
    assert!(runtime.snapshot_needs_refresh(&pane_id));

    let (first_session, first_token, _) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("first visible refresh starts one request");
    assert_eq!(first_session, session_id);
    assert!(!runtime.snapshot_needs_refresh(&pane_id));
    assert!(runtime.begin_snapshot(&pane_id).unwrap().is_none());
    assert!(runtime.pane(&pane_id).unwrap().snapshot_dirty);
    assert!(
        runtime
            .invalidate_snapshot_for_viewport_change(&pane_id, &session_id)
            .unwrap()
    );

    assert!(
        !runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                first_token,
                render_snapshot(session_id.clone(), size, 0, 1),
            )
            .unwrap()
    );
    assert!(
        runtime
            .finish_snapshot_request(&pane_id, &session_id, first_token, false, true)
            .unwrap()
    );

    let (next_session, next_token, request) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("coalesced refresh starts after the first request completes");
    assert_eq!(next_session, session_id);
    assert_eq!(request.since_revision, None);
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                next_token,
                render_snapshot(session_id.clone(), size, 19, 2),
            )
            .unwrap()
    );
    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, next_token, true, true)
            .unwrap()
    );
    assert!(!runtime.pane(&pane_id).unwrap().snapshot_dirty);
    assert!(!runtime.snapshot_needs_refresh(&pane_id));
}

/// Output, scrolling, and resizing only refresh the engine snapshot; the UI does not carry or replay the viewport offset.
///
/// @author kongweiguang
#[test]
fn engine_viewport_snapshot_survives_scroll_refresh_and_resize() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id.clone()))
        .expect("valid v3 snapshot");
    let session_id = SessionId::new();
    let original_size = TerminalSize::new(80, 24, 800, 480).unwrap();
    let resized_size = TerminalSize::new(100, 30, 1000, 600).unwrap();
    runtime
        .install_session(&pane_id, session_id.clone(), local_target(), original_size)
        .unwrap();

    let (_, initial_token, initial_request) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert_eq!(initial_request.since_revision, None);
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                initial_token,
                render_snapshot(session_id.clone(), original_size, 7, 1),
            )
            .unwrap()
    );
    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, initial_token, true, true)
            .unwrap()
    );

    assert!(
        runtime
            .invalidate_snapshot_for_viewport_change(&pane_id, &session_id)
            .unwrap()
    );
    let (_, viewport_token, viewport_request) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert_eq!(viewport_request.since_revision, Some(1));
    assert!(runtime.begin_snapshot(&pane_id).unwrap().is_none());
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                viewport_token,
                render_snapshot(session_id.clone(), original_size, 11, 2),
            )
            .unwrap()
    );
    assert!(
        runtime
            .finish_snapshot_request(&pane_id, &session_id, viewport_token, true, true)
            .unwrap(),
        "output during a viewport request is merged into one follow-up read"
    );
    let (_, viewport_follow_up_token, follow_up_request) =
        runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert_eq!(follow_up_request.since_revision, Some(2));
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                viewport_follow_up_token,
                render_snapshot(session_id.clone(), original_size, 11, 3),
            )
            .unwrap()
    );
    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, viewport_follow_up_token, true, true)
            .unwrap()
    );

    runtime.mark_resize_pending(&pane_id, resized_size).unwrap();
    assert!(
        runtime
            .complete_resize(&pane_id, &session_id, resized_size, true)
            .unwrap()
    );
    assert_eq!(
        runtime
            .pane(&pane_id)
            .unwrap()
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.size),
        Some(original_size),
        "the previous frame remains available while the resized grid is read"
    );
    assert!(
        runtime.snapshot_session_is_current(&pane_id, &session_id),
        "resize keeps the watcher bound to the same session"
    );
    assert!(
        !runtime.snapshot_session_is_current(&pane_id, &SessionId::new()),
        "a stale session event must not keep a replacement watcher alive"
    );

    let (started_session, resize_token, request) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("resize refresh starts for the still-ready session");
    assert_eq!(started_session, session_id);
    assert_eq!(request.since_revision, Some(3));

    // Palette changes are delivered through the same Output refresh path; while this read is
    // outstanding, another output notification must coalesce instead of ending the watcher.
    assert!(runtime.begin_snapshot(&pane_id).unwrap().is_none());
    assert!(runtime.pane(&pane_id).unwrap().snapshot_dirty);
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                resize_token,
                render_snapshot(session_id.clone(), resized_size, 11, 4),
            )
            .unwrap()
    );
    assert!(
        runtime
            .finish_snapshot_request(&pane_id, &session_id, resize_token, true, true)
            .unwrap(),
        "coalesced output requires a follow-up read after the resize snapshot"
    );
    let (_, follow_up_token, follow_up_request) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("single-flight completion schedules the merged refresh");
    assert_eq!(follow_up_request.since_revision, Some(4));
    assert!(
        runtime
            .accept_snapshot(
                &pane_id,
                &session_id,
                follow_up_token,
                render_snapshot(session_id.clone(), resized_size, 11, 5),
            )
            .unwrap()
    );
    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, follow_up_token, true, true)
            .unwrap()
    );

    runtime.begin_close(&pane_id).unwrap();
    assert!(!runtime.snapshot_session_is_current(&pane_id, &session_id));
    assert!(
        runtime
            .remove_closed_session(&pane_id, &session_id)
            .unwrap()
    );
    runtime
        .register_pending_pane(tab_id, persisted)
        .expect("the same pane identity can be rebound");
    let replacement_session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            replacement_session_id.clone(),
            local_target(),
            resized_size,
        )
        .unwrap();
    assert!(!runtime.snapshot_session_is_current(&pane_id, &session_id));
    assert!(runtime.snapshot_session_is_current(&pane_id, &replacement_session_id));
}

/// The first output after the snapshot might occur earlier than the binding process. The dirty
/// state must be retained until the binding is completed; no concurrency or hot cycling is allowed
/// in case of failure. If the attempt fails during hiding, the first chance to rebind should be
/// preserved. Otherwise, re-display may continue stuck in the old state.
///
/// @author kongweiguang
#[test]
fn deferred_and_failed_snapshot_remains_retryable_without_parallel_rpc() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id.clone()))
            .expect("valid v3 snapshot");
    let session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();

    runtime
        .accept_initial_snapshot(
            &pane_id,
            &session_id,
            render_snapshot(session_id.clone(), TerminalSize::default(), 0, 1),
        )
        .unwrap();
    assert!(!runtime.snapshot_needs_refresh(&pane_id));
    assert!(!runtime.prepare_bound_snapshot(&tab_id, &pane_id, None));
    assert!(runtime.pane(&pane_id).unwrap().snapshot_in_flight.is_none());
    assert!(runtime.pane(&pane_id).unwrap().snapshot_dirty);
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner: SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
        session_generation: 1,
    };
    let mut wrong_binding = binding.clone();
    wrong_binding.session_id = SessionId::new();
    assert!(!runtime.prepare_bound_snapshot(&tab_id, &pane_id, Some(&wrong_binding)));
    assert!(runtime.prepare_bound_snapshot(&tab_id, &pane_id, Some(&binding)));
    assert!(runtime.snapshot_needs_refresh(&pane_id));
    let (started_session, token, request) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("becoming visible starts the deferred refresh");
    assert_eq!(started_session, session_id);
    assert_eq!(request.since_revision, Some(1));

    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, token, false, false)
            .unwrap()
    );
    assert!(runtime.snapshot_needs_refresh(&pane_id));
    assert!(!runtime.pane(&pane_id).unwrap().last_snapshot_error);
    let (_, token, _) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("first visible request keeps its recovery opportunity");

    runtime
        .mark_snapshot_failed(&pane_id, &session_id, token)
        .unwrap();
    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &session_id, token, false, false)
            .unwrap(),
        "failed RPC is not retried in a hot loop"
    );
    assert!(runtime.pane(&pane_id).unwrap().snapshot_dirty);
    let (_, rebound_token, _) = runtime.begin_snapshot(&pane_id).unwrap().unwrap();
    assert!(
        !runtime
            .mark_snapshot_failed(&pane_id, &session_id, token)
            .unwrap(),
        "an old error cannot dirty a replacement request"
    );
    assert!(!runtime.pane(&pane_id).unwrap().snapshot_dirty);
    assert_eq!(
        runtime
            .pane(&pane_id)
            .unwrap()
            .snapshot_in_flight
            .as_ref()
            .unwrap()
            .token,
        rebound_token
    );
    assert!(
        runtime
            .mark_snapshot_failed(&pane_id, &session_id, rebound_token)
            .unwrap()
    );
    assert!(
        runtime
            .finish_snapshot_request(&pane_id, &session_id, rebound_token, false, true)
            .unwrap(),
        "a binding installed while the old request was in flight gets one coalesced retry"
    );
    assert!(runtime.snapshot_needs_refresh(&pane_id));
}

/// After a pane is closed and recreated using the same ID, the old session’s acknowledgment message cannot be used to continue the ongoing requests of the new session.
///
/// @author kongweiguang
#[test]
fn stale_snapshot_completion_cannot_clear_rebound_session_request() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let persisted = pane(pane_id.clone());
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot(persisted.clone(), tab_id.clone()))
        .expect("valid v3 snapshot");
    let old_session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            old_session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();
    let (_, old_token, _) = runtime
        .begin_snapshot(&pane_id)
        .unwrap()
        .expect("old session request starts");

    runtime.begin_close(&pane_id).unwrap();
    assert!(
        runtime
            .remove_closed_session(&pane_id, &old_session_id)
            .unwrap()
    );
    runtime
        .register_pending_pane(tab_id, persisted)
        .expect("closed pane identity can be restored");
    let new_session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            new_session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .unwrap();
    assert!(runtime.begin_snapshot(&pane_id).unwrap().is_some());

    assert!(
        !runtime
            .finish_snapshot_request(&pane_id, &old_session_id, old_token, false, true)
            .unwrap()
    );
    assert!(runtime.begin_snapshot(&pane_id).unwrap().is_none());
    assert_eq!(
        runtime.pane(&pane_id).unwrap().session_id.as_ref(),
        Some(&new_session_id)
    );
}

/// Only accept successful acknowledgments from generations that have been precisely cleaned. This prevents tests from bypassing the production owner state machine and directly deleting records.
#[test]
fn orphan_cleanup_owner_is_queryable_and_removed_by_matching_generation() {
    let mut runtime = WorkspaceRuntime::default();
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let size = TerminalSize::new(90, 28, 900, 560).unwrap();

    runtime
        .retain_orphan_cleanup(OrphanCleanupInput {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
            session_id: session_id.clone(),
            target: local_target(),
            size,
            snapshot: None,
            status: SharedString::from("cleanup required"),
            external_lease: None,
            transient: false,
        })
        .expect("orphan cleanup owner is retained");

    let owner = runtime
        .orphan_cleanup(&session_id)
        .expect("owner remains visible to cleanup UI");
    assert_eq!(owner.tab_id, tab_id);
    assert_eq!(owner.pane_id, pane_id);
    assert_eq!(owner.session_id, session_id);
    assert_eq!(owner.size, size);
    assert_eq!(runtime.orphan_cleanup_sessions().count(), 1);
    let generation = runtime
        .begin_orphan_cleanup(&session_id, SharedString::from("closing"))
        .expect("retained owner can enter cleanup");
    assert!(
        runtime
            .finish_orphan_cleanup(&SessionId::new(), generation)
            .is_none()
    );
    assert!(
        runtime
            .finish_orphan_cleanup(&session_id, generation + 1)
            .is_none()
    );
    assert!(
        runtime
            .orphan_cleanup(&session_id)
            .unwrap()
            .cleanup_in_flight
    );
    assert!(
        runtime
            .finish_orphan_cleanup(&session_id, generation)
            .is_some()
    );
    assert!(runtime.orphan_cleanup_sessions().next().is_none());
}

/// If the save operation in the new tab fails, the unique “Ready Owner” information can be transferred to the existing “orphan” instances. This allows for retrying the process, thereby preventing any leaks of data during periods when no Tab sessions are available.
///
/// @author kongweiguang
#[test]
fn ready_single_pane_owner_moves_atomically_to_orphan_cleanup() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let mut runtime =
        WorkspaceRuntime::from_snapshot(&snapshot(pane(pane_id.clone()), tab_id.clone()))
            .expect("valid single-pane workspace snapshot");
    let session_id = SessionId::new();
    runtime
        .install_session(
            &pane_id,
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .expect("ready session owner is installed");

    let moved_session = runtime
        .move_ready_pane_to_orphan_cleanup(
            &pane_id,
            SharedString::from("workspace persistence failed"),
        )
        .expect("failed new tab transfers its resource owner");

    assert_eq!(moved_session, session_id);
    assert!(runtime.pane(&pane_id).is_none());
    assert_eq!(runtime.pane_for_session(&session_id), None);
    assert!(runtime.tab_layout(&tab_id).is_none());
    let owner = runtime
        .orphan_cleanup(&session_id)
        .expect("same session remains owned by cleanup retry state");
    assert_eq!(owner.tab_id, tab_id);
    assert_eq!(owner.pane_id, pane_id);
    assert_eq!(owner.session_id, session_id);
    assert_eq!(owner.status.as_ref(), "workspace persistence failed");
    let generation = runtime
        .begin_orphan_cleanup(&session_id, SharedString::from("closing"))
        .expect("transferred owner can enter existing retry flow");
    assert!(
        runtime
            .finish_orphan_cleanup(&session_id, generation)
            .is_some()
    );
    assert!(runtime.orphan_cleanup(&session_id).is_none());
}

/// In Runtime, only the fully transient layout is marked as a permanent tab, allowing the persistent projection to be folded and mixed with the split pane while maintaining the normal pane.
#[test]
fn mixed_transient_pane_projects_to_persisted_layout_before_cas_request() {
    let persistent_pane = pane(PaneId::new());
    let transient_pane = pane(PaneId::new());
    let tab_id = TabId::new();
    let mut source = snapshot(persistent_pane.clone(), tab_id.clone());
    source.terminal_panes.push(transient_pane.clone());
    let layout = TerminalLayoutNode::pane(persistent_pane.id.clone())
        .split_pane(
            &persistent_pane.id,
            transient_pane.id.clone(),
            SplitDirection::Horizontal,
            "split-test",
            false,
        )
        .expect("split keeps both pane identities");
    let Some(WorkspaceSessionTab::Terminal {
        layout: tab_layout, ..
    }) = source.terminal_tabs.first_mut()
    else {
        panic!("test snapshot has one terminal tab");
    };
    *tab_layout = layout;

    let mut runtime = WorkspaceRuntime::from_snapshot(&source).expect("valid mixed layout");
    runtime
        .set_resource_owner(&transient_pane.id, None, true)
        .expect("runtime tracks transient pane");
    let (transient_tabs, transient_panes) = runtime.transient_ids();
    assert!(
        transient_tabs.is_empty(),
        "mixed tab must not be dropped whole"
    );
    assert_eq!(transient_panes, [transient_pane.id.clone()].into());

    let mut controller = WorkspaceController::from_missing().expect("empty v3 baseline");
    controller
        .synchronize_snapshot(source.clone())
        .expect("complete runtime view is valid");
    let persisted = without_transient_resources(&source, &transient_tabs, &transient_panes)
        .expect("projection retains safe pane");
    let request = controller
        .begin_save_projected(persisted.clone())
        .expect("projected CAS can begin")
        .expect("persistent pane differs from empty baseline");

    assert_eq!(request.source_snapshot, source);
    assert_eq!(request.desired_snapshot, persisted);
    assert_eq!(request.desired_snapshot.terminal_panes.len(), 1);
    assert_eq!(
        request.desired_snapshot.terminal_panes[0].id,
        persistent_pane.id
    );
    assert_eq!(request.desired_snapshot.terminal_tabs.len(), 1);
    assert_eq!(
        request.desired_snapshot.terminal_tabs[0]
            .terminal_layout()
            .expect("terminal tab retains a layout")
            .pane_ids(),
        vec![persistent_pane.id]
    );
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Saving { .. }
    ));
}

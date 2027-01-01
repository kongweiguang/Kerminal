//! After reconnecting with the same SessionId, the directory and output subscriptions' Root will regression; all services and terminal engines are isolated in memory.
//!
//! @author kongweiguang

/// To close the failed tag, a "retain tag" option is provided: only the controller/entry gate is
/// released, while the session and layout are retained. Saving this configuration will restore its
/// functionality, allowing users to close it again later without failure.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_tab_close_can_keep_session_and_reclose_later(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, root, sessions, _, visual) = fixture(app);
    settle(&runtime, visual);
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    let live = LiveSession::new(target.clone());
    let session_id = live.info.session_id.clone();
    *sessions.live.lock().unwrap() = Some(live);
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    let tab_id = visual.update(|_, app| {
        root.update(app, |root, _| {
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .first()
                .map(|tab| tab.id().clone())
        })
    });
    let tab_id = tab_id.expect("opened terminal tab");
    // By default, the close service returns an error, simulating a situation where the session cannot be reclaimed continuously.
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(&WorkspaceTabEvent::Close(tab_id.clone()), window, cx);
        });
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        let root = root.read(app);
        assert!(
            matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation(),
                Some(WorkspaceResourceOperation::CloseTab { tab_id: pending, .. })
                    if pending == tab_id
            ),
            "tab close failure must remain retryable"
        );
        let pane = root
            .workspace_runtime
            .pane(&pane_id)
            .expect("session retained");
        assert_eq!(pane.phase, RuntimePanePhase::CloseFailed);
        assert_eq!(pane.session_id.as_ref(), Some(&session_id));
        window.draw(app).clear(app);
        for selector in [
            format!("workspace-pane-retry-close-{}", pane_id.as_str()),
            format!("workspace-pane-keep-{}", pane_id.as_str()),
        ] {
            let id: gpui_kit::ElementId = selector.into();
            assert!(
                gpui_kit::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| node.visible() && node.path().contains(&id)),
                "close failure placeholder must expose {id:?}"
            );
        }
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::KeepTab {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                },
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none()
            );
            assert!(root.workspace_resource_operations.is_empty());
            let pane = root
                .workspace_runtime
                .pane(&pane_id)
                .expect("kept pane remains");
            assert_eq!(pane.phase, RuntimePanePhase::Ready);
            assert_eq!(pane.session_id.as_ref(), Some(&session_id));
            assert!(
                root.workspace_controller
                    .as_mut()
                    .unwrap()
                    .begin_save()
                    .is_ok(),
                "keep must release the workspace save gate"
            );
            cx.notify();
        });
    });
    // After subscription and input, it cannot be disabled. Try to remove it in advance: The same
    // fake session still needs to continue driving the lifecycle generation updates and generating
    // snapshots. Otherwise, the interface will show that the terminal is alive, but the content
    // will never be refreshed again.
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(
                root.session_watch_cancellations.contains_key(&session_id),
                "kept terminal must retain its session watch"
            );
            assert!(
                root.pane_input_handlers.contains_key(&session_id),
                "kept terminal must retain its input handler"
            );
        });
    });
    {
        let mut fixture = sessions.live.lock().unwrap();
        let live = fixture.as_mut().expect("live session retained");
        live.generation += 1;
        live.engine = TerminalEngine::new(
            session_id.clone(),
            live.info.size,
            TerminalLimits::default(),
        )
        .unwrap();
        live.changes
            .send(SessionChange {
                revision: 1,
                kind: SessionChangeKind::Lifecycle,
            })
            .unwrap();
    }
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert_eq!(
                root.terminal_view_bindings
                    .get(&session_id)
                    .expect("kept binding")
                    .session_generation,
                2,
                "kept session must still observe lifecycle changes"
            );
        });
    });
    {
        let mut fixture = sessions.live.lock().unwrap();
        let live = fixture.as_mut().expect("live session retained");
        live.engine
            .process_output(b"\x1b]7;file:///kept-output\x07");
        live.changes
            .send(SessionChange {
                revision: 2,
                kind: SessionChangeKind::Output,
            })
            .unwrap();
    }
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert_eq!(
                root.workspace_runtime
                    .pane(&pane_id)
                    .expect("kept pane")
                    .current_working_directory
                    .as_deref(),
                Some("/kept-output"),
                "kept session output must refresh the pane snapshot"
            );
        });
    });
    sessions.close_succeeds.store(true, Ordering::Relaxed);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(&WorkspaceTabEvent::Close(tab_id.clone()), window, cx);
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        assert!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .is_empty(),
            "kept terminal can still be closed normally"
        );
        assert!(root.workspace_runtime.pane(&pane_id).is_none());
    });
    assert!(
        sessions
            .closed
            .lock()
            .unwrap()
            .iter()
            .all(|closed| closed == &session_id),
        "no other session may be closed"
    );
    assert!(!sessions.closed.lock().unwrap().is_empty());
}

/// Two-pane terminal layout: The second pane contains a memory session that can be closed, while
/// the first pane only occupies part of the layout. If the closure fails, the regression process
/// shares this layout to avoid duplicating the controller and running state projections.
fn two_pane_terminal_with_live_second(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    runtime: &Runtime,
    sessions: &Arc<CapturingSessions>,
) -> (TabId, PaneId, PaneId, SessionId) {
    settle(runtime, visual);
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    let live = LiveSession::new(target.clone());
    let session_id = live.info.session_id.clone();
    *sessions.live.lock().unwrap() = Some(live);
    let pane_b = open_live_terminal(root, visual, target);
    settle(runtime, visual);
    let (tab_id, pane_a) = visual.update(|_, app| {
        root.update(app, |root, cx| {
            let controller = root.workspace_controller.as_mut().unwrap();
            let mut snapshot = controller.snapshot().clone();
            let tab_id = snapshot
                .terminal_tabs
                .first()
                .map(|tab| tab.id().clone())
                .expect("terminal tab");
            let pane_b_persisted = snapshot
                .terminal_panes
                .iter()
                .find(|pane| pane.id == pane_b)
                .cloned()
                .expect("persisted pane");
            let mut pane_a_persisted = pane_b_persisted.clone();
            pane_a_persisted.id = PaneId::new();
            pane_a_persisted.title = "second".to_owned();
            let pane_a = pane_a_persisted.id.clone();
            snapshot.terminal_panes.push(pane_a_persisted);
            let layout = kerminal_core::model::workspace::TerminalLayoutNode::Split {
                id: "tab-close-retry-split".to_owned(),
                direction: SplitDirection::Horizontal,
                children: vec![
                    kerminal_core::model::workspace::TerminalLayoutNode::Pane {
                        pane_id: pane_b.clone(),
                    },
                    kerminal_core::model::workspace::TerminalLayoutNode::Pane {
                        pane_id: pane_a.clone(),
                    },
                ],
                sizes: None,
            };
            for tab in &mut snapshot.terminal_tabs {
                if tab.id() == &tab_id
                    && let WorkspaceSessionTab::Terminal {
                        layout: tab_layout, ..
                    } = tab
                {
                    *tab_layout = layout.clone();
                }
            }
            controller.synchronize_snapshot(snapshot).unwrap();
            root.workspace_runtime
                .register_pending_pane(
                    tab_id.clone(),
                    controller
                        .snapshot()
                        .terminal_panes
                        .iter()
                        .find(|pane| pane.id == pane_a)
                        .cloned()
                        .unwrap(),
                )
                .unwrap();
            // The remaining pane only serves as a placeholder for the layout. RestoreFailed causes
            // the replay to end, and the empty pane is used for cleanup, avoiding the need to
            // simulate the actual admission process during testing.
            root.workspace_runtime.mark_restore_failed(&pane_a).unwrap();
            root.workspace_runtime
                .register_tab_layout(tab_id.clone(), layout);
            root.refresh_workspace_views(cx);
            (tab_id, pane_a)
        })
    });
    (tab_id, pane_a, pane_b, session_id)
}

/// When there are already failed ClosePanes in multiple panes, the tab will only attempt to close
/// those panes again, while retaining the previous tab intentions. If successful, the remaining
/// panes will be closed according to the previous actions. If there are still failures, the
/// previous intentions will be retained, allowing for further attempts.
///
/// @author kongweiguang
#[gpui_kit::test]
fn tab_close_retries_failed_pane_and_replays_remaining_panes(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, pane_a, pane_b, session_id) =
        two_pane_terminal_with_live_second(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Close(pane_b.clone()),
                },
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        assert!(
            matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation(),
                Some(WorkspaceResourceOperation::ClosePane { pane_id, .. }) if pane_id == pane_b
            ),
            "pane close must fail as a retryable ClosePane"
        );
        assert_eq!(
            root.workspace_runtime.pane(&pane_b).unwrap().phase,
            RuntimePanePhase::CloseFailed
        );
    });
    // First attempt to close the tab failed again: The tab must remain attached to the same pane entry.
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(&WorkspaceTabEvent::Close(tab_id.clone()), window, cx);
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        assert!(
            matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation(),
                Some(WorkspaceResourceOperation::ClosePane { pane_id, .. }) if pane_id == pane_b
            ),
            "repeated failure keeps the same ClosePane retry"
        );
        assert!(
            root.workspace_resource_operations.contains_key(&pane_b),
            "failed retry keeps the entry that owns the Tab intent"
        );
        assert_eq!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .len(),
            1,
            "no pane or tab may be removed before the close succeeds"
        );
    });
    sessions.close_succeeds.store(true, Ordering::Relaxed);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(&WorkspaceTabEvent::Close(tab_id.clone()), window, cx);
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        assert!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .is_empty(),
            "successful pane retry must replay the tab close for the remaining pane; pending={:?}; entries={:?}; status={:?}",
            root.workspace_controller
                .as_ref()
                .unwrap()
                .pending_resource_operation(),
            root.workspace_resource_operations.keys().collect::<Vec<_>>(),
            root.status
        );
        assert!(root.workspace_runtime.pane(&pane_b).is_none());
        assert!(root.workspace_runtime.pane(&pane_a).is_none());
        assert!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .pending_resource_operation()
                .is_none()
        );
    });
    assert!(
        sessions
            .closed
            .lock()
            .unwrap()
            .iter()
            .all(|closed| closed == &session_id),
        "no other session may be closed"
    );
    assert!(!sessions.closed.lock().unwrap().is_empty());
}

/// The "reserved terminal" feature of the ClosePane function only releases the closed gate. It
/// retains the same session with another pane. The saved state can be restored, and it can be
/// closed again later.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_pane_close_can_keep_terminal(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, pane_a, pane_b, session_id) =
        two_pane_terminal_with_live_second(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Close(pane_b.clone()),
                },
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        assert!(matches!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .retry_pending_resource_operation(),
            Some(WorkspaceResourceOperation::ClosePane { pane_id, .. }) if pane_id == pane_b
        ));
        assert_eq!(
            root.workspace_runtime.pane(&pane_b).unwrap().phase,
            RuntimePanePhase::CloseFailed
        );
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::KeepPane {
                    tab_id: tab_id.clone(),
                    pane_id: pane_b.clone(),
                },
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none()
            );
            assert!(root.workspace_resource_operations.is_empty());
            let pane = root.workspace_runtime.pane(&pane_b).expect("kept pane");
            assert_eq!(pane.phase, RuntimePanePhase::Ready);
            assert_eq!(pane.session_id.as_ref(), Some(&session_id));
            assert!(root.workspace_runtime.pane(&pane_a).is_some());
            assert!(
                root.workspace_controller
                    .as_mut()
                    .unwrap()
                    .begin_save()
                    .is_ok(),
                "keep must release the workspace save gate"
            );
            cx.notify();
        });
    });
    assert!(
        sessions
            .closed
            .lock()
            .unwrap()
            .iter()
            .all(|closed| closed == &session_id),
        "keep must not close the retained session"
    );
}

/// When a failure occurs and the retry has been sent but no reply is received, the placeholder must
/// switch to the waiting state and hide the Retry/Keep options. At this point, attempts to use Keep
/// will be rejected, and the pending reply cannot be discarded, leaving the pane permanently in the
/// Closing state.
///
/// @author kongweiguang
#[gpui_kit::test]
fn retry_in_flight_hides_keep_actions_and_rejects_keep(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, pane_a, pane_b, session_id) =
        two_pane_terminal_with_live_second(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Close(pane_b.clone()),
                },
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation(),
                Some(WorkspaceResourceOperation::ClosePane { pane_id, .. }) if pane_id == pane_b
            ));
        });
    });

    let release = Arc::new(tokio::sync::Notify::new());
    *sessions.close_gate.lock().unwrap() =
        Some((Arc::new(tokio::sync::Notify::new()), Arc::clone(&release)));
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::RetryPane {
                    tab_id: tab_id.clone(),
                    pane_id: pane_b.clone(),
                },
                window,
                cx,
            );
        });
    });
    visual.run_until_parked();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation()
                    .is_none(),
                "in-flight retry must clear the failure marker"
            );
            assert!(matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation(),
                Some(WorkspaceResourceOperation::ClosePane { pane_id, .. }) if pane_id == &pane_b
            ));
            assert_eq!(
                root.workspace_runtime.pane(&pane_b).unwrap().phase,
                RuntimePanePhase::Closing
            );
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::KeepPane {
                    tab_id: tab_id.clone(),
                    pane_id: pane_b.clone(),
                },
                window,
                cx,
            );
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_some(),
                "in-flight keep must not discard the close receipt"
            );
            assert_eq!(
                root.workspace_runtime.pane(&pane_b).unwrap().phase,
                RuntimePanePhase::Closing
            );
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.as_ref().contains("等待资源回执")
                        || status.as_ref().contains("waiting for")),
                "rejected keep must explain the in-flight close, status={:?}",
                root.status
            );
        });
        window.draw(app).clear(app);
        for selector in [
            format!("workspace-pane-retry-close-{}", pane_b.as_str()),
            format!("workspace-pane-keep-{}", pane_b.as_str()),
        ] {
            let id: gpui_kit::ElementId = selector.into();
            assert!(
                !gpui_kit::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| node.visible() && node.path().contains(&id)),
                "in-flight retry must hide {id:?}"
            );
        }
    });

    sessions.close_succeeds.store(true, Ordering::Relaxed);
    release.notify_one();
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none(),
                "successful in-flight retry must clear the pending close"
            );
            assert!(root.workspace_runtime.pane(&pane_b).is_none());
            assert!(root.workspace_runtime.pane(&pane_a).is_some());
        });
    });
    assert!(sessions.closed.lock().unwrap().contains(&session_id));
}

/// When the "retry closing" for the placeholder fails, it is necessary to return to the tab closure
/// retry process. It cannot just display a message indicating that it is still being verified,
/// allowing the button to become an ineffective entry point.
///
/// @author kongweiguang
#[gpui_kit::test]
fn retry_pane_retries_failed_tab_close(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    settle(&runtime, visual);
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    let live = LiveSession::new(target.clone());
    let session_id = live.info.session_id.clone();
    *sessions.live.lock().unwrap() = Some(live);
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    let tab_id = visual.update(|_, app| {
        root.update(app, |root, _| {
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .terminal_tabs
                .first()
                .map(|tab| tab.id().clone())
        })
    });
    let tab_id = tab_id.expect("opened terminal tab");
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(&WorkspaceTabEvent::Close(tab_id.clone()), window, cx);
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation(),
                Some(WorkspaceResourceOperation::CloseTab { tab_id: pending, .. })
                    if pending == tab_id
            ));
        });
    });

    let closes_before = sessions.closed.lock().unwrap().len();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::RetryPane {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                },
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    assert!(
        sessions.closed.lock().unwrap().len() > closes_before,
        "RetryPane on failed CloseTab must dispatch the tab close retry"
    );
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(
                !root
                    .status
                    .as_ref()
                    .is_some_and(|status| status.as_ref().contains("关闭仍待核对")),
                "RetryPane must not stop at a dead-end wait message"
            );
            assert!(matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .retry_pending_resource_operation(),
                Some(WorkspaceResourceOperation::CloseTab { tab_id: pending, .. })
                    if pending == tab_id
            ));
        });
    });
    assert!(sessions.closed.lock().unwrap().contains(&session_id));
}

use super::*;

// Reuse the same memory terminal and Root, and check the number of times the right rail is bound and files are read during layout changes.
#[path = "root_sidebar_context.rs"]
mod sidebar_context;

use std::{collections::BTreeMap, ffi::OsString};

use kerminal_core::model::{
    connections::RemoteShellDialect, sessions::SessionLifecycle, workspace::SplitDirection,
};
use kerminal_core::sessions::{
    SessionChange, SessionChangeKind, TerminalCommandAvailability, TerminalCommandUnavailableReason,
};
use kerminal_terminal::{TerminalEngine, TerminalLimits};

use crate::root::{
    WorkspaceTerminalOpenKind, terminal_open::WorkspaceTerminalOpenRequest,
    workspace_pane_for_terminal_target, workspace_runtime::WorkspaceRuntime,
};
use crate::{
    features::{
        workspace_controller::{WorkspaceResourceOperation, WorkspaceRestoreFailure},
        workspace_panes::WorkspacePaneEvent,
        workspace_tabs::WorkspaceTabEvent,
    },
    root::{
        workspace_close::{WorkspaceDeferredCloseIntent, WorkspaceResourceOperationEntry},
        workspace_render::WorkspaceRenderEvent,
    },
};

/// The test only explicitly enables a single subscribable session; samples with authentication failures use None to maintain the original closed service boundaries.
pub(super) struct LiveSession {
    pub(super) info: SessionInfo,
    pub(super) generation: u64,
    pub(super) engine: TerminalEngine,
    pub(super) changes: tokio::sync::watch::Sender<SessionChange>,
    pub(super) restart_wait_for_cancellation: Option<CancellationToken>,
}

impl LiveSession {
    /// Maintain the session identity unchanged, replace the memory engine, simulate real-time reconnection and a smaller new revision.
    ///
    /// @author kongweiguang
    fn new(target: SessionTarget) -> Self {
        let session_id = SessionId::new();
        let size = TerminalSize::default();
        let (changes, _) = tokio::sync::watch::channel(SessionChange {
            revision: 0,
            kind: SessionChangeKind::Lifecycle,
        });
        Self {
            engine: TerminalEngine::new(session_id.clone(), size, TerminalLimits::default())
                .unwrap(),
            info: SessionInfo {
                session_id,
                target,
                owner: SessionOwner::Ui {
                    tab_id: TabId::new(),
                    pane_id: PaneId::new(),
                },
                size,
                lifecycle: SessionLifecycle::Running,
                exit_status: None,
            },
            generation: 1,
            changes,
            restart_wait_for_cancellation: None,
        }
    }

    /// Only valid owner/generation information is provided; no fake shell prompt or suggested actions are allowed.
    ///
    /// @author kongweiguang
    pub(super) fn command_context(&self) -> TerminalCommandContext {
        TerminalCommandContext {
            session_id: self.info.session_id.clone(),
            owner: self.info.owner.clone(),
            session_generation: self.generation,
            prompt_epoch: 0,
            input_generation: 0,
            shell_dialect: RemoteShellDialect::Posix,
            prompt_ready: false,
            prompt_line_empty: false,
            alternate_screen: false,
            screen_epoch: 0,
            availability: TerminalCommandAvailability::Unavailable(
                TerminalCommandUnavailableReason::ShellIntegrationNotObserved,
            ),
        }
    }
}

/// All recoveries should use the same production-based entry points to avoid manual assembly of the Ready state, thereby preventing bypassing the watcher and the initial frame identity verification.
///
/// @author kongweiguang
fn open_live_terminal(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    target: SessionTarget,
) -> PaneId {
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let (pane, _) = workspace_pane_for_terminal_target(Some(&target), "fixture", None);
            let pane_id = pane.id.clone();
            let tab_id = TabId::new();
            let mut controller = WorkspaceController::from_missing().unwrap();
            let mut workspace = controller.snapshot().clone();
            workspace.active_tab_id = Some(tab_id.clone());
            workspace.focused_pane_id = Some(pane_id.clone());
            workspace.terminal_tabs = vec![WorkspaceSessionTab::Terminal {
                id: tab_id.clone(),
                tab_group_id: None,
                title: "fixture".into(),
                machine_id: pane.machine_id.clone(),
                layout: kerminal_core::model::workspace::TerminalLayoutNode::pane(pane_id.clone()),
            }];
            workspace.terminal_panes = vec![pane];
            controller.synchronize_snapshot(workspace).unwrap();
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(controller.snapshot()).unwrap();
            root.workspace_controller = Some(controller);
            root.workspace_load_pending = false;
            root.center_panel = CenterPanel::Terminal;
            let (generation, cancellation) = root.begin_workspace_restore(&pane_id);
            root.open_workspace_terminal_pane(
                WorkspaceTerminalOpenRequest {
                    tab_id,
                    pane_id: pane_id.clone(),
                    kind: WorkspaceTerminalOpenKind::Direct(target),
                    size: TerminalSize::default(),
                    lease: None,
                    transient: false,
                    generation,
                    cancellation,
                },
                cx,
            )
            .unwrap();
            pane_id
        })
    })
}

/// It is necessary to install the watcher using the actual production path. Only after completing the Lifecycle process can the output be updated, thereby avoiding testing only the conditional expressions.
///
/// @author kongweiguang
#[gpui_kit::test]
fn lifecycle_keeps_subscription_and_later_output_updates_directory(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    settle(&runtime, visual);
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    let mut live = LiveSession::new(target.clone());
    live.engine
        .process_output(b"\x1b]7;file:///old-process\x07");
    let session_id = live.info.session_id.clone();
    *sessions.live.lock().unwrap() = Some(live);
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(root.workspace_runtime.pane_directory_is_current(&pane_id));
            assert_eq!(
                root.workspace_runtime
                    .pane(&pane_id)
                    .unwrap()
                    .current_working_directory
                    .as_deref(),
                Some("/old-process")
            );
        })
    });
    {
        let mut fixture = sessions.live.lock().unwrap();
        let live = fixture.as_mut().unwrap();
        live.generation += 1;
        live.engine = TerminalEngine::new(
            session_id.clone(),
            live.info.size,
            TerminalLimits::default(),
        )
        .unwrap();
        live.changes
            .send(SessionChange {
                revision: 1,
                kind: SessionChangeKind::Lifecycle,
            })
            .unwrap();
    }
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(root.workspace_runtime.pane_directory_is_current(&pane_id));
            assert!(
                root.workspace_runtime
                    .pane(&pane_id)
                    .unwrap()
                    .current_working_directory
                    .is_none()
            );
            assert_eq!(
                root.terminal_view_bindings
                    .get(&session_id)
                    .unwrap()
                    .session_generation,
                2
            );
        })
    });
    {
        let mut fixture = sessions.live.lock().unwrap();
        let live = fixture.as_mut().unwrap();
        live.engine
            .process_output(b"\x1b]7;file:///new-process\x07");
        live.changes
            .send(SessionChange {
                revision: 2,
                kind: SessionChangeKind::Output,
            })
            .unwrap();
    }
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert_eq!(
                root.workspace_runtime
                    .pane(&pane_id)
                    .unwrap()
                    .current_working_directory
                    .as_deref(),
                Some("/new-process")
            );
            root.session_watch_cancellations
                .get(&session_id)
                .unwrap()
                .cancel();
        })
    });
    settle(&runtime, visual);
}

/// If the reconnection fails or the cancel operation is performed, the real Root will be used for
/// settlement and rereading. The gate will be verified to have been restored, and no alternative
/// session will be created secretly. The cancel operation must wait until the mock has entered the
/// port before requesting it, ensuring that the cancel operation covers those in transit rather
/// than those canceled before execution.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_and_cancelled_reconnect_rebind_original_session_directory(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    settle(&runtime, visual);
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    let mut live = LiveSession::new(target.clone());
    live.engine
        .process_output(b"\x1b]7;file:///stable-directory\x07");
    let session_id = live.info.session_id.clone();
    *sessions.live.lock().unwrap() = Some(live);
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);

    for cancel in [false, true] {
        let entered = cancel.then(CancellationToken::new);
        sessions
            .live
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .restart_wait_for_cancellation = entered.clone();
        let (binding, attempt_id) = visual.update(|window, app| {
            root.update(app, |root, cx| {
                assert!(root.workspace_pane_can_split(&pane_id));
                let pane = root.workspace_runtime.pane(&pane_id).unwrap();
                let tab_id = pane.tab_id.clone();
                let binding = root.session_action_projection(&pane_id).unwrap().binding;
                root.reconnect_workspace_pane(
                    tab_id.clone(),
                    pane_id.clone(),
                    binding.clone(),
                    window,
                    cx,
                );
                let action = root.session_action_projection(&pane_id).unwrap();
                assert!(action.busy);
                assert!(!root.workspace_pane_can_split(&pane_id));
                assert!(!root.workspace_runtime.pane_directory_is_current(&pane_id));
                root.handle_workspace_render_event(
                    WorkspaceRenderEvent::Pane {
                        tab_id,
                        event: WorkspacePaneEvent::Split {
                            pane_id: pane_id.clone(),
                            direction: kerminal_core::model::workspace::SplitDirection::Horizontal,
                            before: false,
                        },
                    },
                    window,
                    cx,
                );
                assert!(
                    root.workspace_controller
                        .as_ref()
                        .unwrap()
                        .pending_resource_operation()
                        .is_none()
                );
                (binding, action.attempt_id.unwrap())
            })
        });
        settle(&runtime, visual);
        if let Some(entered) = entered {
            assert!(entered.is_cancelled(), "必须实际进入重连端口后才触发取消");
            visual.update(|_, app| {
                root.update(app, |root, cx| {
                    assert!(root.session_action_projection(&pane_id).unwrap().busy);
                    root.cancel_session_reconnect(pane_id.clone(), binding, attempt_id, cx);
                })
            });
            settle(&runtime, visual);
        }
        visual.update(|_, app| {
            root.update(app, |root, _| {
                let action = root.session_action_projection(&pane_id).unwrap();
                assert!(!action.busy);
                assert!(root.workspace_pane_can_split(&pane_id));
                assert!(root.workspace_runtime.pane_directory_is_current(&pane_id));
                let pane = root.workspace_runtime.pane(&pane_id).unwrap();
                assert_eq!(pane.session_id.as_ref(), Some(&session_id));
                assert_eq!(
                    pane.current_working_directory.as_deref(),
                    Some("/stable-directory")
                );
                assert_eq!(
                    root.terminal_view_bindings
                        .get(&session_id)
                        .unwrap()
                        .session_generation,
                    1
                );
            })
        });
        assert_eq!(sessions.creates.lock().unwrap().len(), 1);
    }
    visual.update(|_, app| {
        root.update(app, |root, _| {
            root.session_watch_cancellations
                .get(&session_id)
                .unwrap()
                .cancel();
        })
    });
    settle(&runtime, visual);
}

/// Install a Ready local pane using the actual path, and return to the stable tab/pane/session
/// identity. The split pane and pre-check regression share this setup to avoid separate simulation
/// of the running state.
fn open_ready_local_pane(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    runtime: &Runtime,
    sessions: &Arc<CapturingSessions>,
) -> (TabId, PaneId, SessionId) {
    settle(runtime, visual);
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("fixture-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    *sessions.live.lock().unwrap() = Some(LiveSession::new(target.clone()));
    let source_pane = open_live_terminal(root, visual, target);
    settle(runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            let pane = root
                .workspace_runtime
                .pane(&source_pane)
                .expect("source pane is ready");
            (
                pane.tab_id.clone(),
                source_pane.clone(),
                pane.session_id
                    .clone()
                    .expect("source pane owns a live session"),
            )
        })
    })
}

/// Install a Ready local pane using the actual path, and then let the Root generate an unadmitted
/// split pane candidate. For subsequent failed/closed tests, only this precise candidate needs to
/// be operated on, without relying on network or user configurations.
fn ready_split_candidate(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    runtime: &Runtime,
    sessions: &Arc<CapturingSessions>,
) -> (TabId, PaneId, WorkspaceResourceOperation) {
    let (tab_id, source_pane, _) = open_ready_local_pane(root, visual, runtime, sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::Split {
                        pane_id: source_pane.clone(),
                        direction: SplitDirection::Vertical,
                        before: false,
                    },
                },
                window,
                cx,
            );
            let operation = root
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.pending_resource_operation())
                .cloned()
                .expect("split must produce a CreatePane candidate");
            (tab_id, source_pane, operation)
        })
    })
}

/// Cleanup of empty candidates that have been marked as failed will no longer be performed; it must
/// be completed immediately to release the resource slot, rather than allowing deferred closes to
/// wait indefinitely. The original pane and other resources remain unchanged.
///
/// @author kongweiguang
#[gpui_kit::test]
fn completed_split_failure_closes_without_waiting_for_receipt(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, source_pane, operation) =
        ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.workspace_controller
                .as_mut()
                .expect("workspace controller")
                .complete_resource_operation(
                    operation_id,
                    Err(WorkspaceRestoreFailure::ResourceFailure),
                )
                .unwrap();
            root.workspace_runtime
                .mark_restore_failed(&candidate)
                .unwrap();
            root.workspace_resource_operations
                .get_mut(&candidate)
                .expect("split resource entry")
                .try_admit_split_measurement(operation_id, 1);
            assert!(root.defer_workspace_split_close_intent(
                WorkspaceDeferredCloseIntent::Pane {
                    tab_id: tab_id.clone(),
                    pane_id: candidate.clone(),
                },
                true,
                None,
                None,
                window,
                cx,
            ));
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none()
            );
            assert!(root.workspace_runtime.pane(&candidate).is_none());
            assert!(!root.workspace_resource_operations.contains_key(&candidate));
            assert!(root.workspace_runtime.pane(&source_pane).is_some());
        });
    });
}

/// Right-clicking "Select Another SplitPane Target" should first discard any failed candidates
/// without resources, just like left-clicking on a split pane. Otherwise, the remaining failed
/// items will continue to block new split pane entries.
///
/// @author kongweiguang
#[gpui_kit::test]
fn choose_split_target_discards_unresourced_failed_candidate(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, source_pane, operation) =
        ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.workspace_controller
                .as_mut()
                .expect("workspace controller")
                .complete_resource_operation(
                    operation_id,
                    Err(WorkspaceRestoreFailure::ResourceFailure),
                )
                .unwrap();
            root.workspace_runtime
                .mark_restore_failed(&candidate)
                .unwrap();
            assert!(root.workspace_runtime.has_no_session_or_orphan(&candidate));

            root.handle_workspace_render_event(
                WorkspaceRenderEvent::Pane {
                    tab_id: tab_id.clone(),
                    event: WorkspacePaneEvent::ChooseSplitTarget {
                        pane_id: source_pane.clone(),
                        direction: SplitDirection::Vertical,
                        before: false,
                    },
                },
                window,
                cx,
            );

            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none(),
                "right-click split must discard the unresourced failed candidate"
            );
            assert!(root.workspace_runtime.pane(&candidate).is_none());
            assert!(!root.workspace_resource_operations.contains_key(&candidate));
            assert!(
                root.split_target_picker.read(cx).is_open(),
                "right-click split target picker must open after cleanup"
            );
        });
    });
}

/// Even those candidates that are still in transit can only wait for the actual confirmation of cleanup to occur. It’s not enough to simply close the resource or candidate based on intentions alone.
///
/// @author kongweiguang
#[gpui_kit::test]
fn in_flight_split_close_still_waits_for_receipt(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, _, operation) = ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.workspace_resource_operations
                .get_mut(&candidate)
                .expect("split resource entry")
                .try_admit_split_measurement(operation_id, 1);
            assert!(root.defer_workspace_split_close_intent(
                WorkspaceDeferredCloseIntent::Pane {
                    tab_id: tab_id.clone(),
                    pane_id: candidate.clone(),
                },
                true,
                None,
                None,
                window,
                cx,
            ));
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_some()
            );
            assert!(root.workspace_runtime.pane(&candidate).is_some());
        });
    });
}

/// Cleanup failed. It is necessary to write back the “CreatePane” state to “failed”. The candidate can still be retried, and tag switching should not be blocked.
/// @author kongweiguang
#[gpui_kit::test]
fn ready_writeback_failure_stays_retryable_and_activation_is_allowed(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, _, operation) = ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane { pane, .. } = &operation else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.workspace_runtime
                .mark_restore_failed(&candidate)
                .unwrap();
            root.fail_workspace_split_after_ready(
                &tab_id,
                &candidate,
                crate::locale::text("fixture ready failure", "fixture ready failure"),
                cx,
            );
            assert!(
                matches!(
                    root.workspace_controller
                        .as_ref()
                        .unwrap()
                        .retry_pending_resource_operation(),
                    Some(WorkspaceResourceOperation::CreatePane { .. })
                ),
                "Ready 收尾失败必须留下可重试失败项"
            );
            assert!(
                root.handle_workspace_tab_event(
                    &WorkspaceTabEvent::Activate(tab_id.clone()),
                    window,
                    cx,
                ),
                "失败候选不能阻止标签激活"
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .active_tab_id
                    .as_ref(),
                Some(&tab_id)
            );
        });
    });
}

/// When closing a candidate that fails due to retained sessions, it is necessary to use the CloseSession method instead of waiting for a confirmation message to be generated.
/// @author kongweiguang
#[gpui_kit::test]
fn closing_failed_split_with_session_launches_close_session(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, _, operation) = ready_split_candidate(&root, visual, &runtime, &sessions);
    let session_id = SessionId::new();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            let target = SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("fixture-cleanup"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            });
            root.workspace_runtime
                .retain_cleanup_session(
                    &candidate,
                    session_id.clone(),
                    target,
                    TerminalSize::default(),
                    None,
                    "fixture retained session".into(),
                )
                .unwrap();
            root.workspace_controller
                .as_mut()
                .unwrap()
                .fail_pending_create_pane(
                    &tab_id,
                    &candidate,
                    WorkspaceRestoreFailure::ResourceFailure,
                );
            root.workspace_resource_operations
                .get_mut(&candidate)
                .expect("split resource entry")
                .try_admit_split_measurement(operation_id, 1);
            assert!(root.defer_workspace_split_close_intent(
                WorkspaceDeferredCloseIntent::Pane {
                    tab_id: tab_id.clone(),
                    pane_id: candidate.clone(),
                },
                true,
                None,
                None,
                window,
                cx,
            ));
            assert!(
                matches!(
                    root.workspace_controller
                        .as_ref()
                        .unwrap()
                        .pending_resource_operation(),
                    Some(WorkspaceResourceOperation::ClosePane { pane_id, .. })
                        if *pane_id == candidate
                ),
                "失败候选必须替换为 ClosePane，而不是继续等待 CreatePane ACK"
            );
        });
    });
    settle(&runtime, visual);
    assert!(
        sessions.closed.lock().unwrap().contains(&session_id),
        "带 session 的失败候选必须实际启动关闭"
    );
}

/// Candidates that failed the cleanup are replaced by ClosePane and no longer exist in any
/// submitted layouts. If the closure fails again, no visible pending/entry remains. This situation
/// permanently occupies resources for saving, creating new terminals, and exiting the gate. The
/// session must be handed over to the orphan cleanup panel, which will handle the actual retry
/// process.
///
/// @author kongweiguang
#[gpui_kit::test]
fn invisible_failed_close_transfers_session_to_orphan_cleanup(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, source_pane, operation) =
        ready_split_candidate(&root, visual, &runtime, &sessions);
    let session_id = SessionId::new();
    let candidate = visual.update(|window, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            let target = SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("fixture-close-failure"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            });
            root.workspace_runtime
                .retain_cleanup_session(
                    &candidate,
                    session_id.clone(),
                    target,
                    TerminalSize::default(),
                    None,
                    "fixture retained session".into(),
                )
                .unwrap();
            root.workspace_controller
                .as_mut()
                .unwrap()
                .fail_pending_create_pane(
                    &tab_id,
                    &candidate,
                    WorkspaceRestoreFailure::ResourceFailure,
                );
            root.workspace_resource_operations
                .get_mut(&candidate)
                .expect("split resource entry")
                .try_admit_split_measurement(operation_id, 1);
            // Irrelated resource records cannot be easily cleared during this orphaned transfer process.
            root.workspace_resource_operations.insert(
                source_pane.clone(),
                WorkspaceResourceOperationEntry::new("unrelated-operation".into()),
            );
            assert!(root.defer_workspace_split_close_intent(
                WorkspaceDeferredCloseIntent::Pane {
                    tab_id: tab_id.clone(),
                    pane_id: candidate.clone(),
                },
                true,
                None,
                None,
                window,
                cx,
            ));
            assert!(matches!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation(),
                Some(WorkspaceResourceOperation::ClosePane { pane_id, .. })
                    if pane_id == &candidate
            ));
            candidate
        })
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none(),
                "invisible close failure must release the controller pending"
            );
            assert!(
                !root.workspace_resource_operations.contains_key(&candidate),
                "exact split entry and its focus tickets must be discarded"
            );
            assert!(
                root.workspace_resource_operations
                    .contains_key(&source_pane),
                "unrelated resource entries must survive the transfer"
            );
            assert!(
                root.workspace_runtime.pane(&candidate).is_none(),
                "invisible pane must not retain a fake runtime owner"
            );
            let orphan = root
                .workspace_runtime
                .orphan_cleanup(&session_id)
                .expect("failed invisible close must transfer its session to orphan cleanup");
            assert_eq!(orphan.pane_id, candidate);
            assert!(
                orphan.status.as_ref().contains("保留待清理")
                    || orphan.status.as_ref().contains("retained for cleanup"),
                "orphan owner must explain the transfer, status={:?}",
                orphan.status
            );
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.as_ref().contains("保留待清理")
                        || status.as_ref().contains("retained for cleanup")),
                "root must surface the cleanup handoff"
            );
            assert!(
                root.handle_workspace_tab_event(
                    &WorkspaceTabEvent::Activate(tab_id.clone()),
                    window,
                    cx,
                ),
                "transferred close must not lock the remaining tab"
            );
            assert!(
                root.workspace_controller
                    .as_mut()
                    .unwrap()
                    .begin_save()
                    .is_ok(),
                "transferred close must release the save gate"
            );
            assert!(
                root.workspace_runtime.pane(&source_pane).is_some(),
                "visible source pane stays untouched"
            );
        });
    });

    sessions.close_succeeds.store(true, Ordering::Relaxed);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_orphan_cleanup_event(
                crate::root::workspace_orphan_cleanup::WorkspaceOrphanCleanupEvent::Retry(
                    session_id.clone(),
                ),
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(
                root.workspace_runtime.orphan_cleanup(&session_id).is_none(),
                "orphan cleanup retry must retire the transferred session"
            );
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none(),
                "orphan cleanup success must not resurrect the discarded pending"
            );
        });
    });
    assert!(
        sessions.closed.lock().unwrap().contains(&session_id),
        "orphan cleanup retry must close the retained session"
    );
}

/// Candidates for failure due to lack of sessions/orphans are precisely eliminated before any new terminals are created. No other resource records are deleted as a result.
/// @author kongweiguang
#[gpui_kit::test]
fn reserve_new_terminal_discards_failed_empty_split(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (tab_id, source_pane, operation) =
        ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane { pane, .. } = &operation else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.workspace_runtime
                .mark_restore_failed(&candidate)
                .unwrap();
            root.workspace_controller
                .as_mut()
                .unwrap()
                .fail_pending_create_pane(
                    &tab_id,
                    &candidate,
                    WorkspaceRestoreFailure::ResourceFailure,
                );
            root.workspace_resource_operations.insert(
                source_pane.clone(),
                WorkspaceResourceOperationEntry::new("unrelated-operation".into()),
            );
            let (new_pane, _) =
                workspace_pane_for_terminal_target(None, "after-failed-split", None);
            assert!(
                root.reserve_new_workspace_terminal_tab(
                    new_pane,
                    "After failed split".into(),
                    TerminalSize::default(),
                    false,
                    cx,
                )
                .is_ok(),
                "无资源的失败候选不能阻塞新终端"
            );
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none()
            );
            assert!(root.workspace_runtime.pane(&candidate).is_none());
            assert!(!root.workspace_resource_operations.contains_key(&candidate));
            assert_eq!(
                root.workspace_resource_operations
                    .get(&source_pane)
                    .expect("unrelated entry remains")
                    .operation_id(),
                "unrelated-operation"
            );
        });
    });
}

/// The admission of failed candidates will still be accurately cleared, and it will not affect the ownership of other resources.
///
/// @author kongweiguang
#[gpui_kit::test]
fn split_admission_failure_discards_exact_pending_and_empty_candidate(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (_, _, operation) = ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.fail_workspace_split_admission(
                operation_id,
                &candidate,
                "fixture admission failure".into(),
                cx,
            );
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none()
            );
            assert!(root.workspace_runtime.pane(&candidate).is_none());
            assert!(!root.workspace_resource_operations.contains_key(&candidate));
            let (new_pane, _) =
                workspace_pane_for_terminal_target(None, "after-admission-failure", None);
            assert!(
                root.reserve_new_workspace_terminal_tab(
                    new_pane,
                    "After failure".into(),
                    TerminalSize::default(),
                    false,
                    cx,
                )
                .is_ok()
            );
        });
    });
}

/// If a failed candidate is still under the control of another resource, the admission failure will
/// only discard the pending state. It is not possible to delete other people's panes or operation
/// records.
///
/// @author kongweiguang
#[gpui_kit::test]
fn split_admission_failure_preserves_other_resource_owner(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    let (_, _, operation) = ready_split_candidate(&root, visual, &runtime, &sessions);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id, pane, ..
            } = &operation
            else {
                panic!("split must create a pane");
            };
            let candidate = pane.id.clone();
            root.workspace_resource_operations.insert(
                candidate.clone(),
                WorkspaceResourceOperationEntry::new("other-operation".into()),
            );
            root.fail_workspace_split_admission(
                operation_id,
                &candidate,
                "fixture admission failure".into(),
                cx,
            );
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .pending_resource_operation()
                    .is_none()
            );
            assert!(root.workspace_runtime.pane(&candidate).is_some());
            assert_eq!(
                root.workspace_resource_operations
                    .get(&candidate)
                    .expect("other owner remains")
                    .operation_id(),
                "other-operation"
            );
        });
    });
}

/// After the batch split pane termination, the cleanup re-insertion still requires registering the
/// orphan owner. Only when the summary is not overwritten by the general cleanup message, and both
/// attempts fail, will the "Closed and Not Submitted" status be added to the summary.
///
/// @author kongweiguang
#[gpui_kit::test]
fn aborted_split_batch_still_retains_orphan_cleanup_owner(app: &mut TestAppContext) {
    let (_runtime, root, _sessions, _, visual) = fixture(app);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let target = SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("fixture-cleanup-owner"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            });
            let batch = SharedString::from("split batch summary");
            root.split_batch_abort_status = Some(batch.clone());
            root.status = Some(batch.clone());

            // If there is no target pane in the runtime, the retain_cleanup_session operation will fail; the orphan operation must succeed as a fallback.
            let orphan_pane = PaneId::new();
            root.retain_failed_terminal_open_cleanup(
                crate::root::terminal_open::FailedOpenCleanup {
                    tab_id: TabId::new(),
                    pane_id: orphan_pane.clone(),
                    session_id: SessionId::new(),
                    target: target.clone(),
                    size: TerminalSize::default(),
                    snapshot: None,
                    status: "fixture cleanup".into(),
                    external_lease: None,
                    transient: false,
                },
                true,
                cx,
            );
            assert!(
                root.workspace_runtime
                    .orphan_cleanup_for_pane(&orphan_pane)
                    .next()
                    .is_some(),
                "aborted batch must still register an orphan cleanup owner"
            );
            assert_eq!(root.status.as_ref(), Some(&batch));
            assert_eq!(root.split_batch_abort_status.as_ref(), Some(&batch));

            // Pre-occupying the same session also fails to make the fallback work; critical failures must be included in the summary instead of being ignored.
            let duplicate_session = SessionId::new();
            root.workspace_runtime
                .retain_orphan_cleanup(crate::root::workspace_runtime::OrphanCleanupInput {
                    tab_id: TabId::new(),
                    pane_id: PaneId::new(),
                    session_id: duplicate_session.clone(),
                    target: target.clone(),
                    size: TerminalSize::default(),
                    snapshot: None,
                    status: "existing owner".into(),
                    external_lease: None,
                    transient: false,
                })
                .unwrap();
            root.retain_failed_terminal_open_cleanup(
                crate::root::terminal_open::FailedOpenCleanup {
                    tab_id: TabId::new(),
                    pane_id: PaneId::new(),
                    session_id: duplicate_session,
                    target,
                    size: TerminalSize::default(),
                    snapshot: None,
                    status: "fixture duplicate".into(),
                    external_lease: None,
                    transient: false,
                },
                true,
                cx,
            );
            let status = root
                .status
                .as_ref()
                .expect("critical cleanup failure must stay visible");
            assert!(status.as_ref().starts_with(batch.as_ref()));
            assert!(
                status.as_ref().contains("清理 owner 无法登记")
                    || status
                        .as_ref()
                        .contains("cleanup owner could not be retained"),
                "status must surface the unregistered cleanup owner: {status:?}"
            );
            assert_eq!(
                root.split_batch_abort_status.as_ref(),
                Some(status),
                "batch summary record must include the critical failure"
            );
        });
    });
}

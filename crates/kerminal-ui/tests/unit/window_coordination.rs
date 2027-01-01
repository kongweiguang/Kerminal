//! The window transfer must retain the original workspace and the actual session identity, without borrowing the path to close successfully.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsString,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use gpui_kit::AppContext as _;
use kerminal_application::{
    AppResult,
    sessions::{SessionChange, SessionChangeKind, SessionSubscription, UiSessionBinding},
    workspace::{
        WorkspaceSessionDocument, WorkspaceSessionExpectedRevision, WorkspaceSessionLoad,
        WorkspaceSessionRepository, WorkspaceSessionRevision, WorkspaceSessionService,
    },
};
use tokio_util::sync::CancellationToken;

use kerminal_application::workspace::{
    WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePaneMode, WorkspaceSessionPane,
    WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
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

use crate::keybindings::{
    CompiledKeybindings, KeybindingAction, KeybindingContext, KeybindingDiagnosticKind,
    KeybindingPlatform,
};
use gpui_kit::{KeyContext, Keystroke, TestAppContext};
use kerminal_application::preferences::SettingsSnapshot;

use super::{
    RootView, RootViewEvent,
    quit::QuitIntent,
    window_coordination::{
        DetachedTabTransfer, WindowCoordinator, WindowRole, secondary_plugin_target_blocked,
    },
    workspace_runtime::WorkspaceRuntime,
};
use crate::features::workspace_controller::WorkspaceController;

/// Create a pane for explicit targets, to avoid tests relying on the default shell or local configurations.
///
/// @author kongweiguang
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

/// The same tag contains two split panes, ensuring that the layout and ownership of all sessions are tested and verified.
///
/// @author kongweiguang
fn split_workspace() -> (WorkspaceSessionSnapshot, TabId, Vec<PaneId>) {
    let tab_id = TabId::new();
    let panes = vec![PaneId::new(), PaneId::new()];
    let layout = TerminalLayoutNode::pane(panes[0].clone())
        .split_pane(
            &panes[0],
            panes[1].clone(),
            SplitDirection::Horizontal,
            "split",
            false,
        )
        .expect("split fixture");
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(panes[1].clone()),
        selected_machine_id: Some("local".to_owned()),
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: "shell".to_owned(),
            machine_id: "local".to_owned(),
            layout,
        }],
        terminal_panes: panes.iter().cloned().map(pane).collect(),
        tab_groups: BTreeMap::new(),
    };
    (snapshot, tab_id, panes)
}

/// The execution target is only used for stability purposes. Testing will not initiate child processes or access the actual workspace.
///
/// @author kongweiguang
fn local_target() -> SessionTarget {
    SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("test-shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    })
}

/// Use the real snapshot structure to verify that the old generation has failed, without relying on graphical windows or external terminal services.
///
/// @author kongweiguang
fn frame(session_id: SessionId, size: TerminalSize) -> RenderSnapshot {
    RenderSnapshot {
        session_id,
        revision: 1,
        size,
        scrollback_offset: 0,
        scroll_origin: 0,
        grid_epoch: 0,
        history_size: 0,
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

/// The recipient takes over all the original SessionId and layout; the original window is no longer mapped, and late snapshots cannot overwrite the new owner.
///
/// @author kongweiguang
#[test]
fn detached_split_transfers_runtime_and_rejects_old_snapshot_receipts() {
    let (snapshot, tab_id, panes) = split_workspace();
    let mut source = WorkspaceController::from_missing().expect("source controller");
    source
        .synchronize_snapshot(snapshot.clone())
        .expect("source snapshot");
    let mut source_runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("source runtime");
    let sessions = [SessionId::new(), SessionId::new()];
    let size = TerminalSize::default();
    for (pane_id, session_id) in panes.iter().zip(&sessions) {
        source_runtime
            .install_session(pane_id, session_id.clone(), local_target(), size)
            .expect("session binding");
        source_runtime
            .accept_initial_snapshot(pane_id, session_id, frame(session_id.clone(), size))
            .expect("initial frame");
    }
    let (_, old_token, _) = source_runtime
        .begin_snapshot(&panes[0])
        .expect("snapshot request")
        .expect("request admitted");
    let detached = source
        .detach_terminal_tab(&tab_id)
        .expect("detach metadata");
    let runtime = source_runtime
        .detach_terminal_tab(&tab_id)
        .expect("detach runtime");
    assert!(source.snapshot().terminal_tabs.is_empty());
    assert!(
        source
            .begin_save()
            .expect("pending transfer blocks save")
            .is_none()
    );
    assert!(source.has_unsaved_or_pending_work());
    assert!(source_runtime.session_for_pane(&panes[0]).is_none());

    let mut target = WorkspaceController::from_memory().expect("memory controller");
    let mut target_runtime = WorkspaceRuntime::default();
    target
        .insert_detached_terminal_tab(&detached, false)
        .expect("insert metadata");
    assert!(target_runtime.insert_detached_terminal_tab(runtime).is_ok());
    assert_eq!(
        target.snapshot().terminal_tabs[0],
        snapshot.terminal_tabs[0]
    );
    assert_eq!(target.snapshot().focused_pane_id, Some(panes[1].clone()));
    for (pane_id, session_id) in panes.iter().zip(&sessions) {
        assert_eq!(target_runtime.session_for_pane(pane_id), Some(session_id));
        assert_eq!(target_runtime.pane_for_session(session_id), Some(pane_id));
    }
    assert!(
        !target_runtime
            .accept_snapshot(
                &panes[0],
                &sessions[0],
                old_token,
                frame(sessions[0].clone(), size)
            )
            .expect("old receipt rejected")
    );
    assert!(target.begin_save().expect("memory save gate").is_none());
    assert!(source.finish_terminal_tab_transfer());
}

/// GPUI broadcasts will clone events; all clones must compete for the same slot to avoid having two session owners.
///
/// @author kongweiguang
#[test]
fn cloned_transfer_handles_share_one_resource_owner() {
    let (snapshot, tab_id, _) = split_workspace();
    let mut source = WorkspaceController::from_memory().expect("source controller");
    source
        .synchronize_snapshot(snapshot.clone())
        .expect("source snapshot");
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("source runtime");
    let metadata = source
        .detach_terminal_tab(&tab_id)
        .expect("detach metadata");
    let runtime = runtime
        .detach_terminal_tab(&tab_id)
        .expect("detach runtime");
    let transfer = DetachedTabTransfer::new(metadata, runtime, Vec::new(), Vec::new());
    let second_handle = transfer.clone();
    assert_eq!(transfer.tab_id(), Some(tab_id));
    let payload = transfer.take().expect("first claimant owns payload");
    assert!(second_handle.take().is_none());
    assert!(second_handle.put_back(payload).is_ok());
    assert!(transfer.take().is_some());
    assert!(second_handle.take().is_none());
}

/// Cancel the global exit of the frozen window collection; canceling or returning to the previous state cannot ensure that all sub-windows have been safely closed.
///
/// @author kongweiguang
#[test]
fn global_close_waits_for_each_secondary_and_rejects_late_receipts() {
    let mut coordinator = WindowCoordinator::default();
    let first = coordinator.reserve_secondary().expect("first window");
    let second = coordinator.reserve_secondary().expect("second window");
    let (round, windows) = coordinator.begin_global_close().expect("first close round");
    assert_eq!(windows, vec![first, second]);
    assert!(coordinator.reserve_secondary().is_none());
    assert!(coordinator.secondary_close_ready(round, first));
    assert!(!coordinator.secondary_close_ready(round, first));
    assert!(!coordinator.global_close_ready(round));
    assert!(coordinator.cancel_global_close(round));
    assert!(!coordinator.secondary_close_ready(round, second));
    assert!(!coordinator.global_close_ready(round));
    assert!(coordinator.remove_secondary(first));
    let (next_round, windows) = coordinator
        .begin_global_close()
        .expect("second close round");
    assert_eq!(windows, vec![second]);
    assert!(!coordinator.secondary_close_ready(round, second));
    assert!(!coordinator.cancel_global_close(round));
    assert!(!coordinator.global_close_ready(next_round));
    assert!(coordinator.secondary_close_ready(next_round, second));
    assert!(coordinator.global_close_ready(next_round));
}

/// When a user closes one window while waiting for the first window to become available, that identity immediately becomes invalid. All other windows must be confirmed individually.
///
/// @author kongweiguang
#[test]
fn independently_closed_queued_window_is_skipped() {
    let mut coordinator = WindowCoordinator::default();
    let a = coordinator.reserve_secondary().expect("A");
    let b = coordinator.reserve_secondary().expect("B");
    let c = coordinator.reserve_secondary().expect("C");
    let (round, _) = coordinator.begin_global_close().expect("退出轮次");
    assert_eq!(coordinator.next_secondary_to_close(round), Some(a));
    assert!(!coordinator.secondary_close_ready(round, b));
    assert!(coordinator.remove_secondary(b));
    assert_eq!(coordinator.next_secondary_to_close(round), Some(a));
    assert!(coordinator.secondary_close_ready(round, a));
    assert_eq!(coordinator.next_secondary_to_close(round), Some(c));
    assert!(!coordinator.global_close_ready(round));
    assert!(coordinator.secondary_close_ready(round, c));
    assert!(coordinator.global_close_ready(round));
}

/// Multiple temporary container panes must be created under the same label through controlled transfer. It is not possible to create incomplete layouts one by one.
///
/// @author kongweiguang
#[test]
fn memory_workspace_accepts_complete_transient_split_without_a_save_request() {
    let (mut snapshot, tab_id, panes) = split_workspace();
    let mut source = WorkspaceController::from_memory().expect("source controller");
    source
        .synchronize_snapshot(snapshot.clone())
        .expect("initial workspace");
    for (index, pane) in snapshot.terminal_panes.iter_mut().enumerate() {
        pane.mode = WorkspacePaneMode::Container;
        pane.target = None;
        pane.container_id = Some(format!("temporary-{index}"));
    }
    source
        .synchronize_snapshot(snapshot.clone())
        .expect("existing panes can become transient");
    let detached = source.detach_terminal_tab(&tab_id).expect("detach split");
    let mut target = WorkspaceController::from_memory().expect("target controller");
    target
        .insert_detached_terminal_tab(&detached, false)
        .expect("complete split accepted");
    assert_eq!(target.snapshot().terminal_panes.len(), panes.len());
    assert_eq!(target.snapshot().terminal_tabs, snapshot.terminal_tabs);
    assert!(target.begin_save().expect("memory save gate").is_none());
}

/// The new window and transition actions must be supported by the default settings of each platform, and they should not conflict with any existing scopes.
///
/// @author kongweiguang
#[test]
fn new_window_and_detach_shortcuts_are_unique_and_resolvable() {
    let preferences = SettingsSnapshot::default().keybindings;
    let mut app = KeyContext::new_with_defaults(KeybindingPlatform::current().operating_system());
    app.add(KeybindingContext::App.as_gpui_identifier());
    let mut workspace = KeyContext::default();
    workspace.add(KeybindingContext::Workspace.as_gpui_identifier());
    let mut terminal = KeyContext::default();
    terminal.add(KeybindingContext::Terminal.as_gpui_identifier());
    let contexts = vec![app, workspace, terminal];
    for (platform, new_key, detach_key) in [
        (
            KeybindingPlatform::Windows,
            "ctrl-shift-n",
            "ctrl-alt-shift-d",
        ),
        (
            KeybindingPlatform::Linux,
            "ctrl-shift-n",
            "ctrl-alt-shift-d",
        ),
        (KeybindingPlatform::Mac, "cmd-shift-n", "cmd-alt-shift-d"),
    ] {
        let compiled = CompiledKeybindings::compile(&preferences, platform);
        assert!(!compiled.diagnostics().iter().any(|diagnostic| {
            diagnostic.kind == KeybindingDiagnosticKind::Conflict
                && (diagnostic.action == "workspace.newWindow"
                    || diagnostic.action == "terminal.detachTabToNewWindow"
                    || matches!(
                        diagnostic.conflicts_with.as_deref(),
                        Some("workspace.newWindow" | "terminal.detachTabToNewWindow")
                    ))
        }));
        for (key, expected) in [
            (new_key, KeybindingAction::WorkspaceNewWindow),
            (detach_key, KeybindingAction::TerminalDetachTabToNewWindow),
        ] {
            assert_eq!(
                compiled
                    .resolve(
                        &[Keystroke::parse(key).expect("shortcut")],
                        &contexts,
                        false,
                        false,
                        false
                    )
                    .action,
                Some(expected),
                "{platform:?}: {key}; diagnostics: {:?}",
                compiled.diagnostics()
            );
        }
    }
}

/// When the identity of the recipient conflicts with that of the caller, the payload still belongs to the caller. The source window can return to its original layout, focus, and the same session.
///
/// @author kongweiguang
#[test]
fn failed_target_install_returns_ownership_for_source_rollback() {
    let (snapshot, tab_id, panes) = split_workspace();
    let mut source = WorkspaceController::from_missing().expect("source controller");
    source
        .synchronize_snapshot(snapshot.clone())
        .expect("source snapshot");
    let mut source_runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("source runtime");
    let session_id = SessionId::new();
    source_runtime
        .install_session(
            &panes[0],
            session_id.clone(),
            local_target(),
            TerminalSize::default(),
        )
        .expect("session binding");
    let (_, old_token, _) = source_runtime
        .begin_snapshot(&panes[0])
        .expect("snapshot request")
        .expect("request admitted");
    let detached = source
        .detach_terminal_tab(&tab_id)
        .expect("detach metadata");
    let runtime = source_runtime
        .detach_terminal_tab(&tab_id)
        .expect("detach runtime");
    let mut conflicting_target =
        WorkspaceRuntime::from_snapshot(&snapshot).expect("conflicting target");
    let (_, returned) = match conflicting_target.insert_detached_terminal_tab(runtime) {
        Ok(()) => panic!("duplicate pane must be rejected"),
        Err(returned) => returned,
    };
    source
        .insert_detached_terminal_tab(&detached, true)
        .expect("restore metadata");
    assert!(
        source_runtime
            .insert_detached_terminal_tab(*returned)
            .is_ok()
    );
    assert_eq!(source.snapshot(), &snapshot);
    assert_eq!(
        source_runtime.session_for_pane(&panes[0]),
        Some(&session_id)
    );
    assert!(
        !source_runtime
            .accept_snapshot(
                &panes[0],
                &session_id,
                old_token,
                frame(session_id.clone(), TerminalSize::default())
            )
            .expect("old receipt rejected after rollback")
    );
}

/// The testing storage only counts, any write operation in the secondary window will be exposed as a regression.
#[derive(Default)]
struct CountingWorkspaceRepository {
    loads: AtomicUsize,
    saves: AtomicUsize,
}

#[async_trait]
impl WorkspaceSessionRepository for CountingWorkspaceRepository {
    /// It does not read the actual user's workspace; independent counting can detect unexpected access to persistent paths.
    ///
    /// @author kongweiguang
    async fn load(&self, _: CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(WorkspaceSessionLoad::Missing)
    }

    /// Data is written using memory receipts to avoid any side effects on the actual session.json file.
    ///
    /// @author kongweiguang
    async fn save(
        &self,
        _: CancellationToken,
        _: &WorkspaceSessionDocument,
        _: WorkspaceSessionExpectedRevision,
    ) -> AppResult<WorkspaceSessionRevision> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(WorkspaceSessionRevision::new("window-test"))
    }
}

/// The memory controller for the actual Root is assembled, and all pane identities originate from the same verified snapshot.
///
/// @author kongweiguang
fn install_root_workspace(
    root: &mut RootView,
    snapshot: &WorkspaceSessionSnapshot,
    role: WindowRole,
) {
    let mut controller = WorkspaceController::from_memory().expect("memory controller");
    controller
        .synchronize_snapshot(snapshot.clone())
        .expect("valid workspace");
    root.workspace_runtime = WorkspaceRuntime::from_snapshot(snapshot).expect("valid runtime");
    root.workspace_controller = Some(controller);
    root.window_role = role;
    root.set_window_coordinator(Rc::new(RefCell::new(WindowCoordinator::default())));
}

/// Even if the sub-window receives notifications from the persistence service, it is not allowed to call methods like “load/save” or modify the session.json file of the main window.
///
/// @author kongweiguang
#[gpui_kit::test]
fn secondary_workspace_persistence_never_calls_the_repository(app: &mut TestAppContext) {
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let repository = Arc::new(CountingWorkspaceRepository::default());
    let (snapshot, _, _) = split_workspace();
    let completed = Rc::new(RefCell::new(false));
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Secondary { window_id: 1 });
            root.services.workspace_sessions =
                Some(WorkspaceSessionService::new(repository.clone()));
            let completed = completed.clone();
            root.persist_workspace_snapshot_with_completion(
                move |_, result, _| {
                    *completed.borrow_mut() = matches!(
                        result,
                        super::terminal_open::WorkspaceSnapshotSaveCompletion::NoChanges
                    );
                },
                cx,
            );
        });
    });
    visual.run_until_parked();
    assert!(*completed.borrow());
    assert_eq!(repository.loads.load(Ordering::SeqCst), 0);
    assert_eq!(repository.saves.load(Ordering::SeqCst), 0);
}

/// When creating a window fails, the same SessionId can be restored through the real Root rollback entry, rather than simulating a successful closure.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_window_creation_restores_the_original_live_session(app: &mut TestAppContext) {
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let (snapshot, tab_id, panes) = split_workspace();
    let session_id = SessionId::new();
    let (_sender, receiver) = tokio::sync::watch::channel(SessionChange {
        revision: 0,
        kind: SessionChangeKind::Output,
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            root.workspace_runtime
                .install_session(
                    &panes[0],
                    session_id.clone(),
                    local_target(),
                    TerminalSize::default(),
                )
                .expect("live session");
            let metadata = root
                .workspace_controller
                .as_mut()
                .expect("controller")
                .detach_terminal_tab(&tab_id)
                .expect("detach metadata");
            let runtime = root
                .workspace_runtime
                .detach_terminal_tab(&tab_id)
                .expect("detach runtime");
            let binding = UiSessionBinding {
                session_id: session_id.clone(),
                owner: SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: panes[0].clone(),
                },
                session_generation: 1,
            };
            let transfer = DetachedTabTransfer::new(
                metadata,
                runtime,
                vec![binding],
                vec![(
                    session_id.clone(),
                    SessionSubscription::from_receiver(receiver),
                )],
            );
            root.pending_window_transfer = Some(transfer.clone());
            assert!(root.rollback_window_transfer(&transfer, window, cx));
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("restored controller")
                    .snapshot(),
                &snapshot
            );
            assert_eq!(
                root.workspace_runtime.session_for_pane(&panes[0]),
                Some(&session_id)
            );
            assert!(root.pending_window_transfer.is_none());
            assert!(root.session_watch_cancellations.contains_key(&session_id));
        });
    });
}

/// The Agent focus cannot borrow the Tab key from the current workspace to execute the move shortcut, so as to avoid the target accidentally switching positions.
///
/// @author kongweiguang
#[gpui_kit::test]
fn agent_terminal_focus_cannot_move_workspace_tab(app: &mut TestAppContext) {
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let (snapshot, _, _) = split_workspace();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            root.focused_agent_terminal = true;
            assert!(root.dispatch_keybinding_action(
                KeybindingAction::TerminalDetachTabToNewWindow,
                window,
                cx
            ));
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("Agent"))
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot(),
                &snapshot
            );
            assert!(root.pending_window_transfer.is_none());
        });
    });
}

/// The plugin host cannot access the sub-window where external plugins are disabled. The source tags remain intact before the failure occurs.
///
/// @author kongweiguang
#[gpui_kit::test]
fn plugin_host_target_is_blocked_before_detachment(app: &mut TestAppContext) {
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let (mut snapshot, tab_id, panes) = split_workspace();
    let target = WorkspaceTargetRef::PluginHost {
        host_id: HostId::parse("plugin-host-1").expect("fixture host"),
    };
    snapshot.terminal_panes[0].target = Some(target.clone());
    assert!(secondary_plugin_target_blocked(
        WindowRole::Primary,
        Some(&target)
    ));
    assert!(!secondary_plugin_target_blocked(
        WindowRole::Secondary { window_id: 3 },
        Some(&target)
    ));
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            assert!(!root.request_window_transfer(tab_id.clone(), cx));
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("插件主机"))
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot(),
                &snapshot
            );
            assert!(root.workspace_runtime.pane(&panes[0]).is_some());
        });
    });
}

/// Place the command service components in separate stack frames, to avoid having large Root structures stacked together during Windows debugging processes.
///
/// @author kongweiguang
#[inline(never)]
fn commands_window_fixture(
    app: &mut TestAppContext,
) -> (
    tokio::runtime::Runtime,
    gpui_kit::Entity<RootView>,
    &mut gpui_kit::VisualTestContext,
) {
    crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
        let (commands, _) = crate::root_commands_service::empty_commands_service_with_calls(
            services.sessions.clone(),
        );
        services.with_commands(Arc::new(commands))
    })
}

/// The hidden editor’s drafts cannot be lost when the window is closed; both labeled and unlabeled
/// files must also be protected from being destroyed during window closure. The Root interface
/// combined with the command panel in Windows Debugging mode requires a separate large stack space,
/// to prevent the default testing thread from overflowing prematurely.
///
/// @author kongweiguang
#[test]
fn hidden_snippet_draft_blocks_tab_transfer() {
    std::thread::Builder::new()
        .name("window-snippet-draft-test".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            gpui_kit::run_test(
                1,
                &[],
                0,
                &mut |dispatcher, _seed| {
                    let mut app =
                        TestAppContext::build(dispatcher.clone(), Some("window_snippet_draft"));
                    let _entity_refcounts = app.app.borrow().ref_counts_drop_handle();
                    exercise_hidden_snippet_draft(&mut app);
                    app.run_until_parked();
                    app.update(|cx| {
                        cx.background_executor().forbid_parking();
                        cx.quit();
                    });
                    app.run_until_parked();
                    drop(app);
                    dispatcher.drain_tasks();
                },
                None,
            );
        })
        .expect("draft test thread")
        .join()
        .expect("draft test completed");
}

/// Test using the same real command view to verify that hidden drafts can still be detected by the gate in various workspace configurations.
///
/// @author kongweiguang
fn exercise_hidden_snippet_draft(app: &mut TestAppContext) {
    let (_runtime, root, visual) = commands_window_fixture(app);
    let (snapshot, tab_id, _) = split_workspace();
    let commands = visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            // The fixture was created with the command view already assembled. The target tag is directly bound to the fixture, thereby avoiding the need for redundant construction and the discard of unnecessary drafts.
            root.tab_tool_contents_tab_id = Some(tab_id.clone());
            assert!(root.window_transfer_tool_blocker(&tab_id, cx).is_none());
            let commands = root.commands_view.clone().expect("commands panel");
            commands.update(cx, |view, cx| view.new_snippet(window, cx));
            commands
        })
    });
    visual.run_until_parked();
    visual.update(|window, app| {
        commands.update(app, |view, cx| view.focus_snippet_editor(window, cx))
    });
    visual.simulate_input("unfinished snippet");
    visual.update(|_, app| commands.update(app, |view, cx| view.close_snippet_editor(cx)));
    visual.run_until_parked();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(!commands.read(cx).snippet_editor_open());
            assert!(!root.request_window_transfer(tab_id.clone(), cx));
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("草稿"))
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot(),
                &snapshot
            );

            let mut transfer_snapshot = snapshot.clone();
            transfer_snapshot.terminal_tabs = vec![WorkspaceSessionTab::SftpTransfer {
                id: tab_id.clone(),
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
            }];
            transfer_snapshot.terminal_panes.clear();
            transfer_snapshot.focused_pane_id = None;
            install_root_workspace(
                root,
                &transfer_snapshot,
                WindowRole::Secondary { window_id: 8 },
            );
            root.request_secondary_window_close(Some(7), window, cx);
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("草稿"))
            );
            assert!(root.secondary_close.is_none());

            root.workspace_controller =
                Some(WorkspaceController::from_memory().expect("empty workspace"));
            root.workspace_runtime = WorkspaceRuntime::default();
            root.tab_tool_contents_tab_id = None;
            root.request_secondary_window_close(Some(8), window, cx);
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("草稿"))
            );
            assert!(root.secondary_close.is_none());
        });
    });
}

/// The updates initiated by the secondary window must carry the same download handle. Once either window cancels, the main window will release any unissued updates from the gate.
///
/// @author kongweiguang
#[gpui_kit::test]
fn coordinated_update_retains_identity_and_cancel_releases_guard(app: &mut TestAppContext) {
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&root, move |_, event: &RootViewEvent, _| {
            events.borrow_mut().push(event.clone())
        })
    });
    let update_id = kerminal_application::updates::DownloadedUpdateId::new();
    let intent = QuitIntent::RestartForUpdate {
        version: "0.4.9".to_owned(),
    };
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let mut coordinator = WindowCoordinator::default();
            coordinator.reserve_secondary().expect("secondary window");
            root.set_window_coordinator(Rc::new(RefCell::new(coordinator)));
            assert!(root.request_coordinated_quit(intent.clone(), Some(update_id), cx));
            assert_eq!(
                root.pending_update_install
                    .as_ref()
                    .map(|request| request.update_id),
                Some(update_id)
            );
        });
    });
    assert!(events.borrow().iter().any(|event| matches!(event, RootViewEvent::CoordinateGlobalQuit { intent: QuitIntent::RestartForUpdate { version }, update_id: Some(id) } if version == "0.4.9" && *id == update_id)));
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.cancel_coordinated_quit(&intent, cx);
            assert!(root.pending_update_install.is_none());
        });
    });
}

/// Even after the update fails due to the secondary window transfer, the original download handle should still be used for retrying. It cannot rely on the absence of the status in the main window panel.
///
/// @author kongweiguang
#[gpui_kit::test]
fn delegated_update_failure_retries_the_original_install(app: &mut TestAppContext) {
    use gpui_kit::base::test_support::find;

    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&root, move |_, event: &RootViewEvent, _| {
            events.borrow_mut().push(event.clone())
        })
    });
    let update_id = kerminal_application::updates::DownloadedUpdateId::new();
    let center = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.pending_update_install = Some(super::UpdateInstallRequest {
                update_id,
                version: "0.4.9".to_owned(),
            });
            root.delegated_update_install = true;
            root.host_shutdown_requested = true;
            root.host_lifecycle = super::RootHostLifecycle::StoppedUpdateFailed;
            cx.notify();
        });
        window.refresh();
        window.draw(app).clear(app);
        find(window, &[], &"host-shutdown-retry-update".into())
            .expect("更新失败应显示重试按钮")
            .bounds()
            .center()
    });
    visual.simulate_click(center, Default::default());
    visual.run_until_parked();
    assert!(events.borrow().iter().any(|event| matches!(event, RootViewEvent::RetryInstallReady { update_id: id, version, .. } if *id == update_id && version == "0.4.9")));
}

/// The cancel function only cancels the current closing attempt. The original session is still held by this window, and the main window is notified to terminate the exit process.
///
/// @author kongweiguang
#[gpui_kit::test]
fn secondary_close_cancel_preserves_session_and_cancels_global_round(app: &mut TestAppContext) {
    use gpui_kit::component::WindowExt as _;
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let (snapshot, _, panes) = split_workspace();
    let session_id = SessionId::new();
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&root, move |_, event: &RootViewEvent, _| {
            events.borrow_mut().push(event.clone())
        })
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Secondary { window_id: 9 });
            root.workspace_runtime
                .install_session(
                    &panes[0],
                    session_id.clone(),
                    local_target(),
                    TerminalSize::default(),
                )
                .expect("live session");
            root.request_secondary_window_close(Some(7), window, cx);
            assert!(root.secondary_close.is_some());
        });
        assert!(window.has_active_dialog(app));
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|_, app| {
        let root = root.read(app);
        assert!(root.secondary_close.is_none());
        assert_eq!(
            root.workspace_runtime.session_for_pane(&panes[0]),
            Some(&session_id)
        );
    });
    assert!(events.borrow().iter().any(|event| matches!(
        event,
        RootViewEvent::SecondaryWindowCloseCancelledForRound {
            window_id: 9,
            round_id: 7
        }
    )));
}

/// The split pane group posting column retains the draft even after being hidden or blurred; window transfer must read the original unique status of the tab.
///
/// @author kongweiguang
#[gpui_kit::test]
fn unsent_broadcast_draft_blocks_window_transfer(app: &mut TestAppContext) {
    use crate::features::workspace_broadcast::WorkspaceBroadcastBarEvent;
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let (snapshot, tab_id, _) = split_workspace();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            root.center_panel = super::CenterPanel::Terminal;
            root.reconcile_workspace_broadcast(window, cx);
            root.workspace_broadcast.bar.update(cx, |_, cx| {
                cx.emit(WorkspaceBroadcastBarEvent::DraftChanged {
                    tab_id: tab_id.clone(),
                    draft: "not sent".to_owned(),
                });
            });
        });
    });
    visual.run_until_parked();
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            assert!(root.window_transfer_broadcast_blocked(&tab_id));
            assert!(!root.request_window_transfer(tab_id.clone(), cx));
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("群发草稿"))
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot(),
                &snapshot
            );
        });
    });
}

/// Even if the Agent terminal is not focused, the activity panel remains bound to the original window and cannot be separated from its tab.
///
/// @author kongweiguang
#[gpui_kit::test]
fn running_agent_panel_blocks_its_tab_transfer(app: &mut TestAppContext) {
    use crate::features::agents::test_support::{FixtureAgentService, fixture_agent_view};
    use kerminal_domain::agents::AgentSessionScope;
    let (snapshot, tab_id, _) = split_workspace();
    let mut agent_view = fixture_agent_view();
    agent_view.session.scope = Some(AgentSessionScope::Tab {
        tab_id: tab_id.clone(),
    });
    let agent_id = agent_view.session.agent_session_id.clone();
    let fixture_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    let agents = Arc::new(fixture_runtime.block_on(FixtureAgentService::new(agent_view)));
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |services| {
            services.with_agents(agents)
        });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            root.reconcile_agent_panel_for_tab(window, cx);
            assert!(!root.window_close_unscoped_agent_blocked(cx));
        });
    });
    let mut selected = false;
    for _ in 0..20 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        selected = visual.update(|_, app| {
            root.update(app, |root, cx| {
                root.agents_panel.as_ref().is_some_and(|panel| {
                    panel.update(cx, |panel, cx| {
                        panel.select_existing_agent(agent_id.clone(), cx).is_ok()
                    })
                })
            })
        });
        if selected {
            break;
        }
    }
    assert!(selected, "the fixture Agent must finish loading");
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(root.window_close_agent_blocked(&tab_id, cx));
            assert!(
                root.agents_panel
                    .as_ref()
                    .is_some_and(|panel| { panel.read(cx).window_close_unscoped_blocked() })
            );
            assert!(!root.request_window_transfer(tab_id.clone(), cx));
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("Agent"))
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("controller")
                    .snapshot(),
                &snapshot
            );
            root.window_role = WindowRole::Secondary { window_id: 12 };
            root.request_secondary_window_close(Some(4), window, cx);
            assert!(
                root.status
                    .as_ref()
                    .is_some_and(|status| status.contains("Agent"))
            );
            assert!(root.secondary_close.is_none());
        });
    });
}

/// The folding or unfolding of the left sidebar in the secondary window only affects this window itself. It does not affect the global settings, nor is it broadcast to the main window. Additionally, it will not be overwritten by any subsequent layout changes made to the main window.
///
/// @author kongweiguang
#[gpui_kit::test]
fn secondary_sidebar_toggle_is_window_local_and_isolated_from_primary_layout_updates(
    app: &mut TestAppContext,
) {
    let (_runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&root, move |_, event: &RootViewEvent, _| {
            events.borrow_mut().push(event.clone())
        })
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.window_role = WindowRole::Secondary { window_id: 21 };
            root.settings_snapshot = None;
            root.secondary_workbench_layout_customized = false;
            root.host_sidebar_collapsed = false;

            // The load-in process for setting up inheritance has been completed. Now, we can proceed with saving the baseline.
            let mut initial = SettingsSnapshot::default();
            initial.workbench_layout.host_sidebar_collapsed = true;
            root.apply_settings_snapshot(initial, window, cx);
            assert!(root.host_sidebar_collapsed);

            // The secondary window expands its own sidebar: Only the state of this window is updated. No changes are made to the settings.toml file, and no broadcasts are sent across windows.
            root.set_host_sidebar_collapsed(false, cx);
            assert!(!root.host_sidebar_collapsed);
            assert!(root.secondary_workbench_layout_customized);
            assert!(root.workbench_layout_intent.is_none());
            assert!(
                !root
                    .preferences_panel
                    .read(cx)
                    .has_pending_workbench_layout()
            );

            // When the main window changes its layout and a new snapshot is pushed, only the baseline is updated, without affecting the current sidebar state of the secondary window.
            let mut primary_update = SettingsSnapshot::default();
            primary_update.workbench_layout.host_sidebar_collapsed = true;
            root.apply_settings_snapshot(primary_update.clone(), window, cx);
            assert!(!root.host_sidebar_collapsed);
            assert_eq!(
                root.settings_snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.workbench_layout.host_sidebar_collapsed),
                Some(true)
            );
        });
    });
    visual.run_until_parked();
    assert!(
        !events
            .borrow()
            .iter()
            .any(|event| matches!(event, RootViewEvent::PreferencesCommitted))
    );
}

/// When creating sub-windows, the snapshot of the main window and the global language are retained. This ensures that no error panels/themes appear in the first frame, and the selected non-system languages are not reset to the system default.
///
/// @author kongweiguang
#[gpui_kit::test]
fn secondary_window_seeds_initial_settings_without_clobbering_global_locale(
    app: &mut TestAppContext,
) {
    use kerminal_application::preferences::{InterfaceLanguage, ThemeMode};

    struct LocaleRestoreGuard(String);
    impl Drop for LocaleRestoreGuard {
        fn drop(&mut self) {
            gpui_kit::component::set_locale(&self.0);
        }
    }
    let _restore_locale = LocaleRestoreGuard(gpui_kit::component::locale().to_string());

    let (_runtime, primary, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| {
            services.with_system_locale("zh-CN".to_owned())
        });

    let seeded = visual.update(|window, app| {
        primary.update(app, |root, cx| {
            let mut snapshot = SettingsSnapshot {
                theme_mode: ThemeMode::Light,
                interface_language: InterfaceLanguage::EnUs,
                ..Default::default()
            };
            snapshot.workbench_layout.host_sidebar_collapsed = true;
            root.apply_settings_snapshot(snapshot, window, cx);
            let services = root.services.clone();
            let initial_theme = Some(root.window_theme_mode());
            let initial_settings = root.window_settings_snapshot();
            (services, initial_theme, initial_settings)
        })
    });
    let (services, initial_theme, initial_settings) = seeded;
    assert_eq!(
        crate::locale::current_language(),
        crate::locale::UiLanguage::EnUs
    );

    let secondary = visual.update(|window, app| {
        app.new(|cx| {
            RootView::new_for_window(
                services,
                WindowRole::Secondary { window_id: 22 },
                initial_theme,
                initial_settings,
                window,
                cx,
            )
        })
    });
    assert_eq!(
        crate::locale::current_language(),
        crate::locale::UiLanguage::EnUs,
        "opening a secondary window must not reset global locale back to system_locale"
    );
    visual.update(|_, app| {
        let secondary = secondary.read(app);
        assert!(secondary.host_sidebar_collapsed);
        assert_eq!(secondary.window_theme_mode(), ThemeMode::Light);
        assert!(secondary.settings_snapshot.is_some());
    });
}

/// Before the asynchronous secondary window is created and becomes active, it’s possible to accurately check whether the reserved identity still remains valid. This helps prevent the insertion of invalid windows into the window table after the reservation has been revoked.
///
/// @author kongweiguang
#[test]
fn window_coordinator_tracks_reserved_secondary_membership() {
    let mut coordinator = WindowCoordinator::default();
    let id = coordinator.reserve_secondary().expect("first reservation");
    assert!(coordinator.contains_secondary(id));
    assert!(!coordinator.contains_secondary(id + 1));
    assert!(coordinator.remove_secondary(id));
    assert!(!coordinator.contains_secondary(id));
}

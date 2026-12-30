//! 窗口转移必须保留原工作区和真实会话身份，不借用关闭成功路径。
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

/// 构造显式目标的 pane，避免测试借助默认 shell 或依赖本机配置。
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

/// 同一标签包含两个分屏，确保测试验证整棵布局及全部会话的所有权。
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

/// 运行目标仅作为稳定身份，测试不会启动子进程或访问真实工作区。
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

/// 使用真实快照结构验证旧代次失效，不依赖图形窗口或外部终端服务。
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

/// 接收方接管全部原始 SessionId 和布局；原窗口失去映射，迟到快照不能覆盖新 owner。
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

/// GPUI 广播会克隆事件；所有克隆必须竞争同一个槽位，避免出现两个会话 owner。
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

/// 全局退出冻结窗口集合；取消或旧回执不能冒充所有副窗口已经安全关闭。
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

/// 用户在等待首窗时关闭另一个窗口，该身份立即失效，其余窗口仍须逐个确认。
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

/// 多个临时容器 pane 必须作为同一标签通过受控转移，不能逐个建立不完整布局。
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

/// 新窗口和转移动作必须在各平台默认配置中可解析且不与已有作用域冲突。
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

/// 接收方身份冲突时载荷仍属于调用方，源窗口可恢复原布局、焦点和相同会话。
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

/// 测试仓储只计数，任何副窗口写入都会作为回归暴露。
#[derive(Default)]
struct CountingWorkspaceRepository {
    loads: AtomicUsize,
    saves: AtomicUsize,
}

#[async_trait]
impl WorkspaceSessionRepository for CountingWorkspaceRepository {
    /// 不读取真实用户工作区；独立计数可发现意外进入持久化路径。
    ///
    /// @author kongweiguang
    async fn load(&self, _: CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(WorkspaceSessionLoad::Missing)
    }

    /// 用内存回执记录写入，避免测试对真实 session.json 产生副作用。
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

/// 装配真实 Root 的内存控制器，所有 pane 身份都来自同一个已验证快照。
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

/// 副窗口即使收到持久化服务，也不得调用 load/save 或覆盖主窗口的 session.json。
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

/// 创建窗口失败时通过真实 Root 回滚入口恢复同一 SessionId，而不是模拟关闭成功。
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

/// Agent 焦点不能借用当前工作区的 Tab 执行移动快捷键，避免目标悄悄切换。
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

/// 插件主机不能进入禁用外部插件的副窗口；失败前源标签仍完整保留。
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

/// 将命令服务装配放在独立栈帧，避免 Windows 调试测试同时堆叠大尺寸 Root 构造对象。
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

/// 隐藏编辑器草稿不能随终端转移丢失；文件标签和无标签状态也须阻止窗口关闭。
/// Windows 调试构建的 Root 与命令面板组合需要独立的大栈，避免默认测试线程提前溢出。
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

/// 测试使用同一个真实命令视图，验证隐藏草稿在多种工作区形态下仍可被门禁发现。
///
/// @author kongweiguang
fn exercise_hidden_snippet_draft(app: &mut TestAppContext) {
    let (_runtime, root, visual) = commands_window_fixture(app);
    let (snapshot, tab_id, _) = split_workspace();
    let commands = visual.update(|window, app| {
        root.update(app, |root, cx| {
            install_root_workspace(root, &snapshot, WindowRole::Primary);
            // 夹具创建时已装配命令视图，直接绑定目标标签以避免重复构造和丢弃真实草稿。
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

/// 副窗口发起的更新必须携带相同下载句柄；任一窗口取消后主窗口释放未派发的更新门禁。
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

/// 副窗口转交的更新失败后仍用原下载句柄重试，不能依赖主窗口面板中不存在的状态。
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

/// 副窗口取消只撤销当前关闭轮次，原会话仍由本窗口持有并通知主窗口终止退出。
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

/// 分屏群发栏隐藏或失焦后仍保存草稿；窗口转移必须读取原 Tab 的唯一状态。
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

/// 即使 Agent 终端未聚焦，活动面板仍绑定原窗口，不能拆出其所属 Tab。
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

/// 副窗口折叠或展开左侧栏只作用于本窗口，不写入全局设置或广播给主窗口，也不被主窗口后续布局变更反向覆盖。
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

            // 首次设置加载继承保存基线。
            let mut initial = SettingsSnapshot::default();
            initial.workbench_layout.host_sidebar_collapsed = true;
            root.apply_settings_snapshot(initial, window, cx);
            assert!(root.host_sidebar_collapsed);

            // 副窗口展开自身侧栏：仅更新本窗口状态，不写入 settings.toml，也不触发跨窗广播。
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

            // 主窗口随后变更布局并推送新快照时，只推进基线不覆盖副窗口当前侧栏状态。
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

/// 副窗口构造时沿用主窗口快照与全局语言，既不会在首帧闪现错误侧栏/主题，也不会把已选非系统语言冲回系统默认。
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

/// 异步副窗口建窗落地前可精确查询预留身份是否仍有效，避免已撤销预留继续插入窗口表。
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

//! Root workspace target recovery and persistence boundary testing.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    path::PathBuf,
};

use gpui_kit::SharedString;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    plugins::{
        HostTypeDescriptor, HostTypeId, PluginDescriptor, PluginId, PluginRegistry,
        PluginRegistryBuilder, ToolDescriptor, ToolId,
    },
    workspace::{
        WorkspaceFileAccess, WorkspaceFileSource, WorkspaceLocalMachineScope,
        WorkspaceMachineStatus, WorkspacePaneMode, WorkspaceSessionDocument,
        WorkspaceSessionExpectedRevision, WorkspaceSessionInvalidReason, WorkspaceSessionLoad,
        WorkspaceSessionPane, WorkspaceSessionRevision, WorkspaceSessionSaveOutcome,
        WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
        WorkspaceTargetUnavailableReason, WorkspaceTmuxBinding,
    },
};
use tokio_util::sync::CancellationToken;

use kerminal_domain::{
    connections::RemoteProtocol,
    files::ContainerRuntime,
    identity::{HostId, PaneId, SessionId, TabId},
    operations::{ContainerTarget, TmuxTarget},
    sessions::{
        ContainerSessionTarget, LocalSessionTarget, SerialSessionTarget, SessionInfo,
        SessionLifecycle, SessionOwner, SessionTarget, SshInitialCommand, SshSessionTarget,
        TelnetSessionTarget, TerminalSize,
    },
    workspace::{SplitDirection, TerminalLayoutNode},
};

use crate::{
    features::{
        workspace_controller::{
            WorkspaceController, WorkspaceControllerEffect, WorkspacePersistenceState,
            WorkspaceResourceOperation, WorkspaceRestoreFailure, WorkspaceRestoreItemId,
            WorkspaceRestoreStatus,
        },
        workspace_panes::WorkspacePaneEvent,
        workspace_tabs::{WorkspaceTabEvent, WorkspaceTabKind},
    },
    root::{
        CenterPanel, PendingPaneFocusIntent, PendingTerminalCreationOwner,
        WorkspaceTerminalOpenKind,
        pane_input_runtime::advance_new_workspace_pane_focus_restore_generation,
        rollback_unpublished_terminal_creation_state,
        terminal_open::{
            can_discard_unpublished_transient_local_container_reservation,
            discard_unpublished_transient_local_container_reservation,
            failed_local_container_session_matches, unpublished_transient_local_container_target,
        },
        workspace_pane_for_terminal_target,
        workspace_runtime::{OrphanCleanupInput, RuntimePanePhase, WorkspaceRuntime},
        workspace_sessions::{
            StartupWorkspaceFocusGate, container_exec_command, container_restore_gate,
            ensure_workspace_protocol_enabled, frozen_host_type_enabled, frozen_tool_enabled,
            initial_workspace_file_center_panel, record_workspace_restore_failure,
            should_recover_snapshot_conflict, startup_workspace_terminal_focus_target,
            tmux_binding_matches_target, tmux_restore_gate, workspace_protocol_disabled,
        },
        workspace_transient::without_transient_resources,
    },
};

/// The new terminal owner must match exactly, and the old generation status cannot be changed for subsequent creation requests.
///
/// @author kongweiguang
#[test]
fn pending_terminal_creation_owner_rejects_stale_generation() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let owner = PendingTerminalCreationOwner {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        generation: 7,
    };

    assert!(owner.matches(&tab_id, &pane_id, 7));
    assert!(!owner.matches(&tab_id, &pane_id, 6));
    assert!(!owner.matches(&tab_id, &PaneId::new(), 7));
    assert!(!owner.matches(&TabId::new(), &pane_id, 7));
}

/// For the first generation, conflicts are resolved through silent re-binding. Only in cases of repeated conflicts will the actual failure be reported to users.
///
/// @author kongweiguang
#[test]
fn snapshot_conflict_recovery_is_bounded_to_the_first_cas_race() {
    assert!(should_recover_snapshot_conflict(
        PublicErrorCode::Conflict,
        false
    ));
    assert!(!should_recover_snapshot_conflict(
        PublicErrorCode::Conflict,
        true
    ));
    assert!(!should_recover_snapshot_conflict(
        PublicErrorCode::NotFound,
        false
    ));
}

/// If a new reservation fails to create, only the current owner will be cleared. The reply forms from the old generation cannot be deleted, as they can still be reused by panes with the same identity.
///
/// @author kongweiguang
#[test]
fn unpublished_terminal_creation_rollback_removes_ghost_and_rejects_stale_generation() {
    let mut runtime = WorkspaceRuntime::default();
    let (pane, _) = workspace_pane_for_terminal_target(None, "local", None);
    let tab_id = TabId::new();
    let pane_id = pane.id.clone();
    runtime
        .register_pending_pane(tab_id.clone(), pane.clone())
        .expect("reservation pane is registered");
    runtime.register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    runtime
        .mark_restore_failed(&pane_id)
        .expect("a failed empty reservation can be removed");

    let controller = WorkspaceController::from_missing().expect("empty controller");
    let mut generations = HashMap::from([(pane_id.clone(), 11)]);
    let cancellation = CancellationToken::new();
    let mut cancellations = HashMap::from([(pane_id.clone(), cancellation.clone())]);
    let mut owner = Some(PendingTerminalCreationOwner {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        generation: 11,
    });
    let mut is_creating = true;
    let mut pending_focus = Some(PendingPaneFocusIntent {
        generation: 1,
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        session_id: None,
        restore_generation: Some(11),
        expected_focus: None,
    });
    #[cfg(feature = "acceptance-metrics")]
    let mut probes = HashMap::from([(pane_id.clone(), 11)]);

    assert!(rollback_unpublished_terminal_creation_state(
        &mut runtime,
        Some(&controller),
        false,
        &mut generations,
        &mut cancellations,
        &mut owner,
        &mut is_creating,
        &mut pending_focus,
        #[cfg(feature = "acceptance-metrics")]
        &mut probes,
        &tab_id,
        &pane_id,
        11,
    ));
    assert!(runtime.pane(&pane_id).is_none());
    assert!(runtime.tab_layout(&tab_id).is_none());
    assert!(cancellation.is_cancelled());
    assert!(!cancellations.contains_key(&pane_id));
    assert!(!generations.contains_key(&pane_id));
    assert!(owner.is_none());
    assert!(!is_creating);
    assert!(pending_focus.is_none());
    #[cfg(feature = "acceptance-metrics")]
    assert!(!probes.contains_key(&pane_id));

    runtime
        .register_pending_pane(tab_id.clone(), pane)
        .expect("the same stable identity can model a newer restore generation");
    runtime.register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    runtime
        .mark_restore_failed(&pane_id)
        .expect("the newer reservation is failed independently");
    generations.insert(pane_id.clone(), 12);
    let newer_cancellation = CancellationToken::new();
    cancellations.insert(pane_id.clone(), newer_cancellation.clone());
    owner = Some(PendingTerminalCreationOwner {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        generation: 12,
    });
    is_creating = true;
    pending_focus = Some(PendingPaneFocusIntent {
        generation: 2,
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        session_id: None,
        restore_generation: Some(12),
        expected_focus: None,
    });

    assert!(!rollback_unpublished_terminal_creation_state(
        &mut runtime,
        Some(&controller),
        false,
        &mut generations,
        &mut cancellations,
        &mut owner,
        &mut is_creating,
        &mut pending_focus,
        #[cfg(feature = "acceptance-metrics")]
        &mut probes,
        &tab_id,
        &pane_id,
        11,
    ));
    assert!(runtime.pane(&pane_id).is_some());
    assert!(runtime.tab_layout(&tab_id).is_some());
    assert!(!newer_cancellation.is_cancelled());
    assert_eq!(generations.get(&pane_id), Some(&12));
    assert_eq!(owner.as_ref().map(|owner| owner.generation), Some(12));
    assert!(is_creating);
    assert!(pending_focus.is_some());
}

/// Rollback rejects published tabs, split pane layouts, sessions, and orphan cleanup owners, to avoid accidentally deleting real workspace resources.
///
/// @author kongweiguang
#[test]
fn unpublished_terminal_rollback_preserves_published_split_and_cleanup_resources() {
    let (pane, _) = workspace_pane_for_terminal_target(None, "local", None);
    let pane_id = pane.id.clone();
    let (tab_id, snapshot) = workspace_snapshot_from_pane(pane.clone());
    let mut published_controller = WorkspaceController::from_missing().expect("empty controller");
    published_controller
        .synchronize_snapshot(snapshot)
        .expect("fixture is a valid published terminal tab");
    let mut published_runtime = WorkspaceRuntime::default();
    published_runtime
        .register_pending_pane(tab_id.clone(), pane.clone())
        .expect("published pane runtime can be constructed");
    published_runtime
        .register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    published_runtime
        .mark_restore_failed(&pane_id)
        .expect("published pane is failed for retry");
    let mut generations = HashMap::from([(pane_id.clone(), 3)]);
    let token = CancellationToken::new();
    let mut cancellations = HashMap::from([(pane_id.clone(), token.clone())]);
    let mut owner = Some(PendingTerminalCreationOwner {
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        generation: 3,
    });
    let mut is_creating = true;
    let mut pending_focus = None;
    #[cfg(feature = "acceptance-metrics")]
    let mut probes = HashMap::new();

    assert!(!rollback_unpublished_terminal_creation_state(
        &mut published_runtime,
        Some(&published_controller),
        false,
        &mut generations,
        &mut cancellations,
        &mut owner,
        &mut is_creating,
        &mut pending_focus,
        #[cfg(feature = "acceptance-metrics")]
        &mut probes,
        &tab_id,
        &pane_id,
        3,
    ));
    assert!(published_runtime.pane(&pane_id).is_some());
    assert!(published_runtime.tab_layout(&tab_id).is_some());
    assert!(!token.is_cancelled());

    let mut split_runtime = WorkspaceRuntime::default();
    let (split_pane, _) = workspace_pane_for_terminal_target(None, "split", None);
    let split_pane_id = split_pane.id.clone();
    let (sibling_pane, _) = workspace_pane_for_terminal_target(None, "sibling", None);
    let sibling_pane_id = sibling_pane.id.clone();
    let split_tab_id = TabId::new();
    split_runtime
        .register_pending_pane(split_tab_id.clone(), split_pane)
        .expect("split candidate pane is registered");
    split_runtime
        .register_pending_pane(split_tab_id.clone(), sibling_pane)
        .expect("sibling pane is registered");
    split_runtime.register_tab_layout(
        split_tab_id.clone(),
        TerminalLayoutNode::Split {
            id: "failed-split".to_owned(),
            direction: SplitDirection::Horizontal,
            children: vec![
                TerminalLayoutNode::pane(split_pane_id.clone()),
                TerminalLayoutNode::pane(sibling_pane_id),
            ],
            sizes: None,
        },
    );
    split_runtime
        .mark_restore_failed(&split_pane_id)
        .expect("split candidate failure is retained for the split owner");
    let split_controller = WorkspaceController::from_missing().expect("empty controller");
    let mut split_generations = HashMap::from([(split_pane_id.clone(), 4)]);
    let split_token = CancellationToken::new();
    let mut split_cancellations = HashMap::from([(split_pane_id.clone(), split_token.clone())]);
    let mut split_owner = Some(PendingTerminalCreationOwner {
        tab_id: split_tab_id.clone(),
        pane_id: split_pane_id.clone(),
        generation: 4,
    });
    let mut split_is_creating = true;
    let mut split_focus = None;
    #[cfg(feature = "acceptance-metrics")]
    let mut split_probes = HashMap::new();

    assert!(!rollback_unpublished_terminal_creation_state(
        &mut split_runtime,
        Some(&split_controller),
        false,
        &mut split_generations,
        &mut split_cancellations,
        &mut split_owner,
        &mut split_is_creating,
        &mut split_focus,
        #[cfg(feature = "acceptance-metrics")]
        &mut split_probes,
        &split_tab_id,
        &split_pane_id,
        4,
    ));
    assert!(split_runtime.pane(&split_pane_id).is_some());
    assert!(split_runtime.tab_layout(&split_tab_id).is_some());
    assert!(!split_token.is_cancelled());

    let mut cleanup_runtime = WorkspaceRuntime::default();
    let (cleanup_pane, _) = workspace_pane_for_terminal_target(None, "cleanup", None);
    let cleanup_pane_id = cleanup_pane.id.clone();
    let cleanup_tab_id = TabId::new();
    cleanup_runtime
        .register_pending_pane(cleanup_tab_id.clone(), cleanup_pane)
        .expect("cleanup-owned pane is registered");
    cleanup_runtime.register_tab_layout(
        cleanup_tab_id.clone(),
        TerminalLayoutNode::pane(cleanup_pane_id.clone()),
    );
    let cleanup_session_id = SessionId::new();
    let cleanup_target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("shell"),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    cleanup_runtime
        .retain_cleanup_session(
            &cleanup_pane_id,
            cleanup_session_id.clone(),
            cleanup_target,
            TerminalSize::default(),
            None,
            SharedString::from("cleanup pending"),
        )
        .expect("cleanup session remains bound to its pane");
    let cleanup_controller = WorkspaceController::from_missing().expect("empty controller");
    let mut cleanup_generations = HashMap::from([(cleanup_pane_id.clone(), 5)]);
    let cleanup_token = CancellationToken::new();
    let mut cleanup_cancellations =
        HashMap::from([(cleanup_pane_id.clone(), cleanup_token.clone())]);
    let mut cleanup_owner = Some(PendingTerminalCreationOwner {
        tab_id: cleanup_tab_id.clone(),
        pane_id: cleanup_pane_id.clone(),
        generation: 5,
    });
    let mut cleanup_is_creating = true;
    let mut cleanup_focus = None;
    #[cfg(feature = "acceptance-metrics")]
    let mut cleanup_probes = HashMap::new();

    assert!(!rollback_unpublished_terminal_creation_state(
        &mut cleanup_runtime,
        Some(&cleanup_controller),
        false,
        &mut cleanup_generations,
        &mut cleanup_cancellations,
        &mut cleanup_owner,
        &mut cleanup_is_creating,
        &mut cleanup_focus,
        #[cfg(feature = "acceptance-metrics")]
        &mut cleanup_probes,
        &cleanup_tab_id,
        &cleanup_pane_id,
        5,
    ));
    assert_eq!(
        cleanup_runtime.session_for_pane(&cleanup_pane_id),
        Some(&cleanup_session_id)
    );
    assert!(cleanup_runtime.tab_layout(&cleanup_tab_id).is_some());
    assert!(!cleanup_token.is_cancelled());
}

/// When restoring the activity file tag, select the central workspace and respect the existing startup user navigation generation.
///
/// @author kongweiguang
#[test]
fn startup_workspace_file_tab_respects_existing_navigation_generation() {
    let transfer = WorkspaceSessionTab::SftpTransfer {
        id: TabId::new(),
        tab_group_id: None,
        title: "Transfer".to_owned(),
        machine_id: "legacy-machine".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: None,
        external_launch_id: None,
        initial_left_path: None,
        initial_right_path: Some("/srv".to_owned()),
        initial_right_selection: None,
    };
    let file = WorkspaceSessionTab::WorkspaceFile {
        id: TabId::new(),
        tab_group_id: None,
        title: "notes.txt".to_owned(),
        machine_id: "local".to_owned(),
        target: WorkspaceTargetRef::Local { profile_id: None },
        path: "C:/workspace/notes.txt".to_owned(),
        root_path: None,
        access: WorkspaceFileAccess::Editable,
        source: WorkspaceFileSource::Local,
    };

    assert_eq!(
        initial_workspace_file_center_panel(true, 0, CenterPanel::Terminal, Some(&transfer),),
        Some(CenterPanel::Files),
        "a persisted active SFTP tab must render its restored FilesPane",
    );
    assert_eq!(
        initial_workspace_file_center_panel(true, 0, CenterPanel::Terminal, Some(&file)),
        Some(CenterPanel::Editor),
        "a persisted active workspace-file tab must render its editor",
    );
    assert_eq!(
        initial_workspace_file_center_panel(true, 0, CenterPanel::Commands, Some(&transfer)),
        None,
        "startup loading must not steal a different selected center view",
    );
    assert_eq!(
        initial_workspace_file_center_panel(true, 1, CenterPanel::Terminal, Some(&transfer)),
        None,
        "an explicit user navigation back to Terminal must not be overridden",
    );
    assert_eq!(
        initial_workspace_file_center_panel(false, 0, CenterPanel::Terminal, Some(&transfer)),
        None,
        "later snapshot installation must not change the center view",
    );
}

/// The host and documents share the Editor. It can be restored upon initial startup, but background installations and explicit navigation do not interfere with the central transfer mechanism.
/// @author kongweiguang
#[test]
fn file_workspace_startup_uses_editor_without_overriding_transfer_navigation() {
    use kerminal_application::workspace::{FileWorkspaceItem, FileWorkspaceState};

    let directory_id = TabId::new();
    let workspace = WorkspaceSessionTab::FileWorkspace {
        id: TabId::new(),
        tab_group_id: None,
        title: "Files".into(),
        machine_id: "local".into(),
        target: WorkspaceTargetRef::Local { profile_id: None },
        state: FileWorkspaceState {
            items: vec![FileWorkspaceItem::Directory {
                id: directory_id.clone(),
                path: "C:/project".into(),
            }],
            active_item_id: Some(directory_id),
            source_tab_ids: Vec::new(),
        },
    };
    assert_eq!(
        initial_workspace_file_center_panel(true, 0, CenterPanel::Terminal, Some(&workspace)),
        Some(CenterPanel::Editor),
    );
    assert_eq!(
        initial_workspace_file_center_panel(true, 0, CenterPanel::Files, Some(&workspace)),
        None,
    );
    assert_eq!(
        initial_workspace_file_center_panel(false, 0, CenterPanel::Terminal, Some(&workspace)),
        None,
    );
    assert_eq!(
        initial_workspace_file_center_panel(true, 1, CenterPanel::Terminal, Some(&workspace)),
        None,
    );
}

/// Successfully read data without occupying the workspace for a long time. Abnormal classifications and reading errors are still clearly indicated, and the original data boundaries are retained.
///
/// @author kongweiguang
#[test]
fn workspace_session_notice_silences_only_missing_or_valid_loaded_state() {
    let loaded = WorkspaceSessionLoad::Loaded {
        document: WorkspaceSessionDocument::empty_v3(),
        revision: WorkspaceSessionRevision::new("notice-test-revision"),
    };
    let missing = WorkspaceSessionLoad::Missing;
    let invalid = WorkspaceSessionLoad::Invalid {
        reason: WorkspaceSessionInvalidReason::MalformedJson,
    };
    let unsupported = WorkspaceSessionLoad::Unsupported { version: 4 };

    assert!(crate::root::workspace_session_notice(None, None).is_none());
    assert!(crate::root::workspace_session_notice(Some(&missing), None).is_none());
    assert!(crate::root::workspace_session_notice(Some(&loaded), None).is_none());

    let invalid_notice = crate::root::workspace_session_notice(Some(&invalid), None)
        .expect("损坏工作区必须保留可见恢复提示")
        .to_string();
    assert!(invalid_notice.contains("JSON 格式错误"));
    assert!(invalid_notice.contains("原数据未修改"));

    let unsupported_notice = crate::root::workspace_session_notice(Some(&unsupported), None)
        .expect("未来版本必须保留可见恢复提示")
        .to_string();
    assert!(unsupported_notice.contains("不支持工作区版本 v4"));
    assert!(unsupported_notice.contains("原数据未修改"));

    let read_error = crate::root::workspace_session_notice(Some(&loaded), Some("读取失败样本"))
        .expect("读取错误必须优先于成功快照显示")
        .to_string();
    assert!(read_error.contains("工作区读取失败"));
    assert!(read_error.contains("原数据未修改"));
    assert!(read_error.contains("读取失败样本"));
}

/// Although the reservation and resolution for creating a new Profile use different recovery generations, the original user focus and navigation generations must remain unchanged.
///
/// @author kongweiguang
#[test]
fn new_profile_focus_intent_follows_only_its_reserved_restore_generation() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut intent = PendingPaneFocusIntent {
        generation: 7,
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        session_id: None,
        restore_generation: Some(1),
        expected_focus: None,
    };

    assert!(advance_new_workspace_pane_focus_restore_generation(
        Some(&mut intent),
        &tab_id,
        &pane_id,
        1,
        2,
    ));
    assert_eq!(intent.restore_generation, Some(2));
    assert_eq!(intent.generation, 7, "不能把旧导航意图变成一次新聚焦");
    assert_eq!(intent.tab_id, tab_id);
    assert_eq!(intent.pane_id, pane_id);
    assert_eq!(intent.session_id, None);
    assert_eq!(intent.expected_focus, None);

    assert!(!advance_new_workspace_pane_focus_restore_generation(
        Some(&mut intent),
        &tab_id,
        &pane_id,
        1,
        3,
    ));
    assert_eq!(
        intent.restore_generation,
        Some(2),
        "迟到旧交接不能改写新代次"
    );
}

/// When the user has navigated, canceled, changed the target, or the session is already bound, it is not possible to inject or revive the initial focus.
///
/// @author kongweiguang
#[test]
fn new_profile_focus_handoff_rejects_missing_changed_or_bound_intent() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    assert!(!advance_new_workspace_pane_focus_restore_generation(
        None, &tab_id, &pane_id, 1, 2,
    ));

    let mut intent = PendingPaneFocusIntent {
        generation: 7,
        tab_id: tab_id.clone(),
        pane_id: pane_id.clone(),
        session_id: None,
        restore_generation: Some(1),
        expected_focus: None,
    };
    for (request_tab, request_pane, previous_generation) in [
        (TabId::new(), pane_id.clone(), 1),
        (tab_id.clone(), PaneId::new(), 1),
        (tab_id.clone(), pane_id.clone(), 9),
    ] {
        assert!(!advance_new_workspace_pane_focus_restore_generation(
            Some(&mut intent),
            &request_tab,
            &request_pane,
            previous_generation,
            2,
        ));
        assert_eq!(intent.restore_generation, Some(1));
    }
    intent.session_id = Some(SessionId::new());
    assert!(!advance_new_workspace_pane_focus_restore_generation(
        Some(&mut intent),
        &tab_id,
        &pane_id,
        1,
        2,
    ));
    assert_eq!(intent.restore_generation, Some(1));
}

/// Enabling automatic focus will only apply to the active terminal pane that was originally focused on, and remains so in the foreground or Terminal mode.
///
/// @author kongweiguang
#[test]
fn startup_terminal_focus_gate_rejects_late_or_user_owned_focus() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let layout = TerminalLayoutNode::pane(pane_id.clone());
    let gate = StartupWorkspaceFocusGate {
        initial_install: true,
        window_active: true,
        terminal_center: true,
        startup_focus_owned: true,
        modal_open: false,
        focus_intent_pending: false,
    };

    assert_eq!(
        startup_workspace_terminal_focus_target(gate, Some((&tab_id, &layout)), Some(&pane_id)),
        Some((tab_id.clone(), pane_id.clone()))
    );
    assert_eq!(
        startup_workspace_terminal_focus_target(gate, Some((&tab_id, &layout)), None),
        Some((tab_id.clone(), pane_id.clone())),
        "缺失焦点按现有活动标签规则落到首 pane，而非猜其它会话"
    );
    assert!(
        startup_workspace_terminal_focus_target(gate, None, None).is_none(),
        "非 Terminal 活动标签不会推导终端焦点"
    );

    let denied_gates = [
        StartupWorkspaceFocusGate {
            initial_install: false,
            ..gate
        },
        StartupWorkspaceFocusGate {
            window_active: false,
            ..gate
        },
        StartupWorkspaceFocusGate {
            terminal_center: false,
            ..gate
        },
        StartupWorkspaceFocusGate {
            startup_focus_owned: false,
            ..gate
        },
        StartupWorkspaceFocusGate {
            modal_open: true,
            ..gate
        },
        StartupWorkspaceFocusGate {
            focus_intent_pending: true,
            ..gate
        },
    ];
    for denied in denied_gates {
        assert!(
            startup_workspace_terminal_focus_target(
                denied,
                Some((&tab_id, &layout)),
                Some(&pane_id)
            )
            .is_none(),
            "每个否决条件都必须阻止首次恢复焦点"
        );
    }
}

/// The cancellation receipts during the stop period still update the real controller/runtime. The original target is retained, and neither new live sessions are created nor persistent snapshots are modified.
///
/// @author kongweiguang
#[test]
fn shutdown_cancelled_restore_records_resource_accounting_and_retains_target() {
    let pane = tmux_pane("shutdown-fixture");
    let pane_id = pane.id.clone();
    let (_, snapshot) = workspace_snapshot_from_pane(pane);
    let mut controller = WorkspaceController::from_missing().expect("empty controller");
    controller
        .synchronize_snapshot(snapshot.clone())
        .expect("install fixture");
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("pending runtime");
    let target = SessionTarget::Local(LocalSessionTarget {
        program: "fixture-shell".into(),
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::new(),
    });
    let message = record_workspace_restore_failure(
        &mut runtime,
        Some(&mut controller),
        &pane_id,
        WorkspaceRestoreFailure::Cancelled,
        Some(target.clone()),
        "固定取消回执".into(),
    );
    assert_eq!(message.as_ref(), "固定取消回执");
    let pane = runtime.pane(&pane_id).expect("owner entry is retained");
    assert_eq!(pane.phase, RuntimePanePhase::RestoreFailed);
    assert_eq!(pane.target.as_ref(), Some(&target));
    assert_eq!(
        pane.status.as_ref(),
        Some(&message),
        "恢复失败的具体错误文案必须写入对应 pane 运行态 status"
    );
    assert!(
        pane.session_id.is_none(),
        "resolve receipt must not create a PTY"
    );
    assert_eq!(
        controller.restore_status(&WorkspaceRestoreItemId::Pane(pane_id)),
        Some(WorkspaceRestoreStatus::Failed(
            WorkspaceRestoreFailure::Cancelled
        ))
    );
    assert_eq!(controller.snapshot(), &snapshot);
}

/// The real failure type cannot be marked as a success or canceled due to the host's cleanup. The controller must retain the original classification that can be verified.
///
/// @author kongweiguang
#[test]
fn shutdown_restore_failure_keeps_its_actual_failure_class() {
    let pane = tmux_pane("shutdown-failure-fixture");
    let pane_id = pane.id.clone();
    let (_, snapshot) = workspace_snapshot_from_pane(pane);
    let mut controller = WorkspaceController::from_missing().expect("empty controller");
    controller
        .synchronize_snapshot(snapshot.clone())
        .expect("install fixture");
    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("pending runtime");
    let message = record_workspace_restore_failure(
        &mut runtime,
        Some(&mut controller),
        &pane_id,
        WorkspaceRestoreFailure::ResourceFailure,
        None,
        "固定真实失败".into(),
    );
    assert_eq!(message.as_ref(), "固定真实失败");
    let pane = runtime.pane(&pane_id).expect("owner entry is retained");
    assert_eq!(pane.phase, RuntimePanePhase::RestoreFailed);
    assert_eq!(
        pane.status.as_ref(),
        Some(&message),
        "真实失败的错误文案必须同步写入对应 pane 运行态 status"
    );
    assert_eq!(
        controller.restore_status(&WorkspaceRestoreItemId::Pane(pane_id)),
        Some(WorkspaceRestoreStatus::Failed(
            WorkspaceRestoreFailure::ResourceFailure
        ))
    );
    assert_eq!(controller.snapshot(), &snapshot);
}

/// After renaming the tag, the split pane must submit the original user's title, and the confirmed new layout should be saved using the same CAS baseline.
///
/// @author kongweiguang
#[test]
fn renamed_tab_split_ack_saves_committed_layout_and_rejects_conflicts() {
    let pane = tmux_pane("profile-fixture");
    let source_pane_id = pane.id.clone();
    let (tab_id, initial_snapshot) = workspace_snapshot_from_pane(pane);
    let mut controller = WorkspaceController::from_missing().expect("empty v3 baseline");
    controller
        .synchronize_snapshot(initial_snapshot.clone())
        .expect("initial pane enters the controller");

    let initial_save = controller
        .begin_save_projected(initial_snapshot)
        .expect("initial projected snapshot is valid")
        .expect("initial workspace needs a CAS write");
    controller
        .finish_save(
            &initial_save.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("split-baseline"),
                document: initial_save.candidate_document.clone(),
            },
        )
        .expect("initial save acknowledgement establishes the CAS baseline");

    assert!(matches!(
        controller
            .apply_tab_event(WorkspaceTabEvent::RenameTab {
                tab_id: tab_id.clone(),
                title: "想".to_owned(),
            })
            .expect("renaming the existing tab is a local snapshot change"),
        WorkspaceControllerEffect::Changed { .. }
    ));
    let renamed_snapshot = controller.snapshot().clone();
    let (transient_tabs, transient_panes) = WorkspaceRuntime::default().transient_ids();
    let renamed_persisted =
        without_transient_resources(&renamed_snapshot, &transient_tabs, &transient_panes)
            .expect("renamed tab remains in the normal persistence projection");
    let rename_save = controller
        .begin_save_projected(renamed_persisted)
        .expect("the renamed snapshot is valid for CAS")
        .expect("renaming changes the persisted snapshot");

    // The real duplicate pane ID still needs to be rejected, and cannot replace the already accepted snapshot.
    let mut conflicting_snapshot = renamed_snapshot.clone();
    conflicting_snapshot
        .terminal_panes
        .push(conflicting_snapshot.terminal_panes[0].clone());
    assert!(
        controller
            .synchronize_snapshot(conflicting_snapshot)
            .is_err()
    );
    assert_eq!(controller.snapshot(), &renamed_snapshot);

    let split = controller
        .apply_pane_event(
            &tab_id,
            WorkspacePaneEvent::Split {
                pane_id: source_pane_id.clone(),
                direction: SplitDirection::Horizontal,
                before: false,
            },
        )
        .expect("splitting a supported pane creates a pending resource operation");
    let WorkspaceControllerEffect::ResourceOperation(WorkspaceResourceOperation::CreatePane {
        operation_id,
        pane: created_pane,
        ..
    }) = split
    else {
        panic!("split must wait for its real pane resource acknowledgement");
    };
    let created_pane_id = created_pane.id.clone();
    assert_ne!(created_pane_id, source_pane_id);

    // Late resource receipts cannot be submitted to the candidate layout, nor can they be cleared from the current pending operations.
    assert!(
        controller
            .complete_resource_operation("stale-split-ack", Ok(()))
            .is_err()
    );
    assert_eq!(controller.snapshot(), &renamed_snapshot);
    assert_eq!(
        controller
            .pending_resource_operation()
            .map(WorkspaceResourceOperation::operation_id),
        Some(operation_id.as_str())
    );

    assert!(matches!(
        controller
            .complete_resource_operation(&operation_id, Ok(()))
            .expect("only the exact resource acknowledgement commits the split"),
        WorkspaceControllerEffect::Changed { .. }
    ));
    let committed = controller.snapshot();
    let terminal_tab = committed
        .terminal_tabs
        .iter()
        .find(|tab| tab.id() == &tab_id)
        .expect("the renamed tab remains in the committed workspace");
    assert_eq!(terminal_tab.title(), "想");
    let layout = terminal_tab
        .terminal_layout()
        .expect("the renamed tab retains its terminal layout");
    let committed_pane_ids = layout.pane_ids();
    assert_eq!(committed_pane_ids.len(), 2);
    assert!(committed_pane_ids.contains(&source_pane_id));
    assert!(committed_pane_ids.contains(&created_pane_id));
    assert_eq!(committed.terminal_panes.len(), 2);

    // When the old renamed CAS receives the Split ACK, it is still in transit. The request from Root to save the data immediately should remain in a pending state until retried.
    let persisted = without_transient_resources(committed, &transient_tabs, &transient_panes)
        .expect("the committed split has a valid persistence projection");
    assert!(
        controller
            .begin_save_projected(persisted.clone())
            .expect("an in-flight CAS leaves the split snapshot pending")
            .is_none()
    );

    controller
        .finish_save(
            &rename_save.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("split-after-rename"),
                document: rename_save.candidate_document.clone(),
            },
        )
        .expect("the older rename CAS acknowledgement is accepted by request ID");
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Dirty
    ));

    let split_save = controller
        .begin_save_projected(persisted)
        .expect("the split snapshot is valid for the ordinary CAS path")
        .expect("the committed split differs from the persisted baseline");
    assert_eq!(
        split_save.expected_revision,
        WorkspaceSessionExpectedRevision::Revision(WorkspaceSessionRevision::new(
            "split-after-rename"
        )),
        "the split save uses the revision returned by the rename CAS"
    );

    // Before saving the application, read the CAS candidates back using the official workspace document codec.
    let readback = split_save
        .candidate_document
        .workspace_snapshot()
        .expect("the CAS candidate decodes through the production workspace codec");
    let readback_tab = readback
        .terminal_tabs
        .iter()
        .find(|tab| tab.id() == &tab_id)
        .expect("codec readback preserves the renamed tab");
    assert_eq!(readback_tab.title(), "想");
    assert_eq!(readback_tab.terminal_layout().unwrap().pane_ids().len(), 2);
    assert_eq!(readback.terminal_panes.len(), 2);

    controller
        .finish_save(
            &split_save.request_id,
            WorkspaceSessionSaveOutcome::Saved {
                revision: WorkspaceSessionRevision::new("split-saved"),
                document: split_save.candidate_document.clone(),
            },
        )
        .expect("the exact CAS save acknowledgement is accepted");
    assert!(matches!(
        controller.persistence_state(),
        WorkspacePersistenceState::Clean
    ));
}

/// The same A/B SSH panel for the restored tab can use its own target. There is no need to reject Panel B due to shared tab metadata issues.
///
/// @author kongweiguang
#[test]
fn mixed_ssh_split_ready_sync_matches_pane_identity_and_preserves_tab_metadata() {
    let tab_id = TabId::new();
    let pane_a_id = PaneId::new();
    let pane_b_id = PaneId::new();
    let host_a = HostId::parse("native:ssh-a").expect("valid host A identity");
    let host_b = HostId::parse("native:ssh-b").expect("valid host B identity");
    let pane_for_host = |id: PaneId, host_id: HostId, title: &str| WorkspaceSessionPane {
        id,
        title: title.to_owned(),
        machine_id: host_id.as_str().to_owned(),
        mode: WorkspacePaneMode::Ssh,
        target: Some(WorkspaceTargetRef::Ssh {
            host_id: host_id.clone(),
        }),
        remote_host_id: Some(host_id),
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
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: None,
        output_history: None,
    };
    let pane_a = pane_for_host(pane_a_id.clone(), host_a.clone(), "SSH A pane");
    let pane_b = pane_for_host(pane_b_id.clone(), host_b.clone(), "SSH B pane");
    let layout = TerminalLayoutNode::Split {
        id: "mixed-ssh-split".to_owned(),
        direction: SplitDirection::Horizontal,
        children: vec![
            TerminalLayoutNode::pane(pane_a_id.clone()),
            TerminalLayoutNode::pane(pane_b_id.clone()),
        ],
        sizes: None,
    };
    let tab = WorkspaceSessionTab::Terminal {
        id: tab_id.clone(),
        tab_group_id: None,
        title: "Shared SSH A/B tab".to_owned(),
        machine_id: host_a.as_str().to_owned(),
        layout: layout.clone(),
    };
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane_b_id.clone()),
        selected_machine_id: Some(host_b.as_str().to_owned()),
        terminal_tabs: vec![tab.clone()],
        terminal_panes: vec![pane_a.clone(), pane_b.clone()],
        tab_groups: BTreeMap::new(),
    };
    snapshot
        .validate()
        .expect("mixed-host split preserves the valid v3 layout contract");

    let tab_metadata_before = match &snapshot.terminal_tabs[0] {
        WorkspaceSessionTab::Terminal {
            title, machine_id, ..
        } => (title.clone(), machine_id.clone()),
        _ => unreachable!("the mixed pane fixture uses a terminal tab"),
    };
    assert!(super::ready_workspace_pane_matches_snapshot(
        &tab_id, &pane_a_id, &pane_a, &tab, &pane_a, &layout,
    ));
    assert!(super::ready_workspace_pane_matches_snapshot(
        &tab_id, &pane_b_id, &pane_b, &tab, &pane_b, &layout,
    ));

    assert!(
        !super::ready_workspace_pane_matches_snapshot(
            &tab_id, &pane_a_id, &pane_b, &tab, &pane_b, &layout,
        ),
        "a pane row cannot be synchronized under another pane ID",
    );
    let mut wrong_target = pane_b.clone();
    wrong_target.target = Some(WorkspaceTargetRef::Ssh {
        host_id: host_a.clone(),
    });
    wrong_target.remote_host_id = Some(host_a);
    assert!(
        !super::ready_workspace_pane_matches_snapshot(
            &tab_id,
            &pane_b_id,
            &pane_b,
            &tab,
            &wrong_target,
            &layout,
        ),
        "a pane with a different typed SSH target must remain a conflict",
    );
    let layout_without_b = TerminalLayoutNode::pane(pane_a_id);
    assert!(
        !super::ready_workspace_pane_matches_snapshot(
            &tab_id,
            &pane_b_id,
            &pane_b,
            &tab,
            &pane_b,
            &layout_without_b,
        ),
        "the exact tab layout must still contain the pane being synchronized",
    );

    match &snapshot.terminal_tabs[0] {
        WorkspaceSessionTab::Terminal {
            title, machine_id, ..
        } => assert_eq!(
            (title.clone(), machine_id.clone()),
            tab_metadata_before,
            "ready matching must leave shared tab title and machine metadata untouched",
        ),
        _ => unreachable!("the mixed pane fixture uses a terminal tab"),
    }
}

/// An explicit target is created for the SSH projection test. It is verified that both the shell text and the argv values during execution can be saved.
fn ssh_target(command: Option<SshInitialCommand>) -> SessionTarget {
    SessionTarget::Ssh(SshSessionTarget {
        host_id: HostId::new(),
        working_directory: None,
        command,
    })
}

/// Place the pane generated by the production projector into the v3 snapshot, which can be used by the controller and CAS codec.
fn workspace_snapshot_from_pane(pane: WorkspaceSessionPane) -> (TabId, WorkspaceSessionSnapshot) {
    let tab_id = TabId::new();
    let layout = TerminalLayoutNode::pane(pane.id.clone());
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane.id.clone()),
        selected_machine_id: Some(pane.machine_id.clone()),
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: pane.title.clone(),
            machine_id: pane.machine_id.clone(),
            layout,
        }],
        terminal_panes: vec![pane],
        tab_groups: BTreeMap::new(),
    };
    (tab_id, snapshot)
}

/// The test samples only retain the fields required for container command encoding. Other
/// persistent fields are set to safe null values. TelnetSessionTarget does not contain HostId; the
/// projection must retain the source host in order for the new pane to pass the verification
/// through the workspace.
///
/// @author kongweiguang
#[test]
fn telnet_pane_projection_keeps_saved_host_identity() {
    let host_id = HostId::new();
    let target = SessionTarget::Telnet(TelnetSessionTarget {
        host: "127.0.0.1".to_owned(),
        port: 23,
    });
    let (pane, transient) =
        workspace_pane_for_terminal_target(Some(&target), "Telnet", Some(&host_id));

    assert!(
        !transient,
        "saved Telnet hosts have a stable workspace reference"
    );
    assert_eq!(pane.mode, WorkspacePaneMode::Telnet);
    assert_eq!(pane.machine_id, host_id.as_str());
    assert_eq!(pane.remote_host_id.as_ref(), Some(&host_id));
    assert_eq!(
        pane.target,
        Some(WorkspaceTargetRef::Telnet {
            host_id: host_id.clone(),
        })
    );

    let (_, snapshot) = workspace_snapshot_from_pane(pane);
    WorkspaceController::from_missing()
        .expect("missing workspace baseline")
        .synchronize_snapshot(snapshot)
        .expect("the newly created Telnet pane must pass the same target gate as SSH");
}

/// SerialSessionTarget does not contain HostId; explicitly specifying the source identity allows the pane to be restored and accepted by the controller.
///
/// @author kongweiguang
#[test]
fn serial_pane_projection_keeps_saved_host_identity() {
    let host_id = HostId::new();
    let target = SessionTarget::Serial(SerialSessionTarget::new(PathBuf::from("COM7")));
    let (pane, transient) =
        workspace_pane_for_terminal_target(Some(&target), "Serial", Some(&host_id));

    assert!(
        !transient,
        "saved serial hosts have a stable workspace reference"
    );
    assert_eq!(pane.mode, WorkspacePaneMode::Serial);
    assert_eq!(pane.machine_id, host_id.as_str());
    assert_eq!(pane.remote_host_id.as_ref(), Some(&host_id));
    assert_eq!(
        pane.target,
        Some(WorkspaceTargetRef::Serial {
            host_id: host_id.clone(),
        })
    );

    let (_, snapshot) = workspace_snapshot_from_pane(pane);
    WorkspaceController::from_missing()
        .expect("missing workspace baseline")
        .synchronize_snapshot(snapshot)
        .expect("the newly created serial pane must pass the same target gate as SSH");
}

/// The test samples only include the fields required for encoding container commands. All other persistent fields are set to safe, empty values.
fn container_pane(shell: &str, args: Vec<String>) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id: PaneId::new(),
        title: "test container".to_owned(),
        machine_id: "container-test".to_owned(),
        mode: WorkspacePaneMode::Container,
        target: None,
        remote_host_id: None,
        container_id: None,
        profile_id: None,
        shell: Some(shell.to_owned()),
        args: Some(args),
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: None,
        output_history: None,
    }
}

/// Create tmux panes that carry explicit local profiles, for reuse in structured identity matching tests.
fn tmux_pane(profile_id: &str) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id: PaneId::new(),
        title: "tmux".to_owned(),
        machine_id: "machine-local".to_owned(),
        mode: WorkspacePaneMode::Local,
        target: Some(WorkspaceTargetRef::Local {
            profile_id: Some(profile_id.to_owned()),
        }),
        remote_host_id: None,
        container_id: None,
        profile_id: Some(profile_id.to_owned()),
        shell: None,
        args: None,
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
        output_history: None,
    }
}

/// It is ensured that the real pane projector remains as it is in the CAS document, without any changes to its shell text. It is not converted into argv at all.
#[test]
fn ssh_shell_command_round_trips_without_rewriting() {
    let command = "cd '/srv/app' && ./run";
    let target = ssh_target(Some(SshInitialCommand::Shell(command.to_owned())));
    let (pane, transient) = workspace_pane_for_terminal_target(Some(&target), "SSH", None);
    assert!(!transient, "可逆的 SSH shell 文本由生产 projector 保留");
    assert_eq!(pane.remote_command.as_deref(), Some(command));

    let (_tab_id, snapshot) = workspace_snapshot_from_pane(pane);
    let runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("projected v3 snapshot");
    let mut controller = WorkspaceController::from_missing().expect("empty v3 baseline");
    controller
        .synchronize_snapshot(snapshot.clone())
        .expect("live workspace accepts the projected pane");
    let (transient_tabs, transient_panes) = runtime.transient_ids();
    let persisted = without_transient_resources(&snapshot, &transient_tabs, &transient_panes)
        .expect("production persistence projection accepts SSH shell text");
    let request = controller
        .begin_save_projected(persisted)
        .expect("the normal CAS entry validates the save candidate")
        .expect("persistent shell target requires a save");
    let candidate = request
        .candidate_document
        .workspace_snapshot()
        .expect("candidate document decodes through the production codec");

    assert_eq!(candidate.terminal_panes.len(), 1);
    assert_eq!(
        candidate.terminal_panes[0].remote_command.as_deref(),
        Some(command)
    );
    assert_eq!(
        request.candidate_document.as_value()["terminalPanes"][0]["remoteCommand"].as_str(),
        Some(command),
        "CAS candidate keeps the exact on-disk shell text"
    );
}

/// It has been confirmed that the structured SSH argv is only stored during the transient execution phase. Actual CAS candidates will not contain replayable commands.
#[test]
fn ssh_process_argv_is_transient_and_not_written_to_workspace_v3() {
    let target = ssh_target(Some(SshInitialCommand::Process {
        program: "tool".to_owned(),
        args: vec!["arg with spaces".to_owned()],
    }));
    let (process_pane, transient) = workspace_pane_for_terminal_target(Some(&target), "SSH", None);
    assert!(
        transient,
        "生产 projector 必须将一次性 argv 标记为 transient"
    );
    assert_eq!(process_pane.remote_command, None);
    let process_pane_id = process_pane.id.clone();
    let process_target = target.clone();
    let (process_tab_id, mut snapshot) = workspace_snapshot_from_pane(process_pane);

    let durable_target = ssh_target(None);
    let (durable_pane, durable_transient) =
        workspace_pane_for_terminal_target(Some(&durable_target), "Saved SSH", None);
    assert!(!durable_transient);
    let durable_pane_id = durable_pane.id.clone();
    let durable_tab_id = TabId::new();
    snapshot.terminal_tabs.push(WorkspaceSessionTab::Terminal {
        id: durable_tab_id.clone(),
        tab_group_id: None,
        title: durable_pane.title.clone(),
        machine_id: durable_pane.machine_id.clone(),
        layout: TerminalLayoutNode::pane(durable_pane.id.clone()),
    });
    snapshot.terminal_panes.push(durable_pane);

    let mut runtime = WorkspaceRuntime::from_snapshot(&snapshot).expect("valid mixed snapshot");
    runtime
        .set_resource_owner(&process_pane_id, None, transient)
        .expect("Root records the projector's transient decision");
    runtime
        .set_restore_target(&process_pane_id, process_target.clone())
        .expect("the exact argv target remains available only in runtime");
    assert_eq!(
        runtime
            .pane(&process_pane_id)
            .and_then(|pane| pane.target.as_ref()),
        Some(&process_target)
    );

    let mut controller = WorkspaceController::from_missing().expect("empty v3 baseline");
    controller
        .synchronize_snapshot(snapshot.clone())
        .expect("complete live workspace keeps the transient tab visible");
    let (transient_tabs, transient_panes) = runtime.transient_ids();
    assert!(transient_tabs.contains(&process_tab_id));
    assert!(transient_panes.contains(&process_pane_id));
    let persisted = without_transient_resources(&snapshot, &transient_tabs, &transient_panes)
        .expect("production persistence filter removes transient target references");
    let request = controller
        .begin_save_projected(persisted)
        .expect("normal CAS entry builds a candidate for the durable tab");
    let request = request.expect("the durable SSH tab remains saveable");
    let candidate = request
        .candidate_document
        .workspace_snapshot()
        .expect("candidate document decodes through the production codec");

    assert_eq!(
        controller.snapshot(),
        &snapshot,
        "UI projection keeps the live tab"
    );
    assert_eq!(candidate.terminal_tabs.len(), 1);
    assert_eq!(candidate.terminal_tabs[0].id(), &durable_tab_id);
    assert_eq!(candidate.terminal_panes.len(), 1);
    assert_eq!(candidate.terminal_panes[0].id, durable_pane_id);
    assert!(
        candidate
            .terminal_panes
            .iter()
            .all(|pane| pane.id != process_pane_id)
    );
    assert!(
        candidate
            .terminal_panes
            .iter()
            .all(|pane| pane.remote_command.is_none())
    );
    assert!(
        !request
            .candidate_document
            .as_value()
            .to_string()
            .contains("arg with spaces"),
        "one-time argv must never enter the v3 save document"
    );
}

/// It has been confirmed that the container’s working directory and argv remain well-defined, even after being quoted by the shell. Single quotes cannot be used within commands.
#[test]
fn container_exec_quotes_workdir_and_arguments() {
    let pane = container_pane("echo", vec!["hello world".to_owned()]);

    let command = container_exec_command(&pane, Some("/srv/a'b"))
        .expect("UTF-8 command is safely representable");

    assert_eq!(
        command,
        vec![
            "sh".to_owned(),
            "-lc".to_owned(),
            "cd -- '/srv/a'\\''b' && exec 'echo' 'hello world'".to_owned(),
        ]
    );
}

/// Confirmed that control characters will not be included in the shell command string. The caller can then report the failure and ask the user to correct the issue.
#[test]
fn container_exec_rejects_control_characters() {
    let pane = container_pane("echo\nunsafe", Vec::new());

    let error = container_exec_command(&pane, None).expect_err("control character rejected");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
}

/// Both combinations of the same old targetRef, in terms of profile/socket, are still distinguished based on the actual structured target. Additionally, any valid `|` values will not be rejected.
#[test]
fn tmux_binding_uses_structured_target_fields_for_ambiguous_legacy_reference() {
    let legacy_target_ref = "local:work|L:dev".to_owned();
    let profile_with_pipe = TmuxTarget {
        host_id: None,
        profile_id: Some("work|L:dev".to_owned()),
        socket_name: None,
        socket_path: None,
        tmux_path: None,
    };
    let profile_with_socket = TmuxTarget {
        host_id: None,
        profile_id: Some("work".to_owned()),
        socket_name: Some("dev".to_owned()),
        socket_path: None,
        tmux_path: None,
    };
    assert_ne!(profile_with_pipe, profile_with_socket);

    let pane_with_pipe = tmux_pane("work|L:dev");
    let pane_with_socket = tmux_pane("work");
    let binding_without_socket = WorkspaceTmuxBinding {
        target_ref: legacy_target_ref.clone(),
        session_id: "$1".to_owned(),
        session_name: "shell".to_owned(),
        attached_at: "2026-10-17T00:00:00Z".to_owned(),
        socket_name: None,
        socket_path: None,
    };
    let binding_with_socket = WorkspaceTmuxBinding {
        target_ref: legacy_target_ref.clone(),
        session_id: "$1".to_owned(),
        session_name: "shell".to_owned(),
        attached_at: "2026-10-17T00:00:00Z".to_owned(),
        socket_name: Some("dev".to_owned()),
        socket_path: None,
    };

    assert_eq!(
        binding_without_socket.target_ref,
        binding_with_socket.target_ref
    );
    assert!(tmux_binding_matches_target(
        &pane_with_pipe,
        &binding_without_socket,
        &profile_with_pipe,
    ));
    assert!(tmux_binding_matches_target(
        &pane_with_socket,
        &binding_with_socket,
        &profile_with_socket,
    ));
    assert!(!tmux_binding_matches_target(
        &pane_with_pipe,
        &binding_without_socket,
        &profile_with_socket,
    ));
    assert!(!tmux_binding_matches_target(
        &pane_with_socket,
        &binding_with_socket,
        &profile_with_pipe,
    ));
}

/// After the simulated transient PTY successfully receives an ACK, it proceeds to synchronize with the running state. It is confirmed that the UI retains all necessary tags, while the CAS removes those tags from the projection process.
#[test]
fn transient_terminal_ack_stays_visible_but_is_filtered_from_saved_snapshot() {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let pane = WorkspaceSessionPane {
        id: pane_id.clone(),
        title: "Temporary shell".to_owned(),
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
    };
    let layout = TerminalLayoutNode::pane(pane_id.clone());
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane_id.clone()),
        selected_machine_id: None,
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: pane.title.clone(),
            machine_id: pane.machine_id.clone(),
            layout: layout.clone(),
        }],
        terminal_panes: vec![pane.clone()],
        tab_groups: BTreeMap::new(),
    };

    let mut runtime = WorkspaceRuntime::default();
    runtime
        .register_pending_pane(tab_id.clone(), pane.clone())
        .expect("new pane identity is available");
    runtime.register_tab_layout(tab_id.clone(), layout);
    runtime
        .set_resource_owner(&pane_id, None, true)
        .expect("transient ownership is recorded before ACK");
    runtime
        .install_session(
            &pane_id,
            SessionId::new(),
            SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("shell"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            TerminalSize::default(),
        )
        .expect("successful resource ACK installs a ready pane");

    let mut controller = WorkspaceController::from_missing().expect("empty v3 baseline");
    controller
        .synchronize_snapshot(snapshot.clone())
        .expect("ACK synchronizes the full UI snapshot");
    let visible = controller.tab_projections();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, tab_id);
    assert_eq!(visible[0].kind, WorkspaceTabKind::Terminal);
    assert!(visible[0].active);

    let (transient_tabs, transient_panes) = runtime.transient_ids();
    let persisted = without_transient_resources(&snapshot, &transient_tabs, &transient_panes)
        .expect("transient resources are removed only from the persisted projection");
    assert!(persisted.terminal_tabs.is_empty());
    assert!(persisted.terminal_panes.is_empty());
    assert!(
        controller
            .begin_save_projected(persisted)
            .expect("a transient-only projection is a valid save candidate")
            .is_none()
    );
    assert_eq!(controller.snapshot(), &snapshot);
}

/// The target panel for constructing the local container is displayed here. The actual identity of the container is only provided by the SessionTarget after it is created.
///
/// @author kongweiguang
fn local_transient_container_snapshot() -> (TabId, PaneId, WorkspaceSessionSnapshot) {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let pane = WorkspaceSessionPane {
        id: pane_id.clone(),
        title: "Local Podman exec".to_owned(),
        machine_id: "machine-local-container".to_owned(),
        mode: WorkspacePaneMode::Container,
        target: None,
        remote_host_id: None,
        container_id: Some("local-container-1".to_owned()),
        profile_id: None,
        shell: Some("podman".to_owned()),
        args: Some(vec!["exec".to_owned(), "local-container-1".to_owned()]),
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Online,
        latency_ms: None,
        local_machine_scope: None,
        output_history: None,
    };
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane_id.clone()),
        selected_machine_id: Some(pane.machine_id.clone()),
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: pane.title.clone(),
            machine_id: pane.machine_id.clone(),
            layout: TerminalLayoutNode::pane(pane_id.clone()),
        }],
        terminal_panes: vec![pane],
        tab_groups: BTreeMap::new(),
    };
    (tab_id, pane_id, snapshot)
}

/// Only precise transient owners can retain the default panel for local container targets in the UI snapshot. Other attempts to add new targets will still fail.
///
/// @author kongweiguang
#[test]
fn local_transient_container_sync_requires_exact_owner_and_is_filtered_from_cas() {
    let (tab_id, pane_id, snapshot) = local_transient_container_snapshot();
    snapshot
        .validate()
        .expect("transient local container is a structurally valid in-memory snapshot");

    let mut ordinary = WorkspaceController::from_missing().expect("empty workspace");
    assert_eq!(
        ordinary
            .synchronize_snapshot(snapshot.clone())
            .expect_err("arbitrary targetless pane must remain rejected")
            .public_code(),
        PublicErrorCode::Invalid
    );
    assert!(ordinary.snapshot().terminal_tabs.is_empty());

    for (wrong_tab, wrong_pane, wrong_container) in [
        (
            TabId::new(),
            pane_id.clone(),
            "local-container-1".to_owned(),
        ),
        (
            tab_id.clone(),
            PaneId::new(),
            "local-container-1".to_owned(),
        ),
        (
            tab_id.clone(),
            pane_id.clone(),
            "different-container".to_owned(),
        ),
    ] {
        let mut controller = WorkspaceController::from_missing().expect("empty workspace");
        assert_eq!(
            controller
                .synchronize_snapshot_for_transient_local_container(
                    snapshot.clone(),
                    &wrong_tab,
                    &wrong_pane,
                    &wrong_container,
                )
                .expect_err("binding 属主或目标不精确时仍应拒绝 targetless pane")
                .public_code(),
            PublicErrorCode::Invalid
        );
        assert!(controller.snapshot().terminal_tabs.is_empty());
    }

    let mut controller = WorkspaceController::from_missing().expect("empty workspace");
    controller
        .synchronize_snapshot_for_transient_local_container(
            snapshot,
            &tab_id,
            &pane_id,
            "local-container-1",
        )
        .expect("Root-proven local transient container can be shown in the UI snapshot");
    let visible = controller.tab_projections();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, tab_id);
    assert!(visible[0].active);

    let mut runtime = WorkspaceRuntime::default();
    let transient_pane = controller
        .snapshot()
        .terminal_panes
        .first()
        .expect("pane is in the live controller snapshot")
        .clone();
    runtime
        .register_pending_pane(tab_id.clone(), transient_pane)
        .expect("transient pane identity is available");
    runtime.register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    runtime
        .set_resource_owner(&pane_id, None, true)
        .expect("runtime owns this temporary pane before resource ACK");
    runtime
        .install_session(
            &pane_id,
            SessionId::new(),
            SessionTarget::Container(ContainerSessionTarget {
                host_id: None,
                runtime: ContainerRuntime::Podman,
                container_id: "local-container-1".to_owned(),
                command: vec![OsString::from("podman"), OsString::from("exec")],
            }),
            TerminalSize::default(),
        )
        .expect("the existing transient owner accepts the live container session");
    let (transient_tabs, transient_panes) = runtime.transient_ids();
    let persisted =
        without_transient_resources(controller.snapshot(), &transient_tabs, &transient_panes)
            .expect("the ordinary persistence projector accepts the targetless transient source");
    assert!(persisted.terminal_tabs.is_empty());
    assert!(persisted.terminal_panes.is_empty());
    assert!(persisted.validate().is_ok());
}

/// Only those transient ContainerExec instances created on this machine can access the failed cleanup branch. Do not confuse them with normal SSH or terminal instances.
///
/// @author kongweiguang
#[test]
fn unpublished_container_exec_classifier_requires_local_transient_new_tab() {
    let target = ContainerTarget {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: "local-container-1".to_owned(),
    };
    let local = WorkspaceTerminalOpenKind::ContainerExec {
        target: target.clone(),
        command: vec!["podman".to_owned(), "exec".to_owned()],
    };
    assert_eq!(
        unpublished_transient_local_container_target(&local, true, true),
        Some(target.clone())
    );
    assert_eq!(
        unpublished_transient_local_container_target(&local, false, true),
        None,
        "非 transient 容器操作保留既有 pane 失败语义"
    );
    assert_eq!(
        unpublished_transient_local_container_target(&local, true, false),
        None,
        "已发布或原有 tab 不能被当成未发布预留删除"
    );

    let ssh = WorkspaceTerminalOpenKind::ContainerExec {
        target: ContainerTarget {
            host_id: Some(HostId::new()),
            ..target
        },
        command: vec!["podman".to_owned(), "exec".to_owned()],
    };
    assert_eq!(
        unpublished_transient_local_container_target(&ssh, true, true),
        None,
        "SSH 容器仍由原有 session/pane lifecycle 持有"
    );
}

/// If the cleanup fails, first move the orphaned resources to a visible state, then delete those empty transient reservations. The panes that have been bound to these resources must be retained.
///
/// @author kongweiguang
#[test]
fn unpublished_local_container_cleanup_removes_only_exact_empty_reservation() {
    let (tab_id, pane_id, snapshot) = local_transient_container_snapshot();
    let target = ContainerTarget {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: "local-container-1".to_owned(),
    };
    let persisted = snapshot.terminal_panes[0].clone();
    let mut runtime = WorkspaceRuntime::default();
    runtime
        .register_pending_pane(tab_id.clone(), persisted)
        .expect("exact local container reservation is unique");
    runtime.register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    runtime
        .set_resource_owner(&pane_id, None, true)
        .expect("transient owner is marked before the async open");

    assert!(
        can_discard_unpublished_transient_local_container_reservation(
            &runtime, &tab_id, &pane_id, &target
        )
    );
    assert!(
        !can_discard_unpublished_transient_local_container_reservation(
            &runtime,
            &tab_id,
            &pane_id,
            &ContainerTarget {
                container_id: "other-container".to_owned(),
                ..target.clone()
            }
        )
    );
    assert!(!discard_unpublished_transient_local_container_reservation(
        &mut runtime,
        &TabId::new(),
        &pane_id,
        &target
    ));
    assert!(discard_unpublished_transient_local_container_reservation(
        &mut runtime,
        &tab_id,
        &pane_id,
        &target
    ));
    assert!(runtime.pane(&pane_id).is_none());
    assert!(runtime.tab_layout(&tab_id).is_none());

    let (tab_id, pane_id, snapshot) = local_transient_container_snapshot();
    let mut runtime = WorkspaceRuntime::default();
    runtime
        .register_pending_pane(tab_id.clone(), snapshot.terminal_panes[0].clone())
        .expect("second exact reservation is unique");
    runtime.register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    runtime
        .set_resource_owner(&pane_id, None, true)
        .expect("transient owner is marked before the async open");
    runtime
        .install_session(
            &pane_id,
            SessionId::new(),
            SessionTarget::Container(ContainerSessionTarget {
                host_id: None,
                runtime: ContainerRuntime::Podman,
                container_id: "local-container-1".to_owned(),
                command: vec![OsString::from("podman"), OsString::from("exec")],
            }),
            TerminalSize::default(),
        )
        .expect("a live resource is installed against the original reservation");
    assert!(!discard_unpublished_transient_local_container_reservation(
        &mut runtime,
        &tab_id,
        &pane_id,
        &target
    ));
    assert!(runtime.pane(&pane_id).is_some());
    assert!(runtime.tab_layout(&tab_id).is_some());
}

/// The orphan transfer mechanism only accepts sessions that belong to the same UI owner as the container. Sessions that are late or incorrectly bound will be rejected.
///
/// @author kongweiguang
#[test]
fn failed_container_cleanup_requires_exact_session_owner_and_target() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let expected_target = ContainerTarget {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: "local-container-1".to_owned(),
    };
    let session = SessionInfo {
        session_id: SessionId::new(),
        target: SessionTarget::Container(ContainerSessionTarget {
            host_id: None,
            runtime: ContainerRuntime::Podman,
            container_id: "local-container-1".to_owned(),
            command: vec![OsString::from("podman"), OsString::from("exec")],
        }),
        owner: SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Failed,
        exit_status: None,
    };
    assert!(failed_local_container_session_matches(
        &session,
        &tab_id,
        &pane_id,
        &expected_target
    ));
    assert!(!failed_local_container_session_matches(
        &session,
        &TabId::new(),
        &pane_id,
        &expected_target
    ));
    assert!(!failed_local_container_session_matches(
        &session,
        &tab_id,
        &PaneId::new(),
        &expected_target
    ));
    assert!(!failed_local_container_session_matches(
        &session,
        &tab_id,
        &pane_id,
        &ContainerTarget {
            container_id: "other-container".to_owned(),
            ..expected_target
        }
    ));
    assert!(!failed_local_container_session_matches(
        &session,
        &tab_id,
        &pane_id,
        &ContainerTarget {
            runtime: ContainerRuntime::Docker,
            host_id: None,
            container_id: "local-container-1".to_owned(),
        }
    ));
}

/// To clean up a session, it’s necessary to assign a separate “owner” to that session first. Only then can the empty panel be removed. The cleanup process still allows for the session to be found as intended.
///
/// @author kongweiguang
#[test]
fn failed_transient_container_session_survives_reservation_removal() {
    let (tab_id, pane_id, snapshot) = local_transient_container_snapshot();
    let expected_target = ContainerTarget {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: "local-container-1".to_owned(),
    };
    let mut runtime = WorkspaceRuntime::default();
    runtime
        .register_pending_pane(tab_id.clone(), snapshot.terminal_panes[0].clone())
        .expect("transient pane reservation is available");
    runtime.register_tab_layout(tab_id.clone(), TerminalLayoutNode::pane(pane_id.clone()));
    runtime
        .set_resource_owner(&pane_id, None, true)
        .expect("the transient owner is installed before the create ACK");

    let session_id = SessionId::new();
    let target = SessionTarget::Container(ContainerSessionTarget {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: "local-container-1".to_owned(),
        command: vec![OsString::from("podman"), OsString::from("exec")],
    });
    runtime
        .retain_orphan_cleanup(OrphanCleanupInput {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
            session_id: session_id.clone(),
            target: target.clone(),
            size: TerminalSize::default(),
            snapshot: None,
            status: SharedString::from("cleanup pending"),
            external_lease: None,
            transient: true,
        })
        .expect("the failed close receipt transfers the original owner");

    assert!(discard_unpublished_transient_local_container_reservation(
        &mut runtime,
        &tab_id,
        &pane_id,
        &expected_target
    ));
    assert!(runtime.pane(&pane_id).is_none());
    assert!(runtime.tab_layout(&tab_id).is_none());
    let cleanup = runtime
        .orphan_cleanup(&session_id)
        .expect("orphan owner remains available for explicit cleanup retry");
    assert_eq!(cleanup.tab_id, tab_id);
    assert_eq!(cleanup.pane_id, pane_id);
    assert_eq!(cleanup.target, target);
    assert!(cleanup.transient);
}

/// The protocol disables the use of existing, unavailable recovery options. This prevents false alarms regarding the activation or deactivation of plugins, as these could potentially indicate that the target has been deleted.
///
/// Tests that have not been integrated with the plugin service and offline hosts are still allowed; production-disabled branches are covered by frozen view tests conducted by application services.
///
/// @author kongweiguang
#[test]
fn disabled_workspace_protocol_reuses_unavailable_restore_failure() {
    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
    ] {
        let (failure, error) = workspace_protocol_disabled(protocol);
        assert_eq!(
            failure,
            WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::UnknownKind
            )
        );
        assert_eq!(error.public_code(), PublicErrorCode::Unsupported);
        assert!(ensure_workspace_protocol_enabled(None, protocol).is_ok());
    }
}

/// The reclamation of containers/tmux is only allowed when the corresponding frozen units are
/// enabled. The disabled results will continue to be categorized as unavailable, while the original
/// tags and states will be retained for retry after re-enabling. This does not affect the closure
/// and reclaim of existing local sessions.
///
/// @author kongweiguang
#[test]
fn workspace_restore_gates_reject_disabled_ssh_containers_and_tmux() {
    for (ssh, containers) in [(false, true), (true, false), (false, false)] {
        let (failure, error) =
            container_restore_gate(ssh, containers).expect_err("disabled capability is rejected");
        assert_eq!(
            failure,
            WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::UnknownKind
            )
        );
        assert_eq!(error.public_code(), PublicErrorCode::Unsupported);
        assert!(error.public_message().contains("已禁用"));
        assert!(error.public_message().contains("原标签和状态仍保留"));
    }
    let (_, ssh_error) =
        container_restore_gate(false, true).expect_err("missing SSH is rejected first");
    assert!(ssh_error.public_message().contains("SSH"));
    let (_, containers_error) =
        container_restore_gate(true, false).expect_err("missing containers is rejected");
    assert!(containers_error.public_message().contains("容器"));
    assert!(container_restore_gate(true, true).is_ok());

    assert!(tmux_restore_gate(true).is_ok());
    let (failure, error) = tmux_restore_gate(false).expect_err("disabled tmux is rejected");
    assert_eq!(
        failure,
        WorkspaceRestoreFailure::UnavailableTarget(WorkspaceTargetUnavailableReason::UnknownKind)
    );
    assert_eq!(error.public_code(), PublicErrorCode::Unsupported);
    assert!(error.public_message().contains("tmux"));
    assert!(error.public_message().contains("原标签和状态仍保留"));
}

/// The freeze view only refuses when the capability is registered and the corresponding provider is
/// disabled. An empty directory indicates that the test/offline host has not connected to any
/// plugins. This behavior is consistent with the existing Rail gate settings, which always allows
/// access. The production combination root always contains a complete built-in snapshot.
///
/// @author kongweiguang
#[test]
fn frozen_plugin_view_blocks_only_registered_disabled_units() {
    assert!(frozen_host_type_enabled(&PluginRegistry::default(), "ssh"));
    assert!(frozen_tool_enabled(&PluginRegistry::default(), "tmux"));

    let registry = gated_workspace_plugins(&["ssh", "containers", "tmux"]);
    assert!(!frozen_host_type_enabled(&registry, "ssh"));
    assert!(!frozen_tool_enabled(&registry, "containers"));
    assert!(!frozen_tool_enabled(&registry, "tmux"));
    assert!(frozen_host_type_enabled(&registry, "sftp"));
    assert!(
        container_restore_gate(
            frozen_host_type_enabled(&registry, "ssh"),
            frozen_tool_enabled(&registry, "containers"),
        )
        .is_err()
    );
    assert!(tmux_restore_gate(frozen_tool_enabled(&registry, "tmux")).is_err());
}

/// Only the frozen directories for the specified testing capabilities are disabled. The core-based provider `kerminal` remains enabled at all times. The items that are disabled are categorized under the “disabled providers”.
///
/// @author kongweiguang
fn gated_workspace_plugins(disabled: &[&str]) -> PluginRegistry {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("valid core provider id");
    let disabled_provider = PluginId::new("test.disabled").expect("valid disabled provider id");
    builder.register_provider(PluginDescriptor::builtin(
        kerminal.clone(),
        "Kerminal",
        false,
    ));
    builder.register_provider(PluginDescriptor::new(
        disabled_provider.clone(),
        "Disabled",
        false,
    ));
    for kind in ["ssh", "sftp"] {
        let provider = if disabled.contains(&kind) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_host_type(HostTypeDescriptor::new(
            HostTypeId::new(format!("host.{kind}")).expect("valid host type id"),
            provider,
            kind,
            kind,
            None,
        ));
    }
    for tool in ["containers", "tmux"] {
        let provider = if disabled.contains(&tool) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_tool(ToolDescriptor::new(
            ToolId::new(tool).expect("valid tool id"),
            provider,
            tool,
            None,
        ));
    }
    builder.freeze().expect("valid gated registry")
}

/// The workspace pane where the plugin terminal opens for intent construction must only save
/// `WorkspaceTargetRef::PluginHost`, and `env`/`shell`/`args`/`cwd`/`remote_command` should be
/// cleared to prevent credentials or environment variables from persisting to disk during
/// operation.
///
/// @author kongweiguang
#[test]
fn plugin_host_terminal_pane_persists_only_plugin_host_target_without_secrets() {
    let host_id = HostId::parse("plugin-host-term").expect("valid plugin host id");
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("/usr/bin/custom-cli"),
        args: vec![OsString::from("--token-env"), OsString::from("API_KEY")],
        working_directory: Some(PathBuf::from("/tmp/work")),
        environment: BTreeMap::from([(
            OsString::from("API_KEY"),
            OsString::from("super-secret-value"),
        )]),
    });

    let pane = crate::root::plugin_hosts::plugin_host_terminal_pane(
        host_id.clone(),
        &target,
        "Plugin CLI",
    );
    assert_eq!(pane.mode, WorkspacePaneMode::Local);
    assert_eq!(
        pane.target,
        Some(WorkspaceTargetRef::PluginHost {
            host_id: host_id.clone(),
        })
    );
    assert_eq!(pane.machine_id, host_id.as_str());
    assert!(pane.env.is_none());
    assert!(pane.shell.is_none());
    assert!(pane.args.is_none());
    assert!(pane.cwd.is_none());
    assert!(pane.current_cwd.is_none());
    assert!(pane.remote_command.is_none());
    assert!(pane.remote_host_id.is_none());

    let (_, snapshot) = workspace_snapshot_from_pane(pane);
    WorkspaceController::from_missing()
        .expect("missing workspace baseline")
        .synchronize_snapshot(snapshot)
        .expect("plugin host pane must pass workspace persistence validation");
}

struct TestEmptyProfiles;
impl kerminal_application::preferences::DefaultLocalShellProvider for TestEmptyProfiles {
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        Err(AppError::unsupported("test profiles has no default shell"))
    }
}
#[async_trait::async_trait]
impl kerminal_application::preferences::ProfileRepository for TestEmptyProfiles {
    async fn list_profiles(&self) -> AppResult<Vec<kerminal_domain::preferences::TerminalProfile>> {
        Ok(Vec::new())
    }
    async fn list_versioned_profiles(
        &self,
    ) -> AppResult<Vec<kerminal_application::preferences::VersionedProfile>> {
        Ok(Vec::new())
    }
    async fn get_profile(
        &self,
        _id: &str,
    ) -> AppResult<Option<kerminal_application::preferences::VersionedProfile>> {
        Ok(None)
    }
    async fn save_profile(
        &self,
        _draft: kerminal_application::preferences::ProfileDraft,
        _expected_revision: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::preferences::VersionedProfile> {
        Err(AppError::unsupported(
            "test profiles repository is readonly",
        ))
    }
    async fn delete_profile(
        &self,
        _id: &str,
        _expected_revision: kerminal_domain::preferences::ConfigRevision,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "test profiles repository is readonly",
        ))
    }
    async fn set_default_profile(
        &self,
        _id: &str,
        _expected_revisions: Vec<kerminal_application::preferences::ProfileRevision>,
    ) -> AppResult<kerminal_application::preferences::VersionedProfile> {
        Err(AppError::unsupported(
            "test profiles repository is readonly",
        ))
    }
}

struct TestPluginHostDirectory {
    plugin_host: kerminal_application::connections::host_types::PluginHost,
}

#[async_trait::async_trait]
impl kerminal_application::connections::management::HostManagementRepository
    for TestPluginHostDirectory
{
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported("test directory is readonly"))
    }
    async fn list_hosts(
        &self,
    ) -> AppResult<std::sync::Arc<[kerminal_application::connections::management::ManagedHost]>>
    {
        Ok(std::sync::Arc::from([]))
    }
    async fn load_host(
        &self,
        _host_id: &HostId,
    ) -> AppResult<Option<kerminal_application::connections::management::ManagedHost>> {
        Ok(None)
    }
    async fn list_plugin_hosts(
        &self,
    ) -> AppResult<std::sync::Arc<[kerminal_application::connections::host_types::PluginHost]>>
    {
        Ok(std::sync::Arc::from([self.plugin_host.clone()]))
    }
    async fn load_plugin_host(
        &self,
        host_id: &HostId,
    ) -> AppResult<Option<kerminal_application::connections::host_types::PluginHost>> {
        Ok((&self.plugin_host.id == host_id).then(|| self.plugin_host.clone()))
    }
    async fn save_host(
        &self,
        _host_id: HostId,
        _draft: kerminal_application::connections::management::HostDraft,
        _expected_revision: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::ManagedHost> {
        Err(AppError::unsupported("test directory is readonly"))
    }
    async fn delete_host(
        &self,
        _host_id: &HostId,
        _expected_revision: &kerminal_domain::preferences::ConfigRevision,
    ) -> AppResult<kerminal_application::connections::management::ManagedHost> {
        Err(AppError::unsupported("test directory is readonly"))
    }
    async fn load_groups(
        &self,
    ) -> AppResult<kerminal_application::connections::management::HostGroupSnapshot> {
        Ok(
            kerminal_application::connections::management::HostGroupSnapshot {
                groups: Vec::new(),
                revision: None,
            },
        )
    }
    async fn save_group(
        &self,
        _draft: kerminal_application::connections::management::HostGroupDraft,
        _expected_revision: Option<kerminal_domain::preferences::ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("test directory is readonly"))
    }
    async fn delete_group_and_reassign(
        &self,
        _group_id: String,
        _destination_group_id: Option<String>,
        _expected_group_revision: kerminal_domain::preferences::ConfigRevision,
        _expected_hosts: Vec<kerminal_application::connections::management::HostDocumentRevision>,
    ) -> AppResult<kerminal_application::connections::management::HostGroupDeletionReceipt> {
        Err(AppError::unsupported("test directory is readonly"))
    }
}

struct IdentityHostCodec;
impl kerminal_application::connections::host_types::HostConfigurationCodec for IdentityHostCodec {
    fn decode(&self, _version: u32, configuration: &toml::Value) -> AppResult<toml::Value> {
        Ok(configuration.clone())
    }
    fn encode(&self, _version: u32, configuration: &toml::Value) -> AppResult<toml::Value> {
        Ok(configuration.clone())
    }
}

struct TestPluginHostOpenProvider {
    intent: kerminal_application::connections::host_types::PluginHostOpenIntent,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl kerminal_application::connections::host_types::HostTypeProvider
    for TestPluginHostOpenProvider
{
    async fn test(
        &self,
        _host: &kerminal_application::connections::host_types::PluginHost,
        _cancel: CancellationToken,
    ) -> AppResult<()> {
        Ok(())
    }
    async fn open(
        &self,
        _host: &kerminal_application::connections::host_types::PluginHost,
        _cancel: CancellationToken,
    ) -> AppResult<kerminal_application::connections::host_types::PluginHostOpenIntent> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.intent.clone())
    }
    async fn open_builtin(
        &self,
        _host: &kerminal_application::connections::host_types::BuiltinHost,
        _cancel: CancellationToken,
    ) -> AppResult<kerminal_application::connections::host_types::PluginHostOpenIntent> {
        Err(AppError::unsupported("not a builtin host"))
    }
}

/// When cold startup recovery occurs for `WorkspaceTargetRef::PluginHost`,
/// `PluginHostService::open` should be called again. When returning to the terminal, a session
/// should be established directly. If the service is missing or it is not a terminal intent, an
/// explicit failure must be reported without attempting to fake the target.
///
/// @author kongweiguang
#[tokio::test]
async fn plugin_host_workspace_restore_reinvokes_host_open_and_rejects_invalid_outcomes() {
    use kerminal_application::connections::host_types::{
        HostConfigurationCatalog, HostConfigurationType, PluginHost, PluginHostOpenIntent,
        PluginHostService,
    };
    use kerminal_application::connections::management::HostManagementService;
    use kerminal_application::preferences::ProfileService;
    use kerminal_domain::preferences::ConfigRevision;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let host_id = HostId::parse("plugin-host-restore").expect("valid host id");
    let resolved_target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("/usr/bin/ssh-wrapper"),
        args: vec![OsString::from("prod")],
        working_directory: None,
        environment: BTreeMap::from([(OsString::from("EPHEMERAL_KEY"), OsString::from("fresh"))]),
    });
    let pane = crate::root::plugin_hosts::plugin_host_terminal_pane(
        host_id.clone(),
        &resolved_target,
        "Plugin Host",
    );
    let profiles = ProfileService::new(Arc::new(TestEmptyProfiles), Arc::new(TestEmptyProfiles));

    let missing_err = super::resolve_workspace_open_target(
        &profiles,
        None,
        None,
        &PluginRegistry::default(),
        &pane,
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("missing plugin host service must fail");
    assert_eq!(missing_err.0, WorkspaceRestoreFailure::MissingTarget);

    let plugin_host = PluginHost {
        id: host_id.clone(),
        provider_id: "acme.plugin".into(),
        type_id: "acme.plugin/custom".into(),
        name: "Plugin Host".into(),
        group_id: None,
        sort_order: 0,
        configuration_version: 1,
        configuration: Some(toml::Value::Table(toml::map::Map::new())),
        runtime_available: true,
        revision: ConfigRevision::from_sha256("rev-plugin-1".into()),
    };
    let hosts = HostManagementService::new(Arc::new(TestPluginHostDirectory {
        plugin_host: plugin_host.clone(),
    }));

    let terminal_provider = Arc::new(TestPluginHostOpenProvider {
        intent: PluginHostOpenIntent::Terminal(resolved_target.clone()),
        calls: AtomicUsize::new(0),
    });
    let catalog = Arc::new(
        HostConfigurationCatalog::new([HostConfigurationType::new(
            "acme.plugin",
            "acme.plugin/custom",
            Arc::new(IdentityHostCodec),
        )
        .unwrap()
        .with_provider(terminal_provider.clone())])
        .unwrap(),
    );
    let service = PluginHostService::new(hosts.clone(), catalog);
    let (open_kind, runtime_target) = super::resolve_workspace_open_target(
        &profiles,
        None,
        Some(&service),
        &PluginRegistry::default(),
        &pane,
        &CancellationToken::new(),
    )
    .await
    .expect("plugin host terminal intent should restore");
    assert_eq!(terminal_provider.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        open_kind,
        WorkspaceTerminalOpenKind::Direct(target) if target == resolved_target
    ));
    assert_eq!(runtime_target, resolved_target);

    // If the plugin returns a non-terminal intention (such as Content), the workspace terminal must explicitly reject the restoration.
    let content_provider = Arc::new(TestPluginHostOpenProvider {
        intent: PluginHostOpenIntent::Content {
            provider_id: "acme.plugin".into(),
            content_type_id: "acme.panel".into(),
            title: "Panel".into(),
            state_version: 1,
            state: serde_json::json!({}),
        },
        calls: AtomicUsize::new(0),
    });
    let content_catalog = Arc::new(
        HostConfigurationCatalog::new([HostConfigurationType::new(
            "acme.plugin",
            "acme.plugin/custom",
            Arc::new(IdentityHostCodec),
        )
        .unwrap()
        .with_provider(content_provider)])
        .unwrap(),
    );
    let content_service = PluginHostService::new(hosts, content_catalog);
    let non_terminal_err = super::resolve_workspace_open_target(
        &profiles,
        None,
        Some(&content_service),
        &PluginRegistry::default(),
        &pane,
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("non-terminal plugin host intent cannot restore as terminal");
    assert_eq!(
        non_terminal_err.0,
        WorkspaceRestoreFailure::UnavailableTarget(WorkspaceTargetUnavailableReason::UnknownKind)
    );
}

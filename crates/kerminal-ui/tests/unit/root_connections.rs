//! Pure type-mapping tests for external connection forwarding.
//!
//! @author kongweiguang

use std::{cell::Cell, collections::BTreeMap, ffi::OsString, rc::Rc, sync::Arc};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};
use kerminal_application::{
    AppError, AppResult,
    connections::management::{
        HostAuthenticationMode, HostDocumentRevision, HostDraft, HostGroupDeletionReceipt,
        HostGroupDraft, HostGroupSnapshot, HostManagementRepository, HostManagementService,
        HostRouteSettings, HostSftpOptions, HostTerminalOptions, ManagedHost, RdpDisplayOptions,
    },
    plugins::{
        HostTypeDescriptor, HostTypeId, PluginDescriptor, PluginId, PluginRegistry,
        PluginRegistryBuilder, ToolDescriptor, ToolId,
    },
    workspace::{
        WorkspaceContainerRuntime, WorkspaceMachineStatus, WorkspacePaneMode,
        WorkspacePinnedContainer, WorkspaceSessionDocument, WorkspaceSessionPane,
        WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    files::FileEndpoint,
    identity::{HostId, PaneId, SessionId, TabId},
    operations::{ContainerRuntime, ContainerTarget},
    preferences::ConfigRevision,
    sessions::{
        ContainerSessionTarget, LocalSessionTarget, SerialSessionTarget, SessionTarget,
        SshInitialCommand, SshSessionTarget, TelnetSessionTarget, TerminalSize,
    },
    workspace::TerminalLayoutNode,
};
use tokio_util::sync::CancellationToken;

use crate::features::connections::{ConnectionsEvent, HostNavigationEvent, HostSessionStatus};
use crate::features::files::{FilePaneSide, FileTargetNameLookup, FilesPane, SftpHostRequested};
use crate::features::workspace_controller::WorkspaceController;
use crate::root::{
    CenterPanel, RootView, TerminalTargetRequest,
    connections::{
        ExistingContainerSessionTarget, FileSftpOrigin, FileSftpSelectionRequest,
        PendingSftpHostCreation, SftpNavigationReceiptDisposition, SftpNavigationRequest,
        connect_target_protocol, consume_sftp_navigation_receipt, external_ssh_session_target,
        handle_connections_event, handle_host_navigation_event, local_profile_target_request,
        open_pinned_container, remove_pinned_container_snapshot,
        select_existing_container_session_target, select_pinned_container_snapshot,
        session_status_for_phase, sftp_host_creation_source_is_current,
        sftp_transfer_tab_activation, upsert_pinned_container_snapshot,
    },
    workspace_files::FilesWorkspaceSelection,
    workspace_runtime::{RuntimePanePhase, WorkspaceRuntime},
};

/// The pre-connect gate only covers disablable transfer protocols; local and containers keep original lifecycle determination.
///
/// The Root handler invokes the same mapping before creating sessions, then queries the injected frozen view; disabled protocols only write to
/// existing state channels, creating no sessions or launching no processes.
///
/// @author kongweiguang
#[test]
fn connect_target_protocol_only_gates_protocol_targets() {
    let host_id = HostId::new();
    assert_eq!(
        connect_target_protocol(&SessionTarget::Ssh(SshSessionTarget {
            host_id: host_id.clone(),
            working_directory: None,
            command: None,
        })),
        Some(RemoteProtocol::Ssh)
    );
    assert_eq!(
        connect_target_protocol(&SessionTarget::Telnet(TelnetSessionTarget {
            host: "fixture.invalid".to_owned(),
            port: 23,
        })),
        Some(RemoteProtocol::Telnet)
    );
    assert_eq!(
        connect_target_protocol(&SessionTarget::Serial(SerialSessionTarget::new(
            "COM1".into()
        ))),
        Some(RemoteProtocol::Serial)
    );
    assert_eq!(
        connect_target_protocol(&SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("pwsh"),
            args: Vec::new(),
            working_directory: None,
            environment: Default::default(),
        })),
        None
    );
    assert_eq!(
        connect_target_protocol(&SessionTarget::Container(ContainerSessionTarget {
            host_id: Some(host_id),
            runtime: ContainerRuntime::Docker,
            container_id: "fixture".to_owned(),
            command: Vec::new(),
        })),
        None
    );
}

/// Neither old operations on the same host nor post-switch successes may steal the current page; confirmation modals without central navigation may continue.
///
/// @author kongweiguang
#[test]
fn sftp_preflight_receipt_requires_original_request_and_navigation() {
    let request = SftpNavigationRequest {
        request_id: "request-current".to_owned(),
        navigation_generation: 8,
    };
    assert!(request.accepts("request-current", 8));
    assert!(!request.accepts("request-old", 8));
    assert!(!request.accepts("request-current", 9));
}

/// Old receipts replaced by newer prechecks must not consume the new request nor regress the newest precheck state to a stale hint.
///
/// @author kongweiguang
#[test]
fn stale_sftp_receipt_preserves_newer_request_and_duplicates_are_ignored() {
    let mut pending = Some(SftpNavigationRequest {
        request_id: "request-new".to_owned(),
        navigation_generation: 9,
    });

    assert_eq!(
        consume_sftp_navigation_receipt(&mut pending, Some("request-new"), "request-old", 9,),
        SftpNavigationReceiptDisposition::Superseded
    );
    assert_eq!(
        pending.as_ref().map(|request| request.request_id.as_str()),
        Some("request-new")
    );
    assert_eq!(
        consume_sftp_navigation_receipt(&mut pending, Some("request-new"), "request-new", 9,),
        SftpNavigationReceiptDisposition::Accepted
    );
    assert_eq!(
        consume_sftp_navigation_receipt(&mut pending, Some("request-new"), "request-new", 9,),
        SftpNavigationReceiptDisposition::Missing
    );
}

/// Explicitly user-created standalone transfer tabs still join the persistent workspace after page switches, but activate only while on the original page.
///
/// @author kongweiguang
#[test]
fn sftp_transfer_result_activates_only_when_navigation_is_unchanged() {
    assert_eq!(
        sftp_transfer_tab_activation(SftpNavigationReceiptDisposition::Accepted),
        Some(true)
    );
    assert_eq!(
        sftp_transfer_tab_activation(SftpNavigationReceiptDisposition::NavigationChanged),
        Some(false)
    );
    assert_eq!(
        sftp_transfer_tab_activation(SftpNavigationReceiptDisposition::Superseded),
        None
    );
    assert_eq!(
        sftp_transfer_tab_activation(SftpNavigationReceiptDisposition::Missing),
        None
    );
}

/// New-host save bounce-backs bind flow, temporary shared Tab identity, and navigation generation simultaneously; page switches or view rebuilds invalidate them.
///
/// @author kongweiguang
#[test]
fn sftp_host_creation_return_requires_original_workbench_source() {
    let workbench_tab_id = TabId::new();
    let pending = PendingSftpHostCreation {
        request_id: "picker-flow".to_owned(),
        workbench_tab_id: workbench_tab_id.clone(),
        navigation_generation: 12,
        saved_host: Some((HostId::new(), true)),
        origin: None,
    };

    assert!(sftp_host_creation_source_is_current(
        &pending,
        "picker-flow",
        &workbench_tab_id,
        12,
        true,
    ));
    assert!(!sftp_host_creation_source_is_current(
        &pending,
        "other-flow",
        &workbench_tab_id,
        12,
        true,
    ));
    assert!(!sftp_host_creation_source_is_current(
        &pending,
        "picker-flow",
        &TabId::new(),
        12,
        true,
    ));
    assert!(!sftp_host_creation_source_is_current(
        &pending,
        "picker-flow",
        &workbench_tab_id,
        13,
        true,
    ));
    assert!(!sftp_host_creation_source_is_current(
        &pending,
        "picker-flow",
        &workbench_tab_id,
        12,
        false,
    ));
}

/// Command-less SSH external requests keep interactive shell semantics.
#[test]
fn empty_external_command_keeps_interactive_shell() {
    let host_id = HostId::new();
    let target =
        external_ssh_session_target(&host_id, &[]).expect("interactive SSH target is valid");

    assert!(matches!(
        target,
        SessionTarget::Ssh(target) if target.host_id == host_id && target.command.is_none()
    ));
}

/// External programs and arguments map item by item; spaces and shell metacharacters stay within their own argv elements.
#[test]
fn external_ssh_command_preserves_argv_boundaries() {
    let host_id = HostId::new();
    let argv = vec![
        "printf".to_owned(),
        "two words".to_owned(),
        "$HOME; whoami".to_owned(),
    ];
    let target = external_ssh_session_target(&host_id, &argv).expect("structured command is valid");

    assert!(matches!(
        target,
        SessionTarget::Ssh(target)
            if target.command == Some(SshInitialCommand::Process {
                program: "printf".to_owned(),
                args: vec!["two words".to_owned(), "$HOME; whoami".to_owned()],
            })
    ));
}

/// Non-empty argv without a program name is rejected, avoiding misinterpretation as the default shell at launch.
#[test]
fn external_ssh_command_rejects_empty_program() {
    let host_id = HostId::new();
    let error = external_ssh_session_target(&host_id, &[String::new()])
        .expect_err("nonempty argv requires an executable name");

    assert_eq!(error.public_message(), "外部 SSH 命令缺少可执行程序");
}

/// Local host details and left-rail double-click share ProfileId, avoiding mistranslation into remote HostId under unified directories.
/// @author kongweiguang
#[test]
fn local_profile_connect_preserves_stable_profile_identity() {
    let request = local_profile_target_request("local-profile-7");

    assert!(matches!(
        request,
        TerminalTargetRequest::ProfileLocal { profile_id } if profile_id == "local-profile-7"
    ));
}

/// Panes in close phase no longer display as active connections; only resource-close failures keep failure hints.
#[test]
fn host_projection_does_not_report_closing_panes_as_ready() {
    assert_eq!(
        session_status_for_phase(RuntimePanePhase::RestorePending),
        Some(HostSessionStatus::Opening)
    );
    assert_eq!(
        session_status_for_phase(RuntimePanePhase::Ready),
        Some(HostSessionStatus::Ready)
    );
    assert_eq!(
        session_status_for_phase(RuntimePanePhase::RestoreFailed),
        Some(HostSessionStatus::Failed)
    );
    assert_eq!(
        session_status_for_phase(RuntimePanePhase::CloseFailed),
        Some(HostSessionStatus::Failed)
    );
    assert_eq!(session_status_for_phase(RuntimePanePhase::Closing), None);
}

/// Pinning the same stable container identity updates display info; selection and removal never modify terminal tabs or focus.
/// @author kongweiguang
#[test]
fn pinned_container_snapshot_updates_selection_without_switching_tabs() {
    let host_id = HostId::new();
    let target = ContainerTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-1".to_owned(),
    };
    let mut snapshot = WorkspaceSessionDocument::empty_v3()
        .workspace_snapshot()
        .unwrap();
    let pin = WorkspacePinnedContainer {
        target: target.clone(),
        name: "worker".to_owned(),
        description: "image · running".to_owned(),
        group_id: Some("production".to_owned()),
    };
    let stable_id = pin.stable_id();

    assert!(upsert_pinned_container_snapshot(&mut snapshot, pin.clone()));
    assert_eq!(snapshot.pinned_containers.len(), 1);
    assert_eq!(
        snapshot.selected_machine_id.as_deref(),
        Some(stable_id.as_str())
    );
    assert_eq!(snapshot.active_tab_id, None);
    assert_eq!(snapshot.focused_pane_id, None);

    let mut renamed = pin;
    renamed.name = "worker-new".to_owned();
    assert!(upsert_pinned_container_snapshot(&mut snapshot, renamed));
    assert_eq!(snapshot.pinned_containers.len(), 1);
    assert_eq!(snapshot.pinned_containers[0].name, "worker-new");
    assert!(!select_pinned_container_snapshot(&mut snapshot, &stable_id));

    assert!(remove_pinned_container_snapshot(&mut snapshot, &stable_id));
    assert!(snapshot.pinned_containers.is_empty());
    assert_eq!(snapshot.selected_machine_id, None);
    assert_eq!(snapshot.active_tab_id, None);
    assert_eq!(snapshot.focused_pane_id, None);
    assert!(!remove_pinned_container_snapshot(&mut snapshot, &stable_id));
}

/// Auto-jump to pinned containers requires unique TabId/PaneId; with multiple matching panes focus is never guessed.
/// @author kongweiguang
#[test]
fn existing_container_session_activation_requires_a_unique_target() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();

    assert_eq!(
        select_existing_container_session_target(Vec::new()),
        ExistingContainerSessionTarget::Missing
    );
    assert_eq!(
        select_existing_container_session_target(vec![(tab_id.clone(), pane_id.clone())]),
        ExistingContainerSessionTarget::Unique {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        }
    );
    assert_eq!(
        select_existing_container_session_target(vec![
            (tab_id.clone(), pane_id),
            (tab_id, PaneId::new())
        ]),
        ExistingContainerSessionTarget::Multiple
    );
}

/// Save-rename and cancel share return rules; late receipts after explicitly leaving the connection page must not seize the central workspace.
///
/// @author kongweiguang
/// The gate only queries the frozen enabled view; no directory writes or reads should occur; the implementation stays failing to prove the path was never entered.
struct GatedHostDirectory;

#[async_trait]
impl HostManagementRepository for GatedHostDirectory {
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported("门禁回归不应访问主机目录"))
    }

    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        Ok(Arc::from([]))
    }

    async fn load_host(&self, _: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(None)
    }

    async fn save_host(
        &self,
        _: HostId,
        _: HostDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        Err(AppError::unsupported("门禁回归不应保存主机"))
    }

    async fn delete_host(&self, _: &HostId, _: &ConfigRevision) -> AppResult<ManagedHost> {
        Err(AppError::unsupported("门禁回归不应删除主机"))
    }

    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot {
            groups: Vec::new(),
            revision: None,
        })
    }

    async fn save_group(
        &self,
        _: HostGroupDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        Err(AppError::unsupported("门禁回归不应保存分组"))
    }

    async fn delete_group_and_reassign(
        &self,
        _: String,
        _: Option<String>,
        _: ConfigRevision,
        _: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        Err(AppError::unsupported("门禁回归不应执行分组事务"))
    }
}

/// Advances real GPUI and Tokio receipts, ensuring Root initialization completes before triggering entries.
fn settle(runtime: &tokio::runtime::Runtime, visual: &mut VisualTestContext) {
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
}

/// With SFTP disabled the workbench new-host entry refuses before capture-source and modal-open, leaving original selection and workspace material unchanged.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_sftp_workbench_entry_fails_without_opening_the_editor(app: &mut TestAppContext) {
    let registry = registry_with_disabled(&["kerminal.sftp"]);
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);

    let (_file_runtime, files, transfers, executor, _calls) =
        crate::features::files::action_test_support::services();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(registry),
            );
            let pane = cx.new(|_| {
                FilesPane::new(
                    files,
                    transfers,
                    executor,
                    FileTargetNameLookup::default(),
                    FileEndpoint::Local {
                        path: "C:/fixture".into(),
                    },
                )
            });
            let started = root.begin_create_sftp_host_from_workbench(
                &pane,
                FilePaneSide::Right,
                1,
                window,
                cx,
            );
            assert!(!started, "禁用协议不能启动新建主机流程");
            assert!(!root.connections_modal_open, "失败时不得打开连接编辑器模态");
            assert!(
                root.pending_sftp_host_creation.is_none(),
                "失败时不得写入待保存回执"
            );
            assert!(
                root.active_file_sftp_selection.is_none(),
                "失败时不得占用文件选择请求"
            );
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("SFTP is disabled") || status.contains("SFTP 已禁用")
                }),
                "失败应复用现有状态反馈"
            );
        });
    });
}

/// Save-rename and cancel share return rules; late receipts after explicitly leaving the connection page must not seize the central workspace.
///
/// @author kongweiguang
#[test]
fn group_rename_return_restores_only_while_connections_remain_active() {
    use crate::root::CenterPanel;

    assert_eq!(
        super::group_rename_return_target(CenterPanel::Connections, Some(CenterPanel::Terminal)),
        Some(CenterPanel::Terminal)
    );
    assert_eq!(
        super::group_rename_return_target(CenterPanel::Connections, Some(CenterPanel::Connections)),
        Some(CenterPanel::Connections)
    );
    assert_eq!(
        super::group_rename_return_target(CenterPanel::Files, Some(CenterPanel::Terminal)),
        None
    );
    assert_eq!(
        super::group_rename_return_target(CenterPanel::Connections, None),
        None
    );
}

/// Host-selection candidate tests return only in-memory snapshots; any write means the selector crossed the read-only boundary.
struct PickerDirectory {
    rows: Vec<ManagedHost>,
}

#[async_trait]
impl HostManagementRepository for PickerDirectory {
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported("候选过滤不应访问主机目录写门禁"))
    }

    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        Ok(Arc::from(self.rows.clone()))
    }

    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(self.rows.iter().find(|host| &host.id == host_id).cloned())
    }

    async fn save_host(
        &self,
        _: HostId,
        _: HostDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        Err(AppError::unsupported("候选过滤不应保存主机"))
    }

    async fn delete_host(&self, _: &HostId, _: &ConfigRevision) -> AppResult<ManagedHost> {
        Err(AppError::unsupported("候选过滤不应删除主机"))
    }

    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot {
            groups: Vec::new(),
            revision: None,
        })
    }

    async fn save_group(
        &self,
        _: HostGroupDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        Err(AppError::unsupported("候选过滤不应保存分组"))
    }

    async fn delete_group_and_reassign(
        &self,
        _: String,
        _: Option<String>,
        _: ConfigRevision,
        _: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        Err(AppError::unsupported("候选过滤不应执行分组事务"))
    }
}

/// Freezes test plugin views; core contributions register statically as `kerminal`, and closed items attribute to the disabled test provider.
///
/// @author kongweiguang
fn registry_with_disabled(disabled: &[&str]) -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("核心提供方 ID 应合法");
    let disabled_provider = PluginId::new("test.disabled").expect("停用提供方 ID 应合法");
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
    for (kind, name) in [
        ("local", "Local"),
        ("ssh", "SSH"),
        ("sftp", "SFTP"),
        ("telnet", "Telnet"),
        ("serial", "Serial"),
        ("rdp", "RDP"),
    ] {
        let legacy_unit = format!("kerminal.{kind}");
        let provider = if disabled.contains(&legacy_unit.as_str()) || disabled.contains(&kind) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_host_type(HostTypeDescriptor::new(
            HostTypeId::new(format!("host.{kind}")).expect("主机类型 ID 应合法"),
            provider,
            kind,
            name,
            None,
        ));
    }
    for (id, name) in [("containers", "Containers"), ("sftp", "SFTP")] {
        let legacy_unit = format!("kerminal.{id}");
        let provider = if disabled.contains(&legacy_unit.as_str()) || disabled.contains(&id) {
            disabled_provider.clone()
        } else {
            kerminal.clone()
        };
        builder.register_tool(ToolDescriptor::new(
            ToolId::new(id).expect("工具 ID 应合法"),
            provider,
            name,
            None,
        ));
    }
    Arc::new(builder.freeze().expect("测试目录应可冻结"))
}

/// Candidate filtering tests default-enable host-level SFTP; only protocols change, avoiding copying another set of defaults into tests.
fn picker_host(protocol: RemoteProtocol) -> ManagedHost {
    ManagedHost {
        id: HostId::new(),
        group_id: None,
        name: format!("{protocol:?} fixture"),
        note: None,
        protocol,
        endpoint: HostEndpoint {
            host: "fixture.invalid".to_owned(),
            port: 22,
            username: "tester".to_owned(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions::default(),
        sftp_options: HostSftpOptions::default(),
        rdp_display: RdpDisplayOptions::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256("picker-fixture".to_owned()),
    }
}

/// In an empty v3 workspace pins one container and clears selection state so disabled paths can prove snapshots were not rewritten.
fn install_pinned_container(root: &mut RootView, host_id: &HostId) -> String {
    let mut controller = WorkspaceController::from_missing().expect("空 v3 基线应有效");
    let mut snapshot = controller.snapshot().clone();
    let pin = WorkspacePinnedContainer {
        target: ContainerTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: "container-1".to_owned(),
        },
        name: "worker".to_owned(),
        description: String::new(),
        group_id: None,
    };
    let stable_id = pin.stable_id();
    assert!(upsert_pinned_container_snapshot(&mut snapshot, pin));
    snapshot.selected_machine_id = None;
    controller
        .synchronize_snapshot(snapshot)
        .expect("固定容器快照应可同步");
    root.workspace_controller = Some(controller);
    stable_id
}

/// The shared workbench entry is an SFTP feature path; with SFTP disabled events must not open file workspaces.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_sftp_workbench_event_is_rejected(app: &mut TestAppContext) {
    let registry = registry_with_disabled(&["kerminal.sftp"]);
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(registry),
            );
            handle_host_navigation_event(
                root,
                &HostNavigationEvent::OpenSftpWorkbenchRequested,
                window,
                cx,
            );
            assert_ne!(
                root.center_panel,
                CenterPanel::Files,
                "禁用时不得切换工作区"
            );
            assert!(!root.sftp_workbench_tab_open, "禁用时不得打开共享工作台");
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("SFTP is disabled") || status.contains("SFTP 已禁用")
                }),
                "拒绝应复用现有状态反馈"
            );
        });
    });
}

/// Panel and navigation snapshots may be out of sync; Root rechecks the SFTP unit before complete, and when disabled cancels the source
/// selection and advances the queue, ensuring the file panel never reads remote directories.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_sftp_selection_ready_is_cancelled_before_complete(app: &mut TestAppContext) {
    let registry = registry_with_disabled(&["kerminal.sftp"]);
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);

    let (_file_runtime, files, transfers, executor, _calls) =
        crate::features::files::action_test_support::services();
    let pane = visual.update(|_, app| {
        app.new(|_| {
            FilesPane::new(
                files,
                transfers,
                executor,
                FileTargetNameLookup::default(),
                FileEndpoint::Local {
                    path: "C:/fixture".into(),
                },
            )
        })
    });
    let generation = Rc::new(Cell::new(None));
    let captured = generation.clone();
    let subscription = visual.update(|_, app| {
        app.subscribe(&pane, move |_, event: &SftpHostRequested, _| {
            captured.set(Some(event.generation))
        })
    });
    //Subscriptions activate only after the next effect refresh; let GPUI finish mounting first, then trigger real panel selection.
    visual.run_until_parked();
    let host_id = HostId::new();
    visual.update(|_, app| {
        pane.update(app, |pane, cx| pane.set_host_picker_enabled(true, cx));
        pane.update(app, |pane, cx| {
            crate::features::files::action_test_support::request_saved_host(
                pane,
                FilePaneSide::Left,
                host_id.clone(),
                cx,
            )
        });
    });
    let generation = generation.get().expect("面板应公布选择代次");

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(registry),
            );
            root.files_pane = Some(pane.clone());
            root.center_panel = CenterPanel::Files;
            root.sftp_workbench_tab_open = true;
            root.active_file_sftp_selection = Some(FileSftpSelectionRequest {
                request_id: "ready-defense".to_owned(),
                host_id: host_id.clone(),
                origin: FileSftpOrigin {
                    source: FilesWorkspaceSelection::Workbench,
                    pane_id: pane.entity_id().as_u64(),
                    side: FilePaneSide::Left,
                    generation,
                    navigation_generation: root.surface_navigation_generation,
                },
            });

            handle_connections_event(
                root,
                &ConnectionsEvent::SftpSelectionReady {
                    request_id: "ready-defense".to_owned(),
                    endpoint: FileEndpoint::remote(host_id, "/srv").expect("远端路径应有效"),
                    initial_local_directory: None,
                },
                window,
                cx,
            );

            assert!(root.active_file_sftp_selection.is_none());
            assert!(
                !pane
                    .read(cx)
                    .host_selection_is_current(FilePaneSide::Left, generation),
                "禁用回执必须取消来源选择，不得 complete"
            );
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("SFTP is disabled") || status.contains("SFTP 已禁用")
                }),
                "防御性拒绝应复用状态反馈"
            );
        });
    });
    drop(subscription);
}

/// Pinned containers gate SSH and containers only on create/reopen; when disabled they must neither rewrite selection snapshots
/// nor create terminal resources, while existing-session reuse paths keep original behavior.
///
/// @author kongweiguang
#[gpui_kit::test]
fn pinned_container_open_rejects_disabled_ssh_or_containers(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let host_id = HostId::new();
            let stable_id = install_pinned_container(root, &host_id);

            let containers_registry = registry_with_disabled(&["kerminal.containers"]);
            root.services.plugins = containers_registry.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory))
                    .with_plugins(containers_registry),
            );
            open_pinned_container(root, &stable_id, window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("containers plugin is disabled")
                        || status.contains("容器插件已禁用")
                }),
                "containers 禁用应给出明确状态"
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("工作区控制器应存在")
                    .snapshot()
                    .selected_machine_id,
                None,
                "拒绝时不得修改选中快照"
            );
            assert!(
                root.workspace_runtime.panes().next().is_none(),
                "拒绝时不得创建容器终端"
            );

            let ssh_registry = registry_with_disabled(&["kerminal.ssh"]);
            root.services.plugins = ssh_registry.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(ssh_registry),
            );
            root.status = None;
            open_pinned_container(root, &stable_id, window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("SSH is disabled") || status.contains("SSH 已禁用")
                }),
                "SSH 禁用应给出明确状态"
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .expect("工作区控制器应存在")
                    .snapshot()
                    .selected_machine_id,
                None,
                "拒绝时不得修改选中快照"
            );
            assert!(
                root.workspace_runtime.panes().next().is_none(),
                "拒绝时不得创建容器终端"
            );
        });
    });
}

/// Even when both SSH and containers are disabled, a previously existing unique container session
/// can still be reused directly, without the need for recreation. The new gateway only affects
/// newly created or reopened paths, thereby avoiding interruptions to ongoing processes caused by
/// plugin failures.
/// @author kongweiguang
#[gpui_kit::test]
fn pinned_container_open_reuses_existing_session_when_units_disabled(app: &mut TestAppContext) {
    let host = picker_host(RemoteProtocol::Ssh);
    let host_id = host.id.clone();
    let registry = registry_with_disabled(&["kerminal.ssh", "kerminal.containers"]);
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |mut services| {
            services.plugins = registry.clone();
            services.hosts = Some(
                HostManagementService::new(Arc::new(PickerDirectory { rows: vec![host] }))
                    .with_plugins(registry),
            );
            services
        });
    settle(&runtime, visual);

    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let container_id = "container-1".to_owned();
    let target = ContainerTarget {
        host_id: Some(host_id.clone()),
        runtime: ContainerRuntime::Docker,
        container_id: container_id.clone(),
    };
    let pin = WorkspacePinnedContainer {
        target: target.clone(),
        name: "worker".to_owned(),
        description: "image · running".to_owned(),
        group_id: None,
    };
    let stable_id = pin.stable_id();
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: vec![pin],
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane_id.clone()),
        selected_machine_id: None,
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: "worker".to_owned(),
            machine_id: host_id.as_str().to_owned(),
            layout: TerminalLayoutNode::pane(pane_id.clone()),
        }],
        terminal_panes: vec![WorkspaceSessionPane {
            id: pane_id.clone(),
            title: "worker".to_owned(),
            machine_id: host_id.as_str().to_owned(),
            mode: WorkspacePaneMode::Container,
            target: Some(WorkspaceTargetRef::DockerContainer {
                host_id: host_id.clone(),
                container_id: container_id.clone(),
                runtime: WorkspaceContainerRuntime::Docker,
                container_name: None,
                user: None,
                workdir: None,
            }),
            remote_host_id: Some(host_id.clone()),
            container_id: Some(container_id.clone()),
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
            local_machine_scope: None,
            output_history: None,
        }],
        tab_groups: BTreeMap::new(),
    };

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let mut controller = WorkspaceController::from_missing().expect("空 v3 基线应有效");
            controller
                .synchronize_snapshot(snapshot.clone())
                .expect("容器会话快照应可同步");
            root.workspace_controller = Some(controller);
            root.workspace_runtime =
                WorkspaceRuntime::from_snapshot(&snapshot).expect("运行时应可恢复");
            root.workspace_runtime
                .install_session(
                    &pane_id,
                    SessionId::new(),
                    SessionTarget::Container(ContainerSessionTarget {
                        host_id: Some(host_id.clone()),
                        runtime: ContainerRuntime::Docker,
                        container_id: container_id.clone(),
                        command: Vec::new(),
                    }),
                    TerminalSize::default(),
                )
                .expect("唯一容器会话应可标记为 Ready");

            open_pinned_container(root, &stable_id, window, cx);

            assert_eq!(root.center_panel, CenterPanel::Terminal);
            assert_eq!(
                root.workspace_runtime.panes().count(),
                1,
                "复用路径不得新建终端"
            );
            let snapshot = root
                .workspace_controller
                .as_ref()
                .expect("工作区控制器应存在")
                .snapshot();
            assert_eq!(snapshot.active_tab_id.as_ref(), Some(&tab_id));
            assert_eq!(snapshot.focused_pane_id.as_ref(), Some(&pane_id));
        });
    });
}

/// The gate for container files must be earlier than the "Fileservice not configured" branch. Use
/// `files_pane = None` as a sentinel, and determine the actual affected branch based on the status
/// message. This prevents creating a fake FilesPane for testing purposes. Local containers do not
/// rely on SSH; they are only judged based on the containers unit. After being allowed access, they
/// will naturally fall into a state where the service is unavailable.
/// @author kongweiguang
#[gpui_kit::test]
fn container_file_gate_precedes_missing_service_and_keeps_local_containers(
    app: &mut TestAppContext,
) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);

    let host_id = HostId::new();
    let remote_target = ContainerTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "container-1".to_owned(),
    };

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.files_pane = None;

            let containers_disabled = registry_with_disabled(&["kerminal.containers"]);
            root.services.plugins = containers_disabled.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory))
                    .with_plugins(containers_disabled),
            );
            root.status = None;
            crate::root::operations::open_container_files(root, &remote_target, "/", window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("容器插件已禁用")
                        || status.contains("containers plugin is disabled")
                }),
                "containers 门禁应早于文件服务缺失分支"
            );
            assert!(root.files_pane.is_none());

            let ssh_disabled = registry_with_disabled(&["kerminal.ssh"]);
            root.services.plugins = ssh_disabled.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(ssh_disabled),
            );
            root.status = None;
            crate::root::operations::open_container_files(root, &remote_target, "/", window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("SSH 已禁用") || status.contains("SSH is disabled")
                }),
                "SSH 门禁应早于文件服务缺失分支"
            );
            assert!(root.files_pane.is_none());

            let enabled = registry_with_disabled(&[]);
            root.services.plugins = enabled.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(enabled),
            );
            root.status = None;
            crate::root::operations::open_container_files(root, &remote_target, "/", window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("SSH 主机已不存在或协议已变化，无法打开容器文件")
                        || status.contains("The SSH host no longer exists or its protocol changed")
                }),
                "启用状态下导航缺少 host 时应拒绝容器文件请求"
            );
            assert!(root.files_pane.is_none());

            let local_target = ContainerTarget {
                host_id: None,
                runtime: ContainerRuntime::Docker,
                container_id: "local-container".to_owned(),
            };
            root.status = None;
            crate::root::operations::open_container_files(root, &local_target, "/", window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("容器文件服务尚未配置")
                        || status.contains("Container file service is unavailable")
                }),
                "本地容器应越过协议门禁，落到文件服务缺失分支"
            );
            assert!(root.files_pane.is_none());
        });
    });
}

/// The entry for fixed items reuse the same containers as the gate. When disabled, no panes should
/// be created. In case of a missing host, the original SSH host status should be retained. The test
/// only verifies the status with respect to the sentinel system; no real file services are created.
/// @author kongweiguang
#[gpui_kit::test]
fn pinned_container_files_gate_blocks_before_any_pane(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let host_id = HostId::new();
            let stable_id = install_pinned_container(root, &host_id);
            root.files_pane = None;

            let containers_disabled = registry_with_disabled(&["kerminal.containers"]);
            root.services.plugins = containers_disabled.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory))
                    .with_plugins(containers_disabled),
            );
            root.status = None;
            crate::root::sidebar_containers::open_pinned_files(root, &stable_id, window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("容器插件已禁用")
                        || status.contains("containers plugin is disabled")
                }),
                "固定项入口应在创建 pane 前拒绝禁用的 containers"
            );
            assert!(root.files_pane.is_none());
            assert!(
                root.workspace_runtime.panes().next().is_none(),
                "拒绝时不得创建终端 pane"
            );

            let enabled = registry_with_disabled(&[]);
            root.services.plugins = enabled.clone();
            root.services.hosts = Some(
                HostManagementService::new(Arc::new(GatedHostDirectory)).with_plugins(enabled),
            );
            root.status = None;
            crate::root::sidebar_containers::open_pinned_files(root, &stable_id, window, cx);
            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("固定容器的 SSH 主机已不存在或协议已变化")
                        || status.contains("SSH host no longer exists or its protocol changed")
                }),
                "导航缺少 host 时应保留既有固定项状态"
            );
            assert!(root.files_pane.is_none());
            assert!(
                root.workspace_runtime.panes().next().is_none(),
                "主机缺失时不得创建终端 pane"
            );
        });
    });
}

/// When containers are enabled and there are valid SSH hosts in the navigation path, the entry for
/// the fixed-item file must allow access to the wrapper component, and then reach the files service
/// responsible for checking `open_container_files`. Use `files_pane = None` as a sentinel to
/// distinguish between missing branches in the shared file service and normal states. The wrapper
/// component will then intercept any such situations.
/// @author kongweiguang
#[gpui_kit::test]
fn pinned_container_files_reach_shared_entry_when_enabled_and_host_present(
    app: &mut TestAppContext,
) {
    let host_id = HostId::new();
    let mut row = picker_host(RemoteProtocol::Ssh);
    row.id = host_id.clone();
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, move |mut services| {
            services.hosts = Some(
                HostManagementService::new(Arc::new(PickerDirectory { rows: vec![row] }))
                    .with_plugins(registry_with_disabled(&[])),
            );
            services
        });
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let stable_id = install_pinned_container(root, &host_id);
            root.files_pane = None;
            root.status = None;
            assert!(
                root.host_navigation
                    .as_ref()
                    .is_some_and(|navigation| navigation
                        .read(cx)
                        .ssh_host_group_id(&host_id)
                        .is_some()),
                "前置条件：导航真实 reload 后应提供有效 SSH 主机"
            );

            crate::root::sidebar_containers::open_pinned_files(root, &stable_id, window, cx);

            assert!(
                root.status.as_ref().is_some_and(|status| {
                    status.contains("容器文件服务尚未配置")
                        || status.contains("Container file service is unavailable.")
                }),
                "放行后应到达共享入口的文件服务缺失分支，而不是被 wrapper 再次拦截"
            );
            assert!(root.files_pane.is_none(), "服务缺失时不得构造文件面板");
            assert!(
                root.workspace_runtime.panes().next().is_none(),
                "服务缺失时不得创建终端 pane"
            );
        });
    });
}

/// The list of host candidates and the pre-check results are displayed together in a frozen view.
/// When SFTP is disabled, this list remains empty. For SSH hosts, it’s still necessary to ensure
/// that SSH is enabled. Local items and offline configurations are not included in this list, and
/// their behavior remains unchanged.
///
/// @author kongweiguang
#[test]
fn sftp_picker_candidates_follow_protocol_enablement() {
    let ssh = picker_host(RemoteProtocol::Ssh);
    let sftp = picker_host(RemoteProtocol::Sftp);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试运行时应可创建");
    let cases: [(Vec<&str>, usize); 3] = [
        (Vec::new(), 2),
        (vec!["kerminal.ssh"], 1),
        (vec!["kerminal.sftp"], 0),
    ];
    for (disabled, expected) in cases {
        let registry = registry_with_disabled(&disabled);
        let hosts = HostManagementService::new(Arc::new(PickerDirectory {
            rows: vec![ssh.clone(), sftp.clone()],
        }))
        .with_plugins(registry);
        let lookup = FileTargetNameLookup::new(Some(hosts), None);
        let directory = runtime
            .block_on(lookup.list_sftp_hosts(CancellationToken::new()))
            .expect("隔离目录应可读取");
        assert_eq!(directory.hosts.len(), expected, "disabled: {disabled:?}");
    }
}

//! Workspace file restore tests cover typed target mapping without real filesystem or network IO.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::Path};

use gpui_kit::{App, Entity};
use kerminal_core::model::{
    files::{ContainerRuntime, FileEndpoint, RemotePath},
    identity::{HostId, TabId},
};
use kerminal_core::{
    AppError, AppResult,
    platform::external_launch::ExternalTargetLease,
    workspace::{
        WorkspaceContainerRuntime, WorkspaceFileAccess, WorkspaceFileSource, WorkspaceSessionPane,
        WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
        WorkspaceTargetUnavailableReason,
    },
};

use crate::features::{
    editor::{EditorTabProjection, EditorWorkspaceProjection, FileEditorWorkspace},
    workspace_controller::WorkspaceController,
};
use crate::root::workspace_files::{
    FilesWorkspaceSelection, WorkspaceFileRestoreIssue, WorkspaceFileRestoreState,
    WorkspaceFileRuntime, editor_projection_contains_endpoint, sftp_transfer_endpoints,
    sftp_transfer_tab_for_host, should_return_to_terminal_after_editor_close,
    update_sftp_transfer_descriptor, workspace_file_action_endpoint, workspace_file_endpoint_parts,
    workspace_file_full_path,
};
use crate::root::{
    CenterPanel, TerminalTargetRequest, is_generated_terminal_pane_title, terminal_tab_title,
};

impl WorkspaceFileRuntime {
    /// Retain the read-only constraints described in Compose, allowing tests to reuse the actual registration and recovery processes for the gate.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn register_pending_compose_yaml_tab(
        &mut self,
        tab: WorkspaceSessionTab,
    ) -> bool {
        if !matches!(
            &tab,
            WorkspaceSessionTab::WorkspaceFile {
                access: WorkspaceFileAccess::Readonly,
                source: WorkspaceFileSource::ComposeYaml,
                ..
            }
        ) {
            return false;
        }
        self.register_pending_file_tab(tab)
    }

    /// The test requires that the directly assembled verified endpoints and their leases are properly configured, in order to assess the independent lifecycle of temporary targets.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn register_open_file_tab(
        &mut self,
        tab: WorkspaceSessionTab,
        endpoint: FileEndpoint,
        external_target_lease: Option<ExternalTargetLease>,
        transient: bool,
    ) -> bool {
        let id = tab.id().clone();
        if !self.register_pending_file_tab(tab) {
            return false;
        }
        if let Some(runtime) = self.tabs.get_mut(&id) {
            runtime.endpoint = Some(endpoint);
            runtime.external_target_lease = external_target_lease;
            runtime.transient = transient;
        }
        true
    }

    /// Test the retention of read-only snapshots and the original transactions of the editor, to avoid losing rollback coverage during the migration of auxiliary code.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn restrict_file_to_readonly(
        &mut self,
        controller: &mut WorkspaceController,
        editor: &Entity<FileEditorWorkspace>,
        tab_id: &TabId,
        endpoint: &FileEndpoint,
        cx: &mut App,
    ) -> AppResult<bool> {
        let runtime = self
            .tabs
            .get_mut(tab_id)
            .ok_or_else(|| AppError::not_found("工作区文件标签不存在"))?;
        if !runtime.matches_file_endpoint(endpoint) {
            return Err(AppError::conflict("工作区文件目标已变化"));
        }
        let WorkspaceSessionTab::WorkspaceFile {
            target: runtime_target,
            path: runtime_path,
            source: runtime_source,
            access: runtime_access,
            ..
        } = &mut runtime.tab
        else {
            return Err(AppError::conflict("工作区标签不是文件"));
        };
        let original = controller.snapshot().clone();
        let mut candidate = original.clone();
        let Some(WorkspaceSessionTab::WorkspaceFile {
            target,
            path,
            source,
            access,
            ..
        }) = candidate
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::conflict("工作区文件描述已变化"));
        };
        if target != runtime_target
            || path != runtime_path
            || source != runtime_source
            || access != runtime_access
        {
            return Err(AppError::conflict("工作区文件描述与运行状态不一致"));
        }
        let changed = *access != WorkspaceFileAccess::Readonly;
        *access = WorkspaceFileAccess::Readonly;

        // First, check the resources of the controller and save the gate information. After that, the editor transactions will not cause concurrent root callbacks.
        controller.synchronize_snapshot(original)?;
        editor.update(cx, |workspace, cx| {
            let old_policy = workspace.workspace_file_readonly_before_restriction(endpoint, cx)?;
            if old_policy == Some(false) {
                workspace.set_workspace_file_readonly(endpoint, true, cx)?;
            }
            if let Err(error) = controller.synchronize_snapshot(candidate) {
                if old_policy == Some(false) {
                    workspace
                        .set_workspace_file_readonly(endpoint, false, cx)
                        .map_err(|_| AppError::conflict("工作区文件只读状态回滚失败"))?;
                }
                return Err(error);
            }
            *runtime_access = WorkspaceFileAccess::Readonly;
            Ok(changed)
        })
    }

    /// During the read-only test, the temporarily stored dual endpoints were verified to ensure that the CAS gate did not discard the latest selection made by the panel.
    ///
    /// @author kongweiguang
    pub(crate) fn pending_transfer_endpoints(
        &self,
        tab_id: &TabId,
    ) -> Option<(FileEndpoint, Option<FileEndpoint>)> {
        self.tabs.get(tab_id)?.pending_transfer_endpoints.clone()
    }
}

/// After closing the current transfer page, the subsequent transfer tags associated with the reducer will no longer be available. Any panels that have been released cannot be referenced anymore.
///
/// @author kongweiguang
#[test]
fn closing_selected_transfer_follows_confirmed_surviving_tab() {
    let closed_id = TabId::new();
    let survivor_id = TabId::new();
    let host_id = HostId::new();
    let tab = sftp_transfer_tab_for_host(
        survivor_id.clone(),
        host_id,
        None,
        &RemotePath::parse("/srv").expect("valid path"),
        "transfer",
    );
    let mut selection = FilesWorkspaceSelection::TransferTab(closed_id.clone());
    selection.reconcile_removed_tab(&closed_id, Some(&snapshot_with_tabs(vec![tab])));
    assert_eq!(selection, FilesWorkspaceSelection::TransferTab(survivor_id));
}

/// When closing the last transfer page or proceeding to the next editing page, make sure to return to the shared workbench. This prevents false reports of missing panels as if they were service failures.
///
/// @author kongweiguang
#[test]
fn closing_selected_transfer_falls_back_to_workbench_without_transfer_successor() {
    let closed_id = TabId::new();
    for snapshot in [
        snapshot_with_tabs(vec![]),
        snapshot_with_tabs(vec![local_workspace_file(
            TabId::new(),
            WorkspaceFileAccess::Editable,
        )]),
    ] {
        let mut selection = FilesWorkspaceSelection::TransferTab(closed_id.clone());
        selection.reconcile_removed_tab(&closed_id, Some(&snapshot));
        assert_eq!(selection, FilesWorkspaceSelection::Workbench);
    }
}

/// The cancellation notification for background tags cannot prevent users from later opening any shared workspaces or other related pages.
///
/// @author kongweiguang
#[test]
fn closing_background_transfer_preserves_explicit_files_surface() {
    let closed_id = TabId::new();
    for selected in [
        FilesWorkspaceSelection::Workbench,
        FilesWorkspaceSelection::TransferTab(TabId::new()),
    ] {
        let mut selection = selected.clone();
        selection.reconcile_removed_tab(&closed_id, Some(&snapshot_with_tabs(vec![])));
        assert_eq!(selection, selected);
    }
}

/// File operations must resolve the Ready endpoint with the same ID; Pending, error IDs, or snapshot target drift will result in rejection.
///
/// @author kongweiguang
#[test]
fn workspace_file_action_requires_exact_ready_tab_endpoint() {
    let id = TabId::parse("file-tab-ready").expect("valid file tab id");
    let tab = local_workspace_file(id.clone(), WorkspaceFileAccess::Editable);
    let endpoint = FileEndpoint::Local {
        path: "C:/workspace/notes.txt".into(),
    };
    let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot_with_tabs(vec![tab.clone()]));
    assert_eq!(
        workspace_file_action_endpoint(&id, Some(&tab), &runtime),
        None
    );

    runtime.set_result(&id, Ok(Some(endpoint.clone())));
    assert_eq!(
        workspace_file_action_endpoint(&id, Some(&tab), &runtime),
        Some(endpoint.clone())
    );

    let other_id = TabId::new();
    assert_eq!(
        workspace_file_action_endpoint(&other_id, Some(&tab), &runtime),
        None
    );
    let mut changed_tab = tab.clone();
    if let WorkspaceSessionTab::WorkspaceFile { path, .. } = &mut changed_tab {
        *path = "C:/workspace/renamed.txt".to_owned();
    }
    assert_eq!(
        workspace_file_action_endpoint(&id, Some(&changed_tab), &runtime),
        None
    );
}

/// Local/distance replication only includes the file path, without disclosing any information about the host ID or other endpoint metadata.
///
/// @author kongweiguang
#[test]
fn workspace_file_full_path_copies_path_without_target_identity() {
    let local = FileEndpoint::Local {
        path: "C:/workspace/notes.txt".into(),
    };
    assert_eq!(
        workspace_file_full_path(&local).as_deref(),
        Some("C:/workspace/notes.txt")
    );
    let remote = FileEndpoint::Remote {
        host_id: HostId::parse("ssh-host-1").expect("valid test host id"),
        path: RemotePath::parse("/srv/app/notes.txt").expect("valid remote path"),
    };
    assert_eq!(
        workspace_file_full_path(&remote).as_deref(),
        Some("/srv/app/notes.txt")
    );
}

/// The default Profile title only uses the cached loaded display name. When it is not ready, the localized fallback is retained. SSH still uses HostId for naming purposes.
///
/// @author kongweiguang
#[test]
fn terminal_tab_title_uses_localized_default_and_explicit_host_alias() {
    assert_eq!(
        terminal_tab_title(&TerminalTargetRequest::ProfileDefaultLocal, None),
        crate::locale::text("本地终端", "Local terminal")
    );

    let profile_title = terminal_tab_title(
        &TerminalTargetRequest::ProfileDefaultLocal,
        Some(gpui_kit::SharedString::from("PowerShell 7")),
    );
    assert_eq!(profile_title.to_string(), "PowerShell 7");

    let host_id = HostId::parse("ssh-host-1").expect("valid test host id");
    let target = TerminalTargetRequest::ExplicitHost {
        host_id: host_id.clone(),
        target: kerminal_core::model::sessions::SessionTarget::Ssh(
            kerminal_core::model::sessions::SshSessionTarget {
                host_id,
                working_directory: None,
                command: None,
            },
        ),
    };
    assert_eq!(
        terminal_tab_title(&target, Some(gpui_kit::SharedString::from("Fixture host"))).to_string(),
        "Fixture host"
    );
}

/// Automatic local tag names cannot override the shell title of the panel. The actual user name will still be displayed as specified.
///
/// @author kongweiguang
#[test]
fn localized_local_tab_title_keeps_shell_pane_title() {
    let target = kerminal_core::model::sessions::SessionTarget::Local(
        kerminal_core::model::sessions::LocalSessionTarget {
            program: OsString::from("pwsh.exe"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        },
    );

    assert!(is_generated_terminal_pane_title("本地终端", Some(&target)));
    assert!(is_generated_terminal_pane_title(
        "Local terminal",
        Some(&target)
    ));
    assert!(!is_generated_terminal_pane_title(
        "Shell tools",
        Some(&target)
    ));
}

/// Create a snapshot of the smallest typed workspace to avoid testing dependencies on the JSON codec or disk fixtures.
fn snapshot_with_tabs(tabs: Vec<WorkspaceSessionTab>) -> WorkspaceSessionSnapshot {
    WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: tabs.first().map(|tab| tab.id().clone()),
        focused_pane_id: None,
        selected_machine_id: None,
        terminal_tabs: tabs,
        terminal_panes: Vec::<WorkspaceSessionPane>::new(),
        tab_groups: BTreeMap::new(),
    }
}

/// Create a local workspace file called DTO, to centrally maintain consistency between the targets used in testing and the source contract.
fn local_workspace_file(id: TabId, access: WorkspaceFileAccess) -> WorkspaceSessionTab {
    WorkspaceSessionTab::WorkspaceFile {
        id,
        tab_group_id: None,
        title: "notes".to_owned(),
        machine_id: "local".to_owned(),
        target: WorkspaceTargetRef::Local { profile_id: None },
        path: "C:/workspace/notes.txt".to_owned(),
        root_path: None,
        access,
        source: WorkspaceFileSource::Local,
    }
}

/// The new YAML entry must inherit the read-only policy of the workspace. Duplicate registrations cannot replace existing resource descriptions.
///
/// @author kongweiguang
#[test]
fn new_compose_yaml_tab_retains_readonly_policy_and_rejects_duplicate_registration() {
    let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot_with_tabs(Vec::new()));
    let id = TabId::new();
    let mut tab = local_workspace_file(id.clone(), WorkspaceFileAccess::Readonly);
    if let WorkspaceSessionTab::WorkspaceFile { source, .. } = &mut tab {
        *source = WorkspaceFileSource::ComposeYaml;
    }
    assert!(runtime.register_pending_compose_yaml_tab(tab.clone()));
    assert!(!runtime.register_pending_compose_yaml_tab(tab));
    assert_eq!(
        runtime.restore_state(&id),
        Some(&WorkspaceFileRestoreState::Pending)
    );
    assert!(
        runtime.workspace_file_requires_readonly(&FileEndpoint::Local {
            path: "C:/workspace/notes.txt".into(),
        })
    );
}

/// The dedicated entry for Compose cannot be bypassed by writable files or general file aliases. Resources are not lost before the snapshot is installed.
///
/// @author kongweiguang
#[test]
fn compose_yaml_registration_rejects_editable_or_non_compose_descriptors() {
    let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot_with_tabs(Vec::new()));
    let mut editable = local_workspace_file(TabId::new(), WorkspaceFileAccess::Editable);
    if let WorkspaceSessionTab::WorkspaceFile { source, .. } = &mut editable {
        *source = WorkspaceFileSource::ComposeYaml;
    }
    assert!(!runtime.register_pending_compose_yaml_tab(editable));
    assert!(
        !runtime.register_pending_compose_yaml_tab(local_workspace_file(
            TabId::new(),
            WorkspaceFileAccess::Readonly,
        ))
    );
    assert!(runtime.pending_tab_ids().is_empty());
}

/// The mapping rules retain the SSH host identity and absolute POSIX paths. The target is not inferred from the label “machineId”.
#[test]
fn workspace_file_ssh_target_maps_to_remote_endpoint() {
    let host_id = HostId::parse("ssh-host-1").expect("valid test host id");
    let endpoint = workspace_file_endpoint_parts(
        &WorkspaceTargetRef::Ssh {
            host_id: host_id.clone(),
        },
        "/srv/app/config.toml",
        WorkspaceFileSource::Sftp,
    )
    .expect("valid SSH file target");

    assert_eq!(
        endpoint,
        FileEndpoint::Remote {
            host_id,
            path: RemotePath::parse("/srv/app/config.toml").expect("valid remote path"),
        }
    );
}

/// Container path mapping retains both the saved runtime information and container IDs. It does not implicitly convert them to Docker format.
#[test]
fn workspace_file_container_target_preserves_podman_runtime() {
    let host_id = HostId::parse("ssh-host-1").expect("valid test host id");
    let endpoint = workspace_file_endpoint_parts(
        &WorkspaceTargetRef::DockerContainer {
            host_id: host_id.clone(),
            container_id: "container-7".to_owned(),
            runtime: WorkspaceContainerRuntime::Podman,
            container_name: Some("api".to_owned()),
            user: None,
            workdir: None,
        },
        "/etc/app/config.toml",
        WorkspaceFileSource::Container,
    )
    .expect("valid container file target");

    assert_eq!(
        endpoint,
        FileEndpoint::Container {
            host_id: Some(host_id),
            runtime: ContainerRuntime::Podman,
            container_id: "container-7".to_owned(),
            path: RemotePath::parse("/etc/app/config.toml").expect("valid container path"),
        }
    );
}

/// Targets that cannot be safely resolved and temporary external hosts should not be silently fallback to local or selected hosts.
///
/// @author kongweiguang
#[test]
fn unavailable_and_external_targets_are_rejected() {
    let unavailable = WorkspaceTargetRef::Unavailable {
        raw: serde_json::json!({ "kind": "ssh" }),
        reason: WorkspaceTargetUnavailableReason::InvalidHostId,
    };
    assert_eq!(
        workspace_file_endpoint_parts(&unavailable, "/tmp/notes.txt", WorkspaceFileSource::Sftp,),
        Err(WorkspaceFileRestoreIssue::Unavailable(
            WorkspaceTargetUnavailableReason::InvalidHostId
        ))
    );

    assert_eq!(
        workspace_file_endpoint_parts(
            &WorkspaceTargetRef::Telnet {
                host_id: HostId::parse("telnet-host-1").expect("valid test host id"),
            },
            "/tmp/notes.txt",
            WorkspaceFileSource::Sftp,
        ),
        Err(WorkspaceFileRestoreIssue::UnsupportedTarget)
    );

    let external_id = HostId::parse("external:session-1").expect("valid opaque test id");
    assert_eq!(
        workspace_file_endpoint_parts(
            &WorkspaceTargetRef::Ssh {
                host_id: external_id,
            },
            "/tmp/notes.txt",
            WorkspaceFileSource::Sftp,
        ),
        Err(WorkspaceFileRestoreIssue::ExternalTarget)
    );
}

/// SFTP dual-panel restoration strictly relies on using the persistent values of the locked left-host, right-directory, and initially selected items.
#[test]
fn sftp_transfer_restores_both_endpoints_and_selection() {
    let previous_left = HostId::parse("previous-left").expect("valid test host id");
    let locked_left = HostId::parse("locked-left").expect("valid test host id");
    let right_host = HostId::parse("right-host").expect("valid test host id");
    let tab = WorkspaceSessionTab::SftpTransfer {
        id: TabId::new(),
        tab_group_id: None,
        title: "SFTP".to_owned(),
        machine_id: "legacy-machine".to_owned(),
        left_host_id: Some(previous_left),
        locked_left_host_id: Some(locked_left.clone()),
        right_host_id: Some(right_host.clone()),
        external_launch_id: None,
        initial_left_path: None,
        initial_right_path: Some("/srv/releases".to_owned()),
        initial_right_selection: Some("release.tar".to_owned()),
    };

    let endpoints =
        sftp_transfer_endpoints(&tab, Path::new("C:/workspace")).expect("persisted SFTP endpoints");

    assert_eq!(
        endpoints.left,
        FileEndpoint::Remote {
            host_id: locked_left.clone(),
            path: RemotePath::parse("/").expect("root path"),
        }
    );
    assert_eq!(
        endpoints.right,
        Some(FileEndpoint::Remote {
            host_id: right_host,
            path: RemotePath::parse("/srv/releases").expect("right path"),
        })
    );
    assert_eq!(endpoints.locked_left_host_id, Some(locked_left));
    assert_eq!(
        endpoints.initial_right_selection.as_deref(),
        Some("release.tar")
    );
}

/// Create a new SFTP tag to define the target host, remote path, and local starting directory. Also, create a separate instance ready for restoration.
///
/// @author kongweiguang
#[test]
fn new_host_transfer_tab_preserves_exact_host_path_and_pending_tab_identity() {
    let tab_id = TabId::parse("new-transfer-tab").expect("valid tab id");
    let host_id = HostId::parse("requested-ssh-host").expect("valid host id");
    let remote_path = RemotePath::parse("/srv/releases").expect("valid remote path");
    let tab = sftp_transfer_tab_for_host(
        tab_id.clone(),
        host_id.clone(),
        Some("C:/Users/example/Downloads".to_owned()),
        &remote_path,
        "Transfer · Build host",
    );
    let WorkspaceSessionTab::SftpTransfer {
        right_host_id,
        initial_left_path,
        initial_right_path,
        left_host_id,
        locked_left_host_id,
        external_launch_id,
        ..
    } = &tab
    else {
        panic!("new host transfer must use the existing SftpTransfer descriptor");
    };
    assert_eq!(right_host_id.as_ref(), Some(&host_id));
    assert_eq!(
        initial_left_path.as_deref(),
        Some("C:/Users/example/Downloads")
    );
    assert_eq!(initial_right_path.as_deref(), Some("/srv/releases"));
    assert!(left_host_id.is_none());
    assert!(locked_left_host_id.is_none());
    assert!(external_launch_id.is_none());

    let existing_id = TabId::parse("existing-transfer-tab").expect("valid existing tab id");
    let existing = sftp_transfer_tab_for_host(
        existing_id.clone(),
        HostId::parse("existing-ssh-host").expect("valid existing host id"),
        None,
        &RemotePath::parse("/").expect("valid root path"),
        "Existing transfer",
    );
    let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot_with_tabs(vec![existing]));
    assert!(runtime.register_pending_sftp_transfer_tab(tab.clone()));
    assert_eq!(
        runtime.pending_tab_ids(),
        vec![existing_id.clone(), tab_id.clone()]
    );
    assert_eq!(
        runtime.restore_state(&tab_id),
        Some(&WorkspaceFileRestoreState::Pending)
    );
    assert!(!runtime.register_pending_sftp_transfer_tab(tab));
    assert_eq!(runtime.pending_tab_ids(), vec![existing_id, tab_id]);
}

/// The previous description of SFTP lacked a mechanism for restoring the connection to its initial state when the target on the right side was missing. Additionally, temporary connections could not be considered as recoverable connections at all.
///
/// @author kongweiguang
#[test]
fn sftp_transfer_local_path_and_ephemeral_target_are_handled_explicitly() {
    let local_tab = WorkspaceSessionTab::SftpTransfer {
        id: TabId::new(),
        tab_group_id: None,
        title: "Local transfer".to_owned(),
        machine_id: "legacy-machine".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: Some(HostId::parse("right-host").expect("valid test host id")),
        external_launch_id: None,
        initial_left_path: Some("C:/Users/alice/Downloads".to_owned()),
        initial_right_path: Some("C:/downloads".to_owned()),
        initial_right_selection: None,
    };
    let local = sftp_transfer_endpoints(&local_tab, Path::new("C:/workspace"))
        .expect("local left endpoint and remote right endpoint");
    assert_eq!(
        local.left,
        FileEndpoint::Local {
            path: "C:/Users/alice/Downloads".into()
        }
    );

    let local_pair_tab = WorkspaceSessionTab::SftpTransfer {
        id: TabId::new(),
        tab_group_id: None,
        title: "Local transfer".to_owned(),
        machine_id: "sftp-transfer".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: None,
        external_launch_id: None,
        initial_left_path: None,
        initial_right_path: None,
        initial_right_selection: None,
    };
    let local_pair = sftp_transfer_endpoints(&local_pair_tab, Path::new("C:/workspace"))
        .expect("hostless transfer workspace keeps an unselected right side");
    assert_eq!(
        local_pair.left,
        FileEndpoint::Local {
            path: "C:/workspace".into()
        }
    );
    assert_eq!(local_pair.right, None);

    let external_tab = WorkspaceSessionTab::SftpTransfer {
        id: TabId::new(),
        tab_group_id: None,
        title: "Transient".to_owned(),
        machine_id: "external:session-1".to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: None,
        external_launch_id: Some("launch-1".to_owned()),
        initial_left_path: None,
        initial_right_path: None,
        initial_right_selection: None,
    };
    assert_eq!(
        sftp_transfer_endpoints(&external_tab, Path::new("C:/workspace")),
        Err(WorkspaceFileRestoreIssue::ExternalTarget)
    );
}

/// The right side shows a combination of v3 versions where the local machine’s version is different from the selected version. The old lock mechanism only applies to the initial state; it will be removed after the next change occurs.
///
/// @author kongweiguang
#[test]
fn transfer_descriptor_roundtrips_local_remote_and_unselected_targets() {
    let left_host = HostId::parse("new-left").expect("valid host");
    let old_host = HostId::parse("old-left").expect("valid host");
    let right_host = HostId::parse("new-right").expect("valid host");
    let mut tab = WorkspaceSessionTab::SftpTransfer {
        id: TabId::new(),
        tab_group_id: None,
        title: "My transfer".to_owned(),
        machine_id: "old-left".to_owned(),
        left_host_id: None,
        locked_left_host_id: Some(old_host),
        right_host_id: Some(right_host.clone()),
        external_launch_id: None,
        initial_left_path: Some("/old".to_owned()),
        initial_right_path: Some("/old-right".to_owned()),
        initial_right_selection: Some("stale-file".to_owned()),
    };
    let left = FileEndpoint::Remote {
        host_id: left_host,
        path: RemotePath::parse("/srv/source").expect("valid path"),
    };
    let remote_right = FileEndpoint::Remote {
        host_id: right_host,
        path: RemotePath::parse("/srv/destination").expect("valid path"),
    };
    let local_right = FileEndpoint::Local {
        path: "C:/destination".into(),
    };

    for right in [Some(remote_right), Some(local_right), None] {
        update_sftp_transfer_descriptor(&mut tab, &left, &right).expect("persistable endpoints");
        let restored = sftp_transfer_endpoints(&tab, Path::new("C:/workspace"))
            .expect("updated descriptor restores");
        assert_eq!(restored.left, left);
        assert_eq!(restored.right, right);
        assert!(restored.locked_left_host_id.is_none());
        assert!(restored.initial_right_selection.is_none());
        assert_eq!(tab.title(), "My transfer");
    }
}

/// Do not refer to temporary connections as “recoverable hosts”. If the verification fails, the original tag description must be modified completely.
///
/// @author kongweiguang
#[test]
fn transfer_descriptor_rejects_temporary_target_without_mutating_tab() {
    let host = HostId::parse("saved-host").expect("valid host");
    let mut tab = sftp_transfer_tab_for_host(
        TabId::new(),
        host,
        None,
        &RemotePath::parse("/").expect("root"),
        "Transfer",
    );
    let original = tab.clone();
    let left = FileEndpoint::Local {
        path: "C:/source".into(),
    };
    let right = Some(FileEndpoint::Remote {
        host_id: HostId::parse("external:temporary").expect("external identity"),
        path: RemotePath::parse("/tmp").expect("valid path"),
    });
    assert!(update_sftp_transfer_descriptor(&mut tab, &left, &right).is_err());
    assert_eq!(tab, original);
}

/// The read-only policy takes a strict value among the tags of multiple workpaces at the same endpoint, and cannot be relaxed by editable aliases.
#[test]
fn duplicate_workspace_file_endpoint_keeps_readonly_alias() {
    let editable_id = TabId::new();
    let readonly_id = TabId::new();
    let snapshot = snapshot_with_tabs(vec![
        local_workspace_file(editable_id, WorkspaceFileAccess::Editable),
        local_workspace_file(readonly_id, WorkspaceFileAccess::Readonly),
    ]);
    let runtime = WorkspaceFileRuntime::from_snapshot(&snapshot);
    let endpoint = FileEndpoint::Local {
        path: "C:/workspace/notes.txt".into(),
    };

    assert!(runtime.workspace_file_requires_readonly(&endpoint));
}

/// Both from two different sources and those in a state of failure can be reused as complete endpoints. However, paths with the same name from other hosts cannot be merged together.
///
/// @author kongweiguang
#[test]
fn pending_and_failed_file_descriptors_match_endpoint_across_sources() {
    let host = HostId::parse("host-a").unwrap();
    let endpoint = FileEndpoint::Remote {
        host_id: host.clone(),
        path: RemotePath::parse("/srv/compose.yaml").unwrap(),
    };
    let other_host = FileEndpoint::Remote {
        host_id: HostId::parse("host-b").unwrap(),
        path: RemotePath::parse("/srv/compose.yaml").unwrap(),
    };
    for (source, access) in [
        (WorkspaceFileSource::Sftp, WorkspaceFileAccess::Editable),
        (
            WorkspaceFileSource::ComposeYaml,
            WorkspaceFileAccess::Readonly,
        ),
    ] {
        let id = TabId::new();
        let tab = WorkspaceSessionTab::WorkspaceFile {
            id: id.clone(),
            tab_group_id: None,
            title: "compose.yaml".to_owned(),
            machine_id: host.as_str().to_owned(),
            target: WorkspaceTargetRef::Ssh {
                host_id: host.clone(),
            },
            path: "/srv/compose.yaml".to_owned(),
            root_path: None,
            access,
            source,
        };
        let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot_with_tabs(vec![tab]));
        assert_eq!(runtime.tab_for_endpoint(&endpoint), Some(id.clone()));
        assert_eq!(runtime.tab_for_endpoint(&other_host), None);
        runtime.set_result(
            &id,
            Err((
                crate::features::workspace_controller::WorkspaceRestoreFailure::ResourceFailure,
                "fixture restore failure".into(),
            )),
        );
        assert_eq!(runtime.tab_for_endpoint(&endpoint), Some(id));
        assert_eq!(runtime.tab_for_endpoint(&other_host), None);
    }
}

/// The snapshot is only allowed during the first installation. If the root is not disabled before closing the gate, replacement will be refused, and the original TabId mapping will remain intact.
#[test]
fn snapshot_replacement_is_rejected_without_close_gate() {
    let first_id = TabId::new();
    let second_id = TabId::new();
    let first_snapshot = snapshot_with_tabs(vec![local_workspace_file(
        first_id.clone(),
        WorkspaceFileAccess::Editable,
    )]);
    let second_snapshot = snapshot_with_tabs(vec![local_workspace_file(
        second_id,
        WorkspaceFileAccess::Editable,
    )]);
    let mut runtime = WorkspaceFileRuntime::default();

    runtime
        .install_snapshot(&first_snapshot)
        .expect("initial load may install the snapshot");
    assert!(runtime.install_snapshot(&second_snapshot).is_err());
    assert_eq!(runtime.pending_tab_ids(), vec![first_id]);
}

/// The failed items will only re-enter the Pending state after receiving an explicit retry request, to avoid infinite reconnections caused by the render driver.
#[test]
fn retry_changes_failed_tab_back_to_pending() {
    let tab_id = TabId::new();
    let snapshot = snapshot_with_tabs(vec![local_workspace_file(
        tab_id.clone(),
        WorkspaceFileAccess::Editable,
    )]);
    let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot);
    runtime.set_result(
        &tab_id,
        Err((
            crate::features::workspace_controller::WorkspaceRestoreFailure::ResourceFailure,
            "temporarily unavailable".into(),
        )),
    );

    assert!(runtime.retry_failed_tab(&tab_id));
    assert_eq!(
        runtime.restore_state(&tab_id),
        Some(&WorkspaceFileRestoreState::Pending)
    );
}

/// The local container does not have a host identity that can be used for persistent recovery. Therefore, the explicit retry must use the actual endpoint of the current runtime.
///
/// @author kongweiguang
#[test]
fn transient_file_retry_keeps_the_original_endpoint() {
    let tab_id = TabId::new();
    let mut tab = local_workspace_file(tab_id.clone(), WorkspaceFileAccess::Editable);
    if let WorkspaceSessionTab::WorkspaceFile { source, .. } = &mut tab {
        *source = kerminal_core::workspace::WorkspaceFileSource::Container;
    }
    let endpoint = FileEndpoint::Container {
        host_id: None,
        runtime: kerminal_core::model::files::ContainerRuntime::Docker,
        container_id: "ephemeral-container".to_owned(),
        path: RemotePath::parse("/etc/app.txt").expect("fixture path"),
    };
    let mut runtime = WorkspaceFileRuntime::from_snapshot(&snapshot_with_tabs(Vec::new()));
    assert!(runtime.register_open_file_tab(tab, endpoint.clone(), None, true));
    runtime.set_result(
        &tab_id,
        Err((
            crate::features::workspace_controller::WorkspaceRestoreFailure::ResourceFailure,
            "temporarily unavailable".into(),
        )),
    );
    assert!(runtime.retry_failed_tab(&tab_id));
    assert_eq!(runtime.file_endpoint(&tab_id), Some(endpoint));
    assert!(runtime.transient_tab_ids().contains(&tab_id));
}

/// The editor only accepts endpoints that are still open. For late-filed files, it is not possible to reopen the closed files.
///
/// @author kongweiguang
#[test]
fn editor_activation_projection_rejects_closed_endpoint() {
    let open_endpoint = FileEndpoint::Local {
        path: "C:/workspace/open.txt".into(),
    };
    let closed_endpoint = FileEndpoint::Local {
        path: "C:/workspace/closed.txt".into(),
    };
    let projection = EditorWorkspaceProjection {
        revision: 1,
        tabs: vec![EditorTabProjection {
            endpoint: open_endpoint.clone(),
            title: "open.txt".to_owned(),
            dirty: false,
            readonly: false,
            loading: false,
            active: true,
        }],
        active_endpoint: Some(open_endpoint.clone()),
    };

    assert!(editor_projection_contains_endpoint(
        &projection,
        &open_endpoint
    ));
    assert!(!editor_projection_contains_endpoint(
        &projection,
        &closed_endpoint
    ));
    assert!(!should_return_to_terminal_after_editor_close(
        CenterPanel::Editor,
        &projection,
        true,
    ));
}

/// The last temporary file is closed, restoring the original terminal state. However, the empty initial projection, as well as all other pages and file-type tabs, cannot take over as the current focus of the navigation interface.
///
/// @author kongweiguang
#[test]
fn empty_editor_projection_returns_only_to_the_existing_selected_terminal() {
    let projection = EditorWorkspaceProjection {
        revision: 2,
        tabs: Vec::new(),
        active_endpoint: None,
    };
    assert!(should_return_to_terminal_after_editor_close(
        CenterPanel::Editor,
        &projection,
        true,
    ));
    assert!(!should_return_to_terminal_after_editor_close(
        CenterPanel::Connections,
        &projection,
        true,
    ));
    assert!(!should_return_to_terminal_after_editor_close(
        CenterPanel::Editor,
        &projection,
        false,
    ));
}

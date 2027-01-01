//! Test the target conversion from Operations to Root File Panel.
//!
//! @author kongweiguang

use kerminal_core::model::{
    connections::RemoteShellDialect,
    files::{ContainerRuntime, FileEndpoint, FilePathError},
    identity::HostId,
    operations::{ContainerTarget, TmuxTarget},
    sessions::{LocalSessionTarget, SessionTarget, SshSessionTarget},
};
use kerminal_core::workspace::WorkspaceTargetRef;
use kerminal_core::workspace::WorkspaceTmuxBinding;

use super::{
    WorkspaceTerminalOpenKind, container_exec_intent, container_file_endpoint,
    is_host_file_endpoint, tmux_attach_command, tmux_binding_matches_request,
    tmux_binding_target_ref, tmux_detach_key_events, tmux_local_shell_is_wsl,
    tmux_target_matches_terminal, valid_quickref_text,
};
use crate::features::operations::TmuxAttachTarget;

/// Container file routing retains the explicit host/runtime/container structure, while ensuring that POSIX paths are standardized.
#[test]
fn container_endpoint_preserves_explicit_target_and_normalizes_path() {
    let target = ContainerTarget {
        host_id: Some(HostId::parse("host-a").expect("valid host id")),
        runtime: ContainerRuntime::Podman,
        container_id: "container-1".to_owned(),
    };

    let endpoint = container_file_endpoint(&target, "/workspace//./src/main.rs")
        .expect("valid container path");

    assert_eq!(
        endpoint,
        FileEndpoint::Container {
            host_id: target.host_id,
            runtime: ContainerRuntime::Podman,
            container_id: "container-1".to_owned(),
            path: kerminal_core::model::files::RemotePath::parse("/workspace/src/main.rs")
                .expect("normalized path"),
        }
    );
}
/// Empty paths and control characters must be rejected before entering the FilesPane, to prevent invalid paths from being considered as successful navigations.
#[test]
fn container_endpoint_rejects_empty_and_control_paths() {
    let target = ContainerTarget {
        host_id: None,
        runtime: ContainerRuntime::Docker,
        container_id: "local-container".to_owned(),
    };

    assert_eq!(
        container_file_endpoint(&target, ""),
        Err(FilePathError::Empty)
    );
    assert_eq!(
        container_file_endpoint(&target, "/tmp/\u{7}/file"),
        Err(FilePathError::ControlCharacter)
    );
}

/// The exec pane retains the complete argv and explicit container targets, and is always excluded from persistent recovery from the workspace.
#[test]
fn container_exec_intent_is_explicit_and_transient() {
    let target = ContainerTarget {
        host_id: Some(HostId::parse("host-a").expect("valid host id")),
        runtime: ContainerRuntime::Podman,
        container_id: "container-1".to_owned(),
    };
    let command = vec!["sh".to_owned(), "-lc".to_owned(), "printf hello".to_owned()];

    let intent = container_exec_intent(&target, &command);

    assert!(intent.transient);
    assert_eq!(
        intent.pane.mode,
        kerminal_core::workspace::WorkspacePaneMode::Container
    );
    assert_eq!(intent.pane.shell.as_deref(), Some("sh"));
    assert_eq!(intent.pane.args.as_deref(), Some(&command[1..]));
    assert_eq!(intent.pane.remote_host_id, target.host_id);
    assert_eq!(intent.pane.container_id.as_deref(), Some("container-1"));
    assert!(matches!(
        intent.kind,
        WorkspaceTerminalOpenKind::ContainerExec {
            target: actual_target,
            command: actual_command,
        } if actual_target == target && actual_command == command
    ));
}

/// The tmux request must match both the current SSH transport and the persistent host reference simultaneously, to avoid conflicts between the panel’s selection and the terminal’s focus.
///
/// @author kongweiguang
#[test]
fn tmux_target_requires_exact_focused_ssh_host() {
    let host = HostId::parse("host-a").expect("valid host id");
    let target = TmuxTarget {
        host_id: Some(host.clone()),
        ..TmuxTarget::default()
    };
    let actual = SessionTarget::Ssh(SshSessionTarget {
        host_id: host.clone(),
        working_directory: None,
        command: None,
    });
    let persisted = WorkspaceTargetRef::Ssh {
        host_id: host.clone(),
    };

    assert!(tmux_target_matches_terminal(&target, &actual, &persisted));
    assert!(!tmux_target_matches_terminal(
        &TmuxTarget {
            host_id: Some(HostId::parse("host-b").expect("valid host id")),
            ..TmuxTarget::default()
        },
        &actual,
        &persisted,
    ));
    assert!(!tmux_target_matches_terminal(
        &TmuxTarget::default(),
        &actual,
        &persisted,
    ));
}

/// The tmux on this machine only supports matching profiles that use the same Local Transport mechanism. Default values cannot replace explicit profiles.
///
/// @author kongweiguang
#[test]
fn tmux_target_accepts_only_exact_focused_local_profile() {
    let target = TmuxTarget {
        profile_id: Some("profile-local".to_owned()),
        ..TmuxTarget::default()
    };
    let actual = SessionTarget::Local(LocalSessionTarget {
        program: "pwsh.exe".into(),
        args: Vec::new(),
        working_directory: None,
        environment: Default::default(),
    });
    let persisted = WorkspaceTargetRef::Local {
        profile_id: Some("profile-local".to_owned()),
    };

    assert!(tmux_target_matches_terminal(&target, &actual, &persisted));
    assert!(!tmux_target_matches_terminal(
        &TmuxTarget::default(),
        &actual,
        &persisted,
    ));
    assert!(!tmux_target_matches_terminal(
        &TmuxTarget {
            profile_id: Some("profile-other".to_owned()),
            ..TmuxTarget::default()
        },
        &actual,
        &persisted,
    ));
    assert!(!tmux_target_matches_terminal(
        &target,
        &actual,
        &WorkspaceTargetRef::Local { profile_id: None },
    ));
}

/// The "Attach typed binding" operation must refuse any changes to local settings or SSH connections. This is necessary to prevent commands from being sent to the new target.
///
/// @author kongweiguang
#[test]
fn tmux_attach_binding_rejects_cross_target_and_retargeted_profile() {
    let local = TmuxAttachTarget::Local {
        profile_id: Some("profile-local".to_owned()),
    };
    let local_tmux = local.to_tmux_target();

    assert_eq!(local.host_id(), None);
    assert!(local.matches_tmux_target(&local_tmux));
    assert!(!local.matches_tmux_target(&TmuxTarget::default()));
    assert!(!local.matches_tmux_target(&TmuxTarget {
        host_id: Some(HostId::parse("host-a").expect("valid host id")),
        ..TmuxTarget::default()
    }));

    let ssh = TmuxAttachTarget::Ssh {
        host_id: HostId::parse("host-a").expect("valid host id"),
    };
    assert!(!ssh.matches_tmux_target(&local_tmux));
}

/// The local target uses the host’s tmux executor, so starting a WSL pane directly cannot carry out commands related to the host session.
///
/// @author kongweiguang
#[test]
fn tmux_local_binding_does_not_claim_wsl_execution() {
    assert!(tmux_local_shell_is_wsl(std::ffi::OsStr::new("wsl.exe")));
    assert!(tmux_local_shell_is_wsl(std::ffi::OsStr::new(
        r"C:\Windows\System32\wsl.exe"
    )));
    assert!(!tmux_local_shell_is_wsl(std::ffi::OsStr::new("pwsh.exe")));
    assert!(!tmux_local_shell_is_wsl(std::ffi::OsStr::new(
        "powershell.exe"
    )));
}

/// The POSIX attach function only accepts the `$N` ID returned by the service. This ID is then encoded into binary, socket, and ID parameters respectively.
///
/// @author kongweiguang
#[test]
fn tmux_attach_command_preserves_posix_encoding() {
    let target = TmuxTarget {
        host_id: Some(HostId::parse("host-a").expect("valid host id")),
        socket_name: Some("shared socket".to_owned()),
        tmux_path: Some("/opt/kerminal's tmux".to_owned()),
        ..TmuxTarget::default()
    };

    assert_eq!(
        tmux_attach_command(&target, "$17", RemoteShellDialect::Posix).as_deref(),
        Some("'/opt/kerminal'\\''s tmux' '-L' 'shared socket' 'attach-session' '-t' '$17'")
    );
    assert!(tmux_attach_command(&target, "'$17; rm -rf /", RemoteShellDialect::Posix).is_none());
}

/// In PowerShell, paths containing spaces or single quotes must be specified by calling the appropriate operators. Additionally, `$0` should be treated as a literal value.
///
/// @author kongweiguang
#[test]
fn tmux_attach_command_encodes_powershell_and_keeps_session_id_literal() {
    let target = TmuxTarget {
        tmux_path: Some(r"C:\Program Files\Kerminal's\tmux.exe".to_owned()),
        ..TmuxTarget::default()
    };

    assert_eq!(
        tmux_attach_command(&target, "$0", RemoteShellDialect::PowerShell).as_deref(),
        Some("& 'C:\\Program Files\\Kerminal''s\\tmux.exe' 'attach-session' '-t' '$0'")
    );
}

/// Unknown dialects (including those that cannot be distinguished) should not be referenced safely. Such dialects must be rejected before they can be used in any operations.
///
/// @author kongweiguang
#[test]
fn tmux_attach_rejects_unknown_shell_dialect() {
    assert!(
        tmux_attach_command(&TmuxTarget::default(), "$0", RemoteShellDialect::Unknown).is_none()
    );
}

/// Dual socket configurations cannot generate the attach command, to avoid sending sessions to a confusing tmux server.
///
/// @author kongweiguang
#[test]
fn tmux_attach_rejects_conflicting_socket_target() {
    let target = TmuxTarget {
        socket_name: Some("named".to_owned()),
        socket_path: Some("/tmp/socket".to_owned()),
        ..TmuxTarget::default()
    };

    assert!(tmux_attach_command(&target, "$1", RemoteShellDialect::Posix).is_none());
    assert_eq!(tmux_binding_target_ref(&target), None);
}
/// The Compose file bridge only supports host file systems. Container paths must be directed through the dedicated entry points for containers.
#[test]
fn compose_config_accepts_only_local_or_remote_endpoints() {
    assert!(is_host_file_endpoint(&FileEndpoint::Local {
        path: std::path::PathBuf::from("C:/compose.yaml"),
    }));
    assert!(is_host_file_endpoint(&FileEndpoint::Remote {
        host_id: HostId::parse("host-a").expect("valid host id"),
        path: kerminal_core::model::files::RemotePath::parse("/srv/compose.yaml")
            .expect("valid remote path"),
    }));
    assert!(!is_host_file_endpoint(&FileEndpoint::Container {
        host_id: None,
        runtime: ContainerRuntime::Docker,
        container_id: "local-container".to_owned(),
        path: kerminal_core::model::files::RemotePath::parse("/compose.yaml")
            .expect("valid container path"),
    }));
}

/// The tmux quickref only sends those sessions, hosts/profiles, and socket connections that were saved during the same attach operation.
#[test]
fn tmux_quickref_requires_exact_persisted_target_and_session() {
    let target = TmuxTarget {
        host_id: Some(HostId::parse("host-a").expect("valid host id")),
        socket_name: Some("kerminal".to_owned()),
        ..TmuxTarget::default()
    };
    let binding = WorkspaceTmuxBinding {
        target_ref: "ssh:host-a|L:kerminal".to_owned(),
        session_id: "$1".to_owned(),
        session_name: "work".to_owned(),
        attached_at: "2026-10-17T00:00:00Z".to_owned(),
        socket_name: Some("kerminal".to_owned()),
        socket_path: None,
    };

    assert!(tmux_binding_matches_request(&binding, &target, "$1"));
    assert!(!tmux_binding_matches_request(&binding, &target, "$2"));
    assert!(!tmux_binding_matches_request(
        &binding,
        &TmuxTarget {
            host_id: Some(HostId::parse("host-b").expect("valid host id")),
            socket_name: Some("kerminal".to_owned()),
            ..TmuxTarget::default()
        },
        "$1"
    ));
}

/// The Quickref payload includes checks to prevent multiple lines of shell injections. Additionally, keyboard shortcuts are limited to Ctrl+B, with one additional visible key being allowed.
#[test]
fn tmux_quickref_payload_is_single_action() {
    assert!(valid_quickref_text(
        "tmux ls",
        super::TmuxQuickrefKind::Command
    ));
    assert!(!valid_quickref_text(
        "tmux ls\nrm -rf /",
        super::TmuxQuickrefKind::Command
    ));
    assert!(valid_quickref_text(
        "\u{2}d",
        super::TmuxQuickrefKind::Shortcut
    ));
    assert!(!valid_quickref_text("d", super::TmuxQuickrefKind::Shortcut));
    assert!(!valid_quickref_text(
        "\u{2}dd",
        super::TmuxQuickrefKind::Shortcut
    ));
}

/// It has been verified that these shortcut options indeed generate actual terminal bytes. In the
/// legacy mode, raw characters were sometimes lost without any notifications; only the prefixes
/// were actually written to the file. Additionally, character events must retain their Kitty
/// encoding, and no new lines should be added during the submission process.
///
/// @author kongweiguang
#[test]
fn tmux_shortcut_character_reaches_legacy_and_kitty_encoders() {
    use kerminal_terminal::{TerminalModes, input::encode_input};
    for key in ['d', '%', '"'] {
        let event = super::tmux_shortcut_key_event(key);
        assert_eq!(
            encode_input(&event, TerminalModes::default()),
            Some(key.to_string().into_bytes())
        );
        let kitty = TerminalModes {
            kitty_keyboard_flags: 0b01000,
            ..TerminalModes::default()
        };
        let encoded = encode_input(&event, kitty).expect("Kitty character must encode");
        assert!(encoded.starts_with(b"\x1b["));
        assert!(!encoded.contains(&b'\r'));
        assert!(!encoded.contains(&b'\n'));
    }
}

/// After the separation action is encoded, each byte must match exactly with the Ctrl-B+d sent by the main client. Additionally, the result cannot become a detach-client command.
///
/// @author kongweiguang
#[test]
fn tmux_detach_sequence_encodes_ctrl_b_then_d() {
    use kerminal_terminal::{TerminalModes, input::encode_input};

    let events = tmux_detach_key_events();
    assert_eq!(
        encode_input(&events[0], TerminalModes::default()),
        Some(vec![0x02])
    );
    assert_eq!(
        encode_input(&events[1], TerminalModes::default()),
        Some(b"d".to_vec())
    );
}

/// The status of tmux during operation only converges after an updated authoritative snapshot is available: active sessions are retained, names are synchronized, and sessions that have been abandoned or ended are automatically cleared.
///
/// @author kongweiguang
#[test]
fn runtime_tmux_attachment_reconciles_with_authoritative_snapshots() {
    use kerminal_core::model::identity::{PaneId, SessionId};
    use kerminal_core::model::operations::TmuxSession;
    use std::collections::HashMap;

    let host_a = HostId::parse("host-a").expect("valid host id");
    let host_b = HostId::parse("host-b").expect("valid host id");
    let target_a = TmuxTarget {
        host_id: Some(host_a.clone()),
        ..TmuxTarget::default()
    };
    let target_b = TmuxTarget {
        host_id: Some(host_b),
        ..TmuxTarget::default()
    };
    let pane_id = PaneId::new();
    let mut attachments = HashMap::new();
    attachments.insert(
        pane_id.clone(),
        super::RuntimeTmuxAttachment {
            session_id: SessionId::new(),
            session_generation: 2,
            observed_tmux_snapshot_generation: 3,
            binding: WorkspaceTmuxBinding {
                target_ref: "ssh:host-a".to_owned(),
                session_id: "$0".to_owned(),
                session_name: "old-name".to_owned(),
                attached_at: String::new(),
                socket_name: None,
                socket_path: None,
            },
        },
    );

    // 1. Old snapshots that are equal to or earlier than the attachment moment should not be cleared from the newly created attachment state.
    assert!(!super::reconcile_runtime_tmux_attachments_map(
        &mut attachments,
        &target_a,
        3,
        &[],
    ));
    assert!(attachments.contains_key(&pane_id));

    // 2. The snapshots of other hosts do not affect the current host's attachment state.
    assert!(!super::reconcile_runtime_tmux_attachments_map(
        &mut attachments,
        &target_b,
        4,
        &[],
    ));
    assert!(attachments.contains_key(&pane_id));

    // 3. The new snapshot shows that it is still attached and has been renamed: Keep the attached state and synchronize with the latest name.
    let live_attached = TmuxSession {
        id: "$0".to_owned(),
        name: "renamed-work".to_owned(),
        attached: true,
        clients: 1,
        windows: 1,
        current_path: None,
        created_at: None,
        activity_at: None,
        target_ref: "ssh:host-a".to_owned(),
    };
    assert!(super::reconcile_runtime_tmux_attachments_map(
        &mut attachments,
        &target_a,
        4,
        std::slice::from_ref(&live_attached),
    ));
    assert_eq!(attachments[&pane_id].binding.session_name, "renamed-work");

    // 4. The new snapshot indicates that clients have disconnected (clients == 0): The attached state is automatically cleared to prevent any remnants from the exit button or nested checks.
    let detached = TmuxSession {
        attached: false,
        clients: 0,
        ..live_attached
    };
    assert!(super::reconcile_runtime_tmux_attachments_map(
        &mut attachments,
        &target_a,
        5,
        &[detached],
    ));
    assert!(!attachments.contains_key(&pane_id));
}

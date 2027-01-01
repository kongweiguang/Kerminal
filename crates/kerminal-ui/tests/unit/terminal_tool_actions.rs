//! Root window terminal log metadata projection test.
//!
//! @author kongweiguang

use super::{broadcast_binding_is_current, session_log_metadata, ui_binding_matches_context};
use kerminal_core::model::connections::RemoteShellDialect;
use kerminal_core::model::{
    identity::{PaneId, SessionId, TabId},
    sessions::{
        ContainerRuntime, ContainerSessionTarget, LocalSessionTarget, SerialSessionTarget,
        SessionInfo, SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget,
        TelnetSessionTarget, TerminalSize,
    },
};
use kerminal_core::sessions::{
    TerminalCommandAvailability, TerminalCommandContext, TerminalCommandUnavailableReason,
    UiSessionBinding,
};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

/// Log headers only use the local target’s shell and initial working directory; no attempt is made to parse the output of the execution into valid metadata.
#[test]
fn local_log_metadata_comes_from_the_session_target() {
    let session = session(SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("pwsh"),
        args: Vec::new(),
        working_directory: Some(PathBuf::from("work")),
        environment: BTreeMap::new(),
    }));

    assert_eq!(
        session_log_metadata(&session),
        ("pwsh".to_owned(), Some("work".to_owned()))
    );
}

/// Remote logging uses protocol headers and the working directory of the user’s request. It does not attempt to access the remote shell environment or guess paths automatically.
#[test]
fn ssh_log_metadata_preserves_explicit_remote_working_directory() {
    let session = session(SessionTarget::Ssh(SshSessionTarget {
        host_id: kerminal_core::model::identity::HostId::parse("host-a")
            .expect("valid fixture host id"),
        working_directory: Some(PathBuf::from("remote-work")),
        command: None,
    }));

    assert_eq!(
        session_log_metadata(&session),
        ("ssh".to_owned(), Some("remote-work".to_owned()))
    );
}

/// There is no protocol that allows for the confirmation of the working directory. Stable labels are used to ensure accuracy, and no fabricated values are used in the cwd field.
#[test]
fn non_shell_targets_do_not_invent_a_working_directory() {
    let telnet = session(SessionTarget::Telnet(TelnetSessionTarget {
        host: "example.test".to_owned(),
        port: 23,
    }));
    let serial = session(SessionTarget::Serial(SerialSessionTarget::new(
        PathBuf::from("COM1"),
    )));
    let container = session(SessionTarget::Container(ContainerSessionTarget {
        host_id: None,
        runtime: ContainerRuntime::Docker,
        container_id: "container-a".to_owned(),
        command: vec![OsString::from("sh")],
    }));

    assert_eq!(session_log_metadata(&telnet), ("telnet".to_owned(), None));
    assert_eq!(session_log_metadata(&serial), ("serial".to_owned(), None));
    assert_eq!(
        session_log_metadata(&container),
        ("container".to_owned(), None)
    );
}

/// The broadcast startup and each input rely on a complete binding registered through the UI. After the generation of reconnects changes, the old targets cannot be used anymore.
#[test]
fn broadcast_binding_rejects_missing_or_reconnected_registration() {
    let binding = ui_binding();
    assert!(broadcast_binding_is_current(&binding, Some(&binding)));

    let mut reconnected = binding.clone();
    reconnected.session_generation += 1;
    assert!(!broadcast_binding_is_current(&binding, Some(&reconnected)));
    assert!(!broadcast_binding_is_current(&binding, None));
}

/// When initiating verification, it is necessary to read-back the server-side owner and generation information. It is not allowed to use the same SessionId to cover up reconnection or ownership changes.
#[test]
fn broadcast_context_must_match_the_captured_ui_binding() {
    let binding = ui_binding();
    assert!(ui_binding_matches_context(
        &binding,
        &terminal_context(&binding)
    ));

    let mut reconnected = terminal_context(&binding);
    reconnected.session_generation += 1;
    assert!(!ui_binding_matches_context(&binding, &reconnected));

    let mut reassigned = terminal_context(&binding);
    reassigned.owner = SessionOwner::Mcp;
    assert!(!ui_binding_matches_context(&binding, &reassigned));

    let mut other_session = terminal_context(&binding);
    other_session.session_id = SessionId::parse("session-b").expect("valid fixture session id");
    assert!(!ui_binding_matches_context(&binding, &other_session));

    let mut agent_binding = binding.clone();
    agent_binding.owner = SessionOwner::Mcp;
    assert!(!ui_binding_matches_context(
        &agent_binding,
        &terminal_context(&agent_binding)
    ));
}

/// Create a UI pane binding using the new identifier. Test the system without relying on fixed UUIDs or actual runtime state.
fn ui_binding() -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse("session-a").expect("valid fixture session id"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-a").expect("valid fixture tab id"),
            pane_id: PaneId::parse("pane-a").expect("valid fixture pane id"),
        },
        session_generation: 4,
    }
}

/// Only the trusted context fields required for broadcasting validation are constructed. It is not claimed that the prompt text can be inferred by the UI.
fn terminal_context(binding: &UiSessionBinding) -> TerminalCommandContext {
    TerminalCommandContext {
        session_id: binding.session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation,
        prompt_epoch: 3,
        input_generation: 7,
        shell_dialect: RemoteShellDialect::Unknown,
        prompt_ready: false,
        prompt_line_empty: false,
        alternate_screen: false,
        screen_epoch: 0,
        availability: TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::UnsupportedShellDialect,
        ),
    }
}

/// Construct a session sample that contains only the field(s) required for logging projections.
fn session(target: SessionTarget) -> SessionInfo {
    SessionInfo {
        session_id: SessionId::parse("session-a").expect("valid fixture session id"),
        target,
        owner: SessionOwner::Mcp,
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    }
}

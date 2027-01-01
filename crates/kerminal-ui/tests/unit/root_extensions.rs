//! The extended restart confirms the use of the actual session identity. Any remaining sessions after shutdown are not counted as active connections.
//! @author kongweiguang

use super::active_session_ids;
use kerminal_domain::{
    identity::{HostId, SessionId},
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        SshSessionTarget, TerminalSize,
    },
};
use std::{collections::BTreeMap, ffi::OsString};

/// In the domain of session reuse, the session structure ensures that testing and confirmation statistics do not depend on visible labels.
fn sample(id: &str, target: SessionTarget, lifecycle: SessionLifecycle) -> SessionInfo {
    SessionInfo {
        session_id: SessionId::parse(id).unwrap(),
        target,
        owner: SessionOwner::Mcp,
        size: TerminalSize::default(),
        lifecycle,
        exit_status: None,
    }
}

/// Results are sorted by status, and any differences between SSH versions are indicated. Changes in status can trigger rechecks after confirmation.
#[test]
fn counts_all_live_owners_and_excludes_closed_sessions() {
    let local = || {
        SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("shell"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        })
    };
    let ssh = || {
        SessionTarget::Ssh(SshSessionTarget {
            host_id: HostId::new(),
            working_directory: None,
            command: None,
        })
    };
    let sessions = vec![
        sample("z-ssh", ssh(), SessionLifecycle::Running),
        sample("a-local", local(), SessionLifecycle::Starting),
        sample("closed", local(), SessionLifecycle::Closed),
    ];
    assert_eq!(
        active_session_ids(&sessions),
        vec![("a-local".into(), false), ("z-ssh".into(), true)]
    );
    assert_ne!(
        active_session_ids(&sessions),
        active_session_ids(&sessions[..1])
    );
}

/// When the number of routes is the same, generation changes still require reconfirmation to prevent new connections from inheriting old authorizations.
#[test]
fn changed_ssh_route_generation_invalidates_confirmation() {
    use super::RestartActivity;
    use kerminal_application::connections::RemoteConnectionActivity;
    let first = RestartActivity {
        sessions: Vec::new(),
        remote: Some(RemoteConnectionActivity {
            routes: 1,
            generation: 1,
        }),
    };
    let mut replacement = first.clone();
    replacement.remote.as_mut().unwrap().generation += 1;
    assert_ne!(first, replacement);
}

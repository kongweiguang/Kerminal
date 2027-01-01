//! The status of the external navigation selection for agents is related to admission and regression.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString};

use kerminal_application::agents::{AgentResumeCapability, AgentSessionView};
use kerminal_domain::{
    agents::{AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionStatus},
    identity::{AgentSessionId, SessionId},
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};

use super::{AgentSelectionError, new_terminal_focus_target, validate_existing_agent_selection};

/// Use the complete business model to construct list items. Navigation tests do not consider the recovery capabilities of providers; by default, these aspects remain unverified.
///
/// @author kongweiguang
fn agent_view(id: AgentSessionId, status: AgentSessionStatus) -> AgentSessionView {
    let mut session = AgentSession::new(
        id,
        AgentProvider::Codex,
        None,
        "Review agent".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "workspace".to_owned(),
        "workspace/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "workspace/agents/session".to_owned(),
        },
        None,
        None,
    )
    .expect("valid Agent session fixture");
    session.status = status;
    AgentSessionView {
        session,
        resume_capability: AgentResumeCapability::MetadataUnavailable,
        terminal: None,
        resume_recovery: None,
    }
}

/// It only accepts the exact IDs from the most recent successful list, and does not consider archived records as active sessions.
///
/// @author kongweiguang
#[test]
fn existing_selection_requires_verified_non_archived_record() {
    let active_id = AgentSessionId::new();
    let stale_id = AgentSessionId::new();
    let archived_id = AgentSessionId::new();
    let sessions = vec![
        agent_view(active_id.clone(), AgentSessionStatus::Active),
        agent_view(stale_id.clone(), AgentSessionStatus::Stale),
        agent_view(archived_id.clone(), AgentSessionStatus::Archived),
    ];

    assert_eq!(
        validate_existing_agent_selection(&sessions, false, true, &active_id),
        Ok(())
    );
    assert_eq!(
        validate_existing_agent_selection(&sessions, false, true, &stale_id),
        Ok(())
    );
    assert_eq!(
        validate_existing_agent_selection(&sessions, false, true, &archived_id),
        Err(AgentSelectionError::Archived)
    );
}

/// Explicitly rejecting sessions due to refreshing in progress, list reading failure, and missing IDs. The caller will not receive an implicit alternative session.
///
/// @author kongweiguang
#[test]
fn existing_selection_rejects_uncertain_or_missing_list_entries() {
    let requested_id = AgentSessionId::new();
    let sessions = vec![agent_view(requested_id.clone(), AgentSessionStatus::Active)];
    let other_id = AgentSessionId::new();

    assert_eq!(
        validate_existing_agent_selection(&sessions, true, true, &requested_id),
        Err(AgentSelectionError::ListRefreshing)
    );
    assert_eq!(
        validate_existing_agent_selection(&sessions, false, false, &requested_id),
        Err(AgentSelectionError::ListUnavailable)
    );
    assert_eq!(
        validate_existing_agent_selection(&sessions, false, true, &other_id),
        Err(AgentSelectionError::NotFound)
    );
}

/// The automatic focus only accepts projects created with the same agent, those in the running state, and those with valid owners. Projects that have been abandoned, archived, or require regular refreshment are not eligible for automatic focus.
///
/// @author kongweiguang
#[test]
fn new_terminal_focus_requires_exact_running_agent_owner() {
    let agent_id = AgentSessionId::new();
    let terminal_id = SessionId::new();
    let mut view = agent_view(agent_id.clone(), AgentSessionStatus::Active);
    view.terminal = Some(SessionInfo {
        session_id: terminal_id.clone(),
        owner: SessionOwner::Agent {
            agent_session_id: agent_id.clone(),
        },
        target: SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("local-test-echo"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    });

    assert_eq!(
        new_terminal_focus_target(&view),
        Some((agent_id.clone(), terminal_id))
    );
    assert_eq!(
        new_terminal_focus_target(&agent_view(agent_id.clone(), AgentSessionStatus::Active,)),
        None
    );

    let mut exited = view.clone();
    exited.terminal.as_mut().unwrap().lifecycle = SessionLifecycle::Exited;
    assert_eq!(new_terminal_focus_target(&exited), None);

    let mut wrong_owner = view.clone();
    wrong_owner.terminal.as_mut().unwrap().owner = SessionOwner::Agent {
        agent_session_id: AgentSessionId::new(),
    };
    assert_eq!(new_terminal_focus_target(&wrong_owner), None);

    let mut archived = view;
    archived.session.status = AgentSessionStatus::Archived;
    assert_eq!(new_terminal_focus_target(&archived), None);
}

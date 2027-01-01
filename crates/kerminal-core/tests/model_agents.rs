//! Regression of public domain behavior for the Agent aggregate and target binding.
//!
//! @author kongweiguang

use kerminal_core::model::agents::{
    AgentDomainError, AgentLauncherKey, AgentProvider, AgentSession, AgentSessionLaunch,
    AgentSessionScope, AgentSessionStatus, AgentTargetBinding, AgentTargetLiveStatus,
};
use kerminal_core::model::identity::{AgentSessionId, PaneId, SessionId, TabId};

/// Builds a valid Codex aggregate so each regression focuses on a single invariant.
fn valid_session(target: Option<AgentTargetBinding>) -> AgentSession {
    AgentSession::new(
        AgentSessionId::new(),
        AgentProvider::Codex,
        Some(AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key is valid")),
        "Codex work".to_owned(),
        "2026-10-16T00:00:00Z".to_owned(),
        "C:/test/.kerminal".to_owned(),
        "C:/test/.kerminal/agents/sessions/test".to_owned(),
        AgentSessionLaunch {
            command_label: "codex".to_owned(),
            shell: "codex".to_owned(),
            args: vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
            cwd: "C:/test/.kerminal/agents/sessions/test".to_owned(),
        },
        Some(AgentSessionScope::Global),
        target,
    )
    .expect("test session is valid")
}

/// Rejects a stale target generation or reuse by a different session, preventing async UI events from overwriting a new binding.
#[test]
fn binding_generation_rejects_stale_and_reused_values() {
    let first = AgentTargetBinding {
        binding_id: Some("binding-a".to_owned()),
        generation: 5,
        pane_id: Some(PaneId::new()),
        tab_id: Some(TabId::new()),
        terminal_session_id: Some(SessionId::new()),
        target_ref: Some("local".to_owned()),
        target_kind: Some("local".to_owned()),
        cwd: Some("C:/workspace".to_owned()),
        shell: Some("pwsh".to_owned()),
        live_status: AgentTargetLiveStatus::Ready,
        last_seen_at: None,
    };
    let mut session = valid_session(Some(first.clone()));
    let mut stale = first.clone();
    stale.generation = 4;
    assert_eq!(
        session.bind_preferred_target(stale, "2026-10-16T00:01:00Z".to_owned()),
        Err(AgentDomainError::StaleBindingGeneration {
            current: 5,
            requested: 4
        })
    );

    let mut reused = first.clone();
    reused.terminal_session_id = Some(SessionId::new());
    assert_eq!(
        session.bind_preferred_target(reused, "2026-10-16T00:02:00Z".to_owned()),
        Err(AgentDomainError::BindingGenerationReused(5))
    );
}

/// The preferred target resolves only an explicit SessionId; a Ready binding missing an ID and a closed target cannot fall back to another terminal.
#[test]
fn preferred_target_never_falls_back_when_missing_or_closed() {
    let mut missing_id = AgentTargetBinding::unbound(1);
    missing_id.live_status = AgentTargetLiveStatus::Ready;
    assert_eq!(
        missing_id.preferred_session_id(),
        Err(AgentDomainError::PreferredTargetUnavailable)
    );
    assert_eq!(
        AgentTargetBinding {
            live_status: AgentTargetLiveStatus::Closed,
            ..AgentTargetBinding::unbound(2)
        }
        .preferred_session_id(),
        Err(AgentDomainError::PreferredTargetUnavailable)
    );
}

/// Invalidating the preferred target does not terminate the Agent CLI session; the target is never implicitly rebound when not valid.
#[test]
fn preferred_target_staleness_is_independent_from_agent_cli_lifecycle() {
    let target_session_id = SessionId::new();
    let binding = AgentTargetBinding {
        terminal_session_id: Some(target_session_id.clone()),
        live_status: AgentTargetLiveStatus::Ready,
        ..AgentTargetBinding::unbound(1)
    };
    let mut session = valid_session(Some(binding.clone()));
    session
        .mark_target_stale(AgentTargetLiveStatus::Closed, "t1".to_owned())
        .expect("explicit target invalidation is valid");
    assert_eq!(session.status, AgentSessionStatus::Active);
    assert_eq!(
        session.target.as_ref().map(|target| target.live_status),
        Some(AgentTargetLiveStatus::Closed)
    );

    let mut rebound = binding;
    rebound.generation = 2;
    rebound.terminal_session_id = Some(SessionId::new());
    session
        .bind_preferred_target(rebound, "t2".to_owned())
        .expect("explicit rebind recovers only preferred-target state");
    assert_eq!(session.status, AgentSessionStatus::Active);
}

/// Explicit target rebinding after CLI exit only repairs the binding and must not fake the Agent process as recovered.
#[test]
fn rebinding_does_not_reactivate_an_exited_agent_cli() {
    let binding = AgentTargetBinding {
        terminal_session_id: Some(SessionId::new()),
        live_status: AgentTargetLiveStatus::Ready,
        ..AgentTargetBinding::unbound(1)
    };
    let mut session = valid_session(Some(binding.clone()));
    session.mark_cli_stale("cli-exited".to_owned());
    let mut rebound = binding;
    rebound.generation = 2;
    rebound.terminal_session_id = Some(SessionId::new());
    session
        .bind_preferred_target(rebound, "target-rebound".to_owned())
        .expect("target can be explicitly rebound");
    assert_eq!(session.status, AgentSessionStatus::Stale);
}

/// The invalidation method accepts only stale/closed, fails when there is no binding, and does not change the Agent CLI state.
#[test]
fn target_invalidation_requires_an_existing_target_and_invalidating_status() {
    let mut session = valid_session(None);
    assert_eq!(
        session.mark_target_stale(AgentTargetLiveStatus::Ready, "t1".to_owned()),
        Err(AgentDomainError::InvalidTargetInvalidationStatus)
    );
    assert_eq!(
        session.mark_target_stale(AgentTargetLiveStatus::Stale, "t2".to_owned()),
        Err(AgentDomainError::TargetBindingMissing)
    );
    assert_eq!(session.status, AgentSessionStatus::Active);
}

/// The history restore entry rejects unknown schemas and non-launchable snapshots, preventing file data from bypassing domain validation.
#[test]
fn restore_rejects_future_schema_and_invalid_ready_binding() {
    let mut target = AgentTargetBinding::unbound(0);
    target.live_status = AgentTargetLiveStatus::Ready;
    let session = valid_session(None);
    assert_eq!(
        AgentSession::restore(
            2,
            session.agent_session_id.clone(),
            session.agent_id,
            session.launcher_key.clone(),
            session.title.clone(),
            session.created_at.clone(),
            session.updated_at.clone(),
            session.status,
            session.workspace_root.clone(),
            session.session_root.clone(),
            session.launch.clone(),
            session.scope.clone(),
            None,
        )
        .unwrap_err(),
        AgentDomainError::UnsupportedSchemaVersion(2)
    );
    assert_eq!(
        AgentSession::restore(
            1,
            session.agent_session_id.clone(),
            session.agent_id,
            session.launcher_key.clone(),
            session.title.clone(),
            session.created_at.clone(),
            session.updated_at.clone(),
            session.status,
            session.workspace_root.clone(),
            session.session_root.clone(),
            session.launch.clone(),
            session.scope.clone(),
            Some(target),
        )
        .unwrap_err(),
        AgentDomainError::PreferredTargetUnavailable
    );
}

/// Debug output does not expand launch arguments or session paths, avoiding diagnostic logs leaking CLI credentials.
#[test]
fn debug_redacts_launch_arguments_and_paths() {
    let mut session = valid_session(None);
    session
        .launch
        .args
        .push("--token=secret-argument".to_owned());
    let debug = format!("{session:?} {:?}", session.launch);
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("secret-argument"));
    assert!(!debug.contains("C:/test/.kerminal"));
}

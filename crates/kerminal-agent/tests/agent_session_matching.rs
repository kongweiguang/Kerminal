//! The agent startup entry reuses historical sessions based on scope, launcher, and actual permission mode.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString};

use kerminal_agent::find_reusable_agent_session;
use kerminal_core::agents::{
    AgentResumeCapability, AgentResumeRecovery, AgentResumeRecoveryStatus, AgentSessionView,
};
use kerminal_core::model::{
    agents::{
        AgentLaunchPermissionMode, AgentLauncherKey, AgentProvider, AgentSession,
        AgentSessionLaunch, AgentSessionScope, AgentSessionStatus,
    },
    identity::{AgentSessionId, SessionId},
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};

/// Create a test session with a fully stable startup identity, without reading or writing any real configuration or terminal data.
fn view(
    key: Option<AgentLauncherKey>,
    provider: AgentProvider,
    args: Vec<String>,
    scope: AgentSessionScope,
    updated_at: &str,
) -> AgentSessionView {
    let mut session = AgentSession::new(
        AgentSessionId::new(),
        provider,
        key,
        provider.as_str().to_owned(),
        "2026-10-27T00:00:00Z".to_owned(),
        "C:\\Users\\test\\.kerminal".to_owned(),
        "C:\\Users\\test\\.kerminal\\agents\\session".to_owned(),
        AgentSessionLaunch {
            command_label: provider.as_str().to_owned(),
            shell: provider.as_str().to_owned(),
            args,
            cwd: "C:\\Users\\test\\.kerminal\\agents\\session".to_owned(),
        },
        Some(scope),
        None,
    )
    .expect("test session has a valid launch snapshot");
    session.updated_at = updated_at.to_owned();
    AgentSessionView {
        session,
        terminal: None,
        resume_recovery: None,
        resume_capability: AgentResumeCapability::Supported,
    }
}

/// Construct a terminal projection that distinguishes between actual running processes and persistent session records.
///
/// @author kongweiguang
fn terminal_for(agent_session_id: &AgentSessionId, lifecycle: SessionLifecycle) -> SessionInfo {
    SessionInfo {
        session_id: SessionId::new(),
        target: SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("test-agent"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        owner: SessionOwner::Agent {
            agent_session_id: agent_session_id.clone(),
        },
        size: TerminalSize::default(),
        lifecycle,
        exit_status: None,
    }
}

/// Convert the previously persisted records into a format suitable for use in the CLI. After doing so, verify the resulting “Stale” status.
///
/// @author kongweiguang
fn persisted(mut view: AgentSessionView) -> AgentSessionView {
    view.session.status = AgentSessionStatus::Stale;
    view.terminal = Some(terminal_for(
        &view.session.agent_session_id,
        SessionLifecycle::Exited,
    ));
    view
}

/// Attach the running CLI to the accurately matched sessions to ensure that it takes precedence over the updated persistent history.
///
/// @author kongweiguang
fn running(mut view: AgentSessionView) -> AgentSessionView {
    view.terminal = Some(terminal_for(
        &view.session.agent_session_id,
        SessionLifecycle::Running,
    ));
    view
}

/// When the process is running, historical data will be given priority over current information. This ensures that users can easily return to the active conversation by pressing Enter.
///
/// @author kongweiguang
#[test]
fn prefers_exact_running_session_over_newer_persisted_match() {
    let key = AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key");
    let scope = AgentSessionScope::Global;
    let older = running(view(
        Some(key.clone()),
        AgentProvider::Codex,
        vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
        scope.clone(),
        "2026-10-26T00:00:00Z",
    ));
    let latest = persisted(view(
        Some(key.clone()),
        AgentProvider::Codex,
        vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
        scope.clone(),
        "2026-10-27T00:00:00Z",
    ));
    let wrong_scope = persisted(view(
        Some(key.clone()),
        AgentProvider::Codex,
        vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
        AgentSessionScope::Tab {
            tab_id: kerminal_core::model::identity::TabId::new(),
        },
        "2026-10-28T00:00:00Z",
    ));

    let sessions = [older, latest, wrong_scope];
    let found = find_reusable_agent_session(
        &sessions,
        &scope,
        &key,
        AgentLaunchPermissionMode::SkipPermissions,
        |_| false,
    )
    .expect("same-scope running match exists");
    assert_eq!(found.session.updated_at, "2026-10-26T00:00:00Z");
}

/// The precise permission history takes precedence over the newer standard permission history; only the skipPermissions entry can be safely returned in a fallback scenario.
///
/// @author kongweiguang
#[test]
fn exact_permission_history_precedes_safe_legacy_permission_fallback() {
    let key = AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key");
    let scope = AgentSessionScope::Global;
    let standard = persisted(view(
        Some(key.clone()),
        AgentProvider::Codex,
        Vec::new(),
        scope.clone(),
        "2026-10-28T00:00:00Z",
    ));
    let elevated = persisted(view(
        Some(key.clone()),
        AgentProvider::Codex,
        vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
        scope.clone(),
        "2026-10-26T00:00:00Z",
    ));
    let sessions = [standard, elevated];

    let full = find_reusable_agent_session(
        &sessions,
        &scope,
        &key,
        AgentLaunchPermissionMode::SkipPermissions,
        |_| false,
    )
    .expect("exact skipPermissions history is restorable");
    assert_eq!(
        full.session.permission_mode,
        AgentLaunchPermissionMode::SkipPermissions
    );
    let standard = find_reusable_agent_session(
        &sessions,
        &scope,
        &key,
        AgentLaunchPermissionMode::Default,
        |_| false,
    )
    .expect("same default mode can reuse the standard session");
    assert_eq!(
        standard.session.permission_mode,
        AgentLaunchPermissionMode::Default
    );
}

/// The full permission entry cannot take over the currently running standard permission sessions.
///
/// @author kongweiguang
#[test]
fn permission_fallback_never_reuses_a_running_standard_session() {
    let scope = AgentSessionScope::Global;
    let key = AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key");
    let standard = running(view(
        Some(key.clone()),
        AgentProvider::Codex,
        Vec::new(),
        scope.clone(),
        "2026-10-27T00:00:00Z",
    ));
    assert!(
        find_reusable_agent_session(
            &[standard],
            &scope,
            &key,
            AgentLaunchPermissionMode::SkipPermissions,
            |_| false,
        )
        .is_none()
    );
}

/// Pending or Unknown recovery transactions remain selected. When entering the command, it should be verified first, rather than initiating another CLI session.
///
/// @author kongweiguang
#[test]
fn unresolved_exact_recovery_precedes_restorable_history() {
    let key = AgentLauncherKey::builtin(AgentProvider::Codex).expect("builtin key");
    let scope = AgentSessionScope::Global;
    let mut recovery = persisted(view(
        Some(key.clone()),
        AgentProvider::Codex,
        vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
        scope.clone(),
        "2026-10-26T00:00:00Z",
    ));
    recovery.resume_recovery = Some(AgentResumeRecovery {
        terminal_session_id: SessionId::new(),
        status: AgentResumeRecoveryStatus::Unknown,
    });
    let newer = persisted(view(
        Some(key.clone()),
        AgentProvider::Codex,
        vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
        scope.clone(),
        "2026-10-27T00:00:00Z",
    ));

    let sessions = [recovery, newer];
    let selected = find_reusable_agent_session(
        &sessions,
        &scope,
        &key,
        AgentLaunchPermissionMode::SkipPermissions,
        |_| false,
    )
    .expect("unresolved recovery must be selected for reconciliation");
    assert!(selected.resume_recovery.is_some());
}

/// The old built-in sessions can be used to derive keys; the old Custom settings must match the startup semantics of the current configuration commands.
///
/// @author kongweiguang
#[test]
fn legacy_builtin_key_is_inferred_but_custom_requires_matching_command() {
    let scope = AgentSessionScope::Global;
    let legacy_builtin = persisted(view(
        None,
        AgentProvider::Pi,
        Vec::new(),
        scope.clone(),
        "2026-10-27T00:00:00Z",
    ));
    let legacy_builtin_sessions = [legacy_builtin];
    let found = find_reusable_agent_session(
        &legacy_builtin_sessions,
        &scope,
        &AgentLauncherKey::builtin(AgentProvider::Pi).expect("builtin key"),
        AgentLaunchPermissionMode::Default,
        |_| false,
    );
    assert!(found.is_some());
    assert!(AgentLaunchPermissionMode::Default.can_reuse(AgentLaunchPermissionMode::Default));

    let custom_key = AgentLauncherKey::new(
        "custom:11111111-1111-4111-8111-111111111111",
        AgentProvider::Custom,
    )
    .expect("custom key");
    let mut legacy_custom = persisted(view(
        None,
        AgentProvider::Custom,
        vec!["--mode".to_owned()],
        scope.clone(),
        "2026-10-27T00:00:00Z",
    ));
    legacy_custom.session.launch.command_label = "review-cli --mode".to_owned();
    assert!(
        find_reusable_agent_session(
            std::slice::from_ref(&legacy_custom),
            &scope,
            &custom_key,
            AgentLaunchPermissionMode::Default,
            |launch| launch.command_label.trim() == "review-cli --mode",
        )
        .is_some()
    );
    assert!(
        find_reusable_agent_session(
            &[legacy_custom],
            &scope,
            &custom_key,
            AgentLaunchPermissionMode::Default,
            |_| false,
        )
        .is_none()
    );
}

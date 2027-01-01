//! Historic session matching for Agent launch entries.
//!
//! @author kongweiguang

use kerminal_core::agents::{AgentResumeCapability, AgentSessionView};
use kerminal_core::model::agents::{
    AgentLaunchPermissionMode, AgentLauncherKey, AgentProvider, AgentSessionLaunch,
    AgentSessionScope, AgentSessionStatus,
};
use kerminal_core::model::sessions::SessionLifecycle;

/// Selects in order: main's exact running session, resumable history, then falls back toward older permission history in the safe direction.
///
/// Unverified resume transactions take precedence over resumable history, so callers never continue a pending-verification record as ordinary history.
/// This function remains the Agent session-matching contract and takes no part in the right rail's "enter" creation semantics.
///
/// @author kongweiguang
pub fn find_reusable_agent_session<'a>(
    sessions: &'a [AgentSessionView],
    scope: &AgentSessionScope,
    launcher_key: &AgentLauncherKey,
    permission_mode: AgentLaunchPermissionMode,
    legacy_custom_launch_matches: impl Fn(&AgentSessionLaunch) -> bool,
) -> Option<&'a AgentSessionView> {
    let matching = sessions
        .iter()
        .filter(|view| {
            let session = &view.session;
            session.status != AgentSessionStatus::Archived
                && session.scope.as_ref() == Some(scope)
                && session_matches_launcher(session, launcher_key, &legacy_custom_launch_matches)
        })
        .collect::<Vec<_>>();

    newest_matching(&matching, |view| {
        view.session.permission_mode == permission_mode && is_running(view)
    })
    .or_else(|| {
        newest_matching(&matching, |view| {
            view.session.permission_mode == permission_mode && view.resume_recovery.is_some()
        })
    })
    .or_else(|| {
        newest_matching(&matching, |view| {
            view.session.permission_mode == permission_mode && is_restorable(view)
        })
    })
    .or_else(|| {
        (permission_mode == AgentLaunchPermissionMode::SkipPermissions
            && matches!(launcher_key.as_str(), "builtin:codex" | "builtin:claude"))
        .then(|| {
            newest_matching(&matching, |view| {
                view.session.permission_mode == AgentLaunchPermissionMode::Default
                    && is_restorable(view)
            })
        })
        .flatten()
    })
}

/// Within the same semantic priority, returns the most recently updated candidate.
///
/// @author kongweiguang
fn newest_matching<'a>(
    candidates: &[&'a AgentSessionView],
    predicate: impl Fn(&AgentSessionView) -> bool,
) -> Option<&'a AgentSessionView> {
    candidates
        .iter()
        .copied()
        .filter(|view| predicate(view))
        .max_by(|left, right| left.session.updated_at.cmp(&right.session.updated_at))
}

/// Only an actually running PTY counts as a running session; Active records that are exiting or restarting are treated as history.
///
/// @author kongweiguang
fn is_running(view: &AgentSessionView) -> bool {
    view.session.status == AgentSessionStatus::Active
        && view.resume_recovery.is_none()
        && view
            .terminal
            .as_ref()
            .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
}

/// Only sessions with confirmed resume capability whose old terminal has exited may be continued.
///
/// @author kongweiguang
fn is_restorable(view: &AgentSessionView) -> bool {
    view.resume_capability == AgentResumeCapability::Supported
        && view.session.status != AgentSessionStatus::Archived
        && view.resume_recovery.is_none()
        && view.terminal.as_ref().is_none_or(|terminal| {
            matches!(
                terminal.lifecycle,
                SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed
            )
        })
}

/// Explicit keys always win; only legacy records missing a key fall back to compatibility matching by launch snapshot.
///
/// @author kongweiguang
fn session_matches_launcher(
    session: &kerminal_core::model::agents::AgentSession,
    requested: &AgentLauncherKey,
    legacy_custom_launch_matches: &impl Fn(&AgentSessionLaunch) -> bool,
) -> bool {
    if let Some(stored) = session.launcher_key.as_ref() {
        return stored == requested;
    }
    match session.agent_id {
        AgentProvider::Custom => {
            requested.as_str().starts_with("custom:")
                && legacy_custom_launch_matches(&session.launch)
        }
        provider => {
            AgentLauncherKey::builtin(provider).is_ok_and(|legacy_key| &legacy_key == requested)
        }
    }
}

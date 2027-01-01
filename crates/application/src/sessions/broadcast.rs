//! Use case for target verification in interactive terminal broadcasting.
//!
//! @author kongweiguang

use kerminal_domain::{
    identity::SessionId,
    sessions::{SessionInfo, SessionLifecycle},
};

use super::{SessionFilter, SessionService};
use crate::{AppError, AppResult};

/// The maximum number of broadcasts is consistent with the terminal selector, to prevent the spread of an input event to an unbounded set of sessions.
pub const MAX_BROADCAST_TARGETS: usize = 64;

/// The session status of a single broadcast target at the verification moment; targets that are missing will retain their original IDs and will never be replaced with active terminals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BroadcastTargetAvailability {
    Ready,
    NotRunning(SessionLifecycle),
    Missing,
}

/// The verification results are returned in the order of the requests. This allows the caller to determine the reasons for each target’s failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BroadcastTargetCheck {
    pub session_id: SessionId,
    pub availability: BroadcastTargetAvailability,
}

/// It only accepts the unique SessionId explicitly selected by the user and checks its current lifecycle through the shared session service.
///
/// The verification is only used for snapshots before enabling broadcasting. Subsequent inputs will
/// still be written using the same ID by the caller. Each target queue needs to continue processing
/// the verification after any disconnections or race conditions occur.
pub async fn validate_broadcast_targets(
    sessions: &dyn SessionService,
    session_ids: &[SessionId],
) -> AppResult<Vec<BroadcastTargetCheck>> {
    validate_target_ids(session_ids)?;

    let live_sessions = sessions.list(SessionFilter::default()).await?;
    Ok(project_target_checks(session_ids, &live_sessions))
}

/// Reject requests that involve empty sets, duplicate identities, or those that exceed the budget allocated for interactive broadcasting. This helps prevent the target from being obscured by these factors at the boundary layer.
fn validate_target_ids(session_ids: &[SessionId]) -> AppResult<()> {
    if session_ids.is_empty() || session_ids.len() > MAX_BROADCAST_TARGETS {
        return Err(AppError::invalid("广播目标数量必须为 1 到 64 个"));
    }

    let mut seen: Vec<SessionId> = Vec::with_capacity(session_ids.len());
    for session_id in session_ids {
        if seen.contains(session_id) {
            return Err(AppError::invalid("广播目标不能重复"));
        }
        seen.push(session_id.clone());
    }
    Ok(())
}

/// Project the shared registry snapshot into a stable state, without reading the UI focus or workspace order.
fn classify_target(
    session_id: &SessionId,
    live_sessions: &[SessionInfo],
) -> BroadcastTargetAvailability {
    match live_sessions
        .iter()
        .find(|session| &session.session_id == session_id)
    {
        Some(session) if session.lifecycle == SessionLifecycle::Running => {
            BroadcastTargetAvailability::Ready
        }
        Some(session) => BroadcastTargetAvailability::NotRunning(session.lifecycle),
        None => BroadcastTargetAvailability::Missing,
    }
}

/// Maintain the identity and order specified in the request, so that the UI can receive status updates for each target individually.
fn project_target_checks(
    session_ids: &[SessionId],
    live_sessions: &[SessionInfo],
) -> Vec<BroadcastTargetCheck> {
    session_ids
        .iter()
        .map(|session_id| BroadcastTargetCheck {
            session_id: session_id.clone(),
            availability: classify_target(session_id, live_sessions),
        })
        .collect()
}

#[cfg(test)]
#[path = "../../tests/unit/session_broadcast.rs"]
mod tests;

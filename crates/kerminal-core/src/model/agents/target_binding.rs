//! Preferred terminal binding value object for Agent sessions.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::model::identity::{PaneId, SessionId, TabId};

use super::AgentDomainError;

/// Live state of the preferred user terminal binding.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentTargetLiveStatus {
    /// No terminal bound yet.
    Unbound,
    /// session id has been explicitly resolved and confirmed usable.
    Ready,
    /// A binding exists, but the target currently cannot be confirmed.
    Stale,
    /// The user terminal has been closed.
    Closed,
}

/// Preferred user terminal of the current right-column Agent; the binding only provides a default target and does not represent an authorization boundary.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentTargetBinding {
    /// Stable identifier for a binding relationship, for the UI to correlate with persisted context.
    #[serde(default)]
    pub binding_id: Option<String>,
    /// Monotonically increasing binding version, preventing stale async UI state from overwriting a new target.
    #[serde(default)]
    pub generation: u64,
    /// Pane containing the visible terminal.
    #[serde(default)]
    pub pane_id: Option<PaneId>,
    /// Tab that owns the right-column assistant.
    #[serde(default)]
    pub tab_id: Option<TabId>,
    /// Explicit runtime id of the preferred user terminal.
    #[serde(default)]
    pub terminal_session_id: Option<SessionId>,
    /// Stable target reference, for the workspace context to interpret the connection type.
    #[serde(default)]
    pub target_ref: Option<String>,
    /// Target type, e.g. local, ssh, or dockerContainer.
    #[serde(default)]
    pub target_kind: Option<String>,
    /// Working directory observed when binding.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Shell label observed when binding.
    #[serde(default)]
    pub shell: Option<String>,
    /// Binding state; it can be resolved as the preferred terminal only when Ready with a session id.
    pub live_status: AgentTargetLiveStatus,
    /// Timestamp of the most recent confirmation that the target is still usable.
    #[serde(default)]
    pub last_seen_at: Option<String>,
}

impl AgentTargetBinding {
    /// Creates a target-less binding, preventing missing context from being interpreted as any visible terminal.
    pub fn unbound(generation: u64) -> Self {
        Self {
            binding_id: None,
            generation,
            pane_id: None,
            tab_id: None,
            terminal_session_id: None,
            target_ref: None,
            target_kind: None,
            cwd: None,
            shell: None,
            live_status: AgentTargetLiveStatus::Unbound,
            last_seen_at: None,
        }
    }

    /// Accepts only a validated explicit session id; an invalid target returns an error instead of looking up another Tab.
    pub fn preferred_session_id(&self) -> Result<Option<&SessionId>, AgentDomainError> {
        match self.live_status {
            AgentTargetLiveStatus::Unbound => Ok(None),
            AgentTargetLiveStatus::Ready => self
                .terminal_session_id
                .as_ref()
                .map(Some)
                .ok_or(AgentDomainError::PreferredTargetUnavailable),
            AgentTargetLiveStatus::Stale | AgentTargetLiveStatus::Closed => {
                Err(AgentDomainError::PreferredTargetUnavailable)
            }
        }
    }

    /// Rejects an unresolvable Ready binding, avoiding discovering a missing explicit session id only after persisting.
    pub fn validate(&self) -> Result<(), AgentDomainError> {
        if self.live_status == AgentTargetLiveStatus::Ready && self.terminal_session_id.is_none() {
            return Err(AgentDomainError::PreferredTargetUnavailable);
        }
        Ok(())
    }

    /// Determines whether two bindings point to the same explicit terminal, so only idempotent replays with the same generation are allowed.
    pub fn points_to_same_session(&self, other: &Self) -> bool {
        self.terminal_session_id == other.terminal_session_id
            && self.pane_id == other.pane_id
            && self.tab_id == other.tab_id
            && self.target_ref == other.target_ref
    }
}

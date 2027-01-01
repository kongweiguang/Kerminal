//! tmux targets and session summaries; this module executes no commands and holds no terminal sessions.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::model::identity::HostId;

/// Scope of a tmux server socket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxTarget {
    pub host_id: Option<HostId>,
    /// Saved launch profile used for a local tmux attach; not applying the local environment to an SSH host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub socket_name: Option<String>,
    pub socket_path: Option<String>,
    pub tmux_path: Option<String>,
}

impl TmuxTarget {
    /// Rejects ambiguous socket configuration, preventing the same request from landing on an unexpected tmux server.
    pub fn validate(&self) -> Result<(), TmuxTargetError> {
        if self.socket_name.is_some() && self.socket_path.is_some() {
            return Err(TmuxTargetError::ConflictingSocketOptions);
        }
        if self
            .socket_name
            .as_deref()
            .into_iter()
            .chain(self.socket_path.as_deref())
            .chain(self.tmux_path.as_deref())
            .any(|value| value.trim().is_empty() || value.chars().any(char::is_control))
        {
            return Err(TmuxTargetError::InvalidText);
        }
        if let Some(profile_id) = self.profile_id.as_deref() {
            if profile_id.trim().is_empty() || profile_id.chars().any(char::is_control) {
                return Err(TmuxTargetError::InvalidProfileId);
            }
            if self.host_id.is_some() {
                return Err(TmuxTargetError::ProfileRequiresLocalTarget);
            }
        }
        Ok(())
    }
}

/// tmux target configuration error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxTargetError {
    ConflictingSocketOptions,
    InvalidText,
    InvalidProfileId,
    ProfileRequiresLocalTarget,
}

/// tmux session summary; the same host with different sockets are different target scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxSession {
    pub id: String,
    pub name: String,
    pub attached: bool,
    pub clients: u32,
    pub windows: u32,
    pub current_path: Option<String>,
    pub created_at: Option<u64>,
    pub activity_at: Option<u64>,
    pub target_ref: String,
}

/// tmux window query projection; the ID is returned with the target scope, preventing callers from guessing the object by window index alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxWindow {
    pub id: String,
    /// Raw tmux window index; read as zero when an old snapshot lacks it, to keep deserialization compatible.
    #[serde(default)]
    pub index: u32,
    pub name: String,
    pub active: bool,
    pub pane_count: u32,
    pub width: u32,
    pub height: u32,
    /// tmux current layout name; empty when an old snapshot or an unreported layout.
    #[serde(default)]
    pub layout: Option<String>,
    /// Raw tmux window flags; tmux version-specific flags are not reinterpreted at the domain layer.
    #[serde(default)]
    pub flags: Option<String>,
    pub current_path: Option<String>,
    pub target_ref: String,
}

/// tmux pane query projection; does not expose process handles or mutable runtime objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxPane {
    pub id: String,
    /// Raw tmux pane index; the user-visible index can still be restored after list order changes.
    #[serde(default)]
    pub index: u32,
    pub session_id: String,
    pub window_id: String,
    pub title: String,
    pub current_command: String,
    pub current_path: Option<String>,
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub dead: bool,
    pub target_ref: String,
}

/// The pane capture result keeps the actual line count and truncation flag, preventing MCP from treating a bounded snapshot as full history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxPaneCapture {
    pub pane_id: String,
    pub text: String,
    pub captured_lines: u32,
    pub truncated: bool,
}

/// The attach plan is only an executable spec and does not implicitly create a Kerminal tab or tmux session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxAttachPlan {
    pub target: TmuxTarget,
    pub session_id: String,
    pub session_name: String,
    pub program: String,
    pub arguments: Vec<String>,
    pub working_directory: Option<String>,
}

/// Return value after a remote tmux create/rename is confirmed successful; a refresh can be retried separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmuxMutationReceipt {
    pub session: TmuxSession,
    pub refresh_required: bool,
}

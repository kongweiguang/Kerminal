//! Agent session aggregate and lifecycle transitions.
//!
//! @author kongweiguang

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::identity::AgentSessionId;

use super::{
    AgentDomainError, AgentLaunchPermissionMode, AgentLauncherKey, AgentProvider,
    AgentSessionScope, AgentTargetBinding, AgentTargetLiveStatus,
};

/// Archived state does not delete history files; a restore action recreates a runtime terminal session.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentSessionStatus {
    /// A session that can be continued from the history list.
    Active,
    /// Read-only history archived by the user.
    Archived,
    /// Metadata is readable, but the current run target can no longer be confirmed.
    Stale,
}

/// Verified actual CLI launch snapshot, used during restore to avoid being affected by later Custom setting changes.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentSessionLaunch {
    /// User-visible command label.
    pub command_label: String,
    /// CLI executable or launch program.
    pub shell: String,
    /// Arguments passed exactly to the CLI.
    #[serde(default)]
    pub args: Vec<String>,
    /// Stable working directory for this Agent session.
    pub cwd: String,
}

impl fmt::Debug for AgentSessionLaunch {
    /// Debug output shows only the argument count, avoiding launch arguments and work paths leaking sensitive command-line info.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSessionLaunch")
            .field("argument_count", &self.args.len())
            .field("sensitive_values", &"<redacted>")
            .finish()
    }
}

impl AgentSessionLaunch {
    /// Validates the minimal snapshot required for a resumable launch, avoiding empty values becoming ambiguous failures during PTY creation.
    pub fn validate(&self) -> Result<(), AgentDomainError> {
        if self.command_label.trim().is_empty() {
            return Err(AgentDomainError::InvalidLaunchSpec("commandLabel"));
        }
        if self.shell.trim().is_empty() {
            return Err(AgentDomainError::InvalidLaunchSpec("shell"));
        }
        if self.cwd.trim().is_empty() {
            return Err(AgentDomainError::InvalidLaunchSpec("cwd"));
        }
        Ok(())
    }
}

/// Persistent business identity of an Agent session; processes and PTYs are runtime concerns and are not disguised as cross-restart objects.
#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct AgentSession {
    /// Currently supported history file schema.
    pub schema_version: u32,
    /// Kerminal-internal primary key for the Agent session.
    pub agent_session_id: AgentSessionId,
    /// External Agent provider.
    pub agent_id: AgentProvider,
    /// Distinguishes different Custom definitions of the same provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_key: Option<AgentLauncherKey>,
    /// Permission mode compatibility field; older schemas infer it from the actual launch argv to avoid reuse after a permission upgrade.
    pub permission_mode: AgentLaunchPermissionMode,
    /// User-visible title.
    pub title: String,
    /// Creation time.
    pub created_at: String,
    /// Time of the most recent business-state change.
    pub updated_at: String,
    /// Lifecycle state.
    pub status: AgentSessionStatus,
    /// Kerminal global config and MCP workspace root path.
    pub workspace_root: String,
    /// Isolated cwd for the current managed Agent.
    pub session_root: String,
    /// Actual command snapshot used for restore.
    pub launch: AgentSessionLaunch,
    /// Only right-column session ownership info; the runtime tool scope is always global.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AgentSessionScope>,
    /// Preferred user terminal, not the terminal session where the Agent TUI runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<AgentTargetBinding>,
}

impl AgentSession {
    /// Builds self-contained session metadata, rejecting half-built state lacking a workspace, launch command, or provider identity.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent_session_id: AgentSessionId,
        agent_id: AgentProvider,
        launcher_key: Option<AgentLauncherKey>,
        title: String,
        created_at: String,
        workspace_root: String,
        session_root: String,
        launch: AgentSessionLaunch,
        scope: Option<AgentSessionScope>,
        target: Option<AgentTargetBinding>,
    ) -> Result<Self, AgentDomainError> {
        launch.validate()?;
        if title.trim().is_empty() {
            return Err(AgentDomainError::EmptyTitle);
        }
        if created_at.trim().is_empty() {
            return Err(AgentDomainError::EmptyTimestamp);
        }
        if workspace_root.trim().is_empty() || session_root.trim().is_empty() {
            return Err(AgentDomainError::EmptyWorkspacePath);
        }
        if let Some(target) = &target {
            target.validate()?;
        }
        if let Some(key) = &launcher_key {
            AgentLauncherKey::new(key.as_str(), agent_id)?;
        }
        let permission_mode = AgentLaunchPermissionMode::from_launch(agent_id, &launch);
        Ok(Self {
            schema_version: 1,
            agent_session_id,
            agent_id,
            launcher_key,
            permission_mode,
            title: title.trim().to_owned(),
            created_at: created_at.clone(),
            updated_at: created_at,
            status: AgentSessionStatus::Active,
            workspace_root,
            session_root,
            launch,
            scope,
            target,
        })
    }

    /// Restores historical state from decoded persisted fields; domain rules still validate version and lifecycle data.
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        schema_version: u32,
        agent_session_id: AgentSessionId,
        agent_id: AgentProvider,
        launcher_key: Option<AgentLauncherKey>,
        title: String,
        created_at: String,
        updated_at: String,
        status: AgentSessionStatus,
        workspace_root: String,
        session_root: String,
        launch: AgentSessionLaunch,
        scope: Option<AgentSessionScope>,
        target: Option<AgentTargetBinding>,
    ) -> Result<Self, AgentDomainError> {
        if schema_version != 1 {
            return Err(AgentDomainError::UnsupportedSchemaVersion(schema_version));
        }
        if updated_at.trim().is_empty() {
            return Err(AgentDomainError::EmptyTimestamp);
        }
        let mut session = Self::new(
            agent_session_id,
            agent_id,
            launcher_key,
            title,
            created_at,
            workspace_root,
            session_root,
            launch,
            scope,
            target,
        )?;
        session.updated_at = updated_at;
        session.status = status;
        Ok(session)
    }

    /// Keeps the tab as history ownership while fixing the tool authorization projection to global.
    pub const fn effective_scope(&self) -> AgentSessionScope {
        AgentSessionScope::Global
    }

    /// Binds an explicit target and uses generation to reject out-of-order UI updates; normal Tab switching does not call this method.
    pub fn bind_preferred_target(
        &mut self,
        requested: AgentTargetBinding,
        updated_at: String,
    ) -> Result<(), AgentDomainError> {
        requested.validate()?;
        if let Some(current) = &self.target {
            if requested.generation < current.generation {
                return Err(AgentDomainError::StaleBindingGeneration {
                    current: current.generation,
                    requested: requested.generation,
                });
            }
            if requested.generation == current.generation
                && !current.points_to_same_session(&requested)
            {
                return Err(AgentDomainError::BindingGenerationReused(
                    requested.generation,
                ));
            }
        }
        self.target = Some(requested);
        self.updated_at = updated_at;
        Ok(())
    }

    /// Marks the bound target as invalid; keeps the old id for the user to reconnect explicitly, without choosing another visible terminal.
    pub fn mark_target_stale(
        &mut self,
        status: AgentTargetLiveStatus,
        updated_at: String,
    ) -> Result<(), AgentDomainError> {
        if !matches!(
            status,
            AgentTargetLiveStatus::Stale | AgentTargetLiveStatus::Closed
        ) {
            return Err(AgentDomainError::InvalidTargetInvalidationStatus);
        }
        let target = self
            .target
            .as_mut()
            .ok_or(AgentDomainError::TargetBindingMissing)?;
        target.live_status = status;
        self.updated_at = updated_at;
        Ok(())
    }

    /// Marks the Agent session inactive only when the associated CLI process has actually ended or cannot recover.
    pub fn mark_cli_stale(&mut self, updated_at: String) {
        self.status = AgentSessionStatus::Stale;
        self.updated_at = updated_at;
    }

    /// Archiving preserves history and the managed directory; repeated archiving can be retried safely.
    pub fn archive(&mut self, updated_at: String) {
        self.status = AgentSessionStatus::Archived;
        self.updated_at = updated_at;
    }

    /// Returns to Active only after an explicit restore succeeds, preventing an invalid target from being silently treated as the current Tab.
    pub fn mark_resumed(
        &mut self,
        launch: AgentSessionLaunch,
        updated_at: String,
    ) -> Result<(), AgentDomainError> {
        launch.validate()?;
        self.permission_mode = AgentLaunchPermissionMode::from_launch(self.agent_id, &launch);
        self.launch = launch;
        self.updated_at = updated_at;
        self.status = AgentSessionStatus::Active;
        Ok(())
    }
}

impl fmt::Debug for AgentSession {
    /// Logs can identify session identity and state, but do not output launch snapshots, environment variables, or local paths.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSession")
            .field("agent_session_id", &self.agent_session_id)
            .field("agent_id", &self.agent_id)
            .field("status", &self.status)
            .field("sensitive_values", &"<redacted>")
            .finish()
    }
}

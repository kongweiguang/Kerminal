//! Minimal Agent query use cases used by scope regression tests.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_core::model::{agents::AgentTargetBinding, identity::AgentSessionId};
use kerminal_core::{
    AppError, AppResult,
    agents::{
        AgentHistoryProjection, AgentHistoryRequest, AgentLauncherCatalog, AgentService,
        AgentSessionView, AgentTargetContext, AgentTargetResolution, AgentTerminalSnapshotRequest,
        AgentTextPreview, AgentTextSubmissionReceipt, CreateAgentSessionFromHistoryRequest,
        CreateAgentSessionRequest, RenameAgentSessionTitleRequest, SendAgentCommandRequest,
    },
};
use tokio_util::sync::CancellationToken;

/// The HTTP endpoint middleware only allows reading a fixed Agent; all uninvolved use cases
/// explicitly reject.
pub struct FixedAgentService {
    view: AgentSessionView,
}

impl FixedAgentService {
    /// Fix a real valid state projection for the routing middleware to verify the session-scoped endpoint.
    pub fn new(view: AgentSessionView) -> Self {
        Self { view }
    }
}

#[async_trait]
impl AgentService for FixedAgentService {
    /// This test does not rewrite the managed Agent's MCP endpoint.
    async fn configure_mcp_endpoint(
        &self,
        _endpoint: Option<String>,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        unused_operation()
    }

    /// This test only verifies the fixed Agent's scope and does not query Launcher config.
    async fn launcher_catalog(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        unused_operation()
    }

    /// This test does not save the Launcher selection.
    async fn select_launcher(
        &self,
        _key: kerminal_core::model::agents::AgentLauncherKey,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        unused_operation()
    }

    /// This test only verifies the existing Agent's tool scope and does not create an Agent.
    async fn create(
        &self,
        _request: CreateAgentSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_operation()
    }

    /// This test does not query the Agent list.
    async fn list(&self, _cancellation: CancellationToken) -> AppResult<Vec<AgentSessionView>> {
        unused_operation()
    }

    /// The scope fake does not query the history filter projection.
    async fn history(
        &self,
        _request: AgentHistoryRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentHistoryProjection> {
        unused_operation()
    }

    /// The scope fake does not create a new session from a history launch snapshot.
    async fn create_from_history(
        &self,
        _request: CreateAgentSessionFromHistoryRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_operation()
    }

    /// The scope fake does not rename history Agents.
    async fn rename_title(
        &self,
        _request: RenameAgentSessionTitleRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_operation()
    }

    /// Return the fixed valid Agent; other IDs must not map to this endpoint owner.
    async fn get(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test Agent lookup cancelled"));
        }
        if agent_session_id != self.view.session.agent_session_id {
            return Err(AppError::not_found("test Agent not found"));
        }
        Ok(self.view.clone())
    }

    /// This test does not resume the Agent CLI.
    async fn resume(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_operation()
    }

    /// This test does not archive Agents.
    async fn archive(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_operation()
    }

    /// This test does not change the Agent's preferred terminal.
    async fn bind_preferred_target(
        &self,
        _agent_session_id: AgentSessionId,
        _binding: AgentTargetBinding,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_operation()
    }

    /// This test does not resolve the Agent's preferred terminal.
    async fn resolve_preferred_target(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTargetResolution> {
        unused_operation()
    }

    /// This test does not read the Agent target context.
    async fn target_context(
        &self,
        _agent_session_id: AgentSessionId,
        _max_snapshot_bytes: usize,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTargetContext> {
        unused_operation()
    }

    /// This fixed fake only serves endpoint scope queries and does not provide the untested text
    /// preview capability.
    ///
    /// @author kongweiguang
    async fn preview_text(
        &self,
        _agent_session_id: AgentSessionId,
        _text: String,
        _max_bytes: usize,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview> {
        unused_operation()
    }

    /// This fixed fake does not control the Agent CLI writer, avoiding mistaking the MCP scope test
    /// for real send verification.
    ///
    /// @author kongweiguang
    async fn send_command_block_text(
        &self,
        _request: SendAgentCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt> {
        unused_operation()
    }

    /// This test does not record Agent terminal snapshots.
    async fn record_terminal_snapshot(
        &self,
        _request: AgentTerminalSnapshotRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        unused_operation()
    }
}

/// Uninvolved Agent operations must explicitly fail, avoiding the test fake fabricating false success.
fn unused_operation<T>() -> AppResult<T> {
    Err(AppError::unsupported("unused test Agent operation"))
}

//! MCP listener endpoint validation, runtime startup gating, and live Agent workspace sync.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use kerminal_application::{AppError, AppResult, sessions::SessionFilter};
use kerminal_domain::{
    agents::{AgentSession, AgentSessionStatus, agent_mcp_endpoint},
    sessions::{SessionLifecycle, SessionOwner},
};
use tokio_util::sync::CancellationToken;

use crate::{
    repository::AgentWorkspaceDocumentKind, workspace_documents::serialize_mcp_endpoint_document,
};

use super::{AgentSessionService, target_context::StoredMcpEndpointContext};

impl AgentSessionService {
    /// Compatible with the setting of endpoint for combined roots; synchronizes agent context through the same workspace CAS use cases.
    pub async fn set_mcp_endpoint(&self, endpoint: &str) -> AppResult<()> {
        self.configure_mcp_endpoint(Some(endpoint.to_owned()), CancellationToken::new())
            .await
    }

    /// In the Agent operation interface, click on the workspace CAS synchronization endpoint. If there is a partial failure, the address will not be released for use by new sessions.
    pub async fn configure_mcp_endpoint(
        &self,
        endpoint: Option<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if let Some(endpoint) = endpoint.as_deref() {
            validate_mcp_endpoint(endpoint)?;
        }
        let _gate = self
            .acquire_operation(&cancellation, "Agent MCP endpoint update was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent MCP endpoint update was cancelled")?;

        // First, cancel the old values to prevent new sessions from obtaining the closed listener addresses in case of stoppage or partial synchronization failures.
        *self.endpoint.write().await = None;
        self.sync_live_agent_endpoints(endpoint.as_deref(), &cancellation)
            .await?;
        if let Some(endpoint) = endpoint {
            *self.endpoint.write().await = Some(endpoint);
        }
        Ok(())
    }

    /// Only the currently running Active Agent workspaces are updated; archived, stale, and custom
    /// AGENTS files are not touched at all. The terminal list already serves as a source of live
    /// facts, and the reading of explicitly identified IDs should not be blocked by corrupted
    /// records from historical session full-table enumerations.
    async fn sync_live_agent_endpoints(
        &self,
        endpoint: Option<&str>,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let terminals = self.sessions.list(SessionFilter::default()).await?;
        let live_agent_ids = terminals
            .iter()
            .filter(|terminal| terminal.lifecycle == SessionLifecycle::Running)
            .filter_map(|terminal| match &terminal.owner {
                SessionOwner::Agent { agent_session_id } => Some(agent_session_id.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let mut first_error = None;

        for id in live_agent_ids {
            self.ensure_request_active(cancellation, "Agent MCP endpoint update was cancelled")?;
            let snapshot = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.read_session(id.clone(), token)
                })
                .await;
            let snapshot = match snapshot {
                Ok(snapshot) if snapshot.session.status == AgentSessionStatus::Active => snapshot,
                Ok(_) => continue,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let document = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.read_document(
                        id.clone(),
                        AgentWorkspaceDocumentKind::McpEndpointContext,
                        token,
                    )
                })
                .await;
            let document = match document {
                Ok(document) => document,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if let Some(contents) = document.contents.as_deref() {
                let stored = match serde_json::from_str::<StoredMcpEndpointContext>(contents) {
                    Ok(stored) => stored,
                    Err(error) => {
                        first_error.get_or_insert_with(|| {
                            AppError::configuration_corrupt("Agent MCP endpoint context")
                                .with_source(error)
                        });
                        continue;
                    }
                };
                if let Err(error) = stored.validate_for(&snapshot.session) {
                    first_error.get_or_insert(error);
                    continue;
                }
            }
            // The endpoint is a verified global listener address. The context file must contain the
            // path that is used for session-scoped operations, and this path should be consistent
            // with the content written during new creation or recovery processes.
            let scoped_endpoint =
                endpoint.map(|base| agent_mcp_endpoint(base, &snapshot.session.agent_session_id));
            let document = match serialize_mcp_endpoint_document(
                &snapshot.session,
                scoped_endpoint.as_deref(),
                document.revision,
            ) {
                Ok(document) => document,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let id = snapshot.session.agent_session_id.clone();
            if let Err(error) = self
                .await_cancellable(cancellation, |token| {
                    self.workspace.write_documents(id, vec![document], token)
                })
                .await
            {
                first_error.get_or_insert(error);
            }
        }

        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }

    /// Before entering the Agent operation gate, ensure that the same MCP controller is started/verified to avoid deadlocks during controller callbacks.
    pub(crate) async fn ensure_mcp_runtime_started(
        &self,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let weak_runtime = self
            .mcp_runtime
            .read()
            .map_err(|_| AppError::infrastructure("Agent MCP runtime reference is unavailable"))?
            .clone();
        let runtime =
            match weak_runtime {
                Some(runtime) => Some(runtime.upgrade().ok_or_else(|| {
                    AppError::unsupported("MCP runtime controller is unavailable")
                })?),
                None => None,
            };
        if let Some(runtime) = runtime {
            runtime.start(cancellation.clone()).await?;
        }
        self.endpoint().await.map(|_| ())
    }
}

/// It only accepts the real loopback HTTP endpoint provided by the MCP server. Writing data to external control addresses is prohibited.
///
/// @author kongweiguang
pub(super) fn validate_mcp_endpoint(endpoint: &str) -> AppResult<()> {
    let parsed = parse_loopback_mcp_endpoint(endpoint)?;
    if parsed.path() != "/mcp" {
        return Err(AppError::invalid(
            "Agent MCP endpoint must use loopback HTTP /mcp",
        ));
    }
    Ok(())
}

/// The data being written must match the scoped path of this session. The global `/mcp` is only
/// used for compatibility with old workspace files. Otherwise, existing sessions before the upgrade
/// will be considered corrupted during the next synchronization.
///
/// @author kongweiguang
pub(super) fn validate_stored_mcp_endpoint(
    endpoint: &str,
    session: &AgentSession,
) -> AppResult<()> {
    let parsed = parse_loopback_mcp_endpoint(endpoint)?;
    let scoped_path = format!("/mcp/agents/{}", session.agent_session_id.as_str());
    if parsed.path() != "/mcp" && parsed.path() != scoped_path {
        return Err(AppError::invalid(
            "Agent MCP endpoint must match the session-scoped path",
        ));
    }
    Ok(())
}

/// Only loopback HTTP addresses are accepted. The path is further validated by the caller, either globally or per scope.
///
/// @author kongweiguang
fn parse_loopback_mcp_endpoint(endpoint: &str) -> AppResult<url::Url> {
    let parsed = url::Url::parse(endpoint)
        .map_err(|_| AppError::invalid("Agent MCP endpoint is invalid"))?;
    if parsed.scheme() != "http"
        || parsed.host_str() != Some("127.0.0.1")
        || parsed.port().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(AppError::invalid(
            "Agent MCP endpoint must use loopback HTTP without credentials or query data",
        ));
    }
    Ok(parsed)
}

//! Protocol mapping for Agent session runtime tools.
//!
//! @author kongweiguang

use kerminal_application::{AppError, sessions::SessionFilter};
use kerminal_domain::sessions::{SessionLifecycle, SessionOwner};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{McpServices, terminal_tools};

const DEFAULT_CONTEXT_BYTES: usize = 24 * 1024;
const MAX_CONTEXT_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentContextArgs {
    agent_session_id: String,
    #[serde(default)]
    max_bytes: Option<usize>,
}

/// Return the agent record, bindings, and bounded terminal context together, so callers
/// do not have to stitch together queries from different generations.
///
/// @author kongweiguang
pub(crate) async fn target_context(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return terminal_tools::failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match terminal_tools::parse_args::<AgentContextArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return terminal_tools::failure(error),
    };
    let max_bytes = args.max_bytes.unwrap_or(DEFAULT_CONTEXT_BYTES);
    if max_bytes == 0 || max_bytes > MAX_CONTEXT_BYTES {
        return terminal_tools::failure(AppError::invalid(
            "maxBytes must be between 1 and 1048576",
        ));
    }
    let agent_id =
        match crate::helpers::resolve_agent_scope(services, Some(&args.agent_session_id), true) {
            Ok(Some(id)) => id,
            Ok(None) => {
                return terminal_tools::failure(AppError::invalid("agentSessionId is required"));
            }
            Err(error) => return terminal_tools::failure(error),
        };
    if services.agent_scope.is_some()
        && let Err(error) = terminal_tools::ensure_live_agent_scope(
            services,
            agent_id.clone(),
            cancellation.clone(),
        )
        .await
    {
        return terminal_tools::failure(error);
    }
    let service = match services.agent_service() {
        Ok(service) => service,
        Err(error) => return terminal_tools::failure(error),
    };
    match service
        .target_context(agent_id, max_bytes, cancellation.clone())
        .await
    {
        Ok(context) => {
            if let Some(recovery) = context
                .record
                .resume_recovery
                .as_ref()
                .or(context.session.resume_recovery.as_ref())
            {
                return terminal_tools::failure_with_data(
                    AppError::outcome_unknown("Agent resume metadata needs readback"),
                    super::agent_wire::resume_recovery_data(recovery),
                );
            }
            let sessions = match services.sessions.list(SessionFilter::default()).await {
                Ok(sessions) => sessions,
                Err(error) => return terminal_tools::failure(error),
            };
            let mut summaries = Vec::new();
            for session in sessions.iter().filter(|session| {
                session.lifecycle == SessionLifecycle::Running
                    && !matches!(session.owner, SessionOwner::Agent { .. })
            }) {
                if cancellation.is_cancelled() {
                    return terminal_tools::failure(AppError::cancelled(
                        "MCP request was cancelled",
                    ));
                }
                let mut summary = terminal_tools::session_summary(services, session).await;
                if let SessionOwner::Ui { tab_id, pane_id } = &session.owner
                    && let Some(object) = summary.as_object_mut()
                {
                    object.insert("tabId".to_owned(), json!(tab_id.as_str()));
                    object.insert("paneId".to_owned(), json!(pane_id.as_str()));
                }
                summaries.push((session.session_id.clone(), summary));
            }

            let terminal_summary = match (&context.snapshot, &context.target.resolved_session_id) {
                (Some(_), Some(target_id)) => match summaries
                    .iter()
                    .find(|(session_id, _)| session_id == target_id)
                {
                    Some((_, summary)) => Some(summary.clone()),
                    None => {
                        return terminal_tools::failure(AppError::conflict(
                            "Agent target changed while its context was being read",
                        ));
                    }
                },
                (Some(_), None) => {
                    return terminal_tools::failure(AppError::conflict(
                        "Agent snapshot has no resolved target session",
                    ));
                }
                (None, _) => None,
            };
            let terminals = summaries.into_iter().map(|(_, summary)| summary).collect();
            match super::agent_wire::target_context_value(
                &context,
                terminals,
                terminal_summary,
                max_bytes,
            ) {
                Ok(value) => {
                    // Hints for the scoped endpoint reflect committed settings; global/test
                    // wiring keeps the original empty hints.
                    let hints = if services.agent_scope.is_some() {
                        terminal_tools::agent_routing_hints(
                            services,
                            context.target.resolved_session_id.is_some(),
                        )
                        .await
                    } else {
                        Vec::new()
                    };
                    terminal_tools::success_with_hints(
                        "已读取 Agent 目标上下文。".to_owned(),
                        value,
                        Vec::new(),
                        hints,
                    )
                }
                Err(error) => terminal_tools::failure(error),
            }
        }
        Err(error) => terminal_tools::failure(error),
    }
}

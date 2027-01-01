//! Explicit adapter from MCP terminal tools to SessionService.
//!
//! @author kongweiguang

use std::ffi::OsString;

use kerminal_core::model::{
    identity::{AgentSessionId, HostId, SessionId},
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        SshInitialCommand, SshSessionTarget, TerminalSize,
    },
};
use kerminal_core::{
    AppError, AppResult,
    agents::AgentTerminalSnapshotRequest,
    sessions::{
        CreateSessionRequest, PlainTextSnapshotRequest, SessionFilter, SessionRuntimeMetadata,
        logging::redact_terminal_text,
    },
};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::McpServices;

const DEFAULT_COLUMNS: u16 = 120;
const DEFAULT_ROWS: u16 = 30;
const DEFAULT_SNAPSHOT_BYTES: usize = 24 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
const MAX_WRITE_WAIT_MS: u64 = 5_000;
const WRITE_WAIT_SNAPSHOT_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateArgs {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    agent_session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExplicitSessionArgs {
    session_id: String,
    #[serde(default)]
    agent_session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriteArgs {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    agent_session_id: Option<String>,
    #[serde(default)]
    binding_generation: Option<u64>,
    data: String,
    #[serde(default)]
    wait_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SnapshotArgs {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    agent_session_id: Option<String>,
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResizeArgs {
    session_id: String,
    cols: u16,
    rows: u16,
    #[serde(default)]
    agent_session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListArgs {
    #[serde(default)]
    agent_session_id: Option<String>,
}

/// Create a background session; the default shell is resolved via the shared ProfileService, and
/// an explicitly supplied shell keeps the caller's choice without creating an Agent TUI.
///
/// @author kongweiguang
pub(crate) async fn create(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match parse_args::<CreateArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let target_name = args.target.as_deref().unwrap_or("local");
    if let Some(agent_session_id) = args.agent_session_id.as_deref()
        && AgentSessionId::parse(agent_session_id).is_err()
    {
        return failure(AppError::invalid("agent session id"));
    }
    let target = match target_name {
        "local" => {
            if args.host_id.is_some() {
                return failure(AppError::invalid("hostId is only valid for an SSH target"));
            }
            if args.cwd.as_ref().is_some_and(|cwd| cwd.trim().is_empty()) {
                return failure(AppError::invalid("cwd cannot be empty"));
            }
            let mut local_target = match args.shell {
                Some(shell) if shell.trim().is_empty() => {
                    return failure(AppError::invalid("shell cannot be empty"));
                }
                Some(shell) => LocalSessionTarget {
                    program: OsString::from(shell),
                    args: Vec::new(),
                    working_directory: None,
                    environment: Default::default(),
                },
                None => {
                    if cancellation.is_cancelled() {
                        return failure(AppError::cancelled("MCP request was cancelled"));
                    }
                    let profiles = match services.require_profiles() {
                        Ok(profiles) => profiles,
                        Err(error) => return failure(error),
                    };
                    match profiles.default_local_session_target().await {
                        Ok(target) => target,
                        Err(error) => return failure(error),
                    }
                }
            };
            if let Some(cwd) = args.cwd {
                local_target.working_directory = Some(cwd.into());
            }
            SessionTarget::Local(local_target)
        }
        "ssh" => {
            if args.shell.is_some() {
                return failure(AppError::invalid("shell is only valid for local targets"));
            }
            let Some(host_id) = args.host_id.as_deref() else {
                return failure(AppError::invalid("SSH target requires hostId"));
            };
            let host_id = match HostId::parse(host_id) {
                Ok(host_id) => host_id,
                Err(error) => {
                    tracing::debug!(%error, "MCP terminal_create received an invalid host id");
                    return failure(AppError::invalid("host id"));
                }
            };
            if args.cwd.as_ref().is_some_and(|cwd| cwd.trim().is_empty()) {
                return failure(AppError::invalid("cwd cannot be empty"));
            }
            SessionTarget::Ssh(SshSessionTarget {
                host_id,
                working_directory: args.cwd.map(Into::into),
                command: None,
            })
        }
        _ => return failure(AppError::invalid("target must be local or ssh")),
    };
    let size = match terminal_size(
        args.cols.unwrap_or(DEFAULT_COLUMNS),
        args.rows.unwrap_or(DEFAULT_ROWS),
    ) {
        Ok(size) => size,
        Err(error) => return failure(error),
    };
    match services
        .sessions
        .create_cancellable(
            CreateSessionRequest {
                target: target.clone(),
                owner: SessionOwner::Mcp,
                size,
                initial_palette: None,
            },
            cancellation,
        )
        .await
    {
        Ok(session) => {
            let session_id = session.session_id.to_string();
            let target_kind = match target {
                SessionTarget::Local(_) => "local",
                SessionTarget::Ssh(_) => "ssh",
                _ => "unsupported",
            };
            success(
                format!("已创建 headless {target_kind} PTY；可继续使用显式 sessionId。"),
                json!({
                    "sessionId": session_id,
                    "session": session_summary(services, &session).await,
                    "target": target_kind,
                    "hostId": args.host_id,
                    "headless": true,
                    "scope": "global",
                    "outputBuffered": true,
                    "ui": { "tabCreated": false, "paneCreated": false }
                }),
                vec![
                    json!({ "type": "terminalSession", "id": session_id, "headless": true, "target": target_kind }),
                ],
            )
        }
        Err(error) => failure(error),
    }
}

/// Submit UTF-8 input verbatim; history eligibility and failure isolation are handled by the
/// application use case, while the Agent endpoint still resolves its target explicitly.
///
/// An explicit target of the right-side Agent is first judged by its real owner: only a Running
/// MCP headless session may bypass the routing setting, because it was created by
/// terminal_create for background execution and carries no risk of rewriting a user-visible
/// terminal. All other explicit targets and the implicit preferred target must read committed
/// settings first; when settings are missing or unreadable, fail closed rather than silently
/// treating a production wiring gap as "visible terminal".
///
/// @author kongweiguang
pub(crate) async fn write(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match parse_args::<WriteArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    if args.data.is_empty() {
        return failure(AppError::invalid("terminal input is empty"));
    }
    let wait_ms = args.wait_ms.unwrap_or(0);
    if wait_ms > MAX_WRITE_WAIT_MS {
        return failure(AppError::invalid("waitMs must be between 0 and 5000"));
    }
    let scoped = services.agent_scope.is_some();
    // An explicit scoped target looks up the real session first, so a confirmed-safe headless
    // write is unaffected by a settings read failure, and background mode does not resolve the
    // preferred binding first only to discover the target is user-visible.
    if scoped && let Some(explicit_session_id) = args.session_id.as_deref() {
        let session_id = match resolve_session_id(
            services,
            Some(explicit_session_id),
            args.agent_session_id.as_deref(),
            args.binding_generation,
            cancellation.clone(),
        )
        .await
        {
            Ok(session_id) => session_id,
            Err(error) => return failure(error),
        };
        let session = match find_session(services, &session_id).await {
            Ok(session) => session,
            Err(error) => return failure(error),
        };
        if session.as_ref().is_some_and(is_running_mcp_session) {
            return write_terminal_input(services, session_id, args.data, wait_ms, cancellation)
                .await;
        }
        let routing = match require_agent_command_routing(services).await {
            Ok(routing) => routing,
            Err(result) => return *result,
        };
        if routing == AgentCommandRouting::Background {
            let Some(session) = session else {
                return agent_background_session_missing();
            };
            // An exited or closing session cannot be written even with the right owner; let the
            // caller re-create rather than treating the application's generic not-found as a signal
            // that it may fall back to another terminal.
            if session.lifecycle != SessionLifecycle::Running {
                return agent_background_session_missing();
            }
            // Background mode accepts only Running MCP headless sessions created by
            // terminal_create; the Agent's own CLI, UI panes, and internal service sessions are
            // not command landing points.
            return agent_write_requires_explicit_headless();
        }
        return write_terminal_input(services, session_id, args.data, wait_ms, cancellation).await;
    }
    // An implicit scoped write must confirm routing before resolving the preferred binding, so
    // background mode does not touch a user-visible terminal.
    // A global endpoint keeps its original behavior even with an explicit agentSessionId,
    // unaffected by this switch.
    if scoped {
        let routing = match require_agent_command_routing(services).await {
            Ok(routing) => routing,
            Err(result) => return *result,
        };
        if routing == AgentCommandRouting::Background {
            return agent_write_requires_explicit_headless();
        }
    }
    let session_id = match resolve_session_id(
        services,
        args.session_id.as_deref(),
        args.agent_session_id.as_deref(),
        args.binding_generation,
        cancellation.clone(),
    )
    .await
    {
        Ok(session_id) => session_id,
        Err(error) => return failure(error),
    };
    write_terminal_input(services, session_id, args.data, wait_ms, cancellation).await
}

/// Execute the actual write uniformly; when optional `wait_ms > 0`, briefly wait after writing
/// and also read back the latest redacted output tail, reducing extra snapshot polling round
/// trips for the Agent in interactive command scenarios.
///
/// @author kongweiguang
async fn write_terminal_input(
    services: &McpServices,
    session_id: SessionId,
    data: String,
    wait_ms: u64,
    cancellation: CancellationToken,
) -> CallToolResult {
    let bytes_written = data.len();
    let commands = match services.require_commands() {
        Ok(commands) => commands,
        Err(error) => return failure(error),
    };
    let receipt = match commands
        .write_mcp_terminal_input(session_id.clone(), data, cancellation.clone())
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => return failure(error),
    };
    let mut payload = json!({ "bytesWritten": bytes_written });
    if wait_ms > 0 && !cancellation.is_cancelled() {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(wait_ms)) => {}
            _ = cancellation.cancelled() => {}
        }
        if !cancellation.is_cancelled()
            && let Ok(snapshot) = services
                .sessions
                .plaintext_snapshot(
                    session_id,
                    PlainTextSnapshotRequest {
                        include_scrollback: true,
                        max_lines: 200,
                        max_bytes: Some(WRITE_WAIT_SNAPSHOT_BYTES),
                    },
                )
                .await
        {
            let (safe_output, redacted) = redact_terminal_text(&snapshot.text);
            let mut safe_output = safe_output.to_string();
            let mut truncated = snapshot.truncated;
            truncate_utf8_to_bytes(&mut safe_output, WRITE_WAIT_SNAPSHOT_BYTES, &mut truncated);
            payload["snapshot"] = json!({
                "output": safe_output,
                "truncated": truncated,
                "redacted": redacted,
            });
        }
    }
    success(
        if receipt.history_error_code.is_some() {
            "已向终端写入输入字节；命令历史未能保存。".to_owned()
        } else {
            "已向终端写入输入字节。".to_owned()
        },
        payload,
        Vec::new(),
    )
}

/// Return a bounded plain-text snapshot from the terminal engine; never guess the Agent's output
/// source from the active Tab.
pub(crate) async fn snapshot(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match parse_args::<SnapshotArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let agent_session_id = match resolve_agent_scope(services, args.agent_session_id.as_deref()) {
        Ok(agent_session_id) => agent_session_id,
        Err(error) => return failure(error),
    };
    if let Some(agent_session_id) = &agent_session_id
        && let Err(error) =
            ensure_live_agent_scope(services, agent_session_id.clone(), cancellation.clone()).await
    {
        return failure(error);
    }
    let session_id = match resolve_session_id(
        services,
        args.session_id.as_deref(),
        args.agent_session_id.as_deref(),
        None,
        cancellation.clone(),
    )
    .await
    {
        Ok(session_id) => session_id,
        Err(error) => return failure(error),
    };
    let session = match services.sessions.list(SessionFilter::default()).await {
        Ok(sessions) => match sessions
            .into_iter()
            .find(|session| session.session_id == session_id)
        {
            Some(session) => session,
            None => return failure(AppError::not_found("Terminal session not found")),
        },
        Err(error) => return failure(error),
    };
    let max_bytes = args.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_BYTES);
    if max_bytes == 0 || max_bytes > MAX_SNAPSHOT_BYTES {
        return failure(AppError::invalid("maxBytes must be between 1 and 1048576"));
    }
    let snapshot = match services
        .sessions
        .plaintext_snapshot(
            session_id.clone(),
            PlainTextSnapshotRequest {
                include_scrollback: true,
                max_lines: 2000,
                max_bytes: Some(max_bytes),
            },
        )
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return failure(error),
    };
    let captured_bytes = snapshot.text.len();
    let (safe_output, redacted) = redact_terminal_text(&snapshot.text);
    let mut safe_output = safe_output.to_string();
    let mut truncated = snapshot.truncated;
    truncate_utf8_to_bytes(&mut safe_output, max_bytes, &mut truncated);
    if let Some(agent_session_id) = agent_session_id {
        let request = AgentTerminalSnapshotRequest {
            agent_session_id,
            target_session_id: session_id.clone(),
            output: safe_output.clone(),
            max_bytes,
            truncated,
            redacted,
        };
        let agent_service = match services.agent_service() {
            Ok(service) => service,
            Err(error) => return failure(error),
        };
        if let Err(error) = agent_service
            .record_terminal_snapshot(request, cancellation.clone())
            .await
        {
            return failure(error);
        }
    }
    success(
        format!(
            "已读取终端最近 {captured_bytes} 字节输出{}。",
            if truncated { "（已截断）" } else { "" }
        ),
        json!({
            "session": session_summary(services, &session).await,
            "snapshot": {
                "data": safe_output,
                "capturedBytes": captured_bytes,
                "maxBytes": max_bytes,
                "truncated": truncated,
                "redacted": redacted
            }
        }),
        vec![json!({ "type": "terminalSession", "id": session_id.as_str() })],
    )
}

/// Reuse the shared helpers, avoiding duplicate maintenance of the same error/parse logic in the
/// history module and external references.
pub(crate) use crate::helpers::{
    failure, failure_with_data, parse_args, success, success_with_hints, truncate_utf8_to_bytes,
};

/// Merge the routing scope with an explicit Agent ID; different identities must not expand a
/// session query into another Agent.
fn resolve_agent_scope(
    services: &McpServices,
    explicit_id: Option<&str>,
) -> Result<Option<AgentSessionId>, AppError> {
    crate::helpers::resolve_agent_scope(services, explicit_id, false)
}

/// Resize the specified session's PTY grid; the Agent routing scope must match the explicit ID,
/// but the operable global terminals are not restricted.
pub(crate) async fn resize(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match parse_args::<ResizeArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let agent_id = match resolve_agent_scope(services, args.agent_session_id.as_deref()) {
        Ok(agent_id) => agent_id,
        Err(error) => return failure(error),
    };
    if let Some(agent_id) = agent_id
        && let Err(error) = ensure_live_agent_scope(services, agent_id, cancellation.clone()).await
    {
        return failure(error);
    }
    let session_id = match SessionId::parse(&args.session_id) {
        Ok(session_id) => session_id,
        Err(error) => {
            tracing::debug!(%error, "MCP terminal_resize received an invalid session id");
            return failure(AppError::invalid("session id"));
        }
    };
    let size = match terminal_size(args.cols, args.rows) {
        Ok(size) => size,
        Err(error) => return failure(error),
    };
    match services.sessions.resize(session_id, size).await {
        Ok(()) => success(
            format!("终端尺寸已调整为 {}x{}。", args.cols, args.rows),
            json!({ "cols": args.cols, "rows": args.rows }),
            Vec::new(),
        ),
        Err(error) => failure(error),
    }
}

/// Close the explicit session and wait for the application service to reclaim the transport;
/// Agent routing only checks session context and is not a target permission boundary.
pub(crate) async fn close(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match parse_args::<ExplicitSessionArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let agent_id = match resolve_agent_scope(services, args.agent_session_id.as_deref()) {
        Ok(agent_id) => agent_id,
        Err(error) => return failure(error),
    };
    if let Some(agent_id) = agent_id
        && let Err(error) = ensure_live_agent_scope(services, agent_id, cancellation.clone()).await
    {
        return failure(error);
    }
    let session_id = match SessionId::parse(&args.session_id) {
        Ok(session_id) => session_id,
        Err(error) => {
            tracing::debug!(%error, "MCP terminal_close received an invalid session id");
            return failure(AppError::invalid("session id"));
        }
    };
    // Closing is a resource reclamation path: it must be allowed to release even if a plugin the
    // session depends on has been disabled, avoiding leftover PTY/transport.
    match services.sessions.close(session_id.clone()).await {
        Ok(()) => success(
            "终端会话已关闭。".to_owned(),
            json!({ "sessionId": session_id.as_str(), "closed": true }),
            vec![json!({ "type": "terminalSession", "id": session_id.as_str() })],
        ),
        Err(error) => failure(error),
    }
}

/// List sessions that actually exist in the runtime; the Agent scope only checks its own liveness
/// and does not narrow the global session capability.
pub(crate) async fn list(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let args = match parse_args::<ListArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let agent_id = match resolve_agent_scope(services, args.agent_session_id.as_deref()) {
        Ok(agent_id) => agent_id,
        Err(error) => return failure(error),
    };
    if let Some(agent_id) = agent_id
        && let Err(error) = ensure_live_agent_scope(services, agent_id, cancellation.clone()).await
    {
        return failure(error);
    }
    let sessions = match services.sessions.list(SessionFilter::default()).await {
        Ok(sessions) if !cancellation.is_cancelled() => sessions,
        Ok(_) => return failure(AppError::cancelled("MCP request was cancelled")),
        Err(error) => return failure(error),
    };
    let mut summaries = Vec::new();
    for session in sessions.iter().filter(|session| {
        session.lifecycle == SessionLifecycle::Running
            && !matches!(session.owner, SessionOwner::Agent { .. })
    }) {
        if cancellation.is_cancelled() {
            return failure(AppError::cancelled("MCP request was cancelled"));
        }
        summaries.push(session_summary(services, session).await);
    }
    let count = summaries.len();
    let entities = summaries
        .iter()
        .filter_map(|summary| {
            summary
                .get("id")
                .and_then(Value::as_str)
                .map(|id| json!({ "type": "terminalSession", "id": id }))
        })
        .collect();
    success(
        format!("当前全局 scope 包含 {count} 个用户终端。"),
        json!({
            "sessionCount": count,
            "sessions": summaries.clone(),
            "scope": { "kind": "global" },
            "terminals": summaries
        }),
        entities,
    )
}

/// Re-check session state before accepting an Agent scope; an unconfirmed resume can still enter
/// a query and explicitly return the original owner state.
pub(crate) async fn ensure_live_agent_scope(
    services: &McpServices,
    agent_id: AgentSessionId,
    cancellation: CancellationToken,
) -> Result<(), AppError> {
    let view = services
        .agent_service()?
        .get(agent_id, cancellation)
        .await?;
    if view.session.status != kerminal_core::model::agents::AgentSessionStatus::Active
        || (view.resume_recovery.is_none()
            && !view
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running))
    {
        return Err(AppError::conflict("Agent session is no longer active"));
    }
    Ok(())
}

/// Summarize the stable fields of a runtime session without serializing internal transport or
/// implementation state.
pub(crate) async fn session_summary(services: &McpServices, session: &SessionInfo) -> Value {
    // Metadata queries come from the session registry; on failure omit unknown details and do not
    // misreport a query fault as the integration being disabled.
    let runtime = match services
        .sessions
        .runtime_metadata(session.session_id.clone())
        .await
    {
        Ok(runtime) => Some(runtime),
        Err(error) => {
            tracing::debug!(%error, session_id = %session.session_id, "terminal runtime metadata is unavailable");
            None
        }
    };
    let (owner, headless) = match &session.owner {
        SessionOwner::Ui { .. } => ("ui", false),
        SessionOwner::Agent { .. } => ("agent", true),
        SessionOwner::Mcp => ("mcp", true),
        SessionOwner::Service { .. } => ("service", true),
    };
    let lifecycle = crate::helpers::session_lifecycle_wire(session.lifecycle);
    let (shell, cwd) = match &session.target {
        SessionTarget::Local(target) => (
            target.program.to_string_lossy().into_owned(),
            target
                .working_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        ),
        SessionTarget::Ssh(target) => (
            "ssh".to_owned(),
            target
                .working_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        ),
        SessionTarget::Telnet(_) => ("telnet".to_owned(), None),
        SessionTarget::Serial(target) => (target.device.to_string_lossy().into_owned(), None),
        SessionTarget::Container(target) => {
            (format!("{:?}", target.runtime).to_ascii_lowercase(), None)
        }
    };
    let target_ref = match &session.target {
        SessionTarget::Ssh(target) => Some(target.host_id.as_str()),
        SessionTarget::Container(target) => target.host_id.as_ref().map(|host_id| host_id.as_str()),
        _ => None,
    };
    let target = match &session.target {
        SessionTarget::Local(_) => json!({
            "type": "local",
            "shell": shell,
            "cwd": cwd
        }),
        SessionTarget::Ssh(target) => json!({
            "type": "ssh",
            "hostId": target.host_id.as_str(),
            "command": ssh_initial_command_value(target.command.as_ref()),
            "cwd": cwd
        }),
        SessionTarget::Telnet(_) => json!({ "type": "telnet" }),
        SessionTarget::Serial(target) => json!({
            "type": "serial",
            "device": target.device.to_string_lossy(),
        }),
        SessionTarget::Container(target) => json!({
            "type": "container",
            "hostId": target.host_id.as_ref().map(|id| id.as_str()),
            "runtime": format!("{:?}", target.runtime).to_ascii_lowercase(),
            "containerId": target.container_id
        }),
    };
    let status = if session.lifecycle == SessionLifecycle::Running {
        "running"
    } else {
        "exited"
    };
    let agent_session_id = match &session.owner {
        SessionOwner::Agent { agent_session_id } => Some(agent_session_id.as_str()),
        _ => None,
    };
    let mut summary = json!({
        "id": session.session_id.as_str(),
        "sessionId": session.session_id.as_str(),
        "shell": shell,
        "cwd": cwd,
        "pid": runtime.and_then(|metadata| metadata.process_id),
        "targetRef": target_ref,
        "targetToken": null,
        "shellIntegration": runtime.map(|metadata| session_shell_integration(session, metadata)),
        "target": target,
        "owner": owner,
        "cols": session.size.columns(),
        "rows": session.size.rows(),
        "status": status,
        "lifecycle": lifecycle,
        "connectionState": if status == "running" { "connected" } else { "disconnected" },
        "headless": headless
    });
    if let Some(agent_session_id) = agent_session_id {
        summary["agentSessionId"] = json!(agent_session_id);
    }
    summary
}

/// Map the structured SSH initial command to a stable wire value, avoiding the domain command
/// type depending on serde.
fn ssh_initial_command_value(command: Option<&SshInitialCommand>) -> Value {
    match command {
        None => Value::Null,
        Some(SshInitialCommand::Shell(script)) => json!({
            "kind": "shell",
            "script": script
        }),
        Some(SshInitialCommand::Process { program, args }) => json!({
            "kind": "process",
            "program": program,
            "args": args
        }),
    }
}

/// Preserve the legacy terminal summary semantics per the transport-reported launch hook and
/// actual OSC state.
fn session_shell_integration(session: &SessionInfo, metadata: SessionRuntimeMetadata) -> Value {
    let enabled = metadata.shell_integration_enabled;
    let reason = if enabled || metadata.shell_integration_observed || metadata.prompt_ready {
        None
    } else {
        Some("Shell integration is not enabled for this session")
    };
    let shell = match &session.target {
        SessionTarget::Local(target) if enabled => target
            .program
            .to_string_lossy()
            .rsplit(['\\', '/'])
            .next()
            .map(str::to_owned),
        _ => None,
    };
    json!({
        "status": if enabled { "enabled" } else { "disabled" },
        "shell": shell,
        "scriptPath": Value::Null,
        "reason": reason
    })
}

/// Keep the `parse_session_id` call site and delegate uniformly to shared domain ID parsing.
fn parse_session_id(value: Option<&str>) -> Result<SessionId, AppError> {
    let value = value.ok_or_else(|| AppError::invalid("sessionId is required"))?;
    crate::helpers::parse_domain_id(value, SessionId::parse, "session id")
}

/// Create a non-zero terminal grid size and reject requests exceeding protocol field widths.
fn terminal_size(columns: u16, rows: u16) -> Result<TerminalSize, AppError> {
    TerminalSize::new(columns, rows, 0, 0).map_err(|_| AppError::invalid("terminal size"))
}

/// The current routing for Agent terminal commands; shares the same committed settings as the
/// settings page and builds no second runtime cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentCommandRouting {
    /// Write to the preferred visible terminal, preserving the pre-0.4 interaction.
    Visible,
    /// Allow only an explicit headless session, avoiding a background Agent rewriting the
    /// terminal the user is viewing.
    Background,
}

/// Read committed settings; when no settings repository is injected return None, keeping the
/// legacy fixture's empty nextHints contract.
///
/// A real read failure must propagate; never silently treat corrupted or unreadable config as
/// "visible terminal" and keep writing.
///
/// @author kongweiguang
async fn stored_agent_command_routing(
    services: &McpServices,
) -> AppResult<Option<AgentCommandRouting>> {
    let Some(preferences) = services.preferences.as_ref() else {
        return Ok(None);
    };
    let loaded = preferences.load_settings().await?;
    Ok(Some(
        if loaded.settings.terminal.agent_commands_in_terminal {
            AgentCommandRouting::Visible
        } else {
            AgentCommandRouting::Background
        },
    ))
}

/// The execution path needs a definite policy; without a settings repository it must not guess
/// where the command should execute.
///
/// The production composition root must inject preferences; only offline fixtures omit them. An
/// explicit Running MCP headless target has already been allowed before calling this function,
/// so rejection here does not block a safe background session; for other implicit or visible
/// targets, when routing is unavailable it is better to fail than to default to writing to the
/// visible terminal.
/// Only allocate the full MCP error response on the failure path, keeping the existing response
/// shape and hints.
///
/// @author kongweiguang
pub(crate) async fn require_agent_command_routing(
    services: &McpServices,
) -> Result<AgentCommandRouting, Box<CallToolResult>> {
    match stored_agent_command_routing(services).await {
        Ok(Some(routing)) => Ok(routing),
        Ok(None) => Err(Box::new(agent_routing_settings_unavailable())),
        Err(error) => Err(Box::new(failure(error))),
    }
}

/// Reject routing-dependent writes when the settings repository is missing, avoiding a silent
/// "visible terminal" assumption on a production wiring gap.
///
/// The alternative path is still an explicit headless session created by terminal_create; that
/// path does not read this setting.
///
/// @author kongweiguang
fn agent_routing_settings_unavailable() -> CallToolResult {
    failure_with_data(
        AppError::unsupported(
            "Agent command routing settings are unavailable; create a headless session with terminal_create and pass its explicit sessionId",
        ),
        json!({
            "setting": "terminal.agentCommandsInTerminal",
            "required": "explicitHeadlessSessionId",
            "route": "unavailable",
            "fallback": crate::protocol::tool_names::TERMINAL_CREATE
        }),
    )
}

/// Determine whether the explicit target is a Running headless session created by terminal_create.
///
/// Accept only the MCP owner: a UI pane is the terminal the user is watching, the Agent's own CLI
/// is the assistant process, and a Service session is an internal orchestration target; even if
/// they are all headless, they cannot be a right-side command landing point.
///
/// @author kongweiguang
fn is_running_mcp_session(session: &SessionInfo) -> bool {
    session.lifecycle == SessionLifecycle::Running && matches!(session.owner, SessionOwner::Mcp)
}

/// Look up the target through the existing session list; do not maintain a second session
/// registry in the adapter.
///
/// @author kongweiguang
async fn find_session(
    services: &McpServices,
    session_id: &SessionId,
) -> AppResult<Option<SessionInfo>> {
    Ok(services
        .sessions
        .list(SessionFilter::default())
        .await?
        .into_iter()
        .find(|session| &session.session_id == session_id))
}

/// In background mode reject visible-terminal writes and give an actionable alternative;
/// `ssh_command` is inherently enabled with core capabilities.
///
/// The hint stays `&'static str` to reuse the stable conflict error construction without
/// interpolating user input.
///
/// @author kongweiguang
fn agent_write_requires_explicit_headless() -> CallToolResult {
    let message = "Agent command routing is set to background; use terminal_create with an explicit headless sessionId, or ssh_command for non-interactive remote work";
    failure_with_data(
        AppError::conflict(message),
        json!({
            "setting": "terminal.agentCommandsInTerminal",
            "required": "explicitHeadlessSessionId",
            "route": "background"
        }),
    )
}

/// In background mode, when an explicit session has disappeared or exited, give a recoverable
/// alternative before writing.
///
/// This uses conflict instead of passing through the application's not-found verbatim, because
/// what the caller really needs to know is "do not fall back to the visible terminal; re-create a
/// headless session"; a session that is exiting must not be written to even if it still appears
/// in the list.
///
/// @author kongweiguang
fn agent_background_session_missing() -> CallToolResult {
    failure_with_data(
        AppError::conflict(
            "Terminal session was not found or is no longer running; create a headless session with terminal_create and pass its sessionId",
        ),
        json!({
            "setting": "terminal.agentCommandsInTerminal",
            "required": "explicitHeadlessSessionId",
            "route": "background",
            "fallback": crate::protocol::tool_names::TERMINAL_CREATE
        }),
    )
}

/// Hints must be tied to the target resolved in this call, avoiding guiding the assistant to
/// write to an unbound or stale terminal when visible mode is on.
///
/// With no settings repository injected, keep the original empty nextHints; on read failure do
/// not speculate the mode.
///
/// @author kongweiguang
pub(crate) async fn agent_routing_hints(
    services: &McpServices,
    has_live_preferred_target: bool,
) -> Vec<String> {
    match stored_agent_command_routing(services).await {
        Ok(None) => Vec::new(),
        Ok(Some(AgentCommandRouting::Visible)) if has_live_preferred_target => vec![
            "当前设置为在绑定的主终端 Tab 中执行。用 terminal_write 提交命令（data 末尾带回车，省略 sessionId，把 targetBinding.generation 传为 bindingGeneration），再用 terminal_snapshot 读取原 targetTerminalSessionId 的输出并确认完成。普通切换 Tab 保留原绑定。".to_owned(),
        ],
        Ok(Some(AgentCommandRouting::Visible)) => vec![
            "可见终端模式已开启，当前没有可用的首选终端。请让用户确认目标后再执行绑定终端的命令。".to_owned(),
        ],
        Ok(Some(AgentCommandRouting::Background)) => vec![
            "当前设置为后台执行：不要写入首选可见终端；一次性或交互式命令都先用 terminal_create 创建 headless 会话并显式传入返回的 sessionId，非交互远程命令也可使用 ssh_command。".to_owned(),
        ],
        Err(_) => vec![
            "无法读取 Agent 命令路由设置；写入可见终端前请先确认设置页中的终端命令路由状态。".to_owned(),
        ],
    }
}

#[cfg(test)]
#[path = "../tests/unit/terminal_command_wire.rs"]
mod terminal_command_wire_tests;

/// The explicit session id always takes precedence; only the built-in Agent endpoint may omit
/// the id and resolve its preferred binding.
async fn resolve_session_id(
    services: &McpServices,
    explicit_session_id: Option<&str>,
    explicit_agent_session_id: Option<&str>,
    binding_generation: Option<u64>,
    cancellation: CancellationToken,
) -> Result<SessionId, AppError> {
    let explicit_agent = explicit_agent_session_id
        .map(AgentSessionId::parse)
        .transpose()
        .map_err(|_| AppError::invalid("agent session id"))?;
    if let (Some(scoped), Some(explicit)) = (&services.agent_scope, &explicit_agent)
        && scoped != explicit
    {
        return Err(AppError::conflict(
            "Agent endpoint session does not match agentSessionId",
        ));
    }
    if let Some(session_id) = explicit_session_id {
        return parse_session_id(Some(session_id));
    }
    let agent_session_id = match (&services.agent_scope, explicit_agent) {
        (Some(scoped), _) => scoped.clone(),
        (None, Some(explicit)) => explicit,
        (None, None) => return Err(AppError::invalid("sessionId is required")),
    };
    let agent_service = services.agent_service()?;
    let resolution = agent_service
        .resolve_preferred_target(agent_session_id, cancellation)
        .await?;
    if binding_generation.is_some_and(|requested| requested != resolution.binding.generation) {
        return Err(AppError::conflict(
            "Agent terminal binding generation has changed",
        ));
    }
    resolution
        .resolved_session_id
        .ok_or_else(|| AppError::conflict("Agent session has no live preferred terminal"))
}

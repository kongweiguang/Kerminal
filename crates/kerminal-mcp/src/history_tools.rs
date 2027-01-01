//! Read-only query adapter for MCP command history.
//!
//! @author kongweiguang

use kerminal_application::AppError;
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget,
    },
    identity::{HostId, PaneId, SessionId},
};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    helpers::{
        collapse_whitespace, failure, lookup_wire_enum, parse_args, parse_domain_id, success,
        truncate_chars,
    },
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HistorySearchArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    pane_id: Option<String>,
    #[serde(default)]
    remote_host_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Dispatch only the frozen `history_search`; MCP gets no history write, configuration, or
/// catalog management entry.
///
/// @author kongweiguang
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if tool_id != crate::protocol::tool_names::HISTORY_SEARCH {
        return failure(AppError::unsupported("history tool is not available"));
    }
    history_search(services, arguments, cancellation).await
}

/// Observe the cancellation token passed by the host before and after the query, ensuring
/// late results are not returned to an already-cancelled call.
///
/// @author kongweiguang
pub(crate) async fn history_search(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("history search cancelled"));
    }
    let args = match parse_args::<HistorySearchArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let request = match build_history_request(args) {
        Ok(request) => request,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("history search cancelled"));
    }
    let commands = match services.require_commands() {
        Ok(commands) => commands,
        Err(error) => return failure(error),
    };
    let entries = match commands.list_history(request).await {
        Ok(entries) => entries,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("history search cancelled"));
    }
    let items: Vec<Value> = entries.iter().map(project_history_entry).collect();
    let entities: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "type": "commandHistory",
                "id": entry.id,
                "target": history_target_wire(entry.target),
                "source": history_source_wire(entry.source),
                "remoteHostId": entry.remote_host_id.as_ref().map(HostId::as_str),
                "sessionId": entry.session_id.as_ref().map(SessionId::as_str),
            })
        })
        .collect();
    success(
        summarize_history(&entries),
        json!({
            "count": items.len(),
            "entries": items,
        }),
        entities,
    )
}

/// Project the structured safe fields of a single command history entry; overlong commands are
/// bounded-truncated at a Unicode boundary for programmatic handling by callers.
///
/// @author kongweiguang
fn project_history_entry(entry: &CommandHistoryEntry) -> Value {
    const MAX_ENTRY_COMMAND_CHARS: usize = 512;
    let mut characters = entry.command.chars();
    let command: String = characters.by_ref().take(MAX_ENTRY_COMMAND_CHARS).collect();
    let truncated = characters.next().is_some();
    json!({
        "id": entry.id,
        "command": command,
        "truncated": truncated,
        "target": history_target_wire(entry.target),
        "source": history_source_wire(entry.source),
        "remoteHostId": entry.remote_host_id.as_ref().map(HostId::as_str),
        "sessionId": entry.session_id.as_ref().map(SessionId::as_str),
        "paneId": entry.pane_id.as_ref().map(PaneId::as_str),
        "cwd": entry.cwd,
        "shell": entry.shell,
        "createdAt": entry.created_at,
    })
}

/// Map the history target enum to a stable lowercase wire value.
///
/// @author kongweiguang
const fn history_target_wire(target: CommandHistoryTarget) -> &'static str {
    match target {
        CommandHistoryTarget::Local => "local",
        CommandHistoryTarget::Ssh => "ssh",
        CommandHistoryTarget::Telnet => "telnet",
        CommandHistoryTarget::Serial => "serial",
        CommandHistoryTarget::Container => "container",
    }
}

/// Map the history source enum to a stable lowercase wire value.
///
/// @author kongweiguang
const fn history_source_wire(source: CommandHistorySource) -> &'static str {
    match source {
        CommandHistorySource::User => "user",
        CommandHistorySource::Snippet => "snippet",
        CommandHistorySource::Broadcast => "broadcast",
        CommandHistorySource::Tool => "tool",
        CommandHistorySource::Workflow => "workflow",
    }
}

/// Parse MCP boundary strings into domain value types, rejecting filter enums not exposed by
/// the history tool contract.
///
/// @author kongweiguang
fn build_history_request(args: HistorySearchArgs) -> Result<CommandHistoryListRequest, AppError> {
    const ALLOWED_TARGETS: &[(&str, CommandHistoryTarget)] = &[
        ("local", CommandHistoryTarget::Local),
        ("ssh", CommandHistoryTarget::Ssh),
    ];
    const ALLOWED_SOURCES: &[(&str, CommandHistorySource)] = &[
        ("user", CommandHistorySource::User),
        ("snippet", CommandHistorySource::Snippet),
        ("broadcast", CommandHistorySource::Broadcast),
        ("tool", CommandHistorySource::Tool),
    ];
    let target = args
        .target
        .as_deref()
        .map(|value| {
            lookup_wire_enum(ALLOWED_TARGETS, value)
                .ok_or_else(|| AppError::invalid("target must be local or ssh"))
        })
        .transpose()?;
    let source = args
        .source
        .as_deref()
        .map(|value| {
            lookup_wire_enum(ALLOWED_SOURCES, value)
                .ok_or_else(|| AppError::invalid("source is not supported by history_search"))
        })
        .transpose()?;
    Ok(CommandHistoryListRequest {
        query: args.query,
        source,
        target,
        pane_id: args
            .pane_id
            .map(|value| parse_domain_id(&value, PaneId::parse, "paneId"))
            .transpose()?,
        remote_host_id: args
            .remote_host_id
            .map(|value| parse_domain_id(&value, HostId::parse, "remoteHostId"))
            .transpose()?,
        session_id: args
            .session_id
            .map(|value| parse_domain_id(&value, SessionId::parse, "sessionId"))
            .transpose()?,
        limit: args.limit,
    })
}

/// Keep the legacy tool's no-match hint and latest-five summary; the structured result remains
/// an empty object for compatibility with the frozen external response.
fn summarize_history(entries: &[CommandHistoryEntry]) -> String {
    if entries.is_empty() {
        return "没有匹配的命令历史。".to_owned();
    }
    let samples = entries
        .iter()
        .take(5)
        .map(|entry| {
            let target = match entry.target {
                CommandHistoryTarget::Local => "本地",
                CommandHistoryTarget::Ssh => "SSH",
                CommandHistoryTarget::Telnet => "Telnet",
                CommandHistoryTarget::Serial => "Serial",
                CommandHistoryTarget::Container => "容器",
            };
            let (summary, _) = truncate_chars(&collapse_whitespace(&entry.command), 160, true);
            format!("{target}: {summary}")
        })
        .collect::<Vec<_>>()
        .join("；");
    format!("找到 {} 条命令历史。最近记录：{samples}。", entries.len())
}

#[cfg(test)]
#[path = "../tests/unit/history_tools.rs"]
mod tests;

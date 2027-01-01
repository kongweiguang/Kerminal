//! MCP 命令历史的只读查询适配。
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

/// 仅派发冻结的 `history_search`；MCP 不获得历史写入、配置或目录管理入口。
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

/// 查询前后都观察 host 传入的取消令牌，确保迟到结果不会继续返回给已取消调用。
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

/// 投影单条命令历史的结构化安全字段，超长命令按 Unicode 边界有界截断，方便调用方程序化处理。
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

/// 映射历史目标枚举为稳定小写 wire 值。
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

/// 映射历史来源枚举为稳定小写 wire 值。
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

/// 把 MCP 边界字符串解析为领域值类型，并拒绝历史工具契约未公开的过滤枚举。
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

/// 保持旧工具的无命中提示和最近五条摘要；结构化结果仍为空对象以兼容冻结外部响应。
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

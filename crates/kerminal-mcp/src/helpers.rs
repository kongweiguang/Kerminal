//! MCP 工具适配层共享的参数解析、标识符校验、状态映射与结构化响应原语。
//!
//! 集中收敛跨工具重复的 JSON-RPC 错误封装、取消检查、空白裁剪、枚举 wire 映射与摘要截断，
//! 确保所有工具对外保持统一安全的错误外形且不重复维护两份规则。
//!
//! @author kongweiguang

use kerminal_application::{AppError, PublicErrorCode};
use kerminal_domain::{
    agents::AgentSessionStatus, identity::AgentSessionId, sessions::SessionLifecycle,
};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::McpServices;

/// 若请求已取消，返回标准 `cancelled` 结构化错误，供各入口在执行业务前统一短路。
///
/// @author kongweiguang
pub(crate) fn check_cancelled(
    cancellation: &CancellationToken,
    message: &'static str,
) -> Option<CallToolResult> {
    cancellation
        .is_cancelled()
        .then(|| failure(AppError::cancelled(message)))
}

/// 将参数映射错误降为不含原始 JSON、命令或 secret 的稳定公开应用错误。
///
/// @author kongweiguang
pub(crate) fn parse_args<T: for<'de> Deserialize<'de>>(
    arguments: Map<String, Value>,
) -> Result<T, AppError> {
    serde_json::from_value(Value::Object(arguments)).map_err(|error| {
        tracing::debug!(%error, "invalid MCP tool argument shape");
        AppError::invalid("tool arguments")
    })
}

/// 按声明式 `(wire_token, value)` 表解析可选枚举参数，避免各工具重复手写 `match`。
///
/// @author kongweiguang
pub(crate) fn lookup_wire_enum<T: Copy>(table: &[(&str, T)], value: &str) -> Option<T> {
    table
        .iter()
        .find_map(|(token, variant)| (*token == value).then_some(*variant))
}

/// 裁剪首尾空白并丢弃空字符串，避免空白筛选词被误当作精确匹配条件。
///
/// @author kongweiguang
pub(crate) fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// 裁剪拥有所有权的可选字符串并过滤空值。
///
/// @author kongweiguang
pub(crate) fn trimmed_owned(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 解析必填或已提供的领域 ID，失败时只返回稳定字段名错误而不泄露原始输入。
///
/// @author kongweiguang
pub(crate) fn parse_domain_id<T, E>(
    raw: &str,
    parse: impl FnOnce(&str) -> Result<T, E>,
    error_message: &'static str,
) -> Result<T, AppError> {
    parse(raw).map_err(|_| AppError::invalid(error_message))
}

/// 合并路由 scope 与显式 Agent ID；不同身份不得把查询扩展到另一 Agent。
///
/// `require_id` 为 true 时在两者均缺失的情况下返回 `agentSessionId is required`。
///
/// @author kongweiguang
pub(crate) fn resolve_agent_scope(
    services: &McpServices,
    explicit_id: Option<&str>,
    require_id: bool,
) -> Result<Option<AgentSessionId>, AppError> {
    let explicit = explicit_id
        .map(|value| parse_domain_id(value, AgentSessionId::parse, "agent session id"))
        .transpose()?;
    match (&services.agent_scope, explicit) {
        (Some(scoped), Some(explicit)) if *scoped != explicit => Err(AppError::conflict(
            "Agent endpoint session does not match agentSessionId",
        )),
        (Some(scoped), _) => Ok(Some(scoped.clone())),
        (None, Some(explicit)) => Ok(Some(explicit)),
        (None, None) if require_id => Err(AppError::invalid("agentSessionId is required")),
        (None, None) => Ok(None),
    }
}

/// 将终端生命周期映射为稳定小写 wire 标识，供终端摘要与运行态快照共用。
///
/// @author kongweiguang
pub(crate) const fn session_lifecycle_wire(lifecycle: SessionLifecycle) -> &'static str {
    match lifecycle {
        SessionLifecycle::Starting => "starting",
        SessionLifecycle::Running => "running",
        SessionLifecycle::Closing => "closing",
        SessionLifecycle::Exited => "exited",
        SessionLifecycle::Closed => "closed",
        SessionLifecycle::Failed => "failed",
    }
}

/// 将 Agent 会话生命周期映射为稳定小写 wire 标识，供运行态快照与 `agent_wire` 共用。
///
/// @author kongweiguang
pub(crate) const fn agent_status_wire(status: AgentSessionStatus) -> &'static str {
    match status {
        AgentSessionStatus::Active => "active",
        AgentSessionStatus::Archived => "archived",
        AgentSessionStatus::Stale => "stale",
    }
}

/// 将多行文本中的连续空白折叠为单空格，用于生成简洁单行摘要。
///
/// @author kongweiguang
pub(crate) fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 按 Unicode 字符边界截断文本，可选追加省略号，避免多字节字符被截断。
///
/// @author kongweiguang
pub(crate) fn truncate_chars(value: &str, max_chars: usize, ellipsis: bool) -> (String, bool) {
    let mut characters = value.chars();
    let truncated: String = characters.by_ref().take(max_chars).collect();
    let was_truncated = characters.next().is_some();
    if was_truncated && ellipsis {
        (format!("{truncated}..."), true)
    } else {
        (truncated, was_truncated)
    }
}

/// 脱敏后可能使字符串变长；截断时严格回退到 UTF-8 字符边界并置位 `truncated`。
///
/// @author kongweiguang
pub(crate) fn truncate_utf8_to_bytes(value: &mut String, max_bytes: usize, truncated: &mut bool) {
    if value.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
    *truncated = true;
}

/// 生成既兼容旧 MCP schema 又携带稳定顶层字段的结构化成功响应。
///
/// @author kongweiguang
pub(crate) fn success(summary: String, data: Value, entities: Vec<Value>) -> CallToolResult {
    success_with_hints(summary, data, entities, Vec::new())
}

/// 生成带实时 `nextHints` 的结构化成功响应，复用既有顶层外形而不扩张协议。
///
/// @author kongweiguang
pub(crate) fn success_with_hints(
    summary: String,
    data: Value,
    entities: Vec<Value>,
    next_hints: Vec<String>,
) -> CallToolResult {
    CallToolResult::structured(json!({
        "summary": summary,
        "data": data,
        "entities": entities,
        "nextHints": next_hints
    }))
}

/// 构造统一结构化错误响应，供所有自定义错误分类复用同一固定 JSON 外形。
///
/// @author kongweiguang
pub(crate) fn structured_error<H: serde::Serialize>(
    message: &str,
    error_kind: &str,
    recoverable: bool,
    data: Value,
    entities: Vec<Value>,
    next_hints: Vec<H>,
) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "summary": message,
        "error": message,
        "data": data,
        "entities": entities,
        "errorKind": error_kind,
        "recoverable": recoverable,
        "nextHints": next_hints
    }))
}

/// 映射应用错误为 MCP 可见的稳定错误码；不泄露底层错误文本或凭据。
///
/// @author kongweiguang
pub(crate) fn failure(error: AppError) -> CallToolResult {
    failure_with_data(error, json!({}))
}

/// 生成带有可恢复查询标识的结构化错误，同时沿用 MCP 的固定安全错误外形。
///
/// @author kongweiguang
pub(crate) fn failure_with_data(error: AppError, data: Value) -> CallToolResult {
    let code = error.public_code();
    let recoverable = matches!(
        code,
        PublicErrorCode::Conflict | PublicErrorCode::Infrastructure
    ) && code != PublicErrorCode::OutcomeUnknown;
    let message = error.public_message();
    let next_hints: Vec<&str> = if code == PublicErrorCode::OutcomeUnknown {
        vec!["先查询或读回受影响资源；确认操作未生效后再决定是否重新提交。"]
    } else if recoverable {
        vec!["确认目标状态后再重试。"]
    } else {
        Vec::new()
    };
    structured_error(
        message,
        code.as_str(),
        recoverable,
        data,
        Vec::new(),
        next_hints,
    )
}

//! Shared primitives for the MCP tool adapter layer: argument parsing, identifier validation,
//! status mapping, and structured responses.
//!
//! Centralizes cross-tool duplication of JSON-RPC error envelopes, cancellation checks,
//! whitespace trimming, enum wire mapping, and summary truncation, so every tool keeps a
//! consistent, safe error shape without maintaining two copies of the rules.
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

/// If the request was cancelled, return the standard `cancelled` structured error so every
/// entry point can short-circuit uniformly before doing business work.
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

/// Downgrade an argument-mapping error to a stable public application error that carries no
/// raw JSON, command, or secret.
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

/// Resolve an optional enum argument from a declarative `(wire_token, value)` table, avoiding
/// repeated hand-written `match` in each tool.
///
/// @author kongweiguang
pub(crate) fn lookup_wire_enum<T: Copy>(table: &[(&str, T)], value: &str) -> Option<T> {
    table
        .iter()
        .find_map(|(token, variant)| (*token == value).then_some(*variant))
}

/// Trim leading/trailing whitespace and drop empty strings, so a blank filter term is not
/// mistaken for an exact-match condition.
///
/// @author kongweiguang
pub(crate) fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Trim an owned optional string and filter out empty values.
///
/// @author kongweiguang
pub(crate) fn trimmed_owned(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Parse a required or already-provided domain ID; on failure return only a stable field-name
/// error without leaking the raw input.
///
/// @author kongweiguang
pub(crate) fn parse_domain_id<T, E>(
    raw: &str,
    parse: impl FnOnce(&str) -> Result<T, E>,
    error_message: &'static str,
) -> Result<T, AppError> {
    parse(raw).map_err(|_| AppError::invalid(error_message))
}

/// Merge the routing scope with an explicit Agent ID; different identities must not expand a
/// query into another Agent.
///
/// When `require_id` is true and both are absent, returns `agentSessionId is required`.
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

/// Map the terminal lifecycle to a stable lowercase wire identifier shared by terminal
/// summaries and runtime snapshots.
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

/// Map the Agent session lifecycle to a stable lowercase wire identifier shared by runtime
/// snapshots and `agent_wire`.
///
/// @author kongweiguang
pub(crate) const fn agent_status_wire(status: AgentSessionStatus) -> &'static str {
    match status {
        AgentSessionStatus::Active => "active",
        AgentSessionStatus::Archived => "archived",
        AgentSessionStatus::Stale => "stale",
    }
}

/// Collapse consecutive whitespace in multi-line text into single spaces to produce a concise
/// single-line summary.
///
/// @author kongweiguang
pub(crate) fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncate text at a Unicode character boundary with an optional ellipsis, so multi-byte
/// characters are never split.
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

/// Redaction can lengthen a string; when truncating, fall back strictly to a UTF-8 character
/// boundary and set `truncated`.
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

/// Produce a structured success response compatible with the legacy MCP schema while carrying
/// stable top-level fields.
///
/// @author kongweiguang
pub(crate) fn success(summary: String, data: Value, entities: Vec<Value>) -> CallToolResult {
    success_with_hints(summary, data, entities, Vec::new())
}

/// Produce a structured success response with live `nextHints`, reusing the existing top-level
/// shape without expanding the protocol.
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

/// Build the unified structured error response so all custom error classifications share the
/// same fixed JSON shape.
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

/// Map an application error to a stable MCP-visible error code; do not leak underlying error
/// text or credentials.
///
/// @author kongweiguang
pub(crate) fn failure(error: AppError) -> CallToolResult {
    failure_with_data(error, json!({}))
}

/// Build a structured error carrying recoverable query identifiers while reusing MCP's fixed
/// safe error shape.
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

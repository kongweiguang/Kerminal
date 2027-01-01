//! Bridge from external plugin `contributes.mcp_tools` to the MCP protocol catalog and runtime calls.
//!
//! MCP tools declared by enabled plugins are exposed uniformly as
//! `plugin_<publisher>_<plugin_name>_<tool_name>`, reusing `PluginRuntimeService` and
//! `PluginRegistry` gating without separately maintaining plugin processes or configuration caches.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use kerminal_application::{
    AppError, plugin_ports::plugin_business_error, plugin_runtime::PluginMcpToolDeclaration,
};
use kerminal_domain::plugins::PluginId;
use kerminal_plugin_protocol::{
    MAX_ONESHOT_TIMEOUT_MS, McpCallResult, PLUGIN_MCP_TOOL_PREFIX, format_plugin_mcp_tool_name,
    is_valid_mcp_tool_name,
};
use rmcp::model::{CallToolResult, ContentBlock, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    terminal_tools::{failure, failure_with_data},
};

pub(crate) const PLUGIN_TOOL_PREFIX: &str = PLUGIN_MCP_TOOL_PREFIX;
const PLUGIN_TOOL_FAMILY: &str = "plugin";

/// Assemble `(plugin_id, tool_name)` into the cross-host-safe MCP tool name
/// `plugin_<publisher>_<name>_<tool>`.
///
/// Because both segments of `PluginId` strictly contain only `[a-z0-9-]` and never `_`,
/// splitting on single underscores fully avoids `.` characters while guaranteeing that any
/// local `tool_name` containing multiple underscores (e.g. `git_status`) round-trips
/// unambiguously 100% of the time.
///
/// @author kongweiguang
pub(crate) fn format_plugin_tool_name(plugin: &PluginId, tool_name: &str) -> String {
    let (publisher, name) = plugin
        .as_str()
        .split_once('.')
        .unwrap_or((plugin.as_str(), ""));
    format_plugin_mcp_tool_name(publisher, name, tool_name)
}

/// Parse `plugin_<publisher>_<name>_<tool>` back into a validated `PluginId` and local tool name.
///
/// Reject names containing `.`, or that are overlong or contain invalid characters; split the
/// first two segments on `_` to restore `publisher.name`, then reuse `PluginId::parse`.
///
/// @author kongweiguang
pub(crate) fn parse_plugin_tool_name(full_name: &str) -> Option<(PluginId, String)> {
    if !is_valid_mcp_tool_name(full_name) {
        return None;
    }
    let rest = full_name.strip_prefix(PLUGIN_TOOL_PREFIX)?;
    let (publisher, after_publisher) = rest.split_once('_')?;
    let (plugin_name, tool_name) = after_publisher.split_once('_')?;
    if !is_valid_mcp_tool_name(tool_name) {
        return None;
    }
    let plugin = PluginId::parse(format!("{publisher}.{plugin_name}")).ok()?;
    Some((plugin, tool_name.to_owned()))
}

/// Check whether the plugin is enabled in the current service context.
///
/// When the composition root injects a frozen `PluginRegistry`, strictly follow its enabled
/// view, preventing leftover runtime entries from being used to call beyond permissions.
///
/// @author kongweiguang
fn is_plugin_enabled(services: &McpServices, plugin: &PluginId) -> bool {
    services
        .plugins
        .as_ref()
        .is_none_or(|registry| registry.is_enabled(plugin.as_str()))
}

/// Enumerate external plugin MCP tool declarations that are currently enabled and pass
/// manifest validation, in a fixed deterministic order.
///
/// @author kongweiguang
pub(crate) fn list_enabled_plugin_tools(services: &McpServices) -> Vec<PluginMcpToolDeclaration> {
    let Some((runtime, locale)) = services.plugin_runtime() else {
        return Vec::new();
    };
    runtime
        .list_mcp_tools_for_locale(&locale)
        .into_iter()
        .filter(|declaration| {
            is_plugin_enabled(services, &declaration.plugin)
                && declaration.tool.input_schema.is_object()
                && is_valid_mcp_tool_name(&declaration.tool.name)
                && is_valid_mcp_tool_name(&format_plugin_tool_name(
                    &declaration.plugin,
                    &declaration.tool.name,
                ))
        })
        .collect()
}

/// Convert MCP tools declared by enabled external plugins into RMCP `Tool` catalog entries.
///
/// @author kongweiguang
pub(crate) fn plugin_tool_definitions(services: &McpServices) -> Vec<Tool> {
    list_enabled_plugin_tools(services)
        .into_iter()
        .map(|declaration| {
            let full_name = format_plugin_tool_name(&declaration.plugin, &declaration.tool.name);
            let input_schema = declaration
                .tool
                .input_schema
                .as_object()
                .cloned()
                .unwrap_or_default();
            Tool::new(full_name, declaration.description, input_schema)
                .with_title(format!(
                    "{} ({})",
                    declaration.tool.name,
                    declaration.plugin.as_str()
                ))
                .with_annotations(ToolAnnotations::from_raw(
                    None,
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(true),
                ))
        })
        .collect()
}

/// Generate external plugin tool catalog entries for `kerminal_help` / `kerminal_runtime_snapshot`.
///
/// Keep the same field structure as built-in static catalog entries, so discovery tools can
/// filter uniformly and generate argument examples.
///
/// @author kongweiguang
pub(crate) fn plugin_catalog_entries(services: &McpServices) -> Vec<Value> {
    list_enabled_plugin_tools(services)
        .into_iter()
        .map(|declaration| {
            let full_name = format_plugin_tool_name(&declaration.plugin, &declaration.tool.name);
            json!({
                "toolId": full_name,
                "title": format!("{} ({})", declaration.tool.name, declaration.plugin.as_str()),
                "description": declaration.description,
                "category": PLUGIN_TOOL_FAMILY,
                "agentScoped": false,
                "family": PLUGIN_TOOL_FAMILY,
                "pluginId": declaration.plugin.as_str(),
                "pluginToolName": declaration.tool.name,
                "inputSchema": declaration.tool.input_schema,
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            })
        })
        .collect()
}

/// Determine whether the given tool ID corresponds to a currently enabled and callable external
/// plugin MCP tool.
///
/// @author kongweiguang
pub(crate) fn is_known_plugin_tool(tool_id: &str, services: &McpServices) -> bool {
    let Some((plugin_id, tool_name)) = parse_plugin_tool_name(tool_id) else {
        return false;
    };
    if !is_plugin_enabled(services, &plugin_id) {
        return false;
    }
    list_enabled_plugin_tools(services)
        .into_iter()
        .any(|item| item.plugin == plugin_id && item.tool.name == tool_name)
}

/// Dispatch an external plugin `plugin_<publisher>_<name>_<tool>` call: validate the enabled
/// state and argument schema, and pass the deadline and cancellation token.
///
/// Use `MAX_ONESHOT_TIMEOUT_MS` as the outer MCP request cap; `ProcessSupervisor` further narrows
/// it per the concrete Oneshot manifest's `timeout_ms`, respecting plugin custom timeouts while
/// preventing unbounded hangs.
///
/// @author kongweiguang
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP plugin tool call was cancelled"));
    }
    let Some((plugin_id, tool_name)) = parse_plugin_tool_name(tool_id) else {
        return failure(AppError::invalid("Invalid plugin MCP tool name"));
    };
    if !is_plugin_enabled(services, &plugin_id) {
        return failure_with_data(
            AppError::not_found("插件"),
            json!({
                "pluginId": plugin_id.as_str(),
                "toolName": tool_name,
            }),
        );
    }
    let Some((runtime, _locale)) = services.plugin_runtime() else {
        return failure_with_data(
            AppError::unsupported("External plugin runtime is unavailable"),
            json!({
                "pluginId": plugin_id.as_str(),
                "toolName": tool_name,
            }),
        );
    };
    let declaration = list_enabled_plugin_tools(services)
        .into_iter()
        .find(|item| item.plugin == plugin_id && item.tool.name == tool_name);
    let Some(declaration) = declaration else {
        return failure_with_data(
            AppError::not_found("插件 MCP 工具"),
            json!({
                "pluginId": plugin_id.as_str(),
                "toolName": tool_name,
            }),
        );
    };
    let args_value = Value::Object(arguments);
    if declaration.tool.validate_arguments(&args_value).is_err() {
        return failure_with_data(
            AppError::invalid("Plugin MCP tool arguments do not match schema"),
            json!({
                "pluginId": plugin_id.as_str(),
                "toolName": tool_name,
            }),
        );
    }
    let deadline = Instant::now() + Duration::from_millis(MAX_ONESHOT_TIMEOUT_MS);
    match runtime
        .call_mcp_tool(
            plugin_id.clone(),
            tool_name.clone(),
            args_value,
            deadline,
            cancellation,
        )
        .await
    {
        Ok(value) => convert_plugin_mcp_result(value),
        Err(error) => map_plugin_call_error(&plugin_id, &tool_name, error),
    }
}

/// Convert the payload returned by plugin `mcp.call` into an MCP `CallToolResult`.
///
/// Prefer recognizing `McpCallResult` (`content` / `structured_content` / `is_error`) and the
/// standard RMCP camelCase result; other ordinary JSON objects are kept as `structuredContent`
/// so external Agents can consume structured fields directly.
///
/// @author kongweiguang
fn convert_plugin_mcp_result(value: Value) -> CallToolResult {
    if let Ok(parsed) = serde_json::from_value::<McpCallResult>(value.clone())
        && (parsed.content.is_some() || parsed.structured_content.is_some() || parsed.is_error)
    {
        let content = content_blocks_from_plugin_value(
            parsed.content,
            parsed.structured_content.as_ref(),
            parsed.is_error,
        );
        let mut result = if parsed.is_error {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        result.structured_content = parsed.structured_content;
        return result;
    }

    if value.as_object().is_some_and(|object| {
        !object.is_empty()
            && object.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "content" | "structuredContent" | "isError" | "_meta"
                )
            })
    }) && let Ok(result) = serde_json::from_value::<CallToolResult>(value.clone())
    {
        return result;
    }

    match value {
        Value::Object(_) => CallToolResult::structured(value),
        Value::String(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        other => CallToolResult::success(vec![ContentBlock::text(other.to_string())]),
    }
}

/// Normalize the plugin-returned `content` payload into an RMCP `ContentBlock` list.
///
/// @author kongweiguang
fn content_blocks_from_plugin_value(
    content: Option<Value>,
    structured_content: Option<&Value>,
    is_error: bool,
) -> Vec<ContentBlock> {
    match content {
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| {
                serde_json::from_value::<ContentBlock>(item.clone()).unwrap_or_else(
                    |_| match item {
                        Value::String(text) => ContentBlock::text(text),
                        other => ContentBlock::text(other.to_string()),
                    },
                )
            })
            .collect(),
        Some(Value::String(text)) => vec![ContentBlock::text(text)],
        Some(other) => vec![
            serde_json::from_value::<ContentBlock>(other.clone())
                .unwrap_or_else(|_| ContentBlock::text(other.to_string())),
        ],
        None => {
            if let Some(structured) = structured_content {
                vec![ContentBlock::text(structured.to_string())]
            } else if is_error {
                vec![ContentBlock::text(
                    "Plugin MCP tool returned an error".to_owned(),
                )]
            } else {
                Vec::new()
            }
        }
    }
}

/// Map plugin runtime errors to MCP structured errors: business error codes keep the plugin's
/// redacted message, while infrastructure errors use the unified safe mapping.
///
/// @author kongweiguang
fn map_plugin_call_error(plugin_id: &PluginId, tool_name: &str, error: AppError) -> CallToolResult {
    if let Some(business) = plugin_business_error(&error) {
        let mut result = crate::helpers::structured_error(
            business.message(),
            error.public_code().as_str(),
            false,
            json!({
                "pluginId": plugin_id.as_str(),
                "toolName": tool_name,
                "pluginErrorCode": business.code(),
            }),
            Vec::new(),
            Vec::<&str>::new(),
        );
        // Keep the top-level errorCode field to preserve the existing wire contract for
        // external plugin business error codes.
        if let Some(Value::Object(object)) = result.structured_content.as_mut() {
            object.insert("errorCode".to_owned(), json!(business.code()));
        }
        return result;
    }
    failure_with_data(
        error,
        json!({
            "pluginId": plugin_id.as_str(),
            "toolName": tool_name,
        }),
    )
}

#[cfg(test)]
#[path = "../tests/unit/plugin_tools_unit.rs"]
mod tests;

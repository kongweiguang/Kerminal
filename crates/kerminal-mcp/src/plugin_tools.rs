//! 外部插件 `contributes.mcp_tools` 到 MCP 协议目录与运行调用的桥接实现。
//!
//! 统一以 `plugin_<publisher>_<plugin_name>_<tool_name>` 命名对外暴露已启用插件声明的 MCP 工具，
//! 复用 `PluginRuntimeService` 与 `PluginRegistry` 门禁，不单独维护插件进程或配置缓存。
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

/// 将 `(plugin_id, tool_name)` 拼装为跨宿主安全的 MCP 工具名 `plugin_<publisher>_<name>_<tool>`。
///
/// 因 `PluginId` 两段严格仅含 `[a-z0-9-]` 且绝不含 `_`，以单下划线分段既彻底规避 `.` 字符，
/// 又保证任意含多个下划线的局部 `tool_name`（如 `git_status`）都能 100% 无歧义反解析。
///
/// @author kongweiguang
pub(crate) fn format_plugin_tool_name(plugin: &PluginId, tool_name: &str) -> String {
    let (publisher, name) = plugin
        .as_str()
        .split_once('.')
        .unwrap_or((plugin.as_str(), ""));
    format_plugin_mcp_tool_name(publisher, name, tool_name)
}

/// 将 `plugin_<publisher>_<name>_<tool>` 解析回已校验的 `PluginId` 与局部工具名。
///
/// 拒绝包含 `.`、超长或非法字符的名称；前两段按 `_` 切分还原 `publisher.name` 后复用 `PluginId::parse`。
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

/// 检查插件在当前服务上下文中是否处于启用状态。
///
/// 当组合根注入了冻结的 `PluginRegistry` 时严格以其启用视图为准，防止仅凭运行时残留条目越权调用。
///
/// @author kongweiguang
fn is_plugin_enabled(services: &McpServices, plugin: &PluginId) -> bool {
    services
        .plugins
        .as_ref()
        .is_none_or(|registry| registry.is_enabled(plugin.as_str()))
}

/// 枚举当前已启用且通过清单校验的外部插件 MCP 工具声明，按固定确定性顺序返回。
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

/// 将已启用外部插件声明的 MCP 工具转换为 RMCP `Tool` 目录项。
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

/// 生成供 `kerminal_help` / `kerminal_runtime_snapshot` 消费的外部插件工具目录条目。
///
/// 保持与内置静态目录项相同的字段结构，方便发现工具统一筛选与生成参数示例。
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

/// 判断给定工具 ID 是否对应当前启用且可调用的外部插件 MCP 工具。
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

/// 分派外部插件 `plugin_<publisher>_<name>_<tool>` 调用：校验启用状态与参数 schema，并传递截止时间与取消令牌。
///
/// 使用 `MAX_ONESHOT_TIMEOUT_MS` 作为外层 MCP 请求上限，由 `ProcessSupervisor` 按具体 Oneshot 清单的
/// `timeout_ms` 进一步收窄，从而既尊重插件自定义超时又防止无界挂起。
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

/// 将插件 `mcp.call` 的返回载荷转换为 MCP `CallToolResult`。
///
/// 优先识别 `McpCallResult`（`content` / `structured_content` / `is_error`）及标准 RMCP camelCase 结果，
/// 其余普通 JSON 对象保留为 `structuredContent` 以便外部 Agent 直接消费结构化字段。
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

/// 将插件返回的 `content` 载荷规整为 RMCP `ContentBlock` 列表。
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

/// 映射插件运行错误到 MCP 结构化错误：业务错误码保留插件脱敏提示，基础设施错误走统一安全映射。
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
        // 保留顶层 errorCode 字段以维持外部插件业务错误码的既有 wire 契约。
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

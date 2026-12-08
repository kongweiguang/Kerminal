//! RMCP handler、按场景收敛的工具目录与具名用例路由。
//!
//! @author kongweiguang

use std::sync::OnceLock;

use axum::http::request::Parts;
use rmcp::{
    ErrorData, RoleServer,
    handler::server::ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::RequestContext,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::{sync::CancellationToken, task::task_tracker::TaskTrackerToken};

use kerminal_domain::identity::AgentSessionId;

use crate::{
    McpServices, agent_tools, config_tools, credentials_tools, files_tools, guides_tools,
    history_tools, host_tools, plugin_tools, port_forward_tools, ssh_tools, terminal_tools,
};

const TOOL_PAGE_SIZE: usize = 50;
const FROZEN_TOOL_CATALOG: &str = include_str!("../resources/tool_catalog.json");

/// 内置 MCP 工具名的单一定义源；全部采用无点号 `snake_case`（满足 `^[A-Za-z0-9_-]{1,64}$`），
/// 避免 OpenAI / Anthropic / Antigravity 等宿主按函数名正则拦截或静默丢弃工具。
///
/// @author kongweiguang
pub(crate) mod tool_names {
    pub(crate) const KERMINAL_HELP: &str = "kerminal_help";
    pub(crate) const KERMINAL_RUNTIME_SNAPSHOT: &str = "kerminal_runtime_snapshot";
    pub(crate) const HOST_LIST: &str = "host_list";
    pub(crate) const TERMINAL_CREATE: &str = "terminal_create";
    pub(crate) const TERMINAL_WRITE: &str = "terminal_write";
    pub(crate) const TERMINAL_SNAPSHOT: &str = "terminal_snapshot";
    pub(crate) const KERMINAL_AGENT_TARGET_CONTEXT: &str = "kerminal_agent_target_context";
    pub(crate) const KERMINAL_CONFIG_VALIDATE: &str = "kerminal_config_validate";
    pub(crate) const TERMINAL_RESIZE: &str = "terminal_resize";
    pub(crate) const TERMINAL_LIST: &str = "terminal_list";
    pub(crate) const TERMINAL_CLOSE: &str = "terminal_close";
    pub(crate) const KERMINAL_HOST_UPSERT_WITH_CREDENTIAL: &str =
        "kerminal_host_upsert_with_credential";
    pub(crate) const KERMINAL_VAULT_ENCRYPT_SECRET: &str = "kerminal_vault_encrypt_secret";
    pub(crate) const SSH_COMMAND: &str = "ssh_command";
    pub(crate) const SFTP_LIST: &str = "sftp_list";
    pub(crate) const SFTP_TRANSFER_ENQUEUE: &str = "sftp_transfer_enqueue";
    pub(crate) const SFTP_TRANSFER_LIST: &str = "sftp_transfer_list";
    pub(crate) const SFTP_TRANSFER_CANCEL: &str = "sftp_transfer_cancel";
    pub(crate) const SFTP_TRANSFER_RETRY: &str = "sftp_transfer_retry";
    pub(crate) const PORT_FORWARD_CREATE: &str = "port_forward_create";
    pub(crate) const PORT_FORWARD_LIST: &str = "port_forward_list";
    pub(crate) const PORT_FORWARD_CLOSE: &str = "port_forward_close";
    pub(crate) const HISTORY_SEARCH: &str = "history_search";

    /// 内置 MCP 工具常量总表；供目录一致性测试核对 `tool_catalog.json` 与 `tool_family` 零漂移。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const ALL_BUILTIN: &[&str] = &[
        KERMINAL_HELP,
        KERMINAL_RUNTIME_SNAPSHOT,
        HOST_LIST,
        TERMINAL_CREATE,
        TERMINAL_WRITE,
        TERMINAL_SNAPSHOT,
        KERMINAL_AGENT_TARGET_CONTEXT,
        KERMINAL_CONFIG_VALIDATE,
        TERMINAL_RESIZE,
        TERMINAL_LIST,
        TERMINAL_CLOSE,
        KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
        KERMINAL_VAULT_ENCRYPT_SECRET,
        SSH_COMMAND,
        SFTP_LIST,
        SFTP_TRANSFER_ENQUEUE,
        SFTP_TRANSFER_LIST,
        SFTP_TRANSFER_CANCEL,
        SFTP_TRANSFER_RETRY,
        PORT_FORWARD_CREATE,
        PORT_FORWARD_LIST,
        PORT_FORWARD_CLOSE,
        HISTORY_SEARCH,
    ];
}

/// 保留 legacy catalog 原始 wire 字段，避免 MCP Tool schema 与安全注解从 handler 推导。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolDefinition {
    name: String,
    title: String,
    description: String,
    category: String,
    annotations: CatalogAnnotations,
    enabled: bool,
    exposed_to_mcp: bool,
    agent_scoped: bool,
    input_schema: Map<String, Value>,
}

/// 把冻结注解字段独立解码，避免把 domain 或 handler 类型直接暴露成 MCP 协议对象。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogAnnotations {
    read_only_hint: bool,
    destructive_hint: bool,
    idempotent_hint: bool,
    open_world_hint: bool,
}

/// Fixture 元数据可附加来源与版本信息，工具定义仍按原始数组顺序作为分页顺序。
#[derive(Debug, Deserialize)]
struct CatalogFixture {
    tools: Vec<ToolDefinition>,
}

/// 缓存固定核心目录，仅按当前 endpoint 的 Agent 上下文增加会话入口。
fn frozen_catalog() -> &'static CatalogFixture {
    static CATALOG: OnceLock<CatalogFixture> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(FROZEN_TOOL_CATALOG)
            .expect("frozen MCP catalog fixture must remain valid JSON")
    })
}

/// 目录与调用门禁共用选择规则，避免隐藏工具仍可通过猜测名称执行。
///
/// 动态拼接已启用外部插件声明的 `plugin_<publisher>_<name>_<tool>` 工具，使新启用/装配插件立即可发现。
///
/// @author kongweiguang
fn tool_definitions(services: &McpServices) -> Vec<Tool> {
    let mut tools: Vec<Tool> = frozen_catalog()
        .tools
        .iter()
        .filter(|definition| tool_in_catalog(definition, services))
        .map(|definition| {
            let _category = &definition.category;
            Tool::new(
                definition.name.clone(),
                definition.description.clone(),
                definition.input_schema.clone(),
            )
            .with_title(definition.title.clone())
            .with_annotations(ToolAnnotations::from_raw(
                None,
                Some(definition.annotations.read_only_hint),
                Some(definition.annotations.destructive_hint),
                Some(definition.annotations.idempotent_hint),
                Some(definition.annotations.open_world_hint),
            ))
        })
        .collect();
    tools.extend(plugin_tools::plugin_tool_definitions(services));
    tools
}

/// 帮助仅描述当前 endpoint 可调用的工具，元数据与 tools/list 复用同一选择规则。
///
/// @author kongweiguang
pub(crate) fn tool_catalog_entries(services: &McpServices) -> Vec<Value> {
    let mut entries: Vec<Value> = frozen_catalog()
        .tools
        .iter()
        .filter(|definition| tool_in_catalog(definition, services))
        .map(|definition| {
            json!({
                "toolId": definition.name.as_str(),
                "title": definition.title.as_str(),
                "description": definition.description.as_str(),
                "category": definition.category.as_str(),
                "agentScoped": definition.agent_scoped,
                "family": tool_family(&definition.name),
                "inputSchema": &definition.input_schema,
                "annotations": {
                    "readOnlyHint": definition.annotations.read_only_hint,
                    "destructiveHint": definition.annotations.destructive_hint,
                    "idempotentHint": definition.annotations.idempotent_hint,
                    "openWorldHint": definition.annotations.open_world_hint
                }
            })
        })
        .collect();
    entries.extend(plugin_tools::plugin_catalog_entries(services));
    entries
}

/// 以公开前缀归并工具族，令 help 和 guide 对外呈现同一套可发现名称。
pub(crate) fn tool_family(tool_id: &str) -> &'static str {
    if tool_id.starts_with(plugin_tools::PLUGIN_TOOL_PREFIX) {
        return "plugin";
    }
    match tool_id {
        tool_names::KERMINAL_HELP | tool_names::KERMINAL_RUNTIME_SNAPSHOT => "discovery",
        tool_names::HOST_LIST => "hosts",
        tool_names::KERMINAL_AGENT_TARGET_CONTEXT => "agent-session",
        tool_names::KERMINAL_CONFIG_VALIDATE => "config",
        tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL
        | tool_names::KERMINAL_VAULT_ENCRYPT_SECRET => "credentials",
        tool_names::SSH_COMMAND => "ssh",
        tool_names::SFTP_LIST
        | tool_names::SFTP_TRANSFER_ENQUEUE
        | tool_names::SFTP_TRANSFER_LIST
        | tool_names::SFTP_TRANSFER_CANCEL
        | tool_names::SFTP_TRANSFER_RETRY => "sftp",
        tool_names::PORT_FORWARD_CREATE
        | tool_names::PORT_FORWARD_LIST
        | tool_names::PORT_FORWARD_CLOSE => "port-forward",
        tool_names::HISTORY_SEARCH => "history",
        tool_names::TERMINAL_CREATE
        | tool_names::TERMINAL_WRITE
        | tool_names::TERMINAL_SNAPSHOT
        | tool_names::TERMINAL_RESIZE
        | tool_names::TERMINAL_LIST
        | tool_names::TERMINAL_CLOSE => "terminal",
        _ => "unknown",
    }
}

/// RMCP protocol adapter；业务调用仅经注入的 application service。
#[derive(Clone)]
pub(crate) struct KerminalMcpHandler {
    services: McpServices,
    server_cancellation: CancellationToken,
    _service_lifetime: TaskTrackerToken,
}

impl KerminalMcpHandler {
    /// 为 RMCP session worker 绑定跟踪令牌与服务关闭信号，使桌面停服能立即取消在途请求并等待释放。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        services: McpServices,
        server_cancellation: CancellationToken,
        service_lifetime: TaskTrackerToken,
    ) -> Self {
        Self {
            services,
            server_cancellation,
            _service_lifetime: service_lifetime,
        }
    }
}

impl ServerHandler for KerminalMcpHandler {
    /// 仅暴露运行态工具能力；没有 resources、prompts 或宿主审批能力。
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("kerminal", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Kerminal MCP 只操作运行态能力；配置文件 CRUD 与调用审批由外部 host 负责。",
            )
    }

    /// 路由工具并让应用 executor 监督完整 handler；请求取消先传递给用例清理再返回。
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool_id = request.name.to_string();
        let services = self.scoped_services(&context);
        // 核心工具随内置提供方固有启用，外部插件工具按当前已启用清单动态暴露；
        // 不在当前 endpoint 目录内时返回协议级未知错误。
        if !is_known_catalog_tool(&tool_id, &services)
            && !plugin_tools::is_known_plugin_tool(&tool_id, &services)
        {
            return Err(unknown_tool(&tool_id));
        }
        let arguments = request.arguments.unwrap_or_default();
        let request_cancellation = context.ct.clone();
        let request_services = services.clone();
        let output = services
            .run_request(
                request_cancellation,
                self.server_cancellation.clone(),
                move |cancellation| async move {
                    Ok(dispatch_tool(&tool_id, &request_services, arguments, cancellation).await)
                },
            )
            .await
            .unwrap_or_else(terminal_tools::failure);
        Ok(CallToolResponse::Complete(output))
    }

    /// 按 endpoint 的真实暴露集合分页，Agent 上下文工具只在会话 endpoint 出现。
    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let offset = request
            .as_ref()
            .and_then(|params| params.cursor.as_deref())
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| invalid_cursor("Invalid tool pagination cursor"))?
            .unwrap_or(0);
        let all_tools = tool_definitions(&self.scoped_services(&context));
        if offset > all_tools.len() {
            return Err(invalid_cursor("Tool pagination cursor is out of range"));
        }
        let end = offset.saturating_add(TOOL_PAGE_SIZE).min(all_tools.len());
        Ok(ListToolsResult {
            meta: None,
            next_cursor: (end < all_tools.len()).then(|| end.to_string()),
            tools: all_tools
                .into_iter()
                .skip(offset)
                .take(end - offset)
                .collect(),
            ..Default::default()
        })
    }
}

/// 把请求范围里的 Agent 身份变成不可变 service facade，避免 handler 间共享 scope。
impl KerminalMcpHandler {
    /// 为单次请求克隆并绑定 Agent scope，避免把请求身份写回共享服务或跨请求泄漏。
    fn scoped_services(&self, context: &RequestContext<RoleServer>) -> McpServices {
        context
            .extensions
            .get::<Parts>()
            .and_then(|parts| parts.extensions.get::<AgentSessionId>())
            .cloned()
            .map(|agent_session_id| self.services.clone().for_agent_session(agent_session_id))
            .unwrap_or_else(|| self.services.clone())
    }
}

/// 显式注册工具 ID 到业务族 adapter，未知名称返回 None 而不猜测近似路由。
async fn dispatch_tool(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    match tool_id {
        tool_names::KERMINAL_HELP | tool_names::KERMINAL_RUNTIME_SNAPSHOT => {
            guides_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        tool_names::KERMINAL_CONFIG_VALIDATE => {
            config_tools::validate(services, arguments, cancellation).await
        }
        tool_names::HOST_LIST => {
            host_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        tool_names::TERMINAL_CREATE => {
            terminal_tools::create(services, arguments, cancellation).await
        }
        tool_names::TERMINAL_WRITE => {
            terminal_tools::write(services, arguments, cancellation).await
        }
        tool_names::TERMINAL_SNAPSHOT => {
            terminal_tools::snapshot(services, arguments, cancellation).await
        }
        tool_names::KERMINAL_AGENT_TARGET_CONTEXT => {
            agent_tools::target_context(services, arguments, cancellation).await
        }
        tool_names::TERMINAL_RESIZE => {
            terminal_tools::resize(services, arguments, cancellation).await
        }
        tool_names::TERMINAL_LIST => terminal_tools::list(services, arguments, cancellation).await,
        tool_names::TERMINAL_CLOSE => {
            terminal_tools::close(services, arguments, cancellation).await
        }
        tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL
        | tool_names::KERMINAL_VAULT_ENCRYPT_SECRET => {
            credentials_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        tool_names::SSH_COMMAND => {
            ssh_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        tool_names::SFTP_LIST
        | tool_names::SFTP_TRANSFER_ENQUEUE
        | tool_names::SFTP_TRANSFER_LIST
        | tool_names::SFTP_TRANSFER_CANCEL
        | tool_names::SFTP_TRANSFER_RETRY => {
            files_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        tool_names::PORT_FORWARD_CREATE
        | tool_names::PORT_FORWARD_LIST
        | tool_names::PORT_FORWARD_CLOSE => {
            port_forward_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        tool_names::HISTORY_SEARCH => {
            history_tools::dispatch(tool_id, services, arguments, cancellation).await
        }
        id if id.starts_with(plugin_tools::PLUGIN_TOOL_PREFIX) => {
            plugin_tools::dispatch(id, services, arguments, cancellation).await
        }
        _ => terminal_tools::failure(kerminal_application::AppError::unsupported(
            "MCP tool handler is not connected",
        )),
    }
}

/// 固定目录只区分全局核心与会话上下文；所有核心能力随 `"kerminal"` 固有可用。
///
/// @author kongweiguang
fn tool_in_catalog(definition: &ToolDefinition, services: &McpServices) -> bool {
    definition.enabled
        && definition.exposed_to_mcp
        && (!definition.agent_scoped || services.agent_scope.is_some())
}

/// 按静态目录与当前 endpoint 的会话范围判断工具是否暴露，供调用分派拒绝未知或越域名称。
///
/// @author kongweiguang
fn is_known_catalog_tool(tool_id: &str, services: &McpServices) -> bool {
    frozen_catalog()
        .tools
        .iter()
        .any(|definition| definition.name == tool_id && tool_in_catalog(definition, services))
}

/// 未知 MCP method 使用协议级 METHOD_NOT_FOUND，不伪装成业务执行错误。
fn unknown_tool(tool_id: &str) -> ErrorData {
    ErrorData::new(
        rmcp::model::ErrorCode::METHOD_NOT_FOUND,
        "Unknown Kerminal tool",
        Some(json!({ "toolId": tool_id })),
    )
}

/// 将不合法的 cursor 映射为一致的 JSON-RPC invalid params 错误。
fn invalid_cursor(message: &'static str) -> ErrorData {
    ErrorData::new(rmcp::model::ErrorCode::INVALID_PARAMS, message, None)
}

/// 冻结目录与能力映射的一致性测试放在 tests/unit，src 只保留外置模块声明。
///
/// @author kongweiguang
#[cfg(test)]
#[path = "../tests/unit/protocol_catalog_capability.rs"]
mod catalog_capability_tests;

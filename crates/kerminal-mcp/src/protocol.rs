//! RMCP handler, scenario-scoped tool catalog, and named use-case routing.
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

/// Single source of truth for built-in MCP tool names; all use dot-free `snake_case`
/// (matching `^[A-Za-z0-9_-]{1,64}$`), avoiding hosts like OpenAI / Anthropic / Antigravity
/// rejecting or silently dropping tools by function-name regex.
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
}

/// Single declarative mapping table from built-in tool names to families, eliminating drift
/// between `tool_family` branches and catalog definitions.
const BUILTIN_TOOL_FAMILIES: &[(&str, &str)] = &[
    (tool_names::KERMINAL_HELP, "discovery"),
    (tool_names::KERMINAL_RUNTIME_SNAPSHOT, "discovery"),
    (tool_names::HOST_LIST, "hosts"),
    (tool_names::KERMINAL_AGENT_TARGET_CONTEXT, "agent-session"),
    (tool_names::KERMINAL_CONFIG_VALIDATE, "config"),
    (
        tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
        "credentials",
    ),
    (tool_names::KERMINAL_VAULT_ENCRYPT_SECRET, "credentials"),
    (tool_names::SSH_COMMAND, "ssh"),
    (tool_names::SFTP_LIST, "sftp"),
    (tool_names::SFTP_TRANSFER_ENQUEUE, "sftp"),
    (tool_names::SFTP_TRANSFER_LIST, "sftp"),
    (tool_names::SFTP_TRANSFER_CANCEL, "sftp"),
    (tool_names::SFTP_TRANSFER_RETRY, "sftp"),
    (tool_names::PORT_FORWARD_CREATE, "port-forward"),
    (tool_names::PORT_FORWARD_LIST, "port-forward"),
    (tool_names::PORT_FORWARD_CLOSE, "port-forward"),
    (tool_names::HISTORY_SEARCH, "history"),
    (tool_names::TERMINAL_CREATE, "terminal"),
    (tool_names::TERMINAL_WRITE, "terminal"),
    (tool_names::TERMINAL_SNAPSHOT, "terminal"),
    (tool_names::TERMINAL_RESIZE, "terminal"),
    (tool_names::TERMINAL_LIST, "terminal"),
    (tool_names::TERMINAL_CLOSE, "terminal"),
];

/// Preserve the legacy catalog's original wire fields, so the MCP Tool schema and safety
/// annotations are not inferred from the handler.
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

/// Decode the frozen annotation fields independently, avoiding exposing domain or handler types
/// directly as MCP protocol objects.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogAnnotations {
    read_only_hint: bool,
    destructive_hint: bool,
    idempotent_hint: bool,
    open_world_hint: bool,
}

/// Fixture metadata may carry source and version info; tool definitions still follow the
/// original array order as the pagination order.
#[derive(Debug, Deserialize)]
struct CatalogFixture {
    tools: Vec<ToolDefinition>,
}

/// Cache the fixed core catalog; only add session entries per the current endpoint's Agent context.
fn frozen_catalog() -> &'static CatalogFixture {
    static CATALOG: OnceLock<CatalogFixture> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(FROZEN_TOOL_CATALOG)
            .expect("frozen MCP catalog fixture must remain valid JSON")
    })
}

/// Catalog and call gating share the selection rule, so hidden tools cannot still be executed
/// by guessing their names.
///
/// Dynamically concatenate enabled external plugin tools declared as
/// `plugin_<publisher>_<name>_<tool>`, so newly enabled/wired plugins are immediately discoverable.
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

/// Help describes only tools callable on the current endpoint; metadata and tools/list share
/// the same selection rule.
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

/// Merge tool families in a single declarative table, so help and guide expose the same
/// discoverable names.
///
/// @author kongweiguang
pub(crate) fn tool_family(tool_id: &str) -> &'static str {
    if tool_id.starts_with(plugin_tools::PLUGIN_TOOL_PREFIX) {
        return "plugin";
    }
    BUILTIN_TOOL_FAMILIES
        .iter()
        .find_map(|(name, family)| (*name == tool_id).then_some(*family))
        .unwrap_or("unknown")
}

/// RMCP protocol adapter; business calls go only through the injected application service.
#[derive(Clone)]
pub(crate) struct KerminalMcpHandler {
    services: McpServices,
    server_cancellation: CancellationToken,
    _service_lifetime: TaskTrackerToken,
}

impl KerminalMcpHandler {
    /// Bind a tracking token and the service shutdown signal to the RMCP session worker, so
    /// desktop shutdown can immediately cancel in-flight requests and wait for release.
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
    /// Expose only runtime tool capabilities; there are no resources, prompts, or host approval capabilities.
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("kerminal", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Kerminal MCP 只操作运行态能力；配置文件 CRUD 与调用审批由外部 host 负责。",
            )
    }

    /// Route tools and let the application executor supervise the full handler; request
    /// cancellation is passed to the use case for cleanup before returning.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool_id = request.name.to_string();
        let services = self.scoped_services(&context);
        // Core tools are inherently enabled with the built-in provider; external plugin tools
        // are exposed dynamically per the current enabled list. A tool outside the current
        // endpoint catalog returns a protocol-level unknown error.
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

    /// Paginate by the endpoint's real exposed set; Agent context tools appear only on session endpoints.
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

/// Turn the Agent identity in request scope into an immutable service facade, avoiding shared
/// scope across handlers.
impl KerminalMcpHandler {
    /// Clone and bind the Agent scope per request, avoiding writing request identity back to
    /// shared services or leaking it across requests.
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

/// Explicitly register tool IDs to business-family adapters; unknown names return None rather
/// than guessing an approximate route.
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

/// The fixed catalog only distinguishes global core from session context; all core capabilities
/// are inherently available with `"kerminal"`.
///
/// @author kongweiguang
fn tool_in_catalog(definition: &ToolDefinition, services: &McpServices) -> bool {
    definition.enabled
        && definition.exposed_to_mcp
        && (!definition.agent_scoped || services.agent_scope.is_some())
}

/// Determine whether a tool is exposed from the static catalog and the current endpoint's
/// session scope, so dispatch rejects unknown or out-of-scope names.
///
/// @author kongweiguang
fn is_known_catalog_tool(tool_id: &str, services: &McpServices) -> bool {
    frozen_catalog()
        .tools
        .iter()
        .any(|definition| definition.name == tool_id && tool_in_catalog(definition, services))
}

/// Unknown MCP methods use protocol-level METHOD_NOT_FOUND, not a disguised business error.
fn unknown_tool(tool_id: &str) -> ErrorData {
    ErrorData::new(
        rmcp::model::ErrorCode::METHOD_NOT_FOUND,
        "Unknown Kerminal tool",
        Some(json!({ "toolId": tool_id })),
    )
}

/// Map an invalid cursor to a consistent JSON-RPC invalid params error.
fn invalid_cursor(message: &'static str) -> ErrorData {
    ErrorData::new(rmcp::model::ErrorCode::INVALID_PARAMS, message, None)
}

/// Consistency tests for the frozen catalog and capability mapping live in tests/unit; src
/// keeps only the external module declaration.
///
/// @author kongweiguang
#[cfg(test)]
#[path = "../tests/unit/protocol_catalog_capability.rs"]
mod catalog_capability_tests;

//! Verify the complete end-to-end behavior from external plugin `contributes.mcp_tools` to the
//! MCP protocol catalog, call routing, cancellation/error mapping, and self-discovery guides.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    external_contributions::PreparedPlugin,
    plugin_ports::{
        PluginBusinessError, PluginHostApi, PluginHostError, PluginHostRouter,
        PluginProcessMessage, PluginProcessPort, PluginViewIdentity,
    },
    plugin_runtime::{PluginRuntimeDescriptor, PluginRuntimeService},
    plugins::{
        PluginDescriptor, PluginId as RegistryPluginId, PluginRegistry, PluginRegistryBuilder,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalCommandContext, TerminalInputEvent, TerminalPalette, TerminalSearchRequest,
        TerminalSearchResult, TerminalSelection, UiCommandLineRequest, UiSessionBinding,
    },
};
use kerminal_domain::{
    identity::SessionId,
    plugins::{PluginId, PluginRuntimeState, PluginVersion},
    sessions::{SessionInfo, TerminalSize},
};
use kerminal_mcp::{McpServer, McpServerConfig, McpServerHandle, McpServices};
use kerminal_plugin_protocol::{
    ManifestPolicy, McpCallParams, McpCallResult, PLUGIN_METHOD_MCP_CALL, ValidatedPackage,
    error_code, parse_manifest,
};
use rmcp::{
    RoleClient, ServiceError, ServiceExt,
    model::{
        CallToolRequestParams, ClientConfig, ContentBlock, ErrorCode, InitializeRequestParams,
    },
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Map, Value, json};
use tokio::{
    runtime::Handle,
    sync::{Notify, broadcast, oneshot},
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct EmptySessionService;

#[async_trait]
impl SessionService for EmptySessionService {
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("test runtime metadata"))
    }
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("test terminal write"))
    }
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal input"))
    }
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("test UI command line"))
    }
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("test terminal resize"))
    }
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test palette"))
    }
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("test scrollback limit"))
    }
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("test render snapshot"))
    }
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("test plaintext snapshot"))
    }
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("test scroll"))
    }
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test UI scroll"))
    }
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test selection"))
    }
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("test search"))
    }
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test reconnect"))
    }
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }
    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("test subscribe"))
    }
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        Err(AppError::unsupported("test shell command"))
    }
}

struct MockPluginProcess {
    calls: Mutex<Vec<(PluginId, u64, String, McpCallParams)>>,
    wait_started: Mutex<Option<oneshot::Sender<()>>>,
    wait_cancelled: Arc<Notify>,
    events: broadcast::Sender<PluginProcessMessage>,
}

impl MockPluginProcess {
    fn new(wait_started: Option<oneshot::Sender<()>>, wait_cancelled: Arc<Notify>) -> Self {
        let (events, _) = broadcast::channel(16);
        Self {
            calls: Mutex::new(Vec::new()),
            wait_started: Mutex::new(wait_started),
            wait_cancelled,
            events,
        }
    }

    fn recorded_calls(&self) -> Vec<(PluginId, u64, String, McpCallParams)> {
        self.calls.lock().expect("mock calls lock").clone()
    }
}

#[async_trait]
impl PluginProcessPort for MockPluginProcess {
    fn register_host_router(
        &self,
        _router: std::sync::Weak<dyn PluginHostRouter>,
    ) -> AppResult<()> {
        Ok(())
    }
    fn state(&self, plugin: &PluginId) -> AppResult<PluginRuntimeState> {
        if plugin.as_str() == "acme.sidecar" {
            Ok(PluginRuntimeState::Ready { generation: 7 })
        } else {
            Ok(PluginRuntimeState::Idle)
        }
    }
    async fn activate(&self, plugin: &PluginId, _deadline: Instant) -> AppResult<u64> {
        if plugin.as_str() == "acme.sidecar" {
            Ok(7)
        } else {
            Err(AppError::unsupported("not a sidecar plugin"))
        }
    }
    async fn call(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        assert_eq!(method, PLUGIN_METHOD_MCP_CALL);
        assert!(deadline > Instant::now());
        let call_params: McpCallParams =
            serde_json::from_value(params).expect("valid McpCallParams");
        self.calls.lock().expect("mock calls lock").push((
            plugin.clone(),
            generation,
            method.to_owned(),
            call_params.clone(),
        ));
        match call_params.tool.as_str() {
            "git_status" => Ok(json!({
                "repo": call_params.arguments["repo"],
                "branch": "main",
                "clean": true
            })),
            "sidecar_inspect" => Ok(serde_json::to_value(McpCallResult {
                content: Some(json!([{ "type": "text", "text": "sidecar ok" }])),
                structured_content: Some(json!({ "generation": generation, "ok": true })),
                is_error: false,
            })
            .expect("serialize McpCallResult")),
            "soft_error" => Ok(serde_json::to_value(McpCallResult {
                content: Some(json!("soft failure from plugin")),
                structured_content: None,
                is_error: true,
            })
            .expect("serialize McpCallResult")),
            "business_error" => {
                let biz = PluginBusinessError::new(-32105, "branch is locked").unwrap();
                Err(AppError::infrastructure_with_source(
                    "plugin business error",
                    biz,
                ))
            }
            "timeout_tool" => Err(AppError::timeout("plugin tool timed out")),
            "wait_cancel" => {
                if let Some(tx) = self.wait_started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                cancellation.cancelled().await;
                self.wait_cancelled.notify_one();
                Err(AppError::cancelled("plugin mcp call cancelled"))
            }
            other => Err(AppError::not_found(if other.is_empty() {
                "empty tool"
            } else {
                "unknown mock tool"
            })),
        }
    }
    async fn notify(
        &self,
        _plugin: &PluginId,
        _generation: u64,
        _method: &str,
        _params: Value,
        _deadline: Instant,
    ) -> AppResult<()> {
        Ok(())
    }
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        self.events.subscribe()
    }
    async fn shutdown_until(&self, _deadline: Instant) -> AppResult<()> {
        Ok(())
    }
}

struct UnusedHostApi;

#[async_trait]
impl PluginHostApi for UnusedHostApi {
    async fn invoke(
        &self,
        _plugin: &PluginId,
        _generation: u64,
        _instance: Option<&PluginViewIdentity>,
        _method: &str,
        _params: Value,
        _cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        Err(PluginHostError {
            code: error_code::METHOD_NOT_FOUND,
            message: "unused".into(),
        })
    }
}

fn build_plugin(id: &str, runtime_json: Value, mcp_tools: Value) -> Arc<PreparedPlugin> {
    let manifest_bytes = serde_json::to_vec(&json!({
        "schema": 1,
        "id": id,
        "publisher": "acme",
        "name": { "en": id },
        "description": { "en": "Test plugin" },
        "version": "1.0.0",
        "api": "^1.0.0",
        "runtime": runtime_json,
        "contributes": {
            "mcp_tools": mcp_tools
        }
    }))
    .expect("serialize manifest");
    let manifest =
        parse_manifest(&manifest_bytes, ManifestPolicy::ThirdParty).expect("valid manifest");
    let mut localizations = BTreeMap::new();
    localizations.insert(
        "en".to_owned(),
        BTreeMap::from([(
            "git.status.desc".to_owned(),
            "Inspect git repository status".to_owned(),
        )]),
    );
    localizations.insert(
        "zh-CN".to_owned(),
        BTreeMap::from([("git.status.desc".to_owned(), "检查 Git 仓库状态".to_owned())]),
    );
    Arc::new(PreparedPlugin {
        id: PluginId::parse(id).expect("valid id"),
        version: PluginVersion::parse("1.0.0").expect("valid version"),
        directory: PathBuf::from("test-plugin"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations,
        resources: BTreeMap::new(),
    })
}

fn oneshot_runtime_json() -> Value {
    json!({
        "kind": "oneshot",
        "main": {
            "windows-x86_64": "bin/plugin.exe",
            "linux-x86_64": "bin/plugin",
            "macos-aarch64": "bin/plugin"
        }
    })
}

fn sidecar_runtime_json() -> Value {
    json!({
        "kind": "sidecar",
        "main": {
            "windows-x86_64": "bin/sidecar.exe",
            "linux-x86_64": "bin/sidecar",
            "macos-aarch64": "bin/sidecar"
        }
    })
}

fn registry_with_plugins(entries: &[(&str, bool)]) -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("builtins register");
    for &(id, enabled) in entries {
        builder.register_provider(PluginDescriptor::new(
            RegistryPluginId::new(id).expect("valid registry id"),
            id,
            enabled,
        ));
    }
    Arc::new(builder.freeze().expect("registry freezes"))
}

async fn start_client(
    services: McpServices,
) -> (
    RunningService<RoleClient, InitializeRequestParams>,
    McpServerHandle,
) {
    let server = McpServer::start(
        &Handle::current(),
        services,
        McpServerConfig::new("127.0.0.1:0".parse::<SocketAddr>().expect("loopback"))
            .expect("valid loopback config"),
    )
    .await
    .expect("MCP server starts");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(server.endpoint()),
        ))
        .await
        .expect("MCP client connects");
    (client, server)
}

async fn stop(
    client: RunningService<RoleClient, InitializeRequestParams>,
    mut server: McpServerHandle,
) {
    let _ = client.cancel().await;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .expect("shutdown stays bounded")
        .expect("shutdown succeeds");
}

async fn call_tool_json(
    client: &RunningService<RoleClient, InitializeRequestParams>,
    name: &str,
    args: Value,
) -> Value {
    let arguments: Map<String, Value> =
        serde_json::from_value(args).expect("arguments must be object");
    client
        .peer()
        .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(arguments))
        .await
        .expect("tool call completes")
        .structured_content
        .expect("structured_content present")
}

/// Verify dynamic registration, permission/enable filtering, multi-result format calls, business/
/// timeout errors, and discovery tool integration for external plugin MCP tools.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_mcp_tools_bridge_lists_routes_validates_and_integrates_guides() {
    let oneshot_plugin = build_plugin(
        "acme.oneshot",
        oneshot_runtime_json(),
        json!([
            {
                "name": "git_status",
                "description": "%git.status.desc%",
                "input_schema": {
                    "type": "object",
                    "properties": { "repo": { "type": "string" } },
                    "required": ["repo"],
                    "additionalProperties": false
                }
            },
            {
                "name": "soft_error",
                "description": "Return McpCallResult error",
                "input_schema": { "type": "object", "properties": {} }
            },
            {
                "name": "business_error",
                "description": "Return plugin business error",
                "input_schema": { "type": "object", "properties": {} }
            },
            {
                "name": "timeout_tool",
                "description": "Simulate timeout",
                "input_schema": { "type": "object", "properties": {} }
            }
        ]),
    );
    let sidecar_plugin = build_plugin(
        "acme.sidecar",
        sidecar_runtime_json(),
        json!([
            {
                "name": "sidecar_inspect",
                "description": "Inspect sidecar state",
                "input_schema": { "type": "object", "properties": {} }
            }
        ]),
    );
    let disabled_plugin = build_plugin(
        "acme.disabled",
        oneshot_runtime_json(),
        json!([
            {
                "name": "secret_tool",
                "description": "Should stay hidden when disabled",
                "input_schema": { "type": "object", "properties": {} }
            }
        ]),
    );
    let declarative_plugin = build_plugin(
        "acme.declarative",
        json!({ "kind": "none" }),
        json!([
            {
                "name": "ignored_tool",
                "description": "Declarative runtime has no process",
                "input_schema": { "type": "object", "properties": {} }
            }
        ]),
    );

    let process = Arc::new(MockPluginProcess::new(None, Arc::new(Notify::new())));
    let runtime = PluginRuntimeService::new(
        vec![
            PluginRuntimeDescriptor::from_prepared(oneshot_plugin),
            PluginRuntimeDescriptor::from_prepared(sidecar_plugin),
            PluginRuntimeDescriptor::from_prepared(disabled_plugin),
            PluginRuntimeDescriptor::from_prepared(declarative_plugin),
        ],
        process.clone(),
        Arc::new(UnusedHostApi),
        ApplicationTaskExecutor::new(Handle::current()),
    )
    .expect("PluginRuntimeService builds");

    let registry = registry_with_plugins(&[
        ("acme.oneshot", true),
        ("acme.sidecar", true),
        ("acme.disabled", false),
        ("acme.declarative", true),
    ]);
    let services = McpServices::new(Arc::new(EmptySessionService)).with_plugins(registry);
    let controller_slot = services.clone();
    let (client, server) = start_client(services).await;

    // Simulate the desktop startup phase: after the server starts, install_external_plugins
    // injects the plugin runtime and locale.
    let initial_tools = client
        .peer()
        .list_tools(None)
        .await
        .expect("initial tools/list succeeds")
        .tools;
    assert_eq!(initial_tools.len(), 22);

    // Before the plugin runtime is mounted, operation_guide(intent=plugin) should cleanly fall
    // back to overview.
    let fallback_op = call_tool_json(
        &client,
        "kerminal_help",
        json!({ "topic": "operation", "intent": "plugin" }),
    )
    .await;
    assert_eq!(fallback_op["data"]["intent"], "overview");
    assert!(fallback_op["data"]["note"].as_str().is_some());

    controller_slot.set_plugin_runtime(runtime, "zh-CN");

    let listed = client
        .peer()
        .list_tools(None)
        .await
        .expect("dynamic tools/list succeeds")
        .tools;
    let listed_names: BTreeSet<String> = listed.iter().map(|t| t.name.to_string()).collect();
    assert!(listed_names.contains("plugin_acme_oneshot_git_status"));
    assert!(listed_names.contains("plugin_acme_sidecar_sidecar_inspect"));
    assert!(!listed_names.contains("plugin_acme_disabled_secret_tool"));
    assert!(!listed_names.contains("plugin_acme_declarative_ignored_tool"));
    assert!(listed_names.iter().all(|name| !name.contains('.')));

    let localized = listed
        .iter()
        .find(|t| t.name == "plugin_acme_oneshot_git_status")
        .expect("git_status exposed");
    assert_eq!(localized.description.as_deref(), Some("检查 Git 仓库状态"));

    // 1) Plain JSON object return: Oneshot is called with generation=0.
    let plain_res = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("plugin_acme_oneshot_git_status")
                .with_arguments(Map::from_iter([("repo".into(), json!("/tmp/demo"))])),
        )
        .await
        .expect("plain JSON plugin tool call succeeds");
    assert_ne!(plain_res.is_error, Some(true));
    assert_eq!(
        plain_res.structured_content,
        Some(json!({ "repo": "/tmp/demo", "branch": "main", "clean": true }))
    );

    // 2) McpCallResult success response: Sidecar auto-activates to generation=7.
    let sidecar_res = client
        .peer()
        .call_tool(CallToolRequestParams::new(
            "plugin_acme_sidecar_sidecar_inspect",
        ))
        .await
        .expect("sidecar McpCallResult succeeds");
    assert_eq!(sidecar_res.is_error, Some(false));
    assert_eq!(
        sidecar_res.structured_content,
        Some(json!({ "generation": 7, "ok": true }))
    );
    assert!(matches!(
        sidecar_res.content.first(),
        Some(ContentBlock::Text(text)) if text.text == "sidecar ok"
    ));

    // 3) McpCallResult(is_error=true) passes through the tool-level error.
    let soft_err = client
        .peer()
        .call_tool(CallToolRequestParams::new("plugin_acme_oneshot_soft_error"))
        .await
        .expect("McpCallResult error returns CallToolResult");
    assert_eq!(soft_err.is_error, Some(true));
    assert!(matches!(
        soft_err.content.first(),
        Some(ContentBlock::Text(text)) if text.text == "soft failure from plugin"
    ));

    // 4) The plugin business error code (-32105) is kept in the structured error.
    let biz_err = client
        .peer()
        .call_tool(CallToolRequestParams::new(
            "plugin_acme_oneshot_business_error",
        ))
        .await
        .expect("business error maps to structured CallToolResult error");
    assert_eq!(biz_err.is_error, Some(true));
    assert_eq!(
        biz_err
            .structured_content
            .as_ref()
            .and_then(|v| v["errorCode"].as_i64()),
        Some(-32105)
    );
    assert_eq!(
        biz_err
            .structured_content
            .as_ref()
            .and_then(|v| v["error"].as_str()),
        Some("branch is locked")
    );

    // 5) Timeout maps to the timeout errorKind.
    let timeout_err = client
        .peer()
        .call_tool(CallToolRequestParams::new(
            "plugin_acme_oneshot_timeout_tool",
        ))
        .await
        .expect("timeout maps to structured error");
    assert_eq!(timeout_err.is_error, Some(true));
    assert_eq!(
        timeout_err
            .structured_content
            .as_ref()
            .and_then(|v| v["errorKind"].as_str()),
        Some("timeout")
    );

    // 6) Schema validation intercepts without invoking the mock process.
    let before_invalid = process.recorded_calls().len();
    let invalid_args = client
        .peer()
        .call_tool(CallToolRequestParams::new("plugin_acme_oneshot_git_status"))
        .await
        .expect("invalid schema returns structured error");
    assert_eq!(invalid_args.is_error, Some(true));
    assert_eq!(
        invalid_args
            .structured_content
            .as_ref()
            .and_then(|v| v["errorKind"].as_str()),
        Some("invalid")
    );
    assert_eq!(process.recorded_calls().len(), before_invalid);

    // 7) A disabled plugin tool returns JSON-RPC METHOD_NOT_FOUND.
    let disabled_call = client
        .peer()
        .call_tool(CallToolRequestParams::new(
            "plugin_acme_disabled_secret_tool",
        ))
        .await;
    assert!(matches!(
        disabled_call,
        Err(ServiceError::McpError(err)) if err.code == ErrorCode::METHOD_NOT_FOUND
    ));

    // 8) Self-discovery verification for guides_tools and runtime_snapshot.
    let overview = call_tool_json(&client, "kerminal_help", json!({ "topic": "overview" })).await;
    assert_eq!(
        overview["data"]["externalPluginTools"]["namingPattern"],
        "plugin_<publisher>_<pluginName>_<toolName>"
    );
    assert_eq!(overview["data"]["externalPluginTools"]["toolCount"], 5);

    let app_guide = call_tool_json(&client, "kerminal_help", json!({ "topic": "app" })).await;
    assert_eq!(app_guide["data"]["areas"].as_array().map(Vec::len), Some(5));
    assert_eq!(
        app_guide["data"]["externalPlugins"]["exposedToolIds"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );

    let config_guide = call_tool_json(&client, "kerminal_help", json!({ "topic": "config" })).await;
    assert!(
        config_guide["data"]["externalPluginBoundary"]
            .as_str()
            .is_some()
    );

    let tools_help = call_tool_json(
        &client,
        "kerminal_help",
        json!({ "topic": "tools", "family": "plugin" }),
    )
    .await;
    assert_eq!(tools_help["data"]["matchedToolCount"], 5);

    let op_guide = call_tool_json(
        &client,
        "kerminal_help",
        json!({ "topic": "operation", "intent": "plugin" }),
    )
    .await;
    assert_eq!(op_guide["data"]["intent"], "plugin");
    assert_eq!(
        op_guide["data"]["workflow"].as_array().map(Vec::len),
        Some(5)
    );

    let snapshot = call_tool_json(&client, "kerminal_runtime_snapshot", json!({})).await;
    assert_eq!(snapshot["data"]["runtime"]["externalPluginToolCount"], 5);
    assert_eq!(
        snapshot["data"]["externalPluginTools"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );
    // This test only wires a narrow HTTP `McpServices` (without `agents`), so only the expected
    // `agentCapabilityUnavailable` diagnostic should be produced.
    let diagnostics = snapshot["data"]["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["code"], "agentCapabilityUnavailable");
    assert!(
        snapshot["data"]["toolFamilies"]
            .as_array()
            .expect("toolFamilies array")
            .iter()
            .any(|family| family == "plugin")
    );

    stop(client, server).await;
}

/// Verify that when server shutdown cancels an in-flight `plugin_<publisher>_<name>_<tool>` call,
/// the cancellation signal reaches `PluginProcessPort::call` directly.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_mcp_call_propagates_cancellation_during_shutdown() {
    let (started_tx, started_rx) = oneshot::channel();
    let cancelled_notify = Arc::new(Notify::new());
    let plugin = build_plugin(
        "acme.cancellable",
        oneshot_runtime_json(),
        json!([
            {
                "name": "wait_cancel",
                "description": "Blocks until cancelled",
                "input_schema": { "type": "object", "properties": {} }
            }
        ]),
    );
    let process = Arc::new(MockPluginProcess::new(
        Some(started_tx),
        Arc::clone(&cancelled_notify),
    ));
    let runtime = PluginRuntimeService::new(
        vec![PluginRuntimeDescriptor::from_prepared(plugin)],
        process,
        Arc::new(UnusedHostApi),
        ApplicationTaskExecutor::new(Handle::current()),
    )
    .expect("PluginRuntimeService builds");

    let registry = registry_with_plugins(&[("acme.cancellable", true)]);
    let services = McpServices::new(Arc::new(EmptySessionService))
        .with_plugins(registry)
        .with_plugin_runtime(runtime);
    let (client, mut server) = start_client(services).await;

    let peer = client.peer().clone();
    let in_flight = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new(
            "plugin_acme_cancellable_wait_cancel",
        ))
        .await
    });

    tokio::time::timeout(Duration::from_secs(3), started_rx)
        .await
        .expect("plugin call enters process port")
        .expect("started signal received");

    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .expect("server shutdown completes cleanly")
        .expect("shutdown ok");

    tokio::time::timeout(Duration::from_secs(3), cancelled_notify.notified())
        .await
        .expect("cancellation reaches PluginProcessPort::call");

    // Cancel the client transport first to stop RMCP's default infinite SSE reconnect backoff,
    // then wait for the in-flight call task to finish.
    let _ = client.cancel().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), in_flight).await;
}

//! Verify consistency of help and runtime snapshot with the core catalog and endpoint scope.
//!
//! Help tools are easily treated by external Agents as a call entry, so this test runs a real
//! RMCP round trip and checks the catalog, workflows, snapshot tool families, and refreshTools,
//! rather than only testing internal mapping.
//!
//! @author kongweiguang

use std::{collections::BTreeSet, net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_core::model::{
    identity::{AgentSessionId, SessionId},
    sessions::SessionInfo,
};
use kerminal_core::{
    AppError, AppResult,
    plugins::{PluginRegistry, PluginRegistryBuilder},
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalCommandContext, TerminalInputEvent, TerminalPalette, TerminalSearchRequest,
        TerminalSearchResult, TerminalSelection, UiCommandLineRequest, UiSessionBinding,
    },
};
use kerminal_mcp::{McpServer, McpServerConfig, McpServerHandle, McpServices};
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, ClientConfig, InitializeRequestParams},
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

/// Help tools do not need a real PTY; an empty session list suffices to drive runtime_snapshot,
/// while the other ports explicitly reject.
#[derive(Default)]
struct EmptySessionService;

#[async_trait]
impl SessionService for EmptySessionService {
    /// The help test does not create real sessions; explicit rejection avoids hiding fake capabilities.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }

    /// The cancellation path rejects just like create, keeping the fake's boundary visible.
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test session create cancelled"));
        }
        Err(AppError::unsupported("test session create"))
    }

    /// The snapshot only reads an empty list, ensuring runtime data comes from the actual
    /// application service.
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }

    /// The test fake has no real transport metadata.
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("test runtime metadata"))
    }

    /// The test fake does not simulate the input byte stream.
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("test terminal write"))
    }

    /// The test fake does not simulate GPUI keyboard encoding.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal input event"))
    }

    /// The test fake does not implement visible UI command-line submission.
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("test UI command line"))
    }

    /// The test fake does not resize a real grid.
    async fn resize(
        &self,
        _session_id: SessionId,
        _size: kerminal_core::model::sessions::TerminalSize,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal resize"))
    }

    /// The test fake maintains no theme palette.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test palette"))
    }

    /// The test fake does not clip scrollback.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("test scrollback limit"))
    }

    /// The test fake does not generate GPUI render snapshots.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("test render snapshot"))
    }

    /// The test fake does not generate plain-text snapshots.
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("test plaintext snapshot"))
    }

    /// The test fake maintains no scroll viewport.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("test scroll"))
    }

    /// The test fake maintains no UI-bound scroll.
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test UI scroll"))
    }

    /// The test fake maintains no grid selection.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test selection"))
    }

    /// The test fake has no selected text.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }

    /// The test fake does not implement scrollback search.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("test search"))
    }

    /// The test fake has no reconnectable target.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test reconnect cancelled"));
        }
        Err(AppError::unsupported("test reconnect"))
    }

    /// The test fake has no closable session.
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }

    /// The test fake completes close immediately and maintains no separate deadline.
    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
    }

    /// The test fake has no sessions to clean up.
    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }

    /// The test fake does not broadcast UI updates.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("test subscribe"))
    }

    /// The test fake does not execute interactive shell commands.
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test shell command cancelled"));
        }
        Err(AppError::unsupported("test shell command"))
    }
}

/// Build a frozen plugin registry containing only the core default capabilities.
///
/// @author kongweiguang
fn default_plugin_registry() -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("内置声明应可注册");
    Arc::new(builder.freeze().expect("启用视图应可冻结"))
}

/// Start a real loopback server and complete the RMCP handshake.
async fn start_client(
    services: McpServices,
) -> (
    RunningService<RoleClient, InitializeRequestParams>,
    McpServerHandle,
) {
    let server = McpServer::start(
        &Handle::current(),
        services,
        McpServerConfig::new("127.0.0.1:0".parse::<SocketAddr>().expect("valid loopback"))
            .expect("loopback is accepted"),
    )
    .await
    .expect("MCP server starts");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(server.endpoint()),
        ))
        .await
        .expect("MCP handshake succeeds");
    (client, server)
}

/// Close the client and wait for the server to reclaim, avoiding leftover listener tasks in the
/// test process.
async fn stop(
    client: RunningService<RoleClient, InitializeRequestParams>,
    server: McpServerHandle,
) {
    let _ = client.cancel().await;
    let mut server = server;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .expect("MCP shutdown stays bounded")
        .expect("MCP shutdown completes");
}

/// Call the help tool with a real RMCP client and take the full structured envelope.
async fn call_envelope(
    client: &RunningService<RoleClient, InitializeRequestParams>,
    name: &'static str,
    args: Value,
) -> Value {
    let arguments: Map<String, Value> =
        serde_json::from_value(args).expect("tool arguments are an object");
    client
        .peer()
        .call_tool(CallToolRequestParams::new(name).with_arguments(arguments))
        .await
        .expect("tool request reaches the server")
        .structured_content
        .expect("Kerminal returns structured content")
}

/// Call the help tool with a real RMCP client and take the business data inside the structured
/// envelope.
async fn call(
    client: &RunningService<RoleClient, InitializeRequestParams>,
    name: &'static str,
    args: Value,
) -> Value {
    let result = call_envelope(client, name, args).await;
    // The success envelope is uniformly wrapped under data; help assertions only care about
    // business fields.
    result["data"].clone()
}

/// Return the set of tool names actually exposed by the current endpoint, for set comparison
/// across help surfaces.
async fn tool_names(client: &RunningService<RoleClient, InitializeRequestParams>) -> Vec<String> {
    client
        .peer()
        .list_tools(None)
        .await
        .expect("tool discovery succeeds")
        .tools
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect()
}

/// Summarize the tool family ids of all areas for set assertions on the trimmed result.
fn area_families(app: &Value) -> Vec<String> {
    app["areas"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|area| area["toolFamilies"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

/// With everything enabled, keep the five-area structure, container panel description, and
/// existing recommended entries.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_enablement_keeps_guide_structure() {
    let services =
        McpServices::new(Arc::new(EmptySessionService)).with_plugins(default_plugin_registry());
    let (client, server) = start_client(services).await;

    let app = call(&client, "kerminal_help", json!({"topic":"app"})).await;
    assert_eq!(app["areas"].as_array().map(Vec::len), Some(5));
    assert!(app.get("containerPanel").is_some());
    let families = area_families(&app);
    for family in [
        "ssh",
        "credentials",
        "terminal",
        "agent-session",
        "sftp",
        "port-forward",
        "discovery",
        "history",
        "config",
    ] {
        assert!(families.iter().any(|entry| entry == family), "{family}");
    }
    assert!(
        app["mcpToolIds"]
            .as_array()
            .expect("tool ids")
            .iter()
            .any(|id| id == "ssh_command")
    );

    let operation = call(
        &client,
        "kerminal_help",
        json!({"topic":"operation","intent":"ssh-command"}),
    )
    .await;
    assert_eq!(operation["intent"], "ssh-command");
    assert!(
        operation["availableReferencedToolIds"]
            .as_array()
            .expect("available ids")
            .iter()
            .any(|id| id == "ssh_command")
    );

    let snapshot = call(&client, "kerminal_runtime_snapshot", json!({})).await;
    let snapshot_families = snapshot["toolFamilies"]
        .as_array()
        .expect("families")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    for family in ["ssh", "credentials", "sftp", "port-forward", "history"] {
        assert!(snapshot_families.contains(&family), "{family}");
    }

    let overview = call(&client, "kerminal_help", json!({"topic":"overview"})).await;
    assert!(
        overview["recommendedFirstCalls"]
            .as_array()
            .expect("recommended calls")
            .iter()
            .any(|id| id == "ssh_command")
    );
    stop(client, server).await;
}

/// The session endpoint keeps the target_context recommendation under default core
/// capabilities and does not fall back to core terminal reads.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_recommendations_keep_target_context() {
    let services = McpServices::new(Arc::new(EmptySessionService))
        .with_plugins(default_plugin_registry())
        .for_agent_session(AgentSessionId::new());
    let (client, server) = start_client(services).await;
    let app = call(&client, "kerminal_help", json!({"topic":"app"})).await;
    assert_eq!(
        app["sessionWorkspace"]["refreshTools"],
        json!(["kerminal_agent_target_context"])
    );
    let session_intent = call(
        &client,
        "kerminal_help",
        json!({"topic":"operation","intent":"session-terminal"}),
    )
    .await;
    assert_eq!(session_intent["intent"], "session-terminal");
    assert!(
        session_intent["availableReferencedToolIds"]
            .as_array()
            .expect("available ids")
            .iter()
            .any(|id| id == "kerminal_agent_target_context")
    );
    stop(client, server).await;
}

/// The help entities, writeToolIds, and tool_help must share the same core catalog visible set
/// as tools/list.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn help_surfaces_share_catalog_visibility_with_tools_list() {
    let services =
        McpServices::new(Arc::new(EmptySessionService)).with_plugins(default_plugin_registry());
    let (client, server) = start_client(services).await;
    let names = tool_names(&client)
        .await
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert!(names.contains("kerminal_vault_encrypt_secret"));
    assert!(names.contains("kerminal_host_upsert_with_credential"));

    let overview = call_envelope(&client, "kerminal_help", json!({"topic":"overview"})).await;
    let entity_ids = overview["entities"]
        .as_array()
        .expect("overview entities")
        .iter()
        .filter_map(|entity| entity["id"].as_str())
        .map(ToOwned::to_owned)
        .collect::<BTreeSet<_>>();
    assert_eq!(entity_ids, names, "overview entities match tools/list");
    let write_ids = overview["data"]["writeToolIds"]
        .as_array()
        .expect("write tool ids")
        .iter()
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>();
    assert!(write_ids.contains("kerminal_host_upsert_with_credential"));
    assert!(write_ids.contains("kerminal_vault_encrypt_secret"));
    let families = overview["data"]["runtimeToolFamilies"]
        .as_array()
        .expect("runtime tool families")
        .iter()
        .filter_map(|family| family["id"].as_str())
        .collect::<BTreeSet<_>>();
    assert!(families.contains("credentials"));
    assert!(families.contains("sftp"));

    let host_help = call(
        &client,
        "kerminal_help",
        json!({"topic":"tools","toolId":"kerminal_host_upsert_with_credential"}),
    )
    .await;
    assert_eq!(host_help["matchedToolCount"], 1, "{host_help}");
    let vault_help = call(
        &client,
        "kerminal_help",
        json!({"topic":"tools","toolId":"kerminal_vault_encrypt_secret"}),
    )
    .await;
    assert_eq!(vault_help["matchedToolCount"], 1, "{vault_help}");
    let missing_help = call(
        &client,
        "kerminal_help",
        json!({"topic":"tools","toolId":"ssh.exec"}),
    )
    .await;
    assert_eq!(missing_help["matchedToolCount"], 0, "{missing_help}");
    assert!(
        missing_help["missingToolIds"]
            .as_array()
            .expect("missing ids")
            .iter()
            .any(|id| id == "ssh.exec")
    );
    stop(client, server).await;
}

/// The missing primary tool for the session-terminal intent on a global endpoint is a scope
/// limitation, not a disabled capability.
///
/// Falsely reporting capabilities disabled would send callers to the extensions page to enable
/// plugins in vain.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_session_intent_reports_endpoint_scope_not_disabled() {
    let services =
        McpServices::new(Arc::new(EmptySessionService)).with_plugins(default_plugin_registry());
    let (client, server) = start_client(services).await;
    let guide = call(
        &client,
        "kerminal_help",
        json!({"topic":"operation","intent":"session-terminal"}),
    )
    .await;
    assert_eq!(guide["intent"], "overview");
    let note = guide["note"].as_str().expect("fallback note");
    assert!(note.contains("global endpoint"), "{note}");
    assert!(!note.contains("capabilities are disabled"), "{note}");
    assert!(
        !guide["availableReferencedToolIds"]
            .as_array()
            .expect("available ids")
            .iter()
            .any(|id| id == "kerminal_agent_target_context")
    );
    stop(client, server).await;
}

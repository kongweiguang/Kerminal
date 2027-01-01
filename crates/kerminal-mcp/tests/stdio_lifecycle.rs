//! Verify the full protocol round trip, headless semantics, plugin gating, and cancellation/EOF
//! wind-down of the headless MCP stdio transport.
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_application::{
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
use kerminal_domain::{
    identity::SessionId,
    sessions::{SessionInfo, TerminalSize},
};
use kerminal_mcp::{McpServices, serve_stdio, serve_transport};
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, ClientConfig, InitializeRequestParams},
    service::RunningService,
};
use serde_json::{Map, Value, json};
use tokio::time::timeout;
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
        Err(AppError::unsupported("test ui command line"))
    }

    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("test resize"))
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
        Err(AppError::unsupported("test scrollback"))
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
        Err(AppError::unsupported("test plain text snapshot"))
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
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test reconnect cancelled"));
        }
        Err(AppError::unsupported("test reconnect"))
    }

    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }

    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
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
    builder.register_builtins().expect("register builtins");
    Arc::new(builder.freeze().expect("freeze plugin registry"))
}

async fn connect_duplex(
    services: McpServices,
    shutdown: CancellationToken,
) -> (
    RunningService<RoleClient, InitializeRequestParams>,
    tokio::task::JoinHandle<AppResult<()>>,
) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task =
        tokio::spawn(async move { serve_transport(services, server_io, shutdown).await });
    let client = ClientConfig::default()
        .serve(client_io)
        .await
        .expect("RMCP client initializes over duplex stdio");
    (client, server_task)
}

fn call_params(name: &str, args: Value) -> CallToolRequestParams {
    let arguments = match args {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    CallToolRequestParams::new(name.to_owned()).with_arguments(arguments)
}

/// Headless wiring validation must explicitly list all missing background use cases and must not
/// require the desktop-only `agents`.
///
/// @author kongweiguang
#[tokio::test]
async fn headless_validation_excludes_desktop_agents_and_blocks_partial_stdio() {
    let services = McpServices::new(Arc::new(EmptySessionService));
    let error = services
        .validate_headless()
        .expect_err("partial headless services must be rejected");
    assert!(!error.missing_services().contains(&"agents"));
    assert_eq!(
        error.missing_services(),
        &[
            "remote_connections",
            "host_management",
            "credentials",
            "files",
            "transfers",
            "operations",
            "commands",
            "profiles",
            "configuration_validation",
            "plugins",
            "task_executor",
        ]
    );
    let serve_error = serve_stdio(services, CancellationToken::new())
        .await
        .expect_err("serve_stdio must fail closed on incomplete services");
    assert!(serve_error.public_message().contains("装配不完整"));
}

/// Verify over an in-memory duplex stream the stdio protocol handshake, 20 core tools, no
/// spurious headless snapshot warnings, and graceful exit on EOF.
///
/// @author kongweiguang
#[tokio::test]
async fn stdio_transport_exposes_headless_catalog_and_closes_cleanly_on_eof() {
    let services =
        McpServices::new(Arc::new(EmptySessionService)).with_plugins(default_plugin_registry());
    let shutdown = CancellationToken::new();
    let (client, server_task) = connect_duplex(services, shutdown).await;

    let tools = client.list_all_tools().await.expect("list_tools succeeds");
    assert_eq!(tools.len(), 22);
    assert!(tools.iter().any(|tool| tool.name == "host_list"));
    assert!(tools.iter().any(|tool| tool.name == "sftp_list"));
    assert!(
        !tools
            .iter()
            .any(|tool| tool.name == "kerminal_agent_target_context")
    );

    let help = client
        .call_tool(call_params("kerminal_help", json!({})))
        .await
        .expect("kerminal_help succeeds");
    let help_data = help.structured_content.expect("structured help response");
    assert_eq!(help_data["data"]["transport"], "stdio");

    let bad_help = client
        .call_tool(call_params(
            "kerminal_help",
            json!({ "topic": "overview", "includeSchemas": false }),
        ))
        .await
        .expect("mixed help arguments return structured error");
    assert_eq!(bad_help.is_error, Some(true));
    let bad_help_data = bad_help.structured_content.expect("bad help error payload");
    assert!(
        bad_help_data["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("includeSchemas") && msg.contains("tools")),
        "help error should explain which topic owns includeSchemas: {bad_help_data}"
    );

    let snapshot = client
        .call_tool(call_params("kerminal_runtime_snapshot", json!({})))
        .await
        .expect("kerminal_runtime_snapshot succeeds");
    let snapshot_data = snapshot
        .structured_content
        .expect("structured snapshot response");
    assert_eq!(snapshot_data["data"]["runtime"]["transport"], "stdio");
    assert_eq!(
        snapshot_data["data"]["diagnostics"]
            .as_array()
            .expect("diagnostics array")
            .len(),
        0,
        "无窗口 stdio 模式未装配桌面 agents 时不应报告降级警告"
    );

    client.cancel().await.expect("client closes transport");
    let server_result = timeout(Duration::from_secs(5), server_task)
        .await
        .expect("stdio server exits promptly on EOF")
        .expect("server task did not panic");
    server_result.expect("stdio server exits cleanly");
}

/// With core capabilities inherently enabled by the built-in provider, the stdio catalog contains
/// ssh_command and an external cancellation token winds down immediately.
///
/// @author kongweiguang
#[tokio::test]
async fn stdio_transport_exits_cleanly_on_external_cancellation() {
    let services =
        McpServices::new(Arc::new(EmptySessionService)).with_plugins(default_plugin_registry());
    let shutdown = CancellationToken::new();
    let (client, server_task) = connect_duplex(services, shutdown.clone()).await;

    let tools = client.list_all_tools().await.expect("list_tools succeeds");
    assert!(tools.iter().any(|tool| tool.name == "ssh_command"));

    shutdown.cancel();
    let server_result = timeout(Duration::from_secs(5), server_task)
        .await
        .expect("stdio server stops on shutdown token")
        .expect("server task did not panic");
    server_result.expect("stdio server exits cleanly on cancel");
    let _ = client.cancel().await;
}

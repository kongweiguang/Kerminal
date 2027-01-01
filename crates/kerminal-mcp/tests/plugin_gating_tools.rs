//! Verify the core MCP catalog exposure baseline, the global and Agent session scope
//! boundaries, and unknown tool rejection.
//!
//! @author kongweiguang

use std::{net::SocketAddr, sync::Arc, time::Duration};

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
    identity::{AgentSessionId, SessionId},
    sessions::{SessionInfo, TerminalSize},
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
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

/// An in-memory session service that only records create/list; the other ports explicitly reject,
/// avoiding the test faking unverified capabilities.
struct FakeSessionService;

#[async_trait]
impl SessionService for FakeSessionService {
    /// The test fake does not create a real PTY.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }

    /// The test fake does not create a real PTY.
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

    /// The catalog baseline test does not query live sessions.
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
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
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

    /// The test fake does not implement close.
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
    mut server: McpServerHandle,
) {
    let _ = client.cancel().await;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .expect("MCP shutdown stays bounded")
        .expect("MCP shutdown completes");
}

/// Return the set of tool names actually exposed by the current endpoint.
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

/// With everything enabled, the global endpoint keeps 22 core tools and the session endpoint adds
/// the Agent context tool.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_enablement_keeps_catalog_baseline_and_agent_scope() {
    let services =
        McpServices::new(Arc::new(FakeSessionService)).with_plugins(default_plugin_registry());
    let (client, server) = start_client(services).await;
    let names = tool_names(&client).await;
    let expected = [
        "kerminal_help",
        "kerminal_runtime_snapshot",
        "kerminal_config_validate",
        "kerminal_host_upsert_with_credential",
        "kerminal_vault_encrypt_secret",
        "ssh_command",
        "terminal_create",
        "terminal_write",
        "terminal_snapshot",
        "terminal_resize",
        "terminal_list",
        "terminal_close",
        "host_list",
        "sftp_list",
        "sftp_transfer_enqueue",
        "sftp_transfer_list",
        "sftp_transfer_cancel",
        "sftp_transfer_retry",
        "port_forward_create",
        "port_forward_list",
        "port_forward_close",
        "history_search",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        names
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        expected
    );
    assert_eq!(names.len(), 22);
    assert!(
        !names
            .iter()
            .any(|name| name == "kerminal_agent_target_context")
    );

    let unknown = client
        .peer()
        .call_tool(CallToolRequestParams::new("kerminal.removed".to_owned()))
        .await;
    assert!(unknown.is_err(), "unknown tools stay METHOD_NOT_FOUND");
    stop(client, server).await;

    let scoped = McpServices::new(Arc::new(FakeSessionService))
        .with_plugins(default_plugin_registry())
        .for_agent_session(AgentSessionId::new());
    let (client, server) = start_client(scoped).await;
    let scoped_names = tool_names(&client).await;
    assert_eq!(scoped_names.len(), 23);
    assert!(
        scoped_names
            .iter()
            .any(|name| name == "kerminal_agent_target_context")
    );
    stop(client, server).await;
}

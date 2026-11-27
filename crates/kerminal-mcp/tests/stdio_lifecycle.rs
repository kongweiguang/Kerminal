//! 验证无窗口 MCP stdio 传输的完整协议往返、无头语义、插件门禁与取消/EOF 收尾。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    plugins::{PluginId, PluginRegistry, PluginRegistryBuilder, capabilities},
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
    model::{CallToolRequestParams, ClientInfo, InitializeRequestParams},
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

fn registry_with_disabled(disabled: &[&str]) -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("register builtins");
    let states = disabled
        .iter()
        .map(|id| (PluginId::new(*id).expect("valid plugin id"), false))
        .collect::<BTreeMap<_, _>>();
    Arc::new(
        builder
            .freeze_with_builtin_states(&states)
            .expect("freeze builtin states"),
    )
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
    let client = ClientInfo::default()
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

/// 无头装配校验必须明确列出所有缺失后台用例，且不强制要求桌面专属的 `agents`。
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

/// 通过内存双向流验证 stdio 协议握手、20 个核心工具、无头快照无误告警及 EOF 优雅退出。
///
/// @author kongweiguang
#[tokio::test]
async fn stdio_transport_exposes_headless_catalog_and_closes_cleanly_on_eof() {
    let services =
        McpServices::new(Arc::new(EmptySessionService)).with_plugins(registry_with_disabled(&[]));
    let shutdown = CancellationToken::new();
    let (client, server_task) = connect_duplex(services, shutdown).await;

    let tools = client.list_all_tools().await.expect("list_tools succeeds");
    assert_eq!(tools.len(), 22);
    assert!(tools.iter().any(|tool| tool.name == "host.list"));
    assert!(tools.iter().any(|tool| tool.name == "sftp.list"));
    assert!(
        !tools
            .iter()
            .any(|tool| tool.name == "kerminal.agent.target_context")
    );

    let help = client
        .call_tool(call_params("kerminal.help", json!({})))
        .await
        .expect("kerminal.help succeeds");
    let help_data = help.structured_content.expect("structured help response");
    assert_eq!(help_data["data"]["transport"], "stdio");

    let bad_help = client
        .call_tool(call_params(
            "kerminal.help",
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
        .call_tool(call_params("kerminal.runtime_snapshot", json!({})))
        .await
        .expect("kerminal.runtime_snapshot succeeds");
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

/// 禁用内置插件单元时，stdio 目录与调用门禁保持一致，且外部取消令牌能立即收尾。
///
/// @author kongweiguang
#[tokio::test]
async fn stdio_transport_enforces_plugin_gating_and_external_cancellation() {
    let services = McpServices::new(Arc::new(EmptySessionService))
        .with_plugins(registry_with_disabled(&[capabilities::SSH_UNIT]));
    let shutdown = CancellationToken::new();
    let (client, server_task) = connect_duplex(services, shutdown.clone()).await;

    let tools = client.list_all_tools().await.expect("list_tools succeeds");
    assert!(!tools.iter().any(|tool| tool.name == "ssh.command"));

    let denied = client
        .call_tool(call_params(
            "ssh.command",
            json!({ "hostId": "host-1", "command": "uname" }),
        ))
        .await
        .expect("disabled tool returns structured business error");
    assert_eq!(denied.is_error, Some(true));
    let payload = denied.structured_content.expect("structured error payload");
    assert_eq!(payload["errorKind"], "plugin_disabled");

    shutdown.cancel();
    let server_result = timeout(Duration::from_secs(5), server_task)
        .await
        .expect("stdio server stops on shutdown token")
        .expect("server task did not panic");
    server_result.expect("stdio server exits cleanly on cancel");
    let _ = client.cancel().await;
}

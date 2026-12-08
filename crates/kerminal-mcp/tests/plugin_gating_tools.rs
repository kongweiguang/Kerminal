//! 验证核心 MCP 目录暴露基线、全局与 Agent 会话作用域边界以及未知工具拒绝。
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

/// 只记录 create/list 的内存会话服务；其余端口显式拒绝，避免测试伪装出未验证能力。
struct FakeSessionService;

#[async_trait]
impl SessionService for FakeSessionService {
    /// 测试 fake 不创建真实 PTY。
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }

    /// 测试 fake 不创建真实 PTY。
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

    /// 目录基线测试不查询实时会话。
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }

    /// 测试 fake 没有真实 transport 元数据。
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("test runtime metadata"))
    }

    /// 测试 fake 不模拟输入字节流。
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("test terminal write"))
    }

    /// 测试 fake 不模拟 GPUI 键盘编码。
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal input event"))
    }

    /// 测试 fake 不实现可见 UI 的命令行提交。
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("test UI command line"))
    }

    /// 测试 fake 不调整真实网格。
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("test terminal resize"))
    }

    /// 测试 fake 不维护主题 palette。
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test palette"))
    }

    /// 测试 fake 不裁剪 scrollback。
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("test scrollback limit"))
    }

    /// 测试 fake 不生成 GPUI 渲染快照。
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("test render snapshot"))
    }

    /// 测试 fake 不生成纯文本快照。
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("test plaintext snapshot"))
    }

    /// 测试 fake 不维护滚动视口。
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("test scroll"))
    }

    /// 测试 fake 不维护 UI 绑定滚动。
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test UI scroll"))
    }

    /// 测试 fake 不维护网格选择。
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test selection"))
    }

    /// 测试 fake 没有选中文本。
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }

    /// 测试 fake 不实现 scrollback 搜索。
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("test search"))
    }

    /// 测试 fake 没有可重连目标。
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

    /// 测试 fake 不实现关闭。
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }

    /// 测试 fake 立即完成关闭，不维护独立 deadline。
    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
    }

    /// 测试 fake 没有需要清理的会话。
    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }

    /// 测试 fake 不广播 UI 更新。
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("test subscribe"))
    }

    /// 测试 fake 不执行交互 shell 命令。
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

/// 构造仅包含核心默认能力的冻结插件注册表。
///
/// @author kongweiguang
fn default_plugin_registry() -> Arc<PluginRegistry> {
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("内置声明应可注册");
    Arc::new(builder.freeze().expect("启用视图应可冻结"))
}

/// 启动真实 loopback server 并完成 RMCP 握手。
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

/// 关闭客户端并等待 server 回收，避免测试进程残留监听任务。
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

/// 返回当前 endpoint 真实暴露的工具名集合。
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

/// 全启用时全局 endpoint 保持 22 个核心工具，会话 endpoint 增加 Agent 上下文工具。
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

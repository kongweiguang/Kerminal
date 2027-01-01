//! Verify the real protocol round trip of background terminal tools using the RMCP HTTP client.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    agents::{AgentResumeCapability, AgentSessionView},
    plugins::PluginRegistryBuilder,
    preferences::{
        CONFIG_GUIDE, DefaultLocalShellProvider, ProfileDraft, ProfileRepository, ProfileRevision,
        ProfileService, VersionedProfile,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionChange, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalInputEvent, TerminalPalette, TerminalSearchRequest, TerminalSearchResult,
        TerminalSelection, UiCommandLineRequest,
    },
};
use kerminal_domain::{
    agents::{AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionScope},
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    preferences::{ConfigRevision, TerminalProfile},
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use kerminal_mcp::{McpServer, McpServerConfig, McpServices};
use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, ClientConfig, InitializeRequestParams, PaginatedRequestParams, Tool,
    },
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    runtime::Handle,
    sync::{Mutex, watch},
    time::{Instant, timeout},
};

#[path = "support/agent_service.rs"]
mod agent_service;
#[path = "support/commands_service.rs"]
mod commands_service;

#[derive(Default)]
struct FakeSessionService {
    sessions: Mutex<HashMap<SessionId, FakeSession>>,
}

struct FakeSession {
    info: SessionInfo,
    output: String,
}

struct FakeProfileRepository;

struct FakeDefaultLocalShellProvider;

/// Build a profile resolver used only by the real HTTP lifecycle test, avoiding reading user
/// configuration or host environment.
fn test_profile_service() -> ProfileService {
    ProfileService::new(
        Arc::new(FakeProfileRepository),
        Arc::new(FakeDefaultLocalShellProvider),
    )
}

#[async_trait]
impl ProfileRepository for FakeProfileRepository {
    /// Return a state with no explicit default profile, covering the real use-case path of the
    /// application's platform shell fallback.
    async fn list_profiles(&self) -> AppResult<Vec<TerminalProfile>> {
        Ok(Vec::new())
    }

    /// This HTTP test reads only the default target and needs no versioned edit list.
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        Err(AppError::unsupported("profile editor is outside this test"))
    }

    /// This HTTP test does not read configuration by profile ID.
    async fn get_profile(&self, _id: &str) -> AppResult<Option<VersionedProfile>> {
        Err(AppError::unsupported("profile lookup is outside this test"))
    }

    /// This HTTP test does not modify file-backed configuration.
    async fn save_profile(
        &self,
        _draft: ProfileDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        Err(AppError::unsupported(
            "profile writes are outside this test",
        ))
    }

    /// This HTTP test does not delete profiles.
    async fn delete_profile(
        &self,
        _id: &str,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "profile deletion is outside this test",
        ))
    }

    /// This HTTP test does not switch the default profile.
    async fn set_default_profile(
        &self,
        _id: &str,
        _expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        Err(AppError::unsupported(
            "profile default changes are outside this test",
        ))
    }
}

impl DefaultLocalShellProvider for FakeDefaultLocalShellProvider {
    /// Return a fixed assertable launch configuration, proving MCP consumes the application
    /// resolution result rather than reading environment variables directly.
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        Ok(LocalSessionTarget {
            program: OsString::from("fake-cli"),
            args: vec![OsString::from("--profile-arg")],
            working_directory: Some("profile-default-cwd".into()),
            environment: BTreeMap::from([(
                OsString::from("PROFILE_TEST"),
                OsString::from("profile-value"),
            )]),
        })
    }
}

/// Verify desktop production wiring lists all missing tool dependencies at once, while the test
/// server can still use narrow fakes to verify single-family protocol behavior.
#[test]
fn production_service_validation_lists_all_missing_capabilities() {
    let services = McpServices::new(Arc::new(FakeSessionService::default()));
    let error = services
        .validate_complete()
        .expect_err("partial services must not be used by the desktop composition root");

    assert_eq!(
        error.missing_services(),
        &[
            "agents",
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
    assert!(error.to_string().contains("MCP 服务装配不完整"));
}

/// The frozen enable view is a required dependency of production wiring; once injected, the
/// missing list no longer includes plugins.
///
/// @author kongweiguang
#[test]
fn production_service_validation_requires_plugin_registry() {
    let services = McpServices::new(Arc::new(FakeSessionService::default()));
    assert!(
        services
            .validate_complete()
            .expect_err("缺少插件启用视图时不能发布完整目录")
            .missing_services()
            .contains(&"plugins")
    );

    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("内置声明应可注册");
    let services = services.with_plugins(Arc::new(builder.freeze().expect("启用视图应可冻结")));
    let missing = services
        .validate_complete()
        .expect_err("其余测试用依赖仍缺失")
        .missing_services()
        .to_vec();
    assert!(!missing.contains(&"plugins"));
    assert!(missing.contains(&"agents"));
}

/// Verify with a real listener the no-Origin native request, exact same-origin request, and DNS
/// rebinding rejection boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_origin_policy_allows_native_clients_and_rejects_untrusted_headers() {
    let mut server = McpServer::start(
        &Handle::current(),
        McpServices::new(Arc::new(FakeSessionService::default()))
            .with_profiles(test_profile_service()),
        McpServerConfig::new("127.0.0.1:0".parse::<SocketAddr>().expect("valid loopback"))
            .expect("loopback is accepted"),
    )
    .await
    .expect("MCP server starts");
    let endpoint = server.endpoint().to_owned();
    let authority = endpoint
        .strip_prefix("http://")
        .and_then(|address| address.split_once('/').map(|(authority, _)| authority))
        .expect("server endpoint contains an HTTP authority");
    let allowed_origin = format!("http://{authority}");

    assert_eq!(
        post_initialize_status(&endpoint, authority, &[], initialize_body()).await,
        200,
        "native clients may omit Origin"
    );
    assert_eq!(
        post_initialize_status(
            &endpoint,
            authority,
            &[allowed_origin.as_str()],
            initialize_body(),
        )
        .await,
        200,
        "the exact endpoint origin is allowed"
    );
    for origins in [
        vec!["http://attacker.invalid"],
        vec!["null"],
        vec!["not-an-origin"],
        vec![allowed_origin.as_str(), allowed_origin.as_str()],
    ] {
        assert_eq!(
            post_initialize_status(&endpoint, authority, &origins, initialize_body()).await,
            403,
            "present foreign, null, malformed, or duplicate Origin values must be forbidden"
        );
    }
    assert_eq!(
        post_initialize_status(&endpoint, "attacker.invalid", &[], initialize_body(),).await,
        403,
        "a non-loopback Host must be forbidden"
    );

    tokio::time::timeout(Duration::from_secs(7), server.shutdown())
        .await
        .expect("MCP shutdown remains bounded after rejected requests")
        .expect("MCP shutdown completes");
}

/// A real interface connection requires a token per TCP peer; loopback can still connect directly
/// for the existing Agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lan_listener_authenticates_real_network_connections() {
    let token = kerminal_application::mcp_runtime::McpAccessToken::new(
        kerminal_application::mcp_runtime::MCP_TOKEN_REFERENCE.to_owned(),
        zeroize::Zeroizing::new("isolated-synthetic-token".to_owned()),
    )
    .unwrap();
    let mut server = McpServer::start_with_token(
        &Handle::current(),
        McpServices::new(Arc::new(FakeSessionService::default()))
            .with_profiles(test_profile_service()),
        McpServerConfig::new("0.0.0.0:0".parse().unwrap()).unwrap(),
        token,
    )
    .await
    .unwrap();
    let port = server
        .endpoint()
        .strip_prefix("http://127.0.0.1:")
        .and_then(|value| value.split_once('/').map(|(port, _)| port))
        .unwrap()
        .parse::<u16>()
        .unwrap();
    assert_eq!(
        post_initialize_status(
            server.endpoint(),
            &format!("127.0.0.1:{port}"),
            &[],
            initialize_body()
        )
        .await,
        200
    );
    if let Some(address) = server.lan_addresses().first().copied() {
        let endpoint = format!("http://{address}:{port}/mcp");
        assert_eq!(lan_status(&endpoint, None, true).await, 401);
        assert_eq!(lan_status(&endpoint, Some("wrong-token"), false).await, 401);
        assert_eq!(
            lan_status(&endpoint, Some("isolated-synthetic-token"), false).await,
            200
        );
    }
    timeout(Duration::from_secs(7), server.shutdown())
        .await
        .unwrap()
        .unwrap();
}

/// Send controlled raw HTTP fields, covering the real connection source and spoofed proxy headers.
async fn lan_status(endpoint: &str, token: Option<&str>, spoof_loopback: bool) -> u16 {
    let (authority, path) = endpoint
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let mut stream = TcpStream::connect(authority).await.unwrap();
    let body = initialize_body();
    let mut request = format!(
        "POST /{path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if spoof_loopback {
        request.push_str("X-Forwarded-For: 127.0.0.1\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    timeout(Duration::from_secs(3), reader.read_line(&mut status_line))
        .await
        .unwrap()
        .unwrap();
    status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

/// Build a valid MCP initialize message, isolating the HTTP security test from RMCP client helpers.
fn initialize_body() -> &'static str {
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"origin-test","version":"1.0.0"}}}"#
}

/// Send one request over raw TCP to control raw Host/Origin HTTP fields and assert the real
/// response status.
async fn post_initialize_status(endpoint: &str, host: &str, origins: &[&str], body: &str) -> u16 {
    let (authority, path) = endpoint
        .strip_prefix("http://")
        .and_then(|value| value.split_once('/'))
        .expect("HTTP endpoint contains authority and path");
    let mut stream = TcpStream::connect(authority)
        .await
        .expect("connect to loopback MCP listener");
    let mut request = format!(
        "POST /{path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for origin in origins {
        request.push_str(&format!("Origin: {origin}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw MCP initialize request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    timeout(Duration::from_secs(3), reader.read_line(&mut status_line))
        .await
        .expect("MCP listener responds before the test deadline")
        .expect("read HTTP response status");
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("HTTP response includes a numeric status")
}

/// Return the connection only after the server begins reading the request body; keep the
/// unfinished body as a real graceful-shutdown barrier rather than relying on scheduling delay.
///
/// @author kongweiguang
async fn open_incomplete_mcp_request(endpoint: &str) -> TcpStream {
    timeout(Duration::from_secs(3), async {
        let (authority, path) = endpoint
            .strip_prefix("http://")
            .and_then(|value| value.split_once('/'))
            .expect("HTTP endpoint contains authority and path");
        let mut stream = TcpStream::connect(authority)
            .await
            .expect("connect shutdown barrier to loopback MCP listener");
        let request = format!(
            "POST /{path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
            initialize_body().len()
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write shutdown barrier request headers without the body");
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .await
            .expect("read shutdown barrier interim status");
        assert_eq!(status_line, "HTTP/1.1 100 Continue\r\n");
        let mut header_end = String::new();
        reader
            .read_line(&mut header_end)
            .await
            .expect("read shutdown barrier interim header boundary");
        assert_eq!(header_end, "\r\n");
        reader.into_inner()
    })
    .await
    .expect("MCP begins reading the controlled request body before the test deadline")
}

/// Check discovery and rejection boundaries of the fixed core catalog over real HTTP; removed
/// tools must not become callable by guessing names.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixed_core_catalog_rejects_every_removed_tool() {
    let expected_core = [
        "kerminal_help",
        "kerminal_runtime_snapshot",
        "kerminal_config_validate",
        "host_list",
        "kerminal_host_upsert_with_credential",
        "kerminal_vault_encrypt_secret",
        "ssh_command",
        "terminal_create",
        "terminal_write",
        "terminal_snapshot",
        "terminal_resize",
        "terminal_list",
        "terminal_close",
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
    .collect::<std::collections::BTreeSet<_>>();
    let sessions = Arc::new(FakeSessionService::default());
    let mut server = McpServer::start(
        &Handle::current(),
        McpServices::new(sessions.clone()),
        McpServerConfig::new("127.0.0.1:0".parse().unwrap()).unwrap(),
    )
    .await
    .expect("server starts");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(server.endpoint()),
        ))
        .await
        .expect("handshake succeeds");
    let listed = client
        .peer()
        .list_tools(None)
        .await
        .expect("discovery succeeds");
    let names = listed
        .tools
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(names, expected_core);
    assert_eq!(listed.tools.len(), 22);
    assert!(listed.next_cursor.is_none());
    assert_catalog_contract(&listed.tools);
    let help = call(&client, "kerminal_help", json!({})).await;
    assert_eq!(data(&help)["data"]["toolCounts"]["exposed"], 22);
    assert!(data(&help)["data"].get("optionalToolGroups").is_none());
    let config = call(&client, "kerminal_help", json!({"topic":"config"})).await;
    assert_eq!(data(&config)["data"]["markdown"], CONFIG_GUIDE);
    let ssh = call(&client, "kerminal_help", json!({"toolId":"ssh_command"})).await;
    let schema = &data(&ssh)["data"]["toolReference"][0]["inputSchema"];
    assert_eq!(schema["required"], json!(["command"]));
    assert!(schema["properties"].get("hostId").is_some());
    assert!(schema["properties"].get("groupName").is_some());
    assert_eq!(
        data(&ssh)["data"]["toolReference"][0]["exampleArguments"]["hostId"],
        "<saved-host-id>"
    );
    for arguments in [
        json!({"topic":"unknown"}),
        json!({"topic":"config","toolId":"ssh_command"}),
    ] {
        assert_eq!(
            call(&client, "kerminal_help", arguments).await.is_error,
            Some(true)
        );
    }
    let baseline: Value =
        serde_json::from_str(include_str!("fixtures/mcp_catalog_v0_3_45.json")).unwrap();
    let unavailable = baseline["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| !expected_core.contains(name))
        .collect::<Vec<_>>();
    assert_eq!(
        unavailable.len(),
        baseline["tools"].as_array().unwrap().len(),
        "all legacy dot-separated v0.3.45 tool IDs must be unavailable"
    );
    for tool_id in unavailable {
        let result = client
            .peer()
            .call_tool(CallToolRequestParams::new(tool_id.to_owned()))
            .await;
        assert!(
            result.is_err(),
            "{tool_id} must be rejected before dispatch"
        );
        let hidden = call(&client, "kerminal_help", json!({"toolId":tool_id})).await;
        assert_eq!(
            data(&hidden)["data"]["matchedToolCount"],
            0,
            "help must not advertise {tool_id}"
        );
    }
    assert!(sessions.sessions.lock().await.is_empty());
    client.cancel().await.expect("client closes");
    server
        .shutdown_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("server shuts down");
}

/// Isolate PTY with minimal application fakes; verify the real HTTP lifecycle, timeout retaining
/// the owner, and shutdown with a live client.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_http_runs_headless_terminal_lifecycle_and_shutdowns_with_client_open() {
    let sessions = Arc::new(FakeSessionService::default());
    let mut server = McpServer::start(
        &Handle::current(),
        McpServices::new(sessions.clone())
            .with_profiles(test_profile_service())
            .with_commands(commands_service::empty_commands_service(sessions.clone())),
        McpServerConfig::new("127.0.0.1:0".parse::<SocketAddr>().expect("valid loopback"))
            .expect("loopback is accepted"),
    )
    .await
    .expect("MCP server starts");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(server.endpoint()),
    );
    let client = ClientConfig::default()
        .serve(transport)
        .await
        .expect("MCP handshake succeeds");

    let mut tools = Vec::new();
    let mut cursor = None;
    loop {
        let page = client
            .peer()
            .list_tools(Some(
                PaginatedRequestParams::default().with_cursor(cursor.clone()),
            ))
            .await
            .expect("tool discovery succeeds");
        tools.extend(page.tools);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_catalog_contract(&tools);

    let capabilities = call(&client, "kerminal_help", json!({"topic":"overview"})).await;
    assert_eq!(data(&capabilities)["data"]["toolCounts"]["exposed"], 22);
    assert_eq!(
        data(&capabilities)["data"]["hostPolicy"]["approvalOwner"],
        "MCP host 决定确认、权限、hook 与审计策略。"
    );

    let config_guide = call(&client, "kerminal_help", json!({"topic":"config"})).await;
    assert_eq!(data(&config_guide)["data"]["markdown"], CONFIG_GUIDE);

    let app_guide = call(&client, "kerminal_help", json!({"topic":"app"})).await;
    assert_app_guide_layout_contract(&data(&app_guide)["data"]);

    let help = call(
        &client,
        "kerminal_help",
        json!({
            "toolId":"terminal_write", "includeSchemas":false
        }),
    )
    .await;
    assert_eq!(data(&help)["data"]["matchMode"], "toolId");
    assert_eq!(
        data(&help)["data"]["availableToolIds"],
        json!(["terminal_write"])
    );
    assert!(
        data(&help)["data"]["toolReference"][0]
            .get("inputSchema")
            .is_none()
    );

    let sftp_help = call(
        &client,
        "kerminal_help",
        json!({"family":"sftp","includeSchemas":false}),
    )
    .await;
    let sftp_help_data = data(&sftp_help);
    let sftp_ids = sftp_help_data["data"]["availableToolIds"]
        .as_array()
        .expect("SFTP family help returns its current tool IDs");
    for tool_id in [
        "sftp_transfer_enqueue",
        "sftp_transfer_list",
        "sftp_transfer_cancel",
        "sftp_transfer_retry",
    ] {
        assert!(
            sftp_ids.iter().any(|id| id == tool_id),
            "SFTP family help discovers {tool_id}"
        );
    }

    let guide = call(&client, "kerminal_help", json!({"intent":"terminal"})).await;
    assert_eq!(data(&guide)["data"]["intent"], "terminal");
    assert!(
        data(&guide)["data"]["workflow"]
            .as_array()
            .is_some_and(|steps| !steps.is_empty())
    );

    let container_guide = call(&client, "kerminal_help", json!({"intent":"container"})).await;
    let container_guide_result = data(&container_guide);
    let container_guide_data = &container_guide_result["data"];
    let available_tools = container_guide_data["availableReferencedToolIds"]
        .as_array()
        .expect("container guide lists available tool IDs");
    assert_eq!(
        available_tools,
        &vec![json!("host_list"), json!("ssh_command")]
    );
    assert!(container_guide_data["containerTextWriteWorkflow"].is_null());
    assert!(
        container_guide_data["workflow"]
            .as_array()
            .is_some_and(|steps| {
                steps
                    .iter()
                    .map(|step| step["toolId"].as_str())
                    .collect::<Vec<_>>()
                    == vec![Some("host_list"), Some("ssh_command")]
            })
    );

    let created = call(
        &client,
        "terminal_create",
        json!({ "target": "local", "cwd": "mcp-test-cwd", "cols": 100, "rows": 35 }),
    )
    .await;
    let created_envelope = data(&created);
    let created_data = &created_envelope["data"];
    assert_eq!(created_data["target"], "local");
    assert_eq!(created_data["headless"], true);
    assert_eq!(created_data["ui"]["tabCreated"], false);
    let session_id = created_data["sessionId"]
        .as_str()
        .expect("session id returned")
        .to_owned();
    assert_eq!(created_data["session"]["shell"], "fake-cli");
    assert_eq!(created_data["session"]["cwd"], "mcp-test-cwd");
    {
        let stored = sessions.sessions.lock().await;
        let session_id = SessionId::parse(&session_id).expect("session id parses");
        let local_target = stored
            .get(&session_id)
            .and_then(|session| match &session.info.target {
                SessionTarget::Local(target) => Some(target),
                _ => None,
            })
            .expect("the default profile creates a local target");
        assert_eq!(local_target.args, [OsString::from("--profile-arg")]);
        assert_eq!(
            local_target
                .environment
                .get(&OsString::from("PROFILE_TEST")),
            Some(&OsString::from("profile-value"))
        );
    }

    let runtime = call(&client, "kerminal_runtime_snapshot", json!({})).await;
    let runtime_data = data(&runtime);
    let listed = runtime_data["data"]["terminalSessions"]
        .as_array()
        .expect("terminal snapshot array");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["sessionId"], session_id);
    assert_eq!(listed[0]["owner"], "mcp");
    assert_eq!(listed[0]["headless"], true);

    let missing_id = SessionId::new().to_string();
    let missing = call(
        &client,
        "terminal_write",
        json!({ "sessionId": missing_id, "data": "must-not-fallback" }),
    )
    .await;
    assert_eq!(data(&missing)["errorKind"], "not_found");

    let written = call(
        &client,
        "terminal_write",
        json!({ "sessionId": session_id, "data": "headless-marker" }),
    )
    .await;
    assert_eq!(data(&written)["data"]["bytesWritten"], 15);

    let secret_written = call(
        &client,
        "terminal_write",
        json!({ "sessionId": session_id, "data": " password=synthetic-secret" }),
    )
    .await;
    assert_eq!(data(&secret_written)["data"]["bytesWritten"], 26);

    let snapshot = call(
        &client,
        "terminal_snapshot",
        json!({ "sessionId": session_id, "maxBytes": 64 }),
    )
    .await;
    assert_eq!(
        data(&snapshot)["data"]["snapshot"]["data"],
        "headless-marker password=[已脱敏]",
    );
    assert_eq!(data(&snapshot)["data"]["snapshot"]["truncated"], false);
    assert_eq!(data(&snapshot)["data"]["snapshot"]["redacted"], true);
    let snapshot_session = &data(&snapshot)["data"]["session"];
    for field in [
        "id",
        "sessionId",
        "shell",
        "cwd",
        "pid",
        "targetRef",
        "targetToken",
        "shellIntegration",
        "target",
        "owner",
        "cols",
        "rows",
        "status",
        "lifecycle",
        "connectionState",
        "headless",
    ] {
        assert!(snapshot_session.get(field).is_some(), "missing {field}");
    }
    assert_eq!(snapshot_session["sessionId"], session_id);
    assert_eq!(snapshot_session["shell"], "fake-cli");
    assert_eq!(snapshot_session["cwd"], "mcp-test-cwd");
    assert_eq!(snapshot_session["owner"], "mcp");
    assert_eq!(snapshot_session["target"]["type"], "local");
    assert_eq!(snapshot_session["target"]["shell"], "fake-cli");
    assert_eq!(snapshot_session["target"]["cwd"], "mcp-test-cwd");
    assert_eq!(snapshot_session["cols"], 100);
    assert_eq!(snapshot_session["rows"], 35);
    assert_eq!(snapshot_session["status"], "running");
    assert_eq!(snapshot_session["lifecycle"], "running");
    assert_eq!(snapshot_session["connectionState"], "connected");
    assert_eq!(snapshot_session["headless"], true);
    assert_eq!(snapshot_session["shellIntegration"]["status"], "disabled");
    assert!(!data(&snapshot).to_string().contains("synthetic-secret"));

    let unicode_written = call(
        &client,
        "terminal_write",
        json!({ "sessionId": session_id, "data": "你好\n" }),
    )
    .await;
    let unicode_data = data(&unicode_written);
    assert_eq!(unicode_data["data"]["bytesWritten"], 7);
    assert_eq!(
        unicode_data["data"].as_object().map(serde_json::Map::len),
        Some(1),
        "terminal_write keeps its existing result shape"
    );
    {
        let sessions = sessions.sessions.lock().await;
        let session_id = SessionId::parse(&session_id).expect("session id parses");
        let raw_output = &sessions
            .get(&session_id)
            .expect("the acknowledged target session remains registered")
            .output;
        assert!(
            raw_output.ends_with("你好\n"),
            "the acknowledged UTF-8 bytes reach the same target session"
        );
    }
    let updated_snapshot = call(
        &client,
        "terminal_snapshot",
        json!({ "sessionId": session_id, "maxBytes": 128 }),
    )
    .await;
    assert_eq!(
        data(&updated_snapshot)["data"]["snapshot"]["data"],
        "headless-marker password=[已脱敏]\n",
        "snapshot redaction covers a Unicode suffix adjacent to a secret value"
    );
    assert!(
        !data(&updated_snapshot)
            .to_string()
            .contains("synthetic-secret")
    );

    let closed = call(
        &client,
        "terminal_close",
        json!({ "sessionId": session_id }),
    )
    .await;
    assert_eq!(data(&closed)["data"]["closed"], true);
    assert!(sessions.sessions.lock().await.is_empty());

    // Only an online RMCP client can be synchronously cleaned up; the 100 Continue barrier ensures
    // the listener still has a real unfinished request at this point.
    let incomplete_request = open_incomplete_mcp_request(server.endpoint()).await;
    let expired_shutdown = server
        .shutdown_until(Instant::now() - Duration::from_millis(1))
        .await;
    // Release the controlled body before asserting and retry the original owner, so a failing case
    // leaves no test connection and does not skip normal resource reclamation.
    drop(incomplete_request);
    // RMCP client remains live here; retry must join its internal service guard before succeeding.
    tokio::time::timeout(
        Duration::from_secs(7),
        server.shutdown_until(Instant::now() + Duration::from_secs(6)),
    )
    .await
    .expect("MCP shutdown is bounded with a connected client")
    .expect("MCP shutdown completes");
    let address = server
        .endpoint()
        .trim_start_matches("http://")
        .split('/')
        .next()
        .expect("loopback address exists")
        .parse::<SocketAddr>()
        .expect("loopback address parses");
    assert!(TcpStream::connect(address).await.is_err());
    let _ = client.cancel().await;
    assert!(
        expired_shutdown.is_err(),
        "an admitted incomplete HTTP body must keep graceful shutdown pending past its deadline"
    );
}

/// Verify Agent-scoped tools use only the session identity, and internal recovery capability does
/// not extend the MCP interface.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_scoped_resize_and_close_require_matching_scope_id_without_target_acl() {
    let sessions = Arc::new(FakeSessionService::default());
    let agent_id = AgentSessionId::new();
    let agent_cli = sessions
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("fake-agent-cli"),
                args: Vec::new(),
                working_directory: Some("agent-workspace".into()),
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Agent {
                agent_session_id: agent_id.clone(),
            },
            size: TerminalSize::default(),
            initial_palette: None,
        })
        .await
        .expect("Agent CLI session is registered");
    let agent_record = AgentSession::new(
        agent_id.clone(),
        AgentProvider::Codex,
        None,
        "Scope test Agent".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "C:\\agent-workspace".to_owned(),
        "C:\\agent-workspace\\sessions\\scope-test".to_owned(),
        AgentSessionLaunch {
            command_label: "codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "C:\\agent-workspace\\sessions\\scope-test".to_owned(),
        },
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("fixture Agent record is valid");
    let agents = Arc::new(agent_service::FixedAgentService::new(AgentSessionView {
        session: agent_record,
        terminal: Some(agent_cli),
        resume_recovery: None,
        resume_capability: AgentResumeCapability::MetadataUnavailable,
    }));
    let target_session = sessions
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("fake-ui-shell"),
                args: Vec::new(),
                working_directory: Some("workspace-cwd".into()),
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id: PaneId::new(),
            },
            size: TerminalSize::default(),
            initial_palette: None,
        })
        .await
        .expect("explicit UI session is registered");
    let target_id = target_session.session_id.to_string();

    let mut server = McpServer::start(
        &Handle::current(),
        McpServices::new(sessions.clone()).with_agents(agents),
        McpServerConfig::new("127.0.0.1:0".parse::<SocketAddr>().expect("valid loopback"))
            .expect("loopback is accepted"),
    )
    .await
    .expect("MCP server starts");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(server.agent_endpoint(&agent_id)),
    );
    let client = ClientConfig::default()
        .serve(transport)
        .await
        .expect("Agent-scoped MCP client connects");
    let mismatched_agent_id = AgentSessionId::new();

    let listed = client
        .peer()
        .list_tools(None)
        .await
        .expect("scoped discovery succeeds");
    assert_eq!(listed.tools.len(), 23);
    assert!(
        listed
            .tools
            .iter()
            .any(|tool| tool.name == "kerminal_agent_target_context")
    );
    let overview = call(&client, "kerminal_help", json!({})).await;
    assert_eq!(data(&overview)["data"]["toolCounts"]["exposed"], 23);

    let rejected_resize = call(
        &client,
        "terminal_resize",
        json!({
            "sessionId": target_id,
            "agentSessionId": mismatched_agent_id,
            "cols": 132,
            "rows": 42
        }),
    )
    .await;
    assert_eq!(data(&rejected_resize)["errorKind"], "conflict");
    {
        let stored = sessions.sessions.lock().await;
        let target = stored
            .get(&target_session.session_id)
            .expect("a scope mismatch must leave the target session alive");
        assert_eq!(target.info.size.columns(), 80);
        assert_eq!(target.info.size.rows(), 24);
    }

    let accepted_resize = call(
        &client,
        "terminal_resize",
        json!({
            "sessionId": target_id,
            "agentSessionId": agent_id,
            "cols": 132,
            "rows": 42
        }),
    )
    .await;
    assert_eq!(data(&accepted_resize)["data"]["cols"], 132);
    assert_eq!(data(&accepted_resize)["data"]["rows"], 42);

    let rejected_close = call(
        &client,
        "terminal_close",
        json!({
            "sessionId": target_id,
            "agentSessionId": mismatched_agent_id
        }),
    )
    .await;
    assert_eq!(data(&rejected_close)["errorKind"], "conflict");
    assert!(
        sessions
            .sessions
            .lock()
            .await
            .contains_key(&target_session.session_id)
    );

    let accepted_close = call(&client, "terminal_close", json!({ "sessionId": target_id })).await;
    assert_eq!(data(&accepted_close)["data"]["closed"], true);
    assert!(
        !sessions
            .sessions
            .lock()
            .await
            .contains_key(&target_session.session_id)
    );

    let _ = client.cancel().await;
    server.shutdown().await.expect("MCP server shuts down");
}

/// Call the real RMCP client API with structured arguments, avoiding hand-built JSON-RPC envelopes
/// in tests.
async fn call(
    client: &RunningService<RoleClient, InitializeRequestParams>,
    name: &'static str,
    args: Value,
) -> rmcp::model::CallToolResult {
    let arguments: Map<String, Value> =
        serde_json::from_value(args).expect("tool arguments are an object");
    client
        .peer()
        .call_tool(CallToolRequestParams::new(name).with_arguments(arguments))
        .await
        .expect("tool request reaches the server")
}

/// Keep the compatible area and target boundaries, while ensuring the default tool layout is not
/// misreported as non-adjustable by the navigation guide.
///
/// @author kongweiguang
fn assert_app_guide_layout_contract(guide: &Value) {
    assert_eq!(guide["schemaVersion"], 1);
    let areas = guide["areas"]
        .as_array()
        .expect("app guide areas are an array");
    assert_eq!(areas.len(), 5);
    let actual_ids = areas
        .iter()
        .map(|area| area["id"].as_str().expect("area id is a string"))
        .collect::<Vec<_>>();
    assert_eq!(
        actual_ids,
        vec![
            "hosts",
            "terminal-workspace",
            "agent-and-tools",
            "bottom-tools",
            "configuration-workspace"
        ],
        "area identifiers and order remain stable"
    );

    for (id, expected_location) in [
        ("hosts", "left"),
        ("terminal-workspace", "center"),
        ("agent-and-tools", "right"),
        ("bottom-tools", "right"),
        ("configuration-workspace", "workspace"),
    ] {
        let area = areas
            .iter()
            .find(|area| area["id"] == id)
            .expect("expected workbench area is present");
        assert!(area.as_object().is_some());
        assert_eq!(area["location"], expected_location);
        assert!(
            area["purpose"]
                .as_str()
                .is_some_and(|purpose| !purpose.trim().is_empty()),
            "area purpose is present for {id}"
        );
        assert!(
            area["toolFamilies"].as_array().is_some(),
            "area toolFamilies is an array for {id}"
        );
    }

    let has_family = |area_id: &str, family: &str| {
        areas
            .iter()
            .find(|area| area["id"] == area_id)
            .and_then(|area| area["toolFamilies"].as_array())
            .is_some_and(|families| families.iter().any(|value| value == family))
    };
    for (area_id, family) in [
        ("hosts", "ssh"),
        ("terminal-workspace", "terminal"),
        ("agent-and-tools", "agent-session"),
        ("agent-and-tools", "sftp"),
        ("agent-and-tools", "ssh"),
        ("bottom-tools", "history"),
        ("configuration-workspace", "config"),
    ] {
        assert!(has_family(area_id, family), "{area_id} includes {family}");
    }

    let area_purpose = |area_id: &str| {
        areas
            .iter()
            .find(|area| area["id"] == area_id)
            .and_then(|area| area["purpose"].as_str())
            .expect("expected area purpose is present")
    };
    let tools_purpose = area_purpose("agent-and-tools");
    assert!(!tools_purpose.contains("Context"));
    assert!(!tools_purpose.contains("更多工作区"));
    let container_panel = &guide["containerPanel"];
    assert_eq!(container_panel["uiToolId"], "containers");
    assert_eq!(container_panel["location"], "right");
    assert_eq!(container_panel["fixedPosition"], false);
    for action in ["右键菜单", "顺序", "显示状态", "内容打开位置"] {
        assert!(
            container_panel["customization"]
                .as_str()
                .unwrap()
                .contains(action)
        );
    }
    assert_eq!(container_panel["defaultAfter"], "sftp");
    assert_eq!(
        container_panel["binding"],
        "当前活动 SSH pane 或文件 Tab 的已核实宿主"
    );
    assert!(
        container_panel["hostMode"]
            .as_str()
            .unwrap()
            .contains("SSH pane 管理对应宿主")
    );
    let container_mode = container_panel["containerMode"].as_str().unwrap();
    for host_binding in ["创建时的 SSH 宿主", "文件 Tab 保留真实宿主身份"] {
        assert!(container_mode.contains(host_binding));
    }
    let unavailable = container_panel["unavailable"].as_str().unwrap();
    for reason in ["无有效目标", "身份不一致", "本机", "Telnet", "串口"] {
        assert!(unavailable.contains(reason));
    }
    assert!(unavailable.contains("不回退到左栏选中的主机"));
    let history_purpose = area_purpose("bottom-tools");
    assert!(history_purpose.contains("右栏底部图标"));
    assert!(history_purpose.contains("兼容保留"));
    assert!(history_purpose.contains("不表示终端底部工具区"));
    assert_eq!(
        guide["sessionWorkspace"]["refreshTools"],
        json!(["terminal_list", "terminal_snapshot"])
    );
    let context_files = guide["sessionWorkspace"]["readFirst"]
        .as_array()
        .expect("Agent context files remain discoverable");
    for file in [
        "context/mcp-endpoint.json",
        "context/target-binding.json",
        "context/terminal-snapshot.json",
    ] {
        assert!(context_files.iter().any(|value| value == file));
    }
}

/// The fixed core catalog's published order, Schema, and safety annotations must exactly match
/// the authoritative `tool_catalog.json` definition.
///
/// @author kongweiguang
fn assert_catalog_contract(actual: &[Tool]) {
    let current: Value = serde_json::from_str(include_str!("../resources/tool_catalog.json"))
        .expect("current MCP catalog is valid JSON");
    let expected = current["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["agentScoped"] != true)
        .collect::<Vec<_>>();
    let names = actual
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(actual.len(), 22);
    assert_eq!(
        names,
        expected
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>()
    );
    for (tool, expected) in actual.iter().zip(expected) {
        assert_eq!(
            serde_json::to_value(&tool.input_schema).unwrap(),
            expected["inputSchema"]
        );
        assert_eq!(
            serde_json::to_value(&tool.annotations).unwrap(),
            expected["annotations"]
        );
    }
}

/// Read the legacy-compatible envelope from the RMCP structured response, clearly separating
/// execution errors from HTTP errors.
fn data(result: &rmcp::model::CallToolResult) -> Value {
    result
        .structured_content
        .clone()
        .expect("Kerminal returns structured content")
}

#[async_trait]
impl SessionService for FakeSessionService {
    /// Create an MCP-owned session in the test registry; does not construct a UI owner or real
    /// child process.
    async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo> {
        let info = SessionInfo {
            session_id: SessionId::new(),
            target: request.target,
            owner: request.owner,
            size: request.size,
            lifecycle: SessionLifecycle::Running,
            exit_status: None,
        };
        self.sessions.lock().await.insert(
            info.session_id.clone(),
            FakeSession {
                info: info.clone(),
                output: String::new(),
            },
        );
        Ok(info)
    }

    /// Reject already-cancelled requests first, then reuse the same fake creation path to verify
    /// supervisor wiring.
    async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test session create cancelled"));
        }
        self.create(request).await
    }

    /// List only the fake registry contents, used to confirm resources are released after close.
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(self
            .sessions
            .lock()
            .await
            .values()
            .map(|session| session.info.clone())
            .collect())
    }

    /// The fake transport does not fabricate local child process PID or OSC 133 state, keeping the
    /// metadata contract consistent with test facts.
    async fn runtime_metadata(&self, session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        use kerminal_domain::connections::RemoteShellDialect;
        self.sessions
            .lock()
            .await
            .contains_key(&session_id)
            .then_some(SessionRuntimeMetadata {
                process_id: None,
                shell_dialect: RemoteShellDialect::Unknown,
                shell_integration_enabled: false,
                shell_integration_observed: false,
                prompt_ready: false,
            })
            .ok_or_else(|| AppError::not_found("session not found"))
    }

    /// Write input to the specified session's fake output buffer; an invalid ID never falls back to
    /// another session.
    async fn write(&self, session_id: SessionId, bytes: Vec<u8>) -> AppResult<()> {
        let mut sessions = self.sessions.lock().await;
        let session = sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::not_found("session not found"))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| AppError::invalid("terminal input is not UTF-8"))?;
        session.output.push_str(&text);
        Ok(())
    }

    /// This test does not simulate the GPUI keyboard encoding path.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal input event"))
    }

    /// The MCP lifecycle fake does not implement UI owner admission and must reject rather than
    /// degrade into an unbound write.
    ///
    /// @author kongweiguang
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<kerminal_application::sessions::TerminalCommandContext> {
        Err(AppError::unsupported(
            "test fake does not implement visible UI command-line submission",
        ))
    }

    /// Update only the specified fake session's grid size.
    async fn resize(&self, session_id: SessionId, size: TerminalSize) -> AppResult<()> {
        let mut sessions = self.sessions.lock().await;
        let session = sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::not_found("session not found"))?;
        session.info.size = size;
        Ok(())
    }

    /// The fake does not render colors but implements the required palette port to keep contract
    /// coverage over the real SessionService.
    async fn set_palette(&self, session_id: SessionId, _palette: TerminalPalette) -> AppResult<()> {
        self.sessions
            .lock()
            .await
            .contains_key(&session_id)
            .then_some(())
            .ok_or_else(|| AppError::not_found("session not found"))
    }

    /// The test fake does not clip the terminal buffer; it only checks the explicit session still
    /// exists and echoes the requested value.
    async fn set_scrollback_limit(&self, session_id: SessionId, lines: usize) -> AppResult<usize> {
        self.sessions
            .lock()
            .await
            .contains_key(&session_id)
            .then_some(lines)
            .ok_or_else(|| AppError::not_found("session not found"))
    }

    /// This test focuses on the MCP plain-text path and does not generate GPUI render snapshots.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("test render snapshot"))
    }

    /// Return a plain-text result within a bounded window to verify MCP uses an explicit byte budget.
    async fn plaintext_snapshot(
        &self,
        session_id: SessionId,
        request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        let sessions = self.sessions.lock().await;
        let session = sessions
            .get(&session_id)
            .ok_or_else(|| AppError::not_found("session not found"))?;
        let mut text = session.output.clone();
        let budget = request.max_bytes.unwrap_or(usize::MAX);
        if text.len() > budget {
            let mut start = text.len() - budget;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text = text[start..].to_owned();
        }
        let first_line = session.output.len().saturating_sub(text.len()) as i64;
        Ok(PlainTextSnapshot {
            session_id,
            line_count: text.lines().count(),
            first_line,
            total_scrollback_lines: session.output.lines().count(),
            truncated: text.len() < session.output.len(),
            text,
        })
    }

    /// The test fake maintains no scroll viewport state.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("test scroll"))
    }

    /// The MCP fake keeps the background scroll contract and does not pretend to be a visible
    /// UI/Agent owner binding.
    ///
    /// @author kongweiguang
    async fn scroll_ui(
        &self,
        _binding: kerminal_application::sessions::UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test UI-bound scroll"))
    }

    /// The test fake maintains no grid selection.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test selection"))
    }

    /// The test fake has no terminal selection content.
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

    /// The test fake has no remote reconnectable target and respects the supervisor's cancellation
    /// signal first.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test reconnect cancelled"));
        }
        Err(AppError::unsupported("test reconnect"))
    }

    /// Close removes only the explicit ID, avoiding leftover test resources.
    async fn close(&self, session_id: SessionId) -> AppResult<()> {
        self.sessions
            .lock()
            .await
            .remove(&session_id)
            .map(|_| ())
            .ok_or_else(|| AppError::not_found("session not found"))
    }

    /// The fake close releases the specified ID immediately, matching the production absolute
    /// deadline port without dropping the wind-down future.
    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
    }

    /// This test does not share runtime sessions created by other processes.
    async fn close_all(&self) -> AppResult<()> {
        self.sessions.lock().await.clear();
        Ok(())
    }

    /// The test fake does not broadcast UI updates.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        let (_sender, receiver) = watch::channel(SessionChange {
            revision: 0,
            kind: kerminal_application::sessions::SessionChangeKind::Output,
        });
        Ok(SessionSubscription::from_receiver(receiver))
    }

    /// This MCP HTTP fake does not implement interactive commands and only explicitly reports the
    /// capability boundary to satisfy the full application port.
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test shell command cancelled"));
        }
        Err(AppError::unsupported("test shell command"))
    }
}

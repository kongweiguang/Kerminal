//! Unit tests for external plugin MCP tool name parsing, payload conversion, and dispatch
//! boundaries.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    external_contributions::PreparedPlugin,
    plugin_ports::{
        PluginHostApi, PluginHostError, PluginHostRouter, PluginProcessMessage, PluginProcessPort,
        PluginViewIdentity,
    },
    plugin_runtime::{PluginRuntimeDescriptor, PluginRuntimeService},
    plugins::{PluginDescriptor, PluginId as RegistryPluginId, PluginRegistryBuilder},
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
use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, error_code, parse_manifest};
use rmcp::model::ContentBlock;
use serde_json::{Map, Value, json};
use tokio::{runtime::Handle, sync::broadcast};
use tokio_util::sync::CancellationToken;

use super::{
    convert_plugin_mcp_result, dispatch, format_plugin_tool_name, is_known_plugin_tool,
    parse_plugin_tool_name,
};
use crate::McpServices;

#[derive(Default)]
struct DummySessionService;

#[async_trait]
impl SessionService for DummySessionService {
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("unit test"))
    }
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("unit test"))
    }
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("unit test"))
    }
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("unit test"))
    }
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("unit test"))
    }
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("unit test"))
    }
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("unit test"))
    }
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("unit test"))
    }
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("unit test"))
    }
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("unit test"))
    }
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        Err(AppError::unsupported("unit test"))
    }
}

struct RecordingProcess {
    calls: Arc<Mutex<Vec<String>>>,
    events: broadcast::Sender<PluginProcessMessage>,
}

impl RecordingProcess {
    fn new(calls: Arc<Mutex<Vec<String>>>) -> Self {
        let (events, _) = broadcast::channel(16);
        Self { calls, events }
    }
}

#[async_trait]
impl PluginProcessPort for RecordingProcess {
    fn register_host_router(
        &self,
        _router: std::sync::Weak<dyn PluginHostRouter>,
    ) -> AppResult<()> {
        Ok(())
    }
    fn state(&self, _plugin: &PluginId) -> AppResult<PluginRuntimeState> {
        Ok(PluginRuntimeState::Ready { generation: 1 })
    }
    async fn activate(&self, _plugin: &PluginId, _deadline: std::time::Instant) -> AppResult<u64> {
        Ok(1)
    }
    async fn call(
        &self,
        _plugin: &PluginId,
        _generation: u64,
        method: &str,
        _params: Value,
        _deadline: std::time::Instant,
        _cancellation: CancellationToken,
    ) -> AppResult<Value> {
        self.calls.lock().unwrap().push(method.to_owned());
        Ok(json!({ "ok": true }))
    }
    async fn notify(
        &self,
        _plugin: &PluginId,
        _generation: u64,
        _method: &str,
        _params: Value,
        _deadline: std::time::Instant,
    ) -> AppResult<()> {
        Ok(())
    }
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        self.events.subscribe()
    }
    async fn shutdown_until(&self, _deadline: std::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

struct StubHostApi;

#[async_trait]
impl PluginHostApi for StubHostApi {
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

fn sample_prepared(id: &str, tool_name: &str) -> Arc<PreparedPlugin> {
    let manifest_bytes = serde_json::to_vec(&json!({
        "schema": 1,
        "id": id,
        "publisher": "acme",
        "name": { "en": "Acme" },
        "description": { "en": "Acme plugin" },
        "version": "1.0.0",
        "api": "^1.0.0",
        "runtime": {
            "kind": "oneshot",
            "main": {
                "windows-x86_64": "bin/tool.exe",
                "linux-x86_64": "bin/tool",
                "macos-aarch64": "bin/tool"
            }
        },
        "contributes": {
            "mcp_tools": [
                {
                    "name": tool_name,
                    "description": "Inspect item",
                    "input_schema": {
                        "type": "object",
                        "properties": {
                            "target": { "type": "string" }
                        },
                        "required": ["target"],
                        "additionalProperties": false
                    }
                }
            ]
        }
    }))
    .expect("serialize manifest");
    let manifest =
        parse_manifest(&manifest_bytes, ManifestPolicy::ThirdParty).expect("valid manifest");
    Arc::new(PreparedPlugin {
        id: PluginId::parse(id).expect("valid plugin id"),
        version: PluginVersion::parse("1.0.0").expect("valid version"),
        directory: PathBuf::from("plugin-dir"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    })
}

/// Verify `plugin_<publisher>_<name>_<tool>` naming and parsing supports local tool names with
/// multiple underscores, and rejects dots, invalid prefixes, or empty tool names.
///
/// @author kongweiguang
#[test]
fn plugin_tool_name_roundtrip_and_validation() {
    let plugin = PluginId::parse("acme.git-tools").unwrap();
    let formatted = format_plugin_tool_name(&plugin, "repo_status");
    assert_eq!(formatted, "plugin_acme_git-tools_repo_status");
    assert!(kerminal_plugin_protocol::is_valid_mcp_tool_name(&formatted));

    let (parsed_id, parsed_tool) = parse_plugin_tool_name(&formatted).unwrap();
    assert_eq!(parsed_id, plugin);
    assert_eq!(parsed_tool, "repo_status");

    assert!(parse_plugin_tool_name("terminal_create").is_none());
    assert!(parse_plugin_tool_name("plugin_acme_only-id").is_none());
    assert!(parse_plugin_tool_name("plugin_acme_valid_").is_none());
    assert!(parse_plugin_tool_name("plugin_BadUpper_tool_run").is_none());
    assert!(parse_plugin_tool_name("plugin.acme.git-tools.repo.status").is_none());
    assert!(parse_plugin_tool_name("plugin_acme_git-tools_repo.status").is_none());

    // Overlong plugin tool names (> 64 chars) must also be strictly rejected, preventing host
    // function-name validation from blocking them.
    let too_long = format!("plugin_acme_git-tools_{}", "a".repeat(50));
    assert!(too_long.len() > 64);
    assert!(!kerminal_plugin_protocol::is_valid_mcp_tool_name(&too_long));
    assert!(parse_plugin_tool_name(&too_long).is_none());
}

/// Verify `convert_plugin_mcp_result` is compatible with both the `McpCallResult` structure and
/// plain JSON object responses.
///
/// @author kongweiguang
#[test]
fn convert_plugin_mcp_result_handles_protocol_and_plain_json() {
    let plain = convert_plugin_mcp_result(json!({ "branch": "main", "dirty": false }));
    assert_ne!(plain.is_error, Some(true));
    assert_eq!(
        plain.structured_content,
        Some(json!({ "branch": "main", "dirty": false }))
    );

    let structured_ok = convert_plugin_mcp_result(json!({
        "content": [{ "type": "text", "text": "done" }],
        "structured_content": { "count": 3 },
        "is_error": false
    }));
    assert_eq!(structured_ok.is_error, Some(false));
    assert_eq!(
        structured_ok.structured_content,
        Some(json!({ "count": 3 }))
    );
    assert!(matches!(
        structured_ok.content.first(),
        Some(ContentBlock::Text(text)) if text.text == "done"
    ));

    let error_result = convert_plugin_mcp_result(json!({
        "content": "boom",
        "is_error": true
    }));
    assert_eq!(error_result.is_error, Some(true));
    assert!(matches!(
        error_result.content.first(),
        Some(ContentBlock::Text(text)) if text.text == "boom"
    ));
}

/// Verify a cancelled token, disabled plugin gating, and argument schema errors are all
/// intercepted before starting a process.
///
/// @author kongweiguang
#[tokio::test]
async fn dispatch_blocks_cancelled_disabled_and_invalid_arguments_before_process() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let process = Arc::new(RecordingProcess::new(Arc::clone(&calls)));
    let runtime = PluginRuntimeService::new(
        vec![PluginRuntimeDescriptor::from_prepared(sample_prepared(
            "acme.git-tools",
            "git_status",
        ))],
        process,
        Arc::new(StubHostApi),
        ApplicationTaskExecutor::new(Handle::current()),
    )
    .expect("runtime builds");

    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().unwrap();
    builder.register_provider(PluginDescriptor::new(
        RegistryPluginId::new("acme.git-tools").unwrap(),
        "Acme",
        false,
    ));
    let disabled_registry = Arc::new(builder.freeze().unwrap());

    let services = McpServices::new(Arc::new(DummySessionService))
        .with_plugins(disabled_registry)
        .with_plugin_runtime(Arc::clone(&runtime));
    assert!(!is_known_plugin_tool(
        "plugin_acme_git-tools_git_status",
        &services
    ));

    let disabled_result = dispatch(
        "plugin_acme_git-tools_git_status",
        &services,
        Map::from_iter([("target".into(), json!("HEAD"))]),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(disabled_result.is_error, Some(true));
    assert_eq!(
        disabled_result
            .structured_content
            .as_ref()
            .and_then(|v| v["errorKind"].as_str()),
        Some("not_found")
    );

    let mut enabled_builder = PluginRegistryBuilder::new();
    enabled_builder.register_builtins().unwrap();
    enabled_builder.register_provider(PluginDescriptor::new(
        RegistryPluginId::new("acme.git-tools").unwrap(),
        "Acme",
        true,
    ));
    let enabled_services = McpServices::new(Arc::new(DummySessionService))
        .with_plugins(Arc::new(enabled_builder.freeze().unwrap()))
        .with_plugin_runtime(runtime);

    let invalid_result = dispatch(
        "plugin_acme_git-tools_git_status",
        &enabled_services,
        Map::new(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(invalid_result.is_error, Some(true));
    assert_eq!(
        invalid_result
            .structured_content
            .as_ref()
            .and_then(|v| v["errorKind"].as_str()),
        Some("invalid")
    );

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancelled_result = dispatch(
        "plugin_acme_git-tools_git_status",
        &enabled_services,
        Map::from_iter([("target".into(), json!("HEAD"))]),
        cancelled,
    )
    .await;
    assert_eq!(cancelled_result.is_error, Some(true));
    assert_eq!(
        cancelled_result
            .structured_content
            .as_ref()
            .and_then(|v| v["errorKind"].as_str()),
        Some("cancelled")
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "禁用、非法参数或已取消调用不应触发插件进程"
    );
}

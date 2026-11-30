//! 覆盖无窗口 `HeadlessCoreComposition` 插件运行时装配、无头 UI 降级与关闭回收。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use kerminal_application::{
    external_contributions::PreparedPlugin, plugin_host_api::PluginUiPort,
    plugin_ports::PluginViewIdentity, plugins::HOST_API_VERSION,
};
use kerminal_domain::plugins::{PluginId, PluginVersion};
use kerminal_infrastructure::storage::StorageCoordinator;
use kerminal_mcp::{McpServer, McpServerConfig};
use kerminal_plugin_protocol::{
    DEFAULT_ONESHOT_TIMEOUT_MS, ManifestPolicy, Platform, ValidatedPackage, error_code,
    parse_manifest,
};
use rmcp::{
    ServiceExt,
    model::ClientConfig,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::json;
use tempfile::TempDir;
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{HeadlessCoreComposition, HeadlessPluginUiPort, build_headless_process_specs};

fn prepared_plugin(id: &str, runtime: serde_json::Value) -> Arc<PreparedPlugin> {
    prepared_plugin_in(PathBuf::from("plugin-pkg"), id, runtime)
}

/// 构造指定目录的已准备外部插件；集成组合测试需传入绝对包目录以匹配生产 `PluginStore` 契约。
///
/// @author kongweiguang
fn prepared_plugin_in(
    directory: PathBuf,
    id: &str,
    runtime: serde_json::Value,
) -> Arc<PreparedPlugin> {
    let bytes = serde_json::to_vec(&json!({
        "schema": 1,
        "id": id,
        "publisher": "acme",
        "name": { "en": id },
        "description": { "en": "Headless test plugin" },
        "version": "1.0.0",
        "api": "^1.0.0",
        "runtime": runtime,
        "contributes": {
            "mcp_tools": [
                {
                    "name": "ping",
                    "description": "Ping headless plugin",
                    "input_schema": {
                        "type": "object",
                        "properties": {}
                    }
                }
            ]
        }
    }))
    .expect("serialize manifest");
    let manifest = parse_manifest(&bytes, ManifestPolicy::ThirdParty).expect("valid manifest");
    Arc::new(PreparedPlugin {
        id: PluginId::parse(id).expect("valid id"),
        version: PluginVersion::parse("1.0.0").expect("valid version"),
        directory,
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

/// 验证无头 UI 端口对窗口交互请求立即返回受控不可用或取消错误，绝不阻塞插件进程。
///
/// @author kongweiguang
#[tokio::test]
async fn headless_plugin_ui_port_rejects_modal_calls_without_blocking() {
    let port = HeadlessPluginUiPort;
    let plugin = PluginId::parse("acme.headless").unwrap();
    let identity = PluginViewIdentity {
        plugin: plugin.clone(),
        view: "main".into(),
        instance: "inst-1".into(),
        generation: 1,
    };

    let err = port
        .invoke(
            &plugin,
            Some(&identity),
            "ui.confirm",
            json!({ "title": "Confirm" }),
            CancellationToken::new(),
        )
        .await
        .expect_err("headless mode must reject modal UI request");
    assert_eq!(err.code, error_code::METHOD_NOT_FOUND);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_err = port
        .invoke(&plugin, None, "ui.notify", json!({}), cancelled)
        .await
        .expect_err("cancelled request returns CANCELLED");
    assert_eq!(cancel_err.code, error_code::CANCELLED);
}

/// 验证无头进程规格构造按 Sidecar / Oneshot / None 分类并保留 Oneshot 超时与默认超时。
///
/// @author kongweiguang
#[test]
fn headless_process_specs_distinguish_sidecar_and_oneshot() {
    if Platform::current().is_none() {
        return;
    }
    let plugins = vec![
        prepared_plugin(
            "acme.oneshot-custom",
            json!({
                "kind": "oneshot",
                "timeout_ms": 12_500,
                "main": {
                    "windows-x86_64": "bin/one.exe",
                    "windows-aarch64": "bin/one.exe",
                    "linux-x86_64": "bin/one",
                    "linux-aarch64": "bin/one",
                    "macos-x86_64": "bin/one",
                    "macos-aarch64": "bin/one"
                }
            }),
        ),
        prepared_plugin(
            "acme.oneshot-default",
            json!({
                "kind": "oneshot",
                "main": {
                    "windows-x86_64": "bin/two.exe",
                    "windows-aarch64": "bin/two.exe",
                    "linux-x86_64": "bin/two",
                    "linux-aarch64": "bin/two",
                    "macos-x86_64": "bin/two",
                    "macos-aarch64": "bin/two"
                }
            }),
        ),
        prepared_plugin(
            "acme.sidecar",
            json!({
                "kind": "sidecar",
                "main": {
                    "windows-x86_64": "bin/side.exe",
                    "windows-aarch64": "bin/side.exe",
                    "linux-x86_64": "bin/side",
                    "linux-aarch64": "bin/side",
                    "macos-x86_64": "bin/side",
                    "macos-aarch64": "bin/side"
                }
            }),
        ),
        prepared_plugin("acme.declarative", json!({ "kind": "none" })),
    ];
    let root = PathBuf::from("headless-root");
    let (sidecars, oneshots) =
        build_headless_process_specs(&plugins, &root, "zh-CN", "dark").expect("specs build");
    assert_eq!(sidecars.len(), 1);
    assert_eq!(sidecars[0].id.as_str(), "acme.sidecar");
    assert_eq!(sidecars[0].host_api, HOST_API_VERSION);
    assert_eq!(sidecars[0].locale, "zh-CN");

    assert_eq!(oneshots.len(), 2);
    assert_eq!(oneshots[0].timeout, Some(Duration::from_millis(12_500)));
    assert_eq!(
        oneshots[1].timeout,
        Some(Duration::from_millis(DEFAULT_ONESHOT_TIMEOUT_MS))
    );
}

/// 验证 `HeadlessCoreComposition::build_with_plugins` 可在无 GPUI 下装配外部插件并正常退出回收。
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_core_composition_builds_with_plugins_and_shuts_down() {
    if Platform::current().is_none() {
        return;
    }
    let temp = TempDir::new().expect("create temp root");
    let plugin = prepared_plugin_in(
        temp.path().join("plugin-pkg"),
        "acme.headless-one",
        json!({
            "kind": "oneshot",
            "main": {
                "windows-x86_64": "bin/tool.exe",
                "windows-aarch64": "bin/tool.exe",
                "linux-x86_64": "bin/tool",
                "linux-aarch64": "bin/tool",
                "macos-x86_64": "bin/tool",
                "macos-aarch64": "bin/tool"
            }
        }),
    );
    let enabled = vec![Arc::clone(&plugin)];
    let (plugins_registry, host_types) =
        crate::plugin_catalogs::catalogs_for_plugins(&enabled, &enabled, "en")
            .expect("plugin catalogs build");
    let storage = StorageCoordinator::new(temp.path());

    let mut composition = HeadlessCoreComposition::build_with_plugins(
        Handle::current(),
        plugins_registry,
        host_types,
        enabled,
        "en".to_owned(),
        storage,
    )
    .await
    .expect("HeadlessCoreComposition builds with external plugin");

    let services = composition.mcp_services();
    assert!(
        services.validate_headless().is_ok(),
        "headless MCP dependencies remain valid"
    );

    let mut server = McpServer::start(
        &Handle::current(),
        services,
        McpServerConfig::new("127.0.0.1:0".parse::<SocketAddr>().expect("loopback"))
            .expect("valid loopback config"),
    )
    .await
    .expect("MCP server starts over headless composition");
    let client = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(server.endpoint()),
        ))
        .await
        .expect("MCP client connects");
    let tools = client
        .peer()
        .list_tools(None)
        .await
        .expect("list_tools succeeds")
        .tools;
    assert!(
        tools
            .iter()
            .any(|t| t.name == "plugin.acme.headless-one.ping"),
        "headless composition must expose enabled plugin contributes.mcp_tools"
    );
    let _ = client.cancel().await;
    server.shutdown().await.expect("MCP server shuts down");

    let deadline = Instant::now() + Duration::from_secs(5);
    composition
        .shutdown_until(deadline)
        .await
        .expect("HeadlessCoreComposition shuts down cleanly");
}

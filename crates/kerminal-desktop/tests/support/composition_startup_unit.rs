//! 桌面组合根的可选能力降级与外部 MCP 有效根传递回归。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use kerminal_application::{AppError, PublicErrorCode};
use kerminal_infrastructure::storage::StorageCoordinator;
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{
    DesktopComposition, available_file_clipboard, build_rdp_platform, mcp_config_root_override,
    mcp_stdio_launch_info, normalized_absolute_path, shutdown_rdp,
};

/// 默认根不变时不增加环境变量，独立根即使没有进程环境覆盖也必须导出实际根。
///
/// @author kongweiguang
#[test]
fn mcp_root_override_follows_effective_root_without_environment_override() {
    let fixture = tempfile::tempdir().expect("isolated MCP root fixture");
    let default_root = fixture.path().join("default");
    let isolated_root = fixture.path().join("isolated-workspace");

    assert_eq!(
        mcp_config_root_override(&default_root, Some(&default_root), false),
        None,
        "default root keeps the existing compact export"
    );
    let exported = mcp_config_root_override(&isolated_root, Some(&default_root), false)
        .expect("isolated root must be exported without an environment override");
    assert_eq!(
        PathBuf::from(exported),
        normalized_absolute_path(&isolated_root).expect("absolute isolated root")
    );

    let explicit = mcp_config_root_override(&default_root, Some(&default_root), true)
        .expect("an explicit environment override remains visible to child processes");
    assert_eq!(
        PathBuf::from(explicit),
        normalized_absolute_path(&default_root).expect("absolute default root")
    );
}

/// 实际启动信息直接携带独立根，UI 的 Claude/Codex/Pi 导出器共用这一字段。
///
/// @author kongweiguang
#[test]
fn mcp_stdio_launch_info_carries_isolated_root() {
    let fixture = tempfile::tempdir().expect("isolated MCP launch fixture");
    let isolated_root = fixture.path().join("isolated-workspace");
    let launch = mcp_stdio_launch_info(&isolated_root).expect("MCP launch info");
    assert_eq!(
        launch.config_root_override.as_deref(),
        normalized_absolute_path(&isolated_root)
            .expect("absolute isolated root")
            .to_str()
    );
}

/// 可选平台构造失败不会留下需要关闭的 owner，也不应重新变成启动错误。
///
/// @author kongweiguang
#[tokio::test(flavor = "current_thread")]
async fn optional_platform_failures_have_no_shutdown_owner() {
    assert!(build_rdp_platform(None).is_none());
    assert!(build_rdp_platform(Some(PathBuf::new())).is_none());
    assert!(
        available_file_clipboard(Err(AppError::unsupported("isolated clipboard fixture")))
            .is_none()
    );
    shutdown_rdp(None, Instant::now())
        .await
        .expect("an unavailable RDP platform has no resource to reclaim");
}

/// 写入一个合法的无进程主机插件，供候选装配失败测试使用。
///
/// @author kongweiguang
fn write_host_plugin(directory: &Path) {
    std::fs::create_dir_all(directory).expect("create host plugin fixture");
    std::fs::write(
        directory.join("kerminal-plugin.json"),
        r#"{
            "schema": 1,
            "id": "acme.transaction",
            "name": {"en": "Transaction fixture"},
            "description": {"en": "Transactional installation fixture"},
            "version": "1.0.0",
            "api": "^1.0",
            "publisher": "acme",
            "runtime": {"kind": "none"},
            "contributes": {
                "host_types": [{"id": "server", "title": "Server", "schema": "schema.json"}]
            }
        }"#,
    )
    .expect("write host plugin manifest");
    std::fs::write(
        directory.join("schema.json"),
        r#"{"type":"object","properties":{"host":{"type":"string"}},"additionalProperties":false}"#,
    )
    .expect("write host plugin schema");
}

/// 为外部候选失败用例构造仅含内置能力的核心组合根。
///
/// @author kongweiguang
async fn builtin_composition(storage: StorageCoordinator) -> DesktopComposition {
    let (plugins, host_types) =
        crate::plugin_catalogs::builtin_catalogs().expect("builtin catalogs");
    DesktopComposition::build_with_plugin_catalogs_and_storage(
        Handle::current(),
        None,
        plugins,
        host_types,
        storage,
    )
    .await
    .expect("build builtin composition")
}

/// 候选 Runtime 创建后的原生装配失败不能污染内置组合根或共享主机目录。
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_external_candidate_failure_preserves_builtin_composition() {
    let fixture = tempfile::tempdir().expect("isolated external candidate fixture");
    let plugin_directory = fixture.path().join("dev-plugin");
    write_host_plugin(&plugin_directory);
    let storage = StorageCoordinator::new(fixture.path().join("config"));
    let startup = crate::plugins::startup::StartupPlugins::load_with_storage(
        storage.clone(),
        crate::plugins::arguments::PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(plugin_directory),
        },
    )
    .expect("load valid external candidate");
    let mut composition = builtin_composition(storage).await;

    // 内置目录没有此外部主机类型，原生表单阶段会在候选 Runtime 已创建后失败。
    composition
        .install_external_plugins(Arc::new(startup))
        .await
        .expect_err("mismatched host form catalog must reject the candidate");
    assert!(!composition.has_external_plugins());
    let services = composition.app_services();
    assert!(services.external_plugin_runtime.is_none());
    assert!(services.external_plugins.is_empty());
    assert!(services.extensions.is_none());
    assert!(services.plugin_ui.is_none());
    assert!(
        composition
            .configuration
            .host_types()
            .runtime_provider("acme.transaction", "acme.transaction/server")
            .expect("read host provider catalog")
            .is_none(),
        "failed candidate must not leave a shared host provider"
    );
    let sessions = services
        .sessions
        .list(Default::default())
        .await
        .expect("core terminal registry remains usable");
    assert!(sessions.is_empty());
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await
        .expect("builtin composition shuts down after candidate rollback");
}

/// Runtime 已创建但 reloader 快照不匹配时，构造内清理同样不能污染核心组合根。
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_external_constructor_failure_preserves_builtin_composition() {
    let fixture = tempfile::tempdir().expect("isolated constructor failure fixture");
    let plugin_directory = fixture.path().join("dev-plugin");
    write_host_plugin(&plugin_directory);
    let storage = StorageCoordinator::new(fixture.path().join("config"));
    let mut startup = crate::plugins::startup::StartupPlugins::load_with_storage(
        storage.clone(),
        crate::plugins::arguments::PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(plugin_directory),
        },
    )
    .expect("load valid external candidate");
    startup.options.dev_plugin = Some(fixture.path().join("missing-reload-snapshot"));
    let mut composition = builtin_composition(storage).await;

    composition
        .install_external_plugins(Arc::new(startup))
        .await
        .expect_err("missing reload snapshot must fail after runtime construction");
    assert!(!composition.has_external_plugins());
    let services = composition.app_services();
    assert!(services.external_plugin_runtime.is_none());
    assert!(services.external_plugins.is_empty());
    assert!(services.extensions.is_none());
    assert!(services.plugin_ui.is_none());
    let sessions = services
        .sessions
        .list(Default::default())
        .await
        .expect("core terminal registry remains usable");
    assert!(sessions.is_empty());
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await
        .expect("builtin composition shuts down after constructor rollback");
}

/// logs 或 logs/sessions 是普通文件时，桌面仍装配核心服务，只有录制读写明确不可用。
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_composition_survives_session_log_path_obstructions() {
    for obstruct_sessions_directory in [false, true] {
        let fixture = tempfile::tempdir().expect("isolated desktop log fixture");
        if obstruct_sessions_directory {
            std::fs::create_dir(fixture.path().join("logs")).expect("create logs directory");
            std::fs::write(fixture.path().join("logs/sessions"), b"not a directory")
                .expect("obstruct sessions directory");
        } else {
            std::fs::write(fixture.path().join("logs"), b"not a directory")
                .expect("obstruct logs directory");
        }

        let mut composition = DesktopComposition::build(Handle::current(), fixture.path())
            .await
            .expect("desktop composition must survive optional log storage failure");
        let expected_root = normalized_absolute_path(fixture.path()).expect("absolute test root");
        let launch = composition
            .app_services
            .mcp_stdio_launch
            .clone()
            .expect("MCP launch info is wired from the effective root");
        assert_eq!(
            launch.config_root_override.as_deref(),
            expected_root.to_str()
        );
        let sessions = composition
            .app_services
            .sessions
            .list(Default::default())
            .await
            .expect("core terminal registry remains usable");
        assert!(sessions.is_empty());

        let log_service = composition
            .app_services
            .session_logs
            .clone()
            .expect("recording facade remains wired");
        let error = log_service
            .list_records(CancellationToken::new())
            .await
            .expect_err("unavailable recording must not look like an empty directory");
        assert_eq!(error.public_code(), PublicErrorCode::Unsupported);

        composition
            .shutdown_until(Instant::now() + Duration::from_secs(30))
            .await
            .expect("desktop composition shuts down after local log degradation");
    }
}

/// 更新恢复目录是可选能力，普通文件同样不能把桌面送进恢复窗口。
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_composition_survives_update_recovery_path_obstruction() {
    let fixture = tempfile::tempdir().expect("isolated updater fixture");
    std::fs::create_dir(fixture.path().join("updates")).expect("create updates directory");
    std::fs::write(fixture.path().join("updates/recovery"), b"not a directory")
        .expect("obstruct updater recovery directory");

    let mut composition = DesktopComposition::build(Handle::current(), fixture.path())
        .await
        .expect("desktop composition must survive optional updater storage failure");
    assert!(
        composition.update_service().is_none(),
        "updater unavailability is explicit instead of aborting startup"
    );
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await
        .expect("desktop composition shuts down after updater degradation");
}

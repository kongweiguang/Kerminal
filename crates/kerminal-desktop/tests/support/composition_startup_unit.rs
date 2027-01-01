//! Regressions for optional capability degradation and effective external MCP root passing in the desktop composition root.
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

/// Add no env var when the default root is unchanged; a standalone root must export the actual root even without process env overrides.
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

/// Actual launch info carries the standalone root directly; UI Claude/Codex/Pi exporters share this field.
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

/// Optional platform construction failure leaves no owner to close and should not become a startup error again.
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

/// Write one valid processless host plugin for candidate assembly failure tests.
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

/// Build a core composition root with only built-in capabilities for external candidate failure cases.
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

/// Native assembly failure after candidate Runtime creation must not pollute the built-in composition root or shared host directory.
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

    // The built-in catalog has no such external host type, so the native form phase fails after the candidate Runtime was created.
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

/// Construction cleanup must likewise not pollute the core composition root when Runtime was created but the reloader snapshot mismatches.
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

/// When logs or logs/sessions are regular files, desktop still assembles core services with only recording read/write explicitly unavailable.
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

/// The update recovery directory is optional; a regular file likewise must not push desktop into the recovery window.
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

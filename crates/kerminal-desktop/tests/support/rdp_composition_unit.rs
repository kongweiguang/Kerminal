//! Regressions for desktop composition root built-in RDP service, plugin merging, and exit ownership.
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc, time::Duration};

use gpui_kit::{App, Window};
use kerminal_application::{
    AppError, AppResult,
    connections::{
        management::{HostAuthenticationMode, HostDraft},
        rdp_session::{
            RdpInputCommand, RdpSessionFactory, RdpSessionOpenRequest, RdpSessionTarget,
        },
    },
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
};
use kerminal_infrastructure::storage::StorageCoordinator;
use kerminal_ui::plugins::content::{
    ContentFactory, ContentInstance, ContentKind, ContentSavedState, ContentScope,
};
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{DesktopComposition, PluginFactories, ShutdownFailures, builtin_plugins};
use crate::plugins::{arguments::PluginStartupOptions, startup::StartupPlugins};

struct ExistingRdpFactory;

impl ContentFactory for ExistingRdpFactory {
    /// Simulate a caller-provided same-identity factory, confirming composition and external plugin install both do not replace the original instance.
    fn content_id(&self) -> &str {
        "rdpSession"
    }

    /// The fixture only represents a tab and creates no real GPUI window.
    fn supports(&self, kind: ContentKind) -> bool {
        kind == ContentKind::Tab
    }

    /// Tests only check factory registration; accidental view creation fails explicitly, avoiding fake pages.
    fn create(
        &self,
        _scope: &ContentScope,
        _state: Option<&ContentSavedState>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        Err(AppError::unsupported("测试工厂不创建视图"))
    }
}

/// Loopback targets depend on no real config, remote RDP service, or external clients.
fn target() -> RdpSessionTarget {
    RdpSessionTarget {
        host_id: HostId::new(),
        host_name: "test".into(),
        endpoint: HostEndpoint {
            host: "127.0.0.1".into(),
            port: 9,
            username: "test".into(),
        },
        password: None,
        initial_width: 640,
        initial_height: 480,
        scale_percent: 100,
        shared_folders: Vec::new(),
    }
}

/// Verify with a real config repository and credential-free drafts that services read the same host from the composition root.
fn draft(id: HostId) -> HostDraft {
    HostDraft {
        id: Some(id),
        group_id: None,
        name: "RDP composition test".into(),
        note: None,
        protocol: RemoteProtocol::Rdp,
        endpoint: HostEndpoint {
            host: "127.0.0.1".into(),
            port: 9,
            username: "test".into(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: Default::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: None,
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
    }
}

/// Requests use saved host identity; tests never persist passwords or access real hosts.
fn request(host_id: HostId) -> RdpSessionOpenRequest {
    RdpSessionOpenRequest {
        host_id,
        override_password: None,
        initial_width: 640,
        initial_height: 480,
        scale_percent: 100,
    }
}

/// Write a minimal native view package so the install path actually appends external tab factories instead of traversing an empty directory.
fn create_external_plugin(directory: &Path) {
    std::fs::create_dir_all(directory).expect("create isolated plugin directory");
    std::fs::write(
        directory.join("kerminal-plugin.json"),
        r#"{
            "schema": 1,
            "id": "acme.composition",
            "name": {"en": "Composition fixture"},
            "description": {"en": "Isolated test plugin"},
            "version": "1.0.0",
            "api": "^1.0",
            "publisher": "acme",
            "runtime": {"kind": "none"},
            "contributes": {"tabs": [{"id": "page", "title": "Fixture", "view": "page", "state_version": 1}]},
            "views": {"page": {"kind": "native", "file": "view.json"}}
        }"#,
    )
    .expect("write isolated plugin manifest");
    std::fs::write(
        directory.join("view.json"),
        r#"{"schema": 1, "data": {}, "root": {"type": "text", "text": "Fixture"}}"#,
    )
    .expect("write isolated plugin view");
}

/// Ordinary construction uses real hosts and factories; exit must close the same session created by application services.
#[tokio::test(flavor = "current_thread")]
async fn builtin_service_uses_saved_hosts_and_shuts_down_its_session() {
    let root = tempfile::tempdir().expect("isolated root");
    let mut composition = DesktopComposition::build(Handle::current(), root.path())
        .await
        .expect("build desktop");
    let services = composition.app_services();
    assert!(services.plugins.is_enabled("kerminal"));
    assert!(services.plugins.content_type_enabled("rdpSession"));
    assert!(services.rdp_clipboard.is_some(), "RDP clipboard injected");
    let sessions = services
        .rdp_sessions
        .as_ref()
        .expect("RDP service injected");
    let host_id = HostId::parse("rdp-composition").expect("valid id");
    services
        .hosts
        .as_ref()
        .expect("host service")
        .save_host(draft(host_id.clone()), None)
        .await
        .expect("save isolated host");
    let handle = sessions
        .open(request(host_id.clone()), CancellationToken::new())
        .await
        .unwrap_or_else(|error| panic!("open managed RDP session: {error:?}"));

    composition
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await
        .expect("shutdown closes embedded session");
    assert!(
        handle
            .try_send_input(RdpInputCommand::ReleaseAllModifiers)
            .is_err()
    );
    handle
        .close_until(std::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("closed session remains idempotent");
    let result = sessions
        .open(request(host_id), CancellationToken::new())
        .await;
    assert!(matches!(result, Err(AppError::Cancelled { .. })));
}

/// Built-in RDP declarations and existing factories are preserved together after real external tab append; neither may overwrite the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_rdp_and_custom_factory_survive_external_plugin_installation() {
    let root = tempfile::tempdir().expect("isolated root");
    let storage = StorageCoordinator::new(root.path().join("config"));
    let plugin_dir = root.path().join("dev-plugin");
    create_external_plugin(&plugin_dir);
    let startup = Arc::new(
        StartupPlugins::load_with_storage(
            storage.clone(),
            PluginStartupOptions {
                safe_mode: false,
                dev_plugin: Some(plugin_dir),
            },
        )
        .expect("load external fixture"),
    );
    let (plugins, hosts) = startup.catalogs("en").expect("freeze catalogs");
    assert!(plugins.is_enabled("kerminal"));
    assert!(plugins.content_type("rdpSession").is_some());
    assert!(plugins.content_type_enabled("rdpSession"));

    let original: Arc<dyn ContentFactory> = Arc::new(ExistingRdpFactory);
    builtin_plugins::validate_content_factories(&plugins, std::slice::from_ref(&original))
        .expect("builtin declaration validates");
    let mut composition = DesktopComposition::build_with_plugin_factories_and_storage(
        Handle::current(),
        None,
        plugins,
        hosts,
        PluginFactories {
            content: vec![original.clone()],
            ..Default::default()
        },
        storage,
    )
    .await
    .expect("build with existing factory");
    let before = composition.app_services();
    let sessions = before
        .rdp_sessions
        .as_ref()
        .expect("RDP service injected")
        .clone();
    composition
        .install_external_plugins(startup)
        .await
        .expect("install external plugin");
    let after = composition.app_services();
    assert!(Arc::ptr_eq(
        &sessions,
        after.rdp_sessions.as_ref().expect("service preserved")
    ));
    assert!(
        after
            .content_factories
            .iter()
            .any(|factory| Arc::ptr_eq(factory, &original))
    );
    assert!(
        after
            .content_factories
            .iter()
            .any(|factory| factory.content_id() == "acme.composition/page")
    );
    builtin_plugins::validate_content_factories(&after.plugins, &after.content_factories)
        .expect("merged factories match frozen declarations");
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await
        .expect("shutdown");
}

/// Keep the RDP actor's independent runtime unscheduled to deterministically check desktop timeout errors and original owner retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_shutdown_timeout_is_reported_and_retry_reclaims_original_owner() {
    let root = tempfile::tempdir().expect("isolated root");
    let mut composition = DesktopComposition::build(Handle::current(), root.path())
        .await
        .expect("build desktop");
    let factory = composition.rdp_embedded_factory.clone();
    let (handle_sender, handle_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = std::sync::mpsc::channel();
    let (finish_sender, finish_receiver) = tokio::sync::oneshot::channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("isolated actor runtime");
        runtime.block_on(async move {
            let handle = factory
                .open(target(), CancellationToken::new())
                .await
                .expect("open actor");
            handle_sender
                .send(handle)
                .unwrap_or_else(|_| panic!("send session handle"));
            release_receiver.recv().expect("release actor runtime");
            let _ = finish_receiver.await;
        });
    });
    let handle = handle_receiver.await.expect("receive session handle");
    let error = composition
        .shutdown_until(Instant::now() + Duration::from_secs(2))
        .await
        .expect_err("blocked actor must time out");
    let failures = match &error {
        AppError::Infrastructure {
            source: Some(source),
            ..
        } => source
            .downcast_ref::<ShutdownFailures>()
            .expect("shutdown failures retained"),
        _ => panic!("unexpected shutdown error: {error:?}"),
    };
    assert!(failures.0.iter().any(|failure| matches!(
        failure,
        AppError::Timeout {
            operation: "等待 RDP 会话资源回收"
        }
    )));
    assert!(matches!(
        composition
            .rdp_embedded_factory
            .open(target(), CancellationToken::new())
            .await,
        Err(AppError::Cancelled { .. })
    ));
    release_sender.send(()).expect("resume actor runtime");
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await
        .expect("retry closes original actor");
    handle
        .close_until(std::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("owner reclaimed");
    let _ = finish_sender.send(());
    worker.join().expect("join actor runtime");
}

/// The frozen catalog keeps the sole built-in provider and RDP content declarations; factory validation passes normally.
#[test]
fn rdp_content_declaration_validates_in_builtin_catalog() {
    let (plugins, _) = crate::plugin_catalogs::catalogs_for_plugins_inner(&[], &[], "en", false)
        .expect("freeze registry");
    let factory: Arc<dyn ContentFactory> = Arc::new(ExistingRdpFactory);
    builtin_plugins::validate_content_factories(&plugins, &[factory])
        .expect("RDP declaration exists");
    assert!(plugins.content_type_enabled("rdpSession"));
}

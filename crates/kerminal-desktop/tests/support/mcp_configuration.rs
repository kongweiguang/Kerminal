//! Verify MCP settings replacement port occupancy and CAS rollback in an isolated composition root.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::credentials::{CredentialService, CredentialVaultRepository},
    mcp_runtime::{McpRuntimeControl, McpRuntimeState, McpTokenStore},
    preferences::{
        ConfigurationRepository, PreferencesService, SettingsRepository, SettingsSnapshot,
        VersionedSettings, settings::McpBindMode,
    },
};
use kerminal_domain::preferences::{
    ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationRecoveryState,
};
use kerminal_infrastructure::configuration::ConfigurationStore;
use kerminal_mcp::{McpRuntimeController, McpServices};
use tokio::{
    net::{TcpListener, TcpStream},
    runtime::Handle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::DesktopComposition;

/// Use production repositories and inject one failure at an explicit read/write boundary, avoiding dependence on task scheduling order.
#[derive(Default)]
struct SettingsFaults {
    conflict: AtomicBool,
    cancel_after_read: Mutex<Option<CancellationToken>>,
    concurrent_port: AtomicU16,
}

struct FaultInjectingRepository {
    store: ConfigurationStore,
    faults: SettingsFaults,
}

#[async_trait]
impl SettingsRepository for FaultInjectingRepository {
    /// Cancel between load completion and commit start to pin the real commit gate.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        let result = self.store.load_settings().await;
        if let Some(cancellation) = self.faults.cancel_after_read.lock().unwrap().take() {
            cancellation.cancel();
        }
        result
    }

    /// Simulate another edit before read-back to distinguish definite conflict from unconfirmable commit results.
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        if self.faults.conflict.swap(false, Ordering::AcqRel) {
            return Err(AppError::conflict("test settings revision conflict"));
        }
        let concurrent_port = self.faults.concurrent_port.swap(0, Ordering::AcqRel);
        if concurrent_port != 0 {
            let mut external = settings;
            external.mcp.port = concurrent_port;
            self.store.save_settings(external, revision).await?;
            return Err(AppError::outcome_unknown(
                "test settings commit unconfirmed",
            ));
        }
        self.store.save_settings(settings, revision).await
    }
}

#[async_trait]
impl ConfigurationRepository for FaultInjectingRepository {
    /// Reuse production recovery state, avoiding tests pretending corrupted config is writable.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        self.store.recovery_state()
    }

    /// This case does not read the original text directly, keeping production config read semantics.
    async fn read(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        self.store.read(path).await
    }

    /// This case does not write the original text directly, still using the production repository version gate.
    async fn write(
        &self,
        path: ConfigDocumentPath,
        source: String,
        revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        self.store.write(path, source, revision).await
    }
}

/// Build a second controller using only real services of the current composition root, without recreating sessions or business services.
fn controller(
    composition: &DesktopComposition,
    repository: Arc<FaultInjectingRepository>,
) -> McpRuntimeController {
    let vault: Arc<dyn CredentialVaultRepository> = composition._vault.clone();
    let app = &composition.app_services;
    let services = McpServices::new(app.sessions.clone())
        .with_task_executor(composition.task_executor.clone())
        .with_agents(composition.agent_manager.clone())
        .with_connections(
            app.remote_connections.clone().unwrap(),
            app.hosts.clone().unwrap(),
            CredentialService::new(vault),
        )
        .with_files(app.files.clone().unwrap())
        .with_transfers(composition.transfers.clone())
        .with_operations(composition.operations.as_ref().clone())
        .with_commands(composition.commands.as_ref().clone())
        .with_profiles(app.profiles.clone())
        .with_configuration_validation(app.configuration_validation.clone().unwrap())
        // Test controllers reuse composition root services and must also inject the same frozen plugin view; omitting it when constructing their own
        // would make validate_complete judge the runtime gate unavailable, diverging from production startup behavior.
        .with_plugins(app.plugins.clone());
    let token_store: Arc<dyn McpTokenStore> = composition._vault.clone();
    McpRuntimeController::with_preferences(
        Handle::current(),
        services,
        PreferencesService::new(repository),
        token_store,
        composition.notifications.as_ref().clone(),
    )
}

/// Choose an isolated temp port for the next bind; real production ports are out of test scope.
async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// Reassemble the production composition root from the real config file each time, simulating the user fully exiting and reopening the app.
async fn build_production_composition(root: &std::path::Path) -> DesktopComposition {
    DesktopComposition::build(Handle::current(), root)
        .await
        .unwrap()
}

/// Composition root shutdown must wait for background owners to reclaim, or restart regression on the same isolated root races with the previous cycle.
async fn shutdown_production_composition(composition: &mut DesktopComposition) {
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await
        .unwrap();
}

/// Cancellation during disk read must block auto-start writes while keeping the listener unstarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_manual_start_cancelled_after_read_does_not_save_intent() {
    let root = tempfile::tempdir().unwrap();
    let mut composition = build_production_composition(root.path()).await;
    let repository = Arc::new(FaultInjectingRepository {
        store: composition.configuration.clone(),
        faults: SettingsFaults::default(),
    });
    let runtime = controller(&composition, repository.clone());
    let cancellation = CancellationToken::new();
    *repository.faults.cancel_after_read.lock().unwrap() = Some(cancellation.clone());

    let error = runtime.start_manually(cancellation).await.unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(runtime.snapshot().state, McpRuntimeState::Stopped);
    assert!(
        !repository
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    shutdown_production_composition(&mut composition).await;
}

/// Read-back with the same auto-start value but a different port must not let an unknown request start at an externally rewritten address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_manual_start_rejects_unknown_commit_with_other_listener() {
    let root = tempfile::tempdir().unwrap();
    let mut composition = build_production_composition(root.path()).await;
    let repository = Arc::new(FaultInjectingRepository {
        store: composition.configuration.clone(),
        faults: SettingsFaults::default(),
    });
    let runtime = controller(&composition, repository.clone());
    let original_port = repository.load_settings().await.unwrap().settings.mcp.port;
    let port = if original_port == 37658 { 37659 } else { 37658 };
    repository
        .faults
        .concurrent_port
        .store(port, Ordering::Release);

    let error = runtime
        .start_manually(CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(runtime.snapshot().state, McpRuntimeState::Stopped);
    let persisted = repository.load_settings().await.unwrap().settings.mcp;
    assert_eq!(persisted.port, port);
    assert!(persisted.auto_start);
    shutdown_production_composition(&mut composition).await;
}

/// Port occupancy cannot interrupt the original listener; CAS conflicts must still restore the original port and config after the new listener starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_reconfigure_preserves_listener_on_conflict() {
    let root = tempfile::tempdir().unwrap();
    let mut composition = DesktopComposition::build(Handle::current(), root.path())
        .await
        .unwrap();
    let repository = Arc::new(FaultInjectingRepository {
        store: composition.configuration.clone(),
        faults: SettingsFaults::default(),
    });
    let control = controller(&composition, repository.clone());
    let loaded = composition.preferences.load_settings().await.unwrap();
    let mut initial = loaded.settings;
    initial.mcp.port = free_port().await;
    let saved = composition
        .preferences
        .save_settings(initial, loaded.revision)
        .await
        .unwrap();
    let old_port = saved.settings.mcp.port;
    let started = control.start(CancellationToken::new()).await.unwrap();
    assert_eq!(started.state, McpRuntimeState::Running);
    let old_endpoint = started.endpoint.clone();

    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut requested = saved.settings.mcp.clone();
    requested.port = occupied.local_addr().unwrap().port();
    let occupied_result = control
        .apply_settings(requested, saved.revision.clone(), CancellationToken::new())
        .await;
    let after_occupied = control.snapshot();
    let old_still_accepts = TcpStream::connect(("127.0.0.1", old_port)).await.is_ok();

    let next_port = free_port().await;
    let mut requested = saved.settings.mcp.clone();
    requested.port = next_port;
    repository.faults.conflict.store(true, Ordering::Release);
    let conflict_result = control
        .apply_settings(requested, saved.revision.clone(), CancellationToken::new())
        .await;
    let after_conflict = control.snapshot();
    let restored_accepts = TcpStream::connect(("127.0.0.1", old_port)).await.is_ok();
    let persisted = composition.preferences.load_settings().await.unwrap();

    let mut requested = saved.settings.mcp.clone();
    requested.bind_mode = McpBindMode::Lan;
    let switched = control
        .apply_settings(
            requested,
            persisted.revision.clone(),
            CancellationToken::new(),
        )
        .await;
    let after_switch = control.snapshot();
    let switched_mode = switched
        .as_ref()
        .ok()
        .map(|value| value.settings.mcp.bind_mode);
    let loopback_still_accepts = TcpStream::connect(("127.0.0.1", old_port)).await.is_ok();

    drop(occupied);
    let controller_shutdown = control
        .shutdown_until(Instant::now() + Duration::from_secs(10))
        .await;
    let composition_shutdown = composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await;
    assert!(controller_shutdown.is_ok());
    assert!(composition_shutdown.is_ok());
    assert!(occupied_result.is_err());
    assert_eq!(after_occupied.state, McpRuntimeState::Running);
    assert_eq!(after_occupied.endpoint, old_endpoint);
    assert!(old_still_accepts);
    assert!(conflict_result.is_err());
    assert_eq!(after_conflict.state, McpRuntimeState::Running);
    assert_eq!(after_conflict.endpoint, old_endpoint);
    assert!(restored_accepts);
    assert_eq!(persisted.settings.mcp.port, old_port);
    assert_eq!(switched_mode, Some(McpBindMode::Lan));
    assert_eq!(after_switch.state, McpRuntimeState::Running);
    assert_eq!(after_switch.endpoint, old_endpoint);
    assert!(loopback_still_accepts);
}

/// Manual start/stop intent must persist across production composition root restarts; first default, Agent on-demand start, and normal exit must not bake it in.
///
/// Regression deliberately uses real `settings.toml` and dynamic ports to repeatedly assemble/close the composition root, avoiding checking only memory repositories.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_manual_auto_start_survives_production_restart() {
    let root = tempfile::tempdir().unwrap();

    let mut composition = build_production_composition(root.path()).await;
    let initial = composition.preferences.load_settings().await.unwrap();
    assert!(!initial.settings.mcp.auto_start);
    assert_eq!(
        composition.restore_mcp_runtime().await.unwrap().state,
        McpRuntimeState::Stopped
    );
    let port = free_port().await;
    let mut settings = initial.settings;
    settings.mcp.port = port;
    composition
        .preferences
        .save_settings(settings, initial.revision)
        .await
        .unwrap();
    assert!(root.path().join("settings.toml").is_file());

    // Agent on-demand start affects only this process; one user call must not become the next auto-start.
    let started = composition
        .mcp_runtime
        .start(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(started.state, McpRuntimeState::Running);
    assert!(
        !composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    shutdown_production_composition(&mut composition).await;

    let mut composition = build_production_composition(root.path()).await;
    assert_eq!(
        composition.restore_mcp_runtime().await.unwrap().state,
        McpRuntimeState::Stopped
    );

    // Manual start confirms intent before binding the listener; normal exit must not overwrite true with false.
    let started = composition
        .mcp_runtime
        .start_manually(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(started.state, McpRuntimeState::Running);
    let confirmed = composition.preferences.load_settings().await.unwrap();
    assert!(confirmed.settings.mcp.auto_start);
    assert_eq!(confirmed.settings.mcp.port, port);
    shutdown_production_composition(&mut composition).await;

    let mut composition = build_production_composition(root.path()).await;
    assert!(
        composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    let restored = composition.restore_mcp_runtime().await.unwrap();
    assert_eq!(restored.state, McpRuntimeState::Running);
    assert!(
        restored
            .endpoint
            .as_deref()
            .is_some_and(|endpoint| { endpoint.contains(&format!("127.0.0.1:{port}")) })
    );

    // Saving a listener draft must not overwrite manual start confirmed preference; even if the caller passes false, disk value is authoritative.
    let current = composition.preferences.load_settings().await.unwrap();
    let mut listener_only = current.settings.mcp.clone();
    listener_only.auto_start = false;
    composition
        .mcp_runtime
        .apply_settings(
            listener_only,
            current.revision.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        composition.mcp_runtime.snapshot().state,
        McpRuntimeState::Running
    );
    assert!(
        composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );

    // Manual stop writes false before cleanup; restart must stay off rather than being revived by normal exit.
    let stopped = composition
        .mcp_runtime
        .stop_manually_until(Instant::now() + Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(stopped.state, McpRuntimeState::Stopped);
    assert!(
        !composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    shutdown_production_composition(&mut composition).await;

    let mut composition = build_production_composition(root.path()).await;
    assert!(
        !composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    assert_eq!(
        composition.restore_mcp_runtime().await.unwrap().state,
        McpRuntimeState::Stopped
    );
    shutdown_production_composition(&mut composition).await;
}

/// Manual start on port occupancy keeps confirmed intent; restart recovery failure stays Failed and can be manually stopped and cleaned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_occupied_port_keeps_auto_start_until_manual_stop() {
    let root = tempfile::tempdir().unwrap();
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_port = occupied.local_addr().unwrap().port();

    let mut composition = build_production_composition(root.path()).await;
    let loaded = composition.preferences.load_settings().await.unwrap();
    let mut settings = loaded.settings;
    settings.mcp.port = occupied_port;
    composition
        .preferences
        .save_settings(settings, loaded.revision)
        .await
        .unwrap();

    // Bind failure cannot revoke just-confirmed user intent, or auto-start would silently vanish after restart.
    composition
        .mcp_runtime
        .start_manually(CancellationToken::new())
        .await
        .unwrap_err();
    let failed = composition.mcp_runtime.snapshot();
    assert_eq!(failed.state, McpRuntimeState::Failed);
    assert!(failed.failure_reason.is_some());
    assert!(
        composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    shutdown_production_composition(&mut composition).await;

    let mut composition = build_production_composition(root.path()).await;
    composition.restore_mcp_runtime().await.unwrap_err();
    let failed = composition.mcp_runtime.snapshot();
    assert_eq!(failed.state, McpRuntimeState::Failed);
    assert!(failed.failure_reason.is_some());
    assert!(
        composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );

    // A Failed state without a listener can also confirm false first, then clear the failure snapshot.
    let stopped = composition
        .mcp_runtime
        .stop_manually_until(Instant::now() + Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(stopped.state, McpRuntimeState::Stopped);
    assert!(stopped.failure_reason.is_none());
    assert!(
        !composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );

    // Cancellation is allowed only before writing intent; pre-cancel must not flip autoStart back to true.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = composition
        .mcp_runtime
        .start_manually(cancelled)
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert!(
        !composition
            .preferences
            .load_settings()
            .await
            .unwrap()
            .settings
            .mcp
            .auto_start
    );
    shutdown_production_composition(&mut composition).await;

    let mut composition = build_production_composition(root.path()).await;
    assert_eq!(
        composition.restore_mcp_runtime().await.unwrap().state,
        McpRuntimeState::Stopped
    );
    shutdown_production_composition(&mut composition).await;
    drop(occupied);
}

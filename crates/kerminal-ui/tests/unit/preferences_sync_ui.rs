//! 端到端加密配置同步页的真实 GPUI 控件与状态闭环单元测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use gpui_kit::{
    AppContext as _, ElementId, Entity, MouseButton, TestAppContext, VisualTestContext, px, size,
};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    configuration_sync::{
        ConfigurationSyncRepository, ConfigurationSyncService, FolderBackendConfig,
        SyncBackendConfig, SyncConflictItem, SyncConflictResolution, SyncEntityCounts,
        SyncEntityKind, SyncOutcome, SyncPreferences, SyncProbeRequest, SyncProbeResult,
        SyncRunReport, SyncSetupRequest, SyncStatusSnapshot,
    },
    preferences::{
        ConfigurationRepository, DefaultLocalShellProvider, PreferencesService, ProfileDraft,
        ProfileRepository, ProfileRevision, ProfileService, SettingsRepository, SettingsSnapshot,
        VersionedProfile, VersionedSettings,
    },
};
use kerminal_domain::{
    preferences::{
        ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
        ConfigurationRecoveryState, TerminalProfile,
    },
    sessions::LocalSessionTarget,
};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::super::panel::{PreferencesPanel, PreferencesPanelServices, PreferencesSection};

struct EmptyConfiguration;

#[async_trait]
impl SettingsRepository for EmptyConfiguration {
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        Ok(VersionedSettings {
            settings: SettingsSnapshot::default(),
            revision: None,
        })
    }

    async fn save_settings(
        &self,
        _: SettingsSnapshot,
        _: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        Err(AppError::unsupported(
            "sync UI fixture does not save settings",
        ))
    }
}

#[async_trait]
impl ConfigurationRepository for EmptyConfiguration {
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    async fn read(&self, _: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        Err(AppError::unsupported(
            "sync UI fixture does not read documents",
        ))
    }

    async fn write(
        &self,
        _: ConfigDocumentPath,
        _: String,
        _: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported(
            "sync UI fixture does not write documents",
        ))
    }
}

#[async_trait]
impl ProfileRepository for EmptyConfiguration {
    async fn list_profiles(&self) -> AppResult<Vec<TerminalProfile>> {
        Ok(Vec::new())
    }
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        Ok(Vec::new())
    }
    async fn get_profile(&self, _: &str) -> AppResult<Option<VersionedProfile>> {
        Ok(None)
    }
    async fn save_profile(
        &self,
        _: ProfileDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        Err(AppError::unsupported("profile write"))
    }
    async fn delete_profile(&self, _: &str, _: ConfigRevision) -> AppResult<bool> {
        Err(AppError::unsupported("profile delete"))
    }
    async fn set_default_profile(
        &self,
        _: &str,
        _: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        Err(AppError::unsupported("profile default"))
    }
}

impl DefaultLocalShellProvider for EmptyConfiguration {
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        Err(AppError::unsupported("shell unavailable"))
    }
}

struct SyncFixture {
    status: Mutex<SyncStatusSnapshot>,
    sync_calls: AtomicUsize,
    resolve_calls: AtomicUsize,
    dismiss_calls: AtomicUsize,
}

impl SyncFixture {
    fn new(status: SyncStatusSnapshot) -> Self {
        Self {
            status: Mutex::new(status),
            sync_calls: AtomicUsize::new(0),
            resolve_calls: AtomicUsize::new(0),
            dismiss_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ConfigurationSyncRepository for SyncFixture {
    async fn status(&self) -> AppResult<SyncStatusSnapshot> {
        Ok(self.status.lock().expect("status lock").clone())
    }

    async fn probe(&self, _: SyncProbeRequest, _: CancellationToken) -> AppResult<SyncProbeResult> {
        Ok(SyncProbeResult {
            reachable: true,
            remote_initialized: false,
            remote_revision: None,
            summary: "连接成功。".to_owned(),
        })
    }

    async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        _: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        let mut status = self.status.lock().expect("status lock");
        status.configured = true;
        status.enabled = true;
        status.backend = Some(request.backend);
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "同步已启用。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: Some(1),
            conflicts: Vec::new(),
        })
    }

    async fn update_preferences(
        &self,
        preferences: SyncPreferences,
    ) -> AppResult<SyncStatusSnapshot> {
        let mut status = self.status.lock().expect("status lock");
        status.preferences = preferences;
        Ok(status.clone())
    }

    async fn synchronize(&self, _: CancellationToken) -> AppResult<SyncRunReport> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "同步完成。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: Some(2),
            conflicts: Vec::new(),
        })
    }

    async fn verify_unknown_outcome(&self, _: CancellationToken) -> AppResult<SyncStatusSnapshot> {
        let mut status = self.status.lock().expect("status lock");
        status.outcome_unknown = false;
        Ok(status.clone())
    }

    async fn resolve_conflict(
        &self,
        entity_id: String,
        _: SyncConflictResolution,
        _: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        let mut status = self.status.lock().expect("status lock");
        status.conflicts.retain(|c| c.entity_id != entity_id);
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "冲突已解决。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: status.conflicts.len(),
            revision: Some(3),
            conflicts: status.conflicts.clone(),
        })
    }

    async fn change_passphrase(
        &self,
        _: Zeroizing<String>,
        _: Zeroizing<String>,
        _: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary: "口令已更新。".to_owned(),
            uploaded_count: 1,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: 0,
            revision: Some(4),
            conflicts: Vec::new(),
        })
    }

    async fn disable(&self, _: bool) -> AppResult<SyncStatusSnapshot> {
        let mut status = self.status.lock().expect("status lock");
        status.enabled = false;
        Ok(status.clone())
    }

    async fn dismiss_legacy_git_notice(&self) -> AppResult<()> {
        self.dismiss_calls.fetch_add(1, Ordering::SeqCst);
        self.status.lock().expect("status lock").legacy_git_notice = false;
        Ok(())
    }

    async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>> {
        Ok(Zeroizing::new(
            "KRM1-AAAA-BBBB-CCCC-DDDD-EEEE-FFFF".to_owned(),
        ))
    }
}

fn enabled_status_with_conflict_and_notice() -> SyncStatusSnapshot {
    SyncStatusSnapshot {
        configured: true,
        enabled: true,
        writable: true,
        backend: Some(SyncBackendConfig::Folder(FolderBackendConfig {
            directory_path: "/tmp/kerminal-sync".to_owned(),
        })),
        preferences: SyncPreferences::default(),
        device_id: "dev-ui".to_owned(),
        last_sync_at: Some("2026-11-30T10:00:00Z".to_owned()),
        last_revision: Some(1),
        entity_counts: SyncEntityCounts {
            hosts: 3,
            host_groups: 1,
            credentials: 2,
            snippets: 4,
            workflows: 1,
            profiles: 0,
            settings: true,
        },
        conflicts: vec![SyncConflictItem {
            entity_id: "host:prod".to_owned(),
            kind: SyncEntityKind::Host,
            display_name: "Production".to_owned(),
            local_updated_at: Some("2026-11-30T10:00:00Z".to_owned()),
            remote_updated_at: Some("2026-11-30T10:05:00Z".to_owned()),
            local_deleted: false,
            remote_deleted: false,
        }],
        outcome_unknown: false,
        legacy_git_notice: true,
        encryption_label: "XChaCha20-Poly1305".to_owned(),
        workspace_root: "/tmp/kerminal".to_owned(),
        vault_key_path: "/tmp/kerminal/secrets/vault-key.toml".to_owned(),
    }
}

fn settle(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..5 {
        visual
            .cx
            .background_executor
            .advance_clock(Duration::from_millis(400));
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        visual.update(|window, app| window.draw(app).clear(app));
    }
}

fn click(visual: &mut VisualTestContext, selector: &str) {
    let id: ElementId = selector.to_owned().into();
    let bounds = visual
        .update(|window, _| {
            gpui_kit::base::test_support::find(window, &[], &id)
                .or_else(|| {
                    gpui_kit::base::test_support::snapshots(window)
                        .into_iter()
                        .filter(|snapshot| snapshot.path().contains(&id))
                        .min_by_key(|snapshot| snapshot.path().len())
                })
                .map(|snapshot| snapshot.bounds())
                .or_else(|| window.debug_selector_bounds(selector))
        })
        .unwrap_or_else(|| panic!("missing production control: {selector}"));
    let position = bounds.center();
    visual.simulate_mouse_move(position, None, Default::default());
    visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
    visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
}

#[gpui_kit::test]
fn sync_panel_renders_conflict_controls_and_dismisses_legacy_git_notice(app: &mut TestAppContext) {
    app.update(|app| {
        crate::init(app);
        app.set_reduce_motion(true);
    });
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = Arc::new(SyncFixture::new(enabled_status_with_conflict_and_notice()));
    let configuration = Arc::new(EmptyConfiguration);
    let services = PreferencesPanelServices {
        preferences: PreferencesService::new(configuration.clone()),
        profiles: ProfileService::new(configuration.clone(), configuration),
        vault_keys: None,
        configuration_sync: Some(ConfigurationSyncService::new(fixture.clone())),
        configuration_changes: None,
        external_protocol: None,
        configuration_directory: None,
        mcp_runtime_available: false,
        mcp_runtime: None,
        executor: ApplicationTaskExecutor::new(runtime.handle().clone()),
    };
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let mounted_panel = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let panel: Entity<PreferencesPanel> =
            cx.new(|cx| PreferencesPanel::new(services, window, cx));
        *mounted_panel.borrow_mut() = Some(panel.clone());
        gpui_kit::base::Root::new(panel, window, cx)
    });
    let panel = mounted.borrow_mut().take().unwrap();
    visual.simulate_resize(size(px(1280.), px(960.)));
    settle(&runtime, visual);
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.section = PreferencesSection::ConfigurationSync;
            cx.notify();
        })
    });
    settle(&runtime, visual);

    click(visual, "sync-dismiss-legacy-git-notice");
    settle(&runtime, visual);
    assert_eq!(fixture.dismiss_calls.load(Ordering::SeqCst), 1);

    click(visual, "sync-conflict-local-host:prod");
    settle(&runtime, visual);
    assert_eq!(fixture.resolve_calls.load(Ordering::SeqCst), 1);

    let remaining = visual.update(|_, cx| {
        panel
            .read(cx)
            .sync_status
            .as_ref()
            .map(|s| s.conflicts.len())
            .unwrap_or(99)
    });
    assert_eq!(remaining, 0);

    click(visual, "workspace-sync-run");
    settle(&runtime, visual);
    assert_eq!(fixture.sync_calls.load(Ordering::SeqCst), 1);
}

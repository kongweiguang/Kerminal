//! Unit testing of the real GPUI control and status end-to-end encryption configuration synchronization page.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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

use super::{
    super::{
        panel::{PreferencesPanel, PreferencesPanelServices, PreferencesSection},
        render_sync_setup::{SyncSetupFeedback, resolve_sync_setup_feedback},
    },
    sync_outcome_unknown_text, sync_service_unavailable_text,
};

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
    probe_remote_initialized: AtomicBool,
    probe_wait_for_cancel: AtomicBool,
    setup_error: Mutex<Option<AppError>>,
    sync_calls: AtomicUsize,
    resolve_calls: AtomicUsize,
    dismiss_calls: AtomicUsize,
}

impl SyncFixture {
    fn new(status: SyncStatusSnapshot) -> Self {
        Self {
            status: Mutex::new(status),
            probe_remote_initialized: AtomicBool::new(false),
            probe_wait_for_cancel: AtomicBool::new(false),
            setup_error: Mutex::new(None),
            sync_calls: AtomicUsize::new(0),
            resolve_calls: AtomicUsize::new(0),
            dismiss_calls: AtomicUsize::new(0),
        }
    }

    fn with_probe_remote_initialized(self, initialized: bool) -> Self {
        self.probe_remote_initialized
            .store(initialized, Ordering::SeqCst);
        self
    }

    fn set_probe_wait_for_cancel(&self, waiting: bool) {
        self.probe_wait_for_cancel.store(waiting, Ordering::SeqCst);
    }

    fn set_setup_error(&self, error: Option<AppError>) {
        *self.setup_error.lock().expect("setup error lock") = error;
    }
}

#[async_trait]
impl ConfigurationSyncRepository for SyncFixture {
    async fn status(&self) -> AppResult<SyncStatusSnapshot> {
        Ok(self.status.lock().expect("status lock").clone())
    }

    async fn probe(
        &self,
        _: SyncProbeRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncProbeResult> {
        if self.probe_wait_for_cancel.load(Ordering::SeqCst) {
            cancellation.cancelled().await;
            return Err(AppError::cancelled("已取消连接测试"));
        }
        Ok(SyncProbeResult {
            reachable: true,
            remote_initialized: self.probe_remote_initialized.load(Ordering::SeqCst),
            remote_revision: None,
            summary: "连接成功。".to_owned(),
        })
    }

    async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        _: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        if let Some(error) = self.setup_error.lock().expect("setup error lock").clone() {
            return Err(error);
        }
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

fn unconfigured_status() -> SyncStatusSnapshot {
    SyncStatusSnapshot {
        configured: false,
        enabled: false,
        writable: true,
        backend: None,
        preferences: SyncPreferences::default(),
        device_id: "dev-setup-ui".to_owned(),
        last_sync_at: None,
        last_revision: None,
        entity_counts: SyncEntityCounts {
            hosts: 0,
            host_groups: 0,
            credentials: 0,
            snippets: 0,
            workflows: 0,
            profiles: 0,
            settings: false,
        },
        conflicts: Vec::new(),
        outcome_unknown: false,
        legacy_git_notice: false,
        encryption_label: "XChaCha20-Poly1305".to_owned(),
        workspace_root: "/tmp/kerminal".to_owned(),
        vault_key_path: "/tmp/kerminal/secrets/vault-key.toml".to_owned(),
    }
}

fn sample_probe(summary: &str) -> SyncProbeResult {
    SyncProbeResult {
        reachable: true,
        remote_initialized: true,
        remote_revision: Some(2),
        summary: summary.to_owned(),
    }
}

fn sample_report(outcome: SyncOutcome, summary: &str) -> SyncRunReport {
    SyncRunReport {
        outcome,
        summary: summary.to_owned(),
        uploaded_count: 0,
        downloaded_count: 0,
        deleted_count: 0,
        conflict_count: 0,
        revision: None,
        conflicts: Vec::new(),
    }
}

/// Verified the 6-level strict priority order for inline feedback slots in boot cards, as well as the `OutcomeUnknown` summary selection rules.
///
/// @author kongweiguang
#[test]
fn sync_setup_feedback_priority_order_is_strict() {
    let probe = sample_probe("连接成功。");
    let blocked_report = sample_report(SyncOutcome::Blocked, "已阻止同步。");
    let unknown_report = sample_report(
        SyncOutcome::OutcomeUnknown,
        "远端清单提交结果未知，请先执行状态核对再重试。",
    );

    // If everything is empty, no feedback will be rendered. Placeholder.
    assert_eq!(
        resolve_sync_setup_feedback(false, false, None, None, false, None, None),
        None
    );

    // 1. `service_missing` overrides all other states.
    assert_eq!(
        resolve_sync_setup_feedback(
            false,
            true,
            Some("sync err"),
            Some("probe err"),
            true,
            Some(&blocked_report),
            Some(&probe),
        ),
        Some(SyncSetupFeedback::Error(sync_service_unavailable_text()))
    );

    // 2. sync_error is given higher priority than probe_error, outcome_unknown, run_result, and those green probes that have expired.
    assert_eq!(
        resolve_sync_setup_feedback(
            false,
            false,
            Some("sync err"),
            Some("probe err"),
            true,
            Some(&blocked_report),
            Some(&probe),
        ),
        Some(SyncSetupFeedback::Error("sync err".into()))
    );

    // 3. probe_error is given higher priority than outcome_unknown, run_result, and probe_result.
    assert_eq!(
        resolve_sync_setup_feedback(
            false,
            false,
            None,
            Some("probe err"),
            true,
            Some(&blocked_report),
            Some(&probe),
        ),
        Some(SyncSetupFeedback::Error("probe err".into()))
    );

    // 4a. When the outcome is “unknown” and the accompanying notification indicates “OutcomeUnknown”, a detailed description will be displayed first (still categorized as “Warning”).
    assert_eq!(
        resolve_sync_setup_feedback(
            false,
            false,
            None,
            None,
            true,
            Some(&unknown_report),
            Some(&probe),
        ),
        Some(SyncSetupFeedback::Warning(unknown_report.summary.into()))
    );

    // 4b. In the enabled state, when there is no corresponding receipt for outcome_unknown, the "verification status" guidance text will be fallback.
    assert_eq!(
        resolve_sync_setup_feedback(
            true,
            false,
            None,
            None,
            true,
            Some(&blocked_report),
            Some(&probe),
        ),
        Some(SyncSetupFeedback::Warning(sync_outcome_unknown_text()))
    );

    // 4c. For the first time, there is no “Verification Status” button in the boot state. Users should be guided to click on “Test Connection” first.
    let setup_unknown = resolve_sync_setup_feedback(
        false,
        false,
        None,
        None,
        true,
        Some(&blocked_report),
        Some(&probe),
    );
    match setup_unknown {
        Some(SyncSetupFeedback::Warning(message)) => {
            assert_ne!(message, sync_outcome_unknown_text());
            assert!(
                message.contains("测试连接") || message.contains("Test connection"),
                "setup outcome_unknown guidance must point to Test connection: {message}"
            );
        }
        other => panic!("expected Warning for setup outcome_unknown, got {other:?}"),
    }

    // 5. sync_run_result has been processed before the expiration of probe_result.
    assert_eq!(
        resolve_sync_setup_feedback(
            false,
            false,
            None,
            None,
            false,
            Some(&blocked_report),
            Some(&probe),
        ),
        Some(SyncSetupFeedback::RunResult {
            summary: blocked_report.summary.clone(),
            outcome: SyncOutcome::Blocked,
        })
    );

    // 6. When only probe_result remains, a green indicator will be displayed to indicate successful detection.
    assert_eq!(
        resolve_sync_setup_feedback(false, false, None, None, false, None, Some(&probe)),
        Some(SyncSetupFeedback::ProbeSuccess("连接成功。".into()))
    );
}

/// In the verified genuine GPUI boot card, the error message indicating submission failure should
/// be displayed directly above the button. It should not be obscured by anything outside the card
/// or by expired green bars. Additionally, the `remote_initialized` detection status should be
/// retained. Repeating the detection process and switching to the backend can effectively clear any
/// outdated states.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sync_setup_card_shows_submit_error_inline_above_actions_and_clears_stale_state(
    app: &mut TestAppContext,
) {
    app.update(|app| {
        crate::init(app);
        app.set_reduce_motion(true);
    });
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let fixture =
        Arc::new(SyncFixture::new(unconfigured_status()).with_probe_remote_initialized(true));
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
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.section = PreferencesSection::ConfigurationSync;
            panel.sync_panel.folder_path.update(cx, |state, cx| {
                state.set_value("/tmp/kerminal-sync-test".to_owned(), window, cx);
            });
            panel.sync_panel.passphrase.update(cx, |state, cx| {
                state.set_value("wrong-passphrase-123".to_owned(), window, cx);
            });
            cx.notify();
        });
    });
    settle(&runtime, visual);

    // 1. Switched to the synchronized folder and tested the connection. The result is that remote_initialized equals true, indicating a successful connection.
    click(visual, "sync-kind-folder");
    settle(&runtime, visual);
    click(visual, "sync-probe-connection");
    settle(&runtime, visual);

    visual.update(|window, _| {
        let feedback = window
            .debug_selector_bounds("sync-setup-feedback-probe-success")
            .expect("probe success feedback must be rendered inside setup card");
        let actions = window
            .debug_selector_bounds("sync-setup-actions")
            .expect("setup actions row must be rendered");
        assert!(feedback.bottom() <= actions.top());
        assert!(
            window
                .debug_selector_bounds("sync-external-feedback-error")
                .is_none()
        );
    });

    // 2. The expired probe_error value was injected into the system, causing the “Enable and
    // Synchronize” operation to fail. It can be confirmed that the failure error remains at the top
    // of the row where the card-related operations were performed. The probe_error value has been
    // cleared, while the probe_result value is still retained for use in the remote_initialized
    // prompt.
    fixture.set_setup_error(Some(AppError::invalid("同步口令不正确")));
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            panel.sync_panel.probe_error = Some("旧探测错误".to_owned());
        });
    });
    click(visual, "sync-setup-submit");
    settle(&runtime, visual);

    visual.update(|window, cx| {
        let state = panel.read(cx);
        assert!(
            state.sync_error.is_some(),
            "submit error must survive status refresh"
        );
        assert!(
            state.sync_panel.probe_error.is_none(),
            "stale probe error must be cleared on submit"
        );
        assert!(
            state
                .sync_panel
                .probe_result
                .as_ref()
                .is_some_and(|p| p.remote_initialized),
            "probe_result must stay in state to keep remote_initialized passphrase hint"
        );
        let feedback = window
            .debug_selector_bounds("sync-setup-feedback-error")
            .expect("submit error must be rendered inline inside setup card");
        let actions = window
            .debug_selector_bounds("sync-setup-actions")
            .expect("setup actions row must be rendered");
        assert!(feedback.bottom() <= actions.top());
        assert!(
            window
                .debug_selector_bounds("sync-setup-feedback-probe-success")
                .is_none(),
            "stale green probe banner must be suppressed by sync_error"
        );
        assert!(
            window
                .debug_selector_bounds("sync-external-feedback-error")
                .is_none(),
            "setup mode must not render duplicate external error notice"
        );
    });

    // 3. When detecting the connection again, it is necessary to clear the old sync_run_result data to prevent priority level 5 from obscuring any recent success notifications.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            panel.connectivity.sync_run_result =
                Some(sample_report(SyncOutcome::Blocked, "旧阻断报告。"));
        });
    });
    click(visual, "sync-probe-connection");
    settle(&runtime, visual);
    visual.update(|window, cx| {
        assert!(panel.read(cx).connectivity.sync_run_result.is_none());
        assert!(
            window
                .debug_selector_bounds("sync-setup-feedback-probe-success")
                .is_some()
        );
    });

    // 4. When switching between storage backends, all outdated feedback fields (probe_result, probe_error, sync_error, sync_run_result) need to be cleared.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            panel.sync_panel.probe_error = Some("旧探测错误".to_owned());
            panel.sync_error = Some("旧提交错误".to_owned());
            panel.connectivity.sync_run_result =
                Some(sample_report(SyncOutcome::Blocked, "旧报告。"));
        });
    });
    click(visual, "sync-kind-s3");
    settle(&runtime, visual);
    visual.update(|window, cx| {
        let state = panel.read(cx);
        assert!(state.sync_panel.probe_result.is_none());
        assert!(state.sync_panel.probe_error.is_none());
        assert!(state.sync_error.is_none());
        assert!(state.connectivity.sync_run_result.is_none());
        assert!(
            window
                .debug_selector_bounds("sync-setup-feedback")
                .is_none()
        );
    });

    // 5. Return to the synchronized folder with the specified path. When simulating a connection probe, a cancel button should be displayed. After cancellation, no red error banner will remain.
    click(visual, "sync-kind-folder");
    settle(&runtime, visual);
    fixture.set_probe_wait_for_cancel(true);
    click(visual, "sync-probe-connection");
    settle(&runtime, visual);
    visual.update(|window, cx| {
        assert!(panel.read(cx).sync_panel.probing);
        assert!(
            window
                .debug_selector_bounds("sync-setup-cancel-active")
                .is_some(),
            "Cancel button must appear while probing"
        );
    });
    click(visual, "sync-setup-cancel-active");
    settle(&runtime, visual);
    visual.update(|window, cx| {
        let state = panel.read(cx);
        assert!(!state.sync_panel.probing);
        assert!(state.sync_panel.probe_error.is_none());
        assert!(state.sync_panel.active_ticket.is_none());
        assert!(
            window
                .debug_selector_bounds("sync-setup-feedback-error")
                .is_none(),
            "cancelling probe must not show an error banner"
        );
    });

    // 6. After entering the sync_outcome_unknown state without configuring the boot mode, the protection status should be automatically lifted upon successful connection again.
    fixture.set_probe_wait_for_cancel(false);
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.sync_outcome_unknown = true;
            cx.notify();
        });
    });
    settle(&runtime, visual);
    click(visual, "sync-probe-connection");
    settle(&runtime, visual);
    visual.update(|window, cx| {
        assert!(
            !panel.read(cx).sync_outcome_unknown,
            "successful probe in unconfigured setup state must clear outcome_unknown"
        );
        assert!(
            window
                .debug_selector_bounds("sync-setup-feedback-probe-success")
                .is_some()
        );
    });
}

//! Verify desktop composition root wiring for terminal notification settings on startup, external refresh, and recovery.
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_application::{
    AppResult,
    configuration_changes::{
        ConfigurationChangeEvent, ConfigurationChangeRepository, ConfigurationChangeService,
    },
    platform::{
        DesktopNotificationEvent, DesktopNotificationService, NotificationDisposition,
        NotificationPayload, NotificationPort, WindowVisibility,
    },
    preferences::{PreferencesService, settings::TerminalBellMode},
};
use kerminal_domain::{
    identity::SessionId,
    preferences::{ConfigurationMode, ConfigurationRecoveryState},
};
use kerminal_infrastructure::configuration::ConfigurationStore;
use tokio::{
    runtime::Handle,
    sync::{Notify, broadcast},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::{
    DesktopComposition, RuntimeSettingsRefreshContext, build_notification_service,
    load_initial_runtime_settings, refresh_runtime_settings_on_changes, reload_runtime_settings,
};

/// Keep the existing notification wiring test signature and directly reuse production `load_initial_runtime_settings` read logic.
///
/// @author kongweiguang
async fn initial_runtime_settings(
    preferences: &PreferencesService,
    writable: bool,
) -> AppResult<(
    kerminal_application::preferences::settings::ExternalLaunchSettings,
    kerminal_application::preferences::settings::DesktopNotificationSettings,
    Option<kerminal_application::preferences::settings::TerminalSettings>,
    kerminal_infrastructure::commands::RemoteSuggestionPolicy,
    kerminal_application::preferences::settings::SftpPerformanceSettings,
    bool,
)> {
    Ok(load_initial_runtime_settings(preferences, writable).await.0)
}

struct TestNotificationPort;

#[async_trait]
impl NotificationPort for TestNotificationPort {
    /// Confirm acceptance directly, avoiding wiring tests opening real system notifications.
    ///
    /// @author kongweiguang
    async fn send(&self, _payload: NotificationPayload) -> AppResult<()> {
        Ok(())
    }
}

struct ObservedChanges {
    store: ConfigurationStore,
    subscribed: Arc<Notify>,
}

impl ConfigurationChangeRepository for ObservedChanges {
    /// Provide a real subscription to the production repository so tests know the consumer task passed the subscription gap.
    ///
    /// @author kongweiguang
    fn subscribe_changes(&self) -> broadcast::Receiver<ConfigurationChangeEvent> {
        let receiver = self.store.subscribe_changes();
        self.subscribed.notify_one();
        receiver
    }

    /// Return the actual config recovery state on rescan, avoiding tests faking repaired results.
    ///
    /// @author kongweiguang
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        self.store.recovery_state()
    }
}

/// Build unique session IDs so shared notification cooldown does not affect settings threshold assertions.
///
/// @author kongweiguang
async fn command_disposition(
    service: &DesktopNotificationService,
    duration_ms: u64,
) -> NotificationDisposition {
    service
        .notify(
            DesktopNotificationEvent::TerminalCommandCompleted {
                session_id: SessionId::new(),
                exit_code: Some(0),
                duration_ms,
            },
            WindowVisibility::Hidden,
        )
        .await
        .expect("notification result")
}

/// Bell uses new sessions to ensure observing current settings rather than cooldown records of existing sessions.
///
/// @author kongweiguang
async fn bell_disposition(service: &DesktopNotificationService) -> NotificationDisposition {
    service
        .notify(
            DesktopNotificationEvent::TerminalBell {
                session_id: SessionId::new(),
            },
            WindowVisibility::Hidden,
        )
        .await
        .expect("bell result")
}

/// Wait for the real change subscription to apply new bell settings; each check uses an independent session.
///
/// @author kongweiguang
async fn wait_for_bell(service: &DesktopNotificationService, expected: NotificationDisposition) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if bell_disposition(service).await == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("settings refresh deadline");
}

/// Wait for the repaired full snapshot to restore background command reminders, not treating read-only exit itself as applied settings.
///
/// @author kongweiguang
async fn wait_for_command(
    service: &DesktopNotificationService,
    duration_ms: u64,
    expected: NotificationDisposition,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if command_disposition(service, duration_ms).await == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("settings recovery deadline");
}

/// Startup uses saved terminal settings; read-only recovery injects no old policy.
///
/// @author kongweiguang
#[tokio::test]
async fn notification_startup_uses_persisted_terminal_settings() {
    let root = tempfile::tempdir().expect("isolated root");
    let store = ConfigurationStore::initialize(root.path()).expect("configuration store");
    let preferences = PreferencesService::new(Arc::new(store));
    let versioned = preferences.load_settings().await.expect("load defaults");
    let mut settings = versioned.settings;
    settings.desktop_notifications.enabled = true;
    settings.desktop_notifications.throttle_ms = 0;
    settings.terminal.bell_mode = TerminalBellMode::Notification;
    settings.terminal.background_command_notify_seconds = 3;
    preferences
        .save_settings(settings, versioned.revision)
        .await
        .expect("save settings");

    let (_, desktop, terminal, _, _, _) = initial_runtime_settings(&preferences, true)
        .await
        .expect("startup settings");
    let service =
        build_notification_service(Arc::new(TestNotificationPort), desktop, terminal.as_ref())
            .expect("notification service");
    assert_eq!(
        bell_disposition(&service).await,
        NotificationDisposition::Submitted
    );
    assert_eq!(
        command_disposition(&service, 2_999).await,
        NotificationDisposition::Disabled
    );
    assert_eq!(
        command_disposition(&service, 3_000).await,
        NotificationDisposition::Submitted
    );
    let (_, desktop, terminal, _, _, _) = initial_runtime_settings(&preferences, false)
        .await
        .expect("recovery settings");
    assert!(terminal.is_none());
    let recovery =
        build_notification_service(Arc::new(TestNotificationPort), desktop, terminal.as_ref())
            .expect("recovery service");
    assert_eq!(
        bell_disposition(&recovery).await,
        NotificationDisposition::Disabled
    );
}

/// Real config change notifications update the same service; corruption disables policy, and repair rescan re-enables the latest value.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_refresh_and_recovery_use_current_terminal_settings() {
    let root = tempfile::tempdir().expect("isolated root");
    let mut composition = DesktopComposition::build(Handle::current(), root.path())
        .await
        .expect("desktop composition");
    let versioned = composition
        .preferences
        .load_settings()
        .await
        .expect("load settings");
    let mut settings = versioned.settings;
    settings.desktop_notifications.enabled = true;
    settings.desktop_notifications.throttle_ms = 0;
    settings.terminal.bell_mode = TerminalBellMode::Notification;
    settings.terminal.background_command_notify_seconds = 3;
    let saved = composition
        .preferences
        .save_settings(settings, versioned.revision)
        .await
        .expect("save initial");
    let (_, desktop, terminal, _, _, _) = initial_runtime_settings(&composition.preferences, true)
        .await
        .expect("initial projection");
    let notifications = Arc::new(
        build_notification_service(Arc::new(TestNotificationPort), desktop, terminal.as_ref())
            .expect("service"),
    );
    assert_eq!(
        bell_disposition(&notifications).await,
        NotificationDisposition::Submitted
    );

    let subscribed = Arc::new(Notify::new());
    let changes = ConfigurationChangeService::new(Arc::new(ObservedChanges {
        store: composition.configuration.clone(),
        subscribed: subscribed.clone(),
    }));
    let cancellation = CancellationToken::new();
    let worker = tokio::spawn(refresh_runtime_settings_on_changes(
        changes,
        RuntimeSettingsRefreshContext {
            preferences: composition.preferences.clone(),
            sessions: composition.sessions.clone(),
            external_launch: composition.external_launch.clone(),
            notifications: notifications.clone(),
            remote_suggestion_policy: composition.remote_suggestion_policy.clone(),
            sftp_transfer_policy: composition.sftp_transfer_policy.clone(),
        },
        cancellation.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(5), subscribed.notified())
        .await
        .expect("subscription ready");

    let mut changed = saved.settings;
    changed.terminal.bell_mode = TerminalBellMode::Visual;
    changed.terminal.background_command_notify_seconds = 7;
    composition
        .preferences
        .save_settings(changed, saved.revision)
        .await
        .expect("save changed settings");
    composition
        .configuration
        .refresh_external_changes(vec!["settings.toml".to_owned()], false)
        .expect("publish external change");
    wait_for_bell(&notifications, NotificationDisposition::Disabled).await;
    assert_eq!(
        command_disposition(&notifications, 6_999).await,
        NotificationDisposition::Disabled
    );
    assert_eq!(
        command_disposition(&notifications, 7_000).await,
        NotificationDisposition::Submitted
    );

    let settings_path = root.path().join("settings.toml");
    let valid_source = std::fs::read(&settings_path).expect("saved source");
    std::fs::write(&settings_path, b"[invalid =").expect("corrupt isolated settings");
    reload_runtime_settings(
        &composition.preferences,
        composition.sessions.as_ref(),
        &composition.external_launch,
        &notifications,
        &composition.remote_suggestion_policy,
        &composition.sftp_transfer_policy,
    )
    .await;
    assert_eq!(
        command_disposition(&notifications, 7_000).await,
        NotificationDisposition::Disabled
    );
    let recovery = composition
        .configuration
        .refresh_external_changes(vec!["settings.toml".to_owned()], false)
        .expect("detect corruption");
    assert_eq!(recovery.mode, ConfigurationMode::ReadOnlyRecovery);
    wait_for_command(&notifications, 7_000, NotificationDisposition::Disabled).await;

    std::fs::write(&settings_path, valid_source).expect("restore settings");
    let recovery = composition
        .configuration
        .refresh_external_changes(vec!["settings.toml".to_owned()], true)
        .expect("recover configuration");
    assert_eq!(recovery.mode, ConfigurationMode::ReadWrite);
    wait_for_command(&notifications, 7_000, NotificationDisposition::Submitted).await;
    assert_eq!(
        bell_disposition(&notifications).await,
        NotificationDisposition::Disabled
    );

    cancellation.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("worker deadline")
        .expect("worker joined");
    composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await
        .expect("desktop shutdown");
}

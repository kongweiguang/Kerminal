//! Runtime settings initialization and config hot-refresh logic; ensures consumers always apply the same validated snapshot.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{
    SessionService,
    configuration_changes::{ConfigurationChangeMessage, ConfigurationChangeService},
    platform::{DesktopNotificationService, external_launch::ExternalLaunchService},
    preferences::{
        PreferencesService,
        settings::{
            DesktopNotificationSettings, ExternalLaunchSettings, SftpPerformanceSettings,
            TerminalSettings, ThemeMode,
        },
    },
    transfers::SftpTransferPolicyStore,
};
use kerminal_domain::preferences::ConfigurationMode;
use kerminal_infrastructure::commands::RemoteSuggestionPolicy;
use tokio_util::sync::CancellationToken;

/// One-shot startup settings slice reused by `install_external_plugins`, avoiding a second disk read/parse of `settings.toml` on cold start.
///
/// @author kongweiguang
pub(super) struct InitialPluginSettings {
    pub(super) theme_mode: ThemeMode,
    pub(super) plugin_catalog_url: String,
}

/// Initial runtime policy tuple type, kept consistent with the existing unit test signature.
pub(super) type InitialRuntimeSettingsTuple = (
    ExternalLaunchSettings,
    DesktopNotificationSettings,
    Option<TerminalSettings>,
    RemoteSuggestionPolicy,
    SftpPerformanceSettings,
    bool,
);

/// Read settings once and project both runtime policies and external plugin defaults; on failure fall back to disabled safe policies.
///
/// @author kongweiguang
pub(super) async fn load_initial_runtime_settings(
    preferences: &PreferencesService,
    writable: bool,
) -> (InitialRuntimeSettingsTuple, Option<InitialPluginSettings>) {
    if !writable {
        return (disabled_runtime_settings_tuple(), None);
    }
    let settings = match preferences.load_settings().await {
        Ok(loaded) => loaded.settings,
        Err(error) => {
            // Use only safe defaults that disable outbound, notifications, and auto-reconnect; no save request is built,
            // so the default snapshot never overwrites a restricted or corrupted original settings file.
            tracing::warn!(
                event = "DESKTOP_SETTINGS_LOAD_FALLBACK",
                code = error.public_code().as_str(),
            );
            return (disabled_runtime_settings_tuple(), None);
        }
    };
    let plugin_defaults = InitialPluginSettings {
        theme_mode: settings.theme_mode,
        plugin_catalog_url: settings.plugin_catalog_url,
    };
    let remote_suggestion_policy = RemoteSuggestionPolicy::new(true);
    let sftp_settings = settings.sftp;
    let auto_reconnect_enabled = settings.terminal.auto_reconnect;
    (
        (
            settings.external_launch,
            settings.desktop_notifications,
            Some(settings.terminal),
            remote_suggestion_policy,
            sftp_settings,
            auto_reconnect_enabled,
        ),
        Some(plugin_defaults),
    )
}

/// Uniformly build the default runtime tuple that disables outbound, notifications, remote completion, and auto-reconnect.
///
/// @author kongweiguang
fn disabled_runtime_settings_tuple() -> InitialRuntimeSettingsTuple {
    (
        disabled_external_launch_settings(),
        disabled_notification_settings(),
        None,
        disabled_remote_suggestion_policy(),
        SftpPerformanceSettings::default(),
        false,
    )
}

/// Prevents a recovery state or corrupted settings from unexpectedly continuing to accept third-party launch arguments.
fn disabled_external_launch_settings() -> ExternalLaunchSettings {
    ExternalLaunchSettings {
        enabled: false,
        accept_vendor_args: false,
        auto_open_sftp: false,
        disabled_tools: Vec::new(),
    }
}

/// Use the disabled state on read-only recovery and parse failure so stale notification preferences cannot keep triggering system popups.
fn disabled_notification_settings() -> DesktopNotificationSettings {
    DesktopNotificationSettings::default()
}

/// Disable remote completion on config recovery or validation failure so corrupted config cannot keep triggering SSH/SFTP probes.
fn disabled_remote_suggestion_policy() -> RemoteSuggestionPolicy {
    RemoteSuggestionPolicy::new(false)
}

/// Config refresh workers share the same dependency snapshot so function parameter lists do not hide how these policies cooperate.
///
/// @author kongweiguang
pub(super) struct RuntimeSettingsRefreshContext {
    pub(super) preferences: PreferencesService,
    pub(super) sessions: Arc<dyn SessionService>,
    pub(super) external_launch: ExternalLaunchService,
    pub(super) notifications: Arc<DesktopNotificationService>,
    pub(super) remote_suggestion_policy: RemoteSuggestionPolicy,
    pub(super) sftp_transfer_policy: SftpTransferPolicyStore,
}

/// Refresh all desktop policies that depend on settings.toml on the single config subscription.
///
/// Each valid change loads one snapshot validated by PreferencesService, avoiding per-consumer disk parsing or brief divergence.
///
/// @author kongweiguang
pub(super) async fn refresh_runtime_settings_on_changes(
    changes: ConfigurationChangeService,
    context: RuntimeSettingsRefreshContext,
    cancellation: CancellationToken,
) {
    let RuntimeSettingsRefreshContext {
        preferences,
        sessions,
        external_launch,
        notifications,
        remote_suggestion_policy,
        sftp_transfer_policy,
    } = context;
    let mut subscription = changes.subscribe();
    let mut current_mode = changes.recovery_state().mode;
    loop {
        let message = subscription.recv(cancellation.child_token()).await;
        match message {
            ConfigurationChangeMessage::Changed(event) => {
                let mode_changed = event.recovery_state.mode != current_mode;
                current_mode = event.recovery_state.mode;
                let settings_changed = event.full_rescan_required
                    || event
                        .relative_paths
                        .iter()
                        .any(|path| path.replace('\\', "/") == "settings.toml");
                if current_mode != ConfigurationMode::ReadWrite {
                    disable_all_runtime_policies(
                        sessions.as_ref(),
                        &external_launch,
                        &notifications,
                        &remote_suggestion_policy,
                    )
                    .await;
                } else if mode_changed || settings_changed {
                    reload_runtime_settings(
                        &preferences,
                        sessions.as_ref(),
                        &external_launch,
                        &notifications,
                        &remote_suggestion_policy,
                        &sftp_transfer_policy,
                    )
                    .await;
                }
            }
            ConfigurationChangeMessage::RescanRequired => {
                current_mode = changes.recovery_state().mode;
                if current_mode == ConfigurationMode::ReadWrite {
                    reload_runtime_settings(
                        &preferences,
                        sessions.as_ref(),
                        &external_launch,
                        &notifications,
                        &remote_suggestion_policy,
                        &sftp_transfer_policy,
                    )
                    .await;
                } else {
                    disable_all_runtime_policies(
                        sessions.as_ref(),
                        &external_launch,
                        &notifications,
                        &remote_suggestion_policy,
                    )
                    .await;
                }
            }
            ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => return,
        }
    }
}

/// Uniformly disable auto-reconnect, external launch, system notifications, and remote completion in non-writable modes.
///
/// @author kongweiguang
async fn disable_all_runtime_policies(
    sessions: &dyn SessionService,
    external_launch: &ExternalLaunchService,
    notifications: &DesktopNotificationService,
    remote_suggestion_policy: &RemoteSuggestionPolicy,
) {
    update_auto_reconnect_safely(sessions, false).await;
    update_external_launch_safely(external_launch, disabled_external_launch_settings());
    update_notification_settings_safely(notifications, disabled_notification_settings(), None);
    update_remote_suggestion_policy_safely(
        remote_suggestion_policy,
        disabled_remote_suggestion_policy(),
    );
}

/// External changes apply only the currently readable valid snapshot; on read failure or recovery state, do not keep using terminal notification policy.
///
/// @author kongweiguang
pub(super) async fn reload_runtime_settings(
    preferences: &PreferencesService,
    sessions: &dyn SessionService,
    external_launch: &ExternalLaunchService,
    notifications: &DesktopNotificationService,
    remote_suggestion_policy: &RemoteSuggestionPolicy,
    sftp_transfer_policy: &SftpTransferPolicyStore,
) {
    match preferences.load_settings().await {
        Ok(snapshot) => {
            let writable = preferences.recovery_state().mode == ConfigurationMode::ReadWrite;
            update_auto_reconnect_safely(
                sessions,
                writable && snapshot.settings.terminal.auto_reconnect,
            )
            .await;
            // The app may enter recovery state during async apply; a stale snapshot must not re-enable notifications or external entry points.
            let writable =
                writable && preferences.recovery_state().mode == ConfigurationMode::ReadWrite;
            update_external_launch_safely(
                external_launch,
                if writable {
                    snapshot.settings.external_launch
                } else {
                    disabled_external_launch_settings()
                },
            );
            update_notification_settings_safely(
                notifications,
                if writable {
                    snapshot.settings.desktop_notifications
                } else {
                    disabled_notification_settings()
                },
                writable.then_some(&snapshot.settings.terminal),
            );
            update_remote_suggestion_policy_safely(
                remote_suggestion_policy,
                RemoteSuggestionPolicy::new(writable),
            );
            if writable {
                update_sftp_transfer_policy_safely(sftp_transfer_policy, snapshot.settings.sftp);
            }
        }
        Err(error) => {
            update_auto_reconnect_safely(sessions, false).await;
            tracing::warn!(
                event = "DESKTOP_SETTINGS_RELOAD_FAILED",
                code = error.public_code().as_str()
            );
            tracing::warn!(
                event = "SFTP_POLICY_REMAINS_LAST_VALID",
                code = error.public_code().as_str()
            );
            update_external_launch_safely(external_launch, disabled_external_launch_settings());
            update_notification_settings_safely(
                notifications,
                disabled_notification_settings(),
                None,
            );
            update_remote_suggestion_policy_safely(
                remote_suggestion_policy,
                disabled_remote_suggestion_policy(),
            );
        }
    }
}

/// Commit a fully valid SFTP parameter snapshot to the queue-shared store, keeping a diagnosable cause on failure.
fn update_sftp_transfer_policy_safely(
    policy: &SftpTransferPolicyStore,
    settings: SftpPerformanceSettings,
) {
    if let Err(error) = policy.update(settings) {
        tracing::error!(
            event = "SFTP_TRANSFER_POLICY_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// Disable auto-reconnect asynchronously when config is unavailable, and wait for policy application before handling the next config change.
async fn update_auto_reconnect_safely(sessions: &dyn SessionService, enabled: bool) {
    if let Err(error) = sessions.set_auto_reconnect_enabled(enabled).await {
        tracing::error!(
            event = "TERMINAL_AUTO_RECONNECT_POLICY_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// Copy the new recovery-state hard gate into the provider's shared atomic without rewriting the user's source preference.
fn update_remote_suggestion_policy_safely(
    policy: &RemoteSuggestionPolicy,
    updated: RemoteSuggestionPolicy,
) {
    policy.set_runtime_available(updated.runtime_available());
}

/// The same settings snapshot updates global and terminal policy; if terminal policy cannot be updated, conservatively disable global notifications.
///
/// @author kongweiguang
fn update_notification_settings_safely(
    notifications: &DesktopNotificationService,
    settings: DesktopNotificationSettings,
    terminal: Option<&TerminalSettings>,
) {
    let terminal_result = match terminal {
        Some(terminal) => notifications.update_terminal_settings(terminal),
        None => notifications.clear_terminal_settings(),
    };
    let settings = if let Err(error) = terminal_result {
        tracing::error!(
            event = "TERMINAL_NOTIFICATION_SETTINGS_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
        disabled_notification_settings()
    } else {
        settings
    };
    if let Err(error) = notifications.update_settings(settings) {
        tracing::error!(
            event = "DESKTOP_NOTIFICATION_SETTINGS_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// Write policy update failures to safe diagnostics so the watcher thread does not silently keep stale startup behavior.
fn update_external_launch_safely(
    external_launch: &ExternalLaunchService,
    settings: ExternalLaunchSettings,
) {
    if let Err(error) = external_launch.update_settings(settings) {
        tracing::error!(
            event = "EXTERNAL_LAUNCH_SETTINGS_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

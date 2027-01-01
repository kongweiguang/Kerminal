//! 运行时设置初始化与配置变更热刷新逻辑；保证消费者始终应用同一份已校验快照。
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

/// 供 `install_external_plugins` 复用的一次性启动设置切片，避免冷启动二次读盘解析 `settings.toml`。
///
/// @author kongweiguang
pub(super) struct InitialPluginSettings {
    pub(super) theme_mode: ThemeMode,
    pub(super) plugin_catalog_url: String,
}

/// 初始运行时策略元组类型，与既有单元测试签名保持一致。
pub(super) type InitialRuntimeSettingsTuple = (
    ExternalLaunchSettings,
    DesktopNotificationSettings,
    Option<TerminalSettings>,
    RemoteSuggestionPolicy,
    SftpPerformanceSettings,
    bool,
);

/// 读取一次设置并同时投影出运行态策略与外部插件默认配置；失败时回退到禁用安全策略。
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
            // 只使用禁用外发、通知和自动重连的安全默认策略；不构造保存请求，
            // 因而不会把默认快照覆盖回受限或损坏的原 settings 文件。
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

/// 统一构造禁用外发、通知、远端补全和自动重连的默认运行时元组。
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

/// 使恢复态或损坏设置不能意外继续接收第三方启动参数。
fn disabled_external_launch_settings() -> ExternalLaunchSettings {
    ExternalLaunchSettings {
        enabled: false,
        accept_vendor_args: false,
        auto_open_sftp: false,
        disabled_tools: Vec::new(),
    }
}

/// 在只读恢复和解析失败时使用禁用状态，不让旧通知偏好继续触发系统弹窗。
fn disabled_notification_settings() -> DesktopNotificationSettings {
    DesktopNotificationSettings::default()
}

/// 配置恢复或校验失败时关闭远端补全，避免损坏配置继续触发 SSH/SFTP 探测。
fn disabled_remote_suggestion_policy() -> RemoteSuggestionPolicy {
    RemoteSuggestionPolicy::new(false)
}

/// 配置刷新 worker 共享同一份依赖快照，避免函数参数列表掩盖这些策略的协同关系。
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

/// 在唯一配置订阅上刷新所有依赖 settings.toml 的桌面策略。
///
/// 每次有效变更只加载一份经过 PreferencesService 校验的快照，避免消费者对磁盘各自解析或短暂分歧。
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

/// 统一停用非可写模式下的自动重连、外部启动、系统通知和远端补全策略。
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

/// 外部变更只应用当前可读的有效快照；读取失败或恢复态不继续沿用终端通知策略。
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
            // 异步应用期间可能已进入恢复态；旧快照不得重新启用通知或外部入口。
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

/// 将完整有效的 SFTP 参数快照提交给队列共享 store，失败时保留可诊断原因。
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

/// 配置不可用时异步关闭自动重连，并等待策略应用后再处理下一次配置变化。
async fn update_auto_reconnect_safely(sessions: &dyn SessionService, enabled: bool) {
    if let Err(error) = sessions.set_auto_reconnect_enabled(enabled).await {
        tracing::error!(
            event = "TERMINAL_AUTO_RECONNECT_POLICY_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// 将新的恢复态硬门禁复制到 provider 持有的共享原子值，不改写用户来源偏好。
fn update_remote_suggestion_policy_safely(
    policy: &RemoteSuggestionPolicy,
    updated: RemoteSuggestionPolicy,
) {
    policy.set_runtime_available(updated.runtime_available());
}

/// 同一设置快照更新全局与终端策略；终端策略无法更新时保守关闭全局通知。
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

/// 把策略更新失败写入安全诊断，避免 watcher 线程静默保持过期的启动行为。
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

//! Platform and path helpers for the desktop composition root, plus the read-only adapter for plugin workspace context.
//!
//! @author kongweiguang

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use kerminal_application::{
    AppError, AppResult, SessionService,
    connections::{SerialPortRepository, SerialPortService},
    platform::{DesktopNotificationService, NotificationPort},
    preferences::settings::TerminalSettings,
    updates::UpdateService,
    workspace::WorkspaceSessionService,
};
use kerminal_infrastructure::connections::serial::TokioSerialPortRepository;
use kerminal_platform::{file_clipboard::SystemFileClipboard, updater::CargoPackagerUpdater};
use kerminal_rdp::SystemRdpPlatformLauncher;
use kerminal_ui::McpStdioLaunchInfo;
use tokio_util::sync::CancellationToken;

/// PowerShell single-quoted literals escape by doubling single quotes; spaces and metacharacters in paths cannot alter command structure.
///
/// @author kongweiguang
pub(super) fn powershell_literal_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// If the composition root cannot resolve the current executable, hide the validator copy entry so no command can run the wrong program.
///
/// @author kongweiguang
pub(super) fn configuration_validator_command(
    executable: &Path,
    configuration_root: &Path,
) -> Option<String> {
    let executable = executable.to_str()?;
    let configuration_root = configuration_root.to_str()?;
    Some(format!(
        "& {} --validate-config {}",
        powershell_literal_argument(executable),
        powershell_literal_argument(configuration_root),
    ))
}

/// Turn a lexical path into an absolute path so external MCP subprocesses do not fall back to the original config root due to a different working directory.
///
/// @author kongweiguang
pub(super) fn normalized_absolute_path(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    Some(crate::config_root::normalize_path(&absolute))
}

/// Omit the env var for the default root with no explicit env override; a standalone root or explicit override always carries the current actual root.
///
/// @author kongweiguang
pub(super) fn mcp_config_root_override(
    configuration_root: &Path,
    default_root: Option<&Path>,
    environment_override: bool,
) -> Option<String> {
    let is_default = default_root.is_some_and(|default_root| {
        crate::config_root::paths_match(configuration_root, default_root)
    });
    if !environment_override && is_default {
        return None;
    }
    normalized_absolute_path(configuration_root)?
        .to_str()
        .map(str::to_owned)
}

/// Derive the bundled `kerminal-mcp` absolute path from the main executable's directory and close the loop by passing the current actual config root.
///
/// Strip the Windows `\\?\` verbatim prefix uniformly so external AI clients do not fail by passing verbatim paths directly to subprocesses.
///
/// @author kongweiguang
pub(super) fn mcp_stdio_launch_info(configuration_root: &Path) -> Option<McpStdioLaunchInfo> {
    let executable = std::env::current_exe().ok()?;
    let sibling =
        crate::config_root::normalize_path(&executable.parent()?.join(if cfg!(windows) {
            "kerminal-mcp.exe"
        } else {
            "kerminal-mcp"
        }));
    let executable_exists = sibling.is_file();
    let command = sibling.to_str()?.to_owned();
    let environment_override = std::env::var_os(crate::config_root::CONFIG_ROOT_ENV)
        .is_some_and(|value| !value.is_empty());
    let default_root = crate::config_root::ConfigRoot::default_root().ok();
    let config_root_override = mcp_config_root_override(
        configuration_root,
        default_root.as_deref(),
        environment_override,
    );
    Some(McpStdioLaunchInfo {
        command,
        config_root_override,
        executable_exists,
    })
}

/// Return None when the RDP external launcher fails; the caller keeps the built-in RDP session and skips the corresponding close resource.
///
/// @author kongweiguang
pub(super) fn build_rdp_platform(
    runtime_directory: Option<PathBuf>,
) -> Option<Arc<SystemRdpPlatformLauncher>> {
    let Some(runtime_directory) = runtime_directory else {
        tracing::warn!(
            event = "RDP_PLATFORM_UNAVAILABLE",
            code = "capability_not_supported",
        );
        return None;
    };
    match SystemRdpPlatformLauncher::new(runtime_directory) {
        Ok(platform) => Some(Arc::new(platform)),
        Err(error) => {
            tracing::warn!(
                event = "RDP_PLATFORM_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    }
}

/// A file clipboard construction failure only revokes that optional adapter; the error code stays in sanitized logs.
///
/// @author kongweiguang
pub(super) fn available_file_clipboard(
    clipboard: AppResult<SystemFileClipboard>,
) -> Option<SystemFileClipboard> {
    match clipboard {
        Ok(clipboard) => Some(clipboard),
        Err(error) => {
            tracing::warn!(
                event = "FILE_CLIPBOARD_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    }
}

/// An unavailable update source or recovery directory only disables update capability without escalating an optional directory failure to full-window recovery.
///
/// @author kongweiguang
pub(super) fn default_update_service(config_root: &Path) -> Option<UpdateService> {
    let settings = match crate::update_configuration::production_updater_settings() {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(
                event = "UPDATER_BUILD_CONFIGURATION_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    };
    match CargoPackagerUpdater::new(settings, config_root.join("updates").join("recovery")) {
        Ok(updater) => Some(UpdateService::new(Arc::new(updater))),
        Err(error) => {
            tracing::warn!(
                event = "UPDATER_RECOVERY_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    }
}

/// Serial port enumeration reuses the sole mature platform adapter; the service itself creates no runtime or thread pool.
///
/// @author kongweiguang
pub(super) fn create_serial_port_service() -> Arc<SerialPortService> {
    let repository: Arc<dyn SerialPortRepository> = Arc::new(TokioSerialPortRepository);
    Arc::new(SerialPortService::new(repository))
}

/// Inject the validated terminal policy before bridge subscription at startup so the first events do not use defaults.
///
/// @author kongweiguang
pub(super) fn build_notification_service(
    port: Arc<dyn NotificationPort>,
    settings: kerminal_application::preferences::settings::DesktopNotificationSettings,
    terminal: Option<&TerminalSettings>,
) -> AppResult<DesktopNotificationService> {
    let notifications = DesktopNotificationService::new(port, settings);
    if let Some(terminal) = terminal {
        notifications.update_terminal_settings(terminal)?;
    }
    Ok(notifications)
}

/// Aggregate the desktop persistent workspace document and shared session counts to provide a sanitized read-only summary for plugin `workspace.context`.
///
/// @author kongweiguang
pub(super) struct DesktopWorkspaceContextAdapter {
    pub(super) workspace_sessions: Option<WorkspaceSessionService>,
    pub(super) sessions: Arc<dyn SessionService>,
}

impl kerminal_application::plugin_host_api::PluginWorkspaceContextPort
    for DesktopWorkspaceContextAdapter
{
    /// Read the current workspace and active session counts on demand; strictly exclude credentials, environment variables, or command-line text.
    ///
    /// @author kongweiguang
    fn snapshot<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _plugin: &'life1 kerminal_domain::plugins::PluginId,
        _instance: Option<&'life2 kerminal_application::plugin_ports::PluginViewIdentity>,
        cancellation: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = AppResult<
                        kerminal_application::plugin_host_api::PluginWorkspaceContextSummary,
                    >,
                > + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("上下文读取已取消"));
            }
            let session_count = self
                .sessions
                .list(kerminal_application::sessions::SessionFilter {
                    owner: None,
                    target: None,
                })
                .await
                .map(|sessions| sessions.len())
                .unwrap_or(0);
            let mut summary =
                kerminal_application::plugin_host_api::PluginWorkspaceContextSummary {
                    summary: Some(format!("sessions={session_count}")),
                    ..Default::default()
                };
            let Some(workspace_sessions) = self.workspace_sessions.as_ref() else {
                return Ok(summary);
            };
            let kerminal_application::workspace::WorkspaceSessionLoad::Loaded { document, .. } =
                workspace_sessions.load(cancellation.clone()).await?
            else {
                return Ok(summary);
            };
            let Ok(snapshot) = document.workspace_snapshot() else {
                return Ok(summary);
            };
            let active_tab = snapshot
                .active_tab_id
                .as_ref()
                .and_then(|tab_id| snapshot.terminal_tabs.iter().find(|tab| tab.id() == tab_id));
            let focused_pane = snapshot
                .focused_pane_id
                .as_ref()
                .and_then(|pane_id| {
                    snapshot
                        .terminal_panes
                        .iter()
                        .find(|pane| &pane.id == pane_id)
                })
                .or_else(|| {
                    active_tab
                        .and_then(|tab| tab.terminal_layout())
                        .and_then(|layout| layout.pane_ids().into_iter().next())
                        .and_then(|pane_id| {
                            snapshot
                                .terminal_panes
                                .iter()
                                .find(|pane| pane.id == pane_id)
                        })
                });
            let target_host_id = |target: &kerminal_application::workspace::WorkspaceTargetRef| {
                match target {
                    kerminal_application::workspace::WorkspaceTargetRef::Ssh { host_id }
                    | kerminal_application::workspace::WorkspaceTargetRef::Telnet { host_id }
                    | kerminal_application::workspace::WorkspaceTargetRef::Serial { host_id }
                    | kerminal_application::workspace::WorkspaceTargetRef::DockerContainer {
                        host_id,
                        ..
                    }
                    | kerminal_application::workspace::WorkspaceTargetRef::PluginHost { host_id } => {
                        Some(host_id.as_str().to_owned())
                    }
                    kerminal_application::workspace::WorkspaceTargetRef::Local { .. }
                    | kerminal_application::workspace::WorkspaceTargetRef::Unavailable { .. } => {
                        None
                    }
                }
            };
            let active_host_id = focused_pane
                .and_then(|pane| {
                    pane.remote_host_id
                        .as_ref()
                        .map(|host_id| host_id.as_str().to_owned())
                        .or_else(|| pane.target.as_ref().and_then(target_host_id))
                })
                .or_else(|| {
                    active_tab.and_then(|tab| match tab {
                        kerminal_application::workspace::WorkspaceSessionTab::FileWorkspace {
                            target,
                            ..
                        }
                        | kerminal_application::workspace::WorkspaceSessionTab::WorkspaceFile {
                            target,
                            ..
                        } => target_host_id(target),
                        kerminal_application::workspace::WorkspaceSessionTab::SftpTransfer {
                            left_host_id,
                            right_host_id,
                            ..
                        } => left_host_id
                            .as_ref()
                            .or(right_host_id.as_ref())
                            .map(|host_id| host_id.as_str().to_owned()),
                        _ => None,
                    })
                });
            let selected_directory = focused_pane
                .and_then(|pane| pane.current_cwd.clone().or_else(|| pane.cwd.clone()))
                .or_else(|| {
                    active_tab.and_then(|tab| match tab {
                        kerminal_application::workspace::WorkspaceSessionTab::FileWorkspace {
                            state,
                            ..
                        } => state.active_path().map(str::to_owned),
                        kerminal_application::workspace::WorkspaceSessionTab::WorkspaceFile {
                            path,
                            ..
                        } => Some(path.clone()),
                        _ => None,
                    })
                });
            summary.active_tab_id = snapshot
                .active_tab_id
                .as_ref()
                .map(|id| id.as_str().to_owned());
            summary.active_tab_title = active_tab.map(|tab| tab.title().to_owned());
            summary.bound_target_id = focused_pane
                .map(|pane| pane.machine_id.clone())
                .or_else(|| snapshot.selected_machine_id.clone())
                .or_else(|| active_host_id.clone());
            summary.active_host_id = active_host_id;
            summary.selected_directory = selected_directory;
            summary.summary = Some(format!(
                "tabs={}, sessions={session_count}",
                snapshot.terminal_tabs.len()
            ));
            Ok(summary)
        })
    }
}

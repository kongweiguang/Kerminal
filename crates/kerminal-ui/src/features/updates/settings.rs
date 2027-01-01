//! Update state projections and restricted action entries needed by the About page in the settings dialog.
//!
//! @author kongweiguang

use gpui_kit::Context;

use super::{
    SettingsInstallStep, UpdatePanelState, UpdatesPanel, about::APP_VERSION, about::LICENSE_SPDX,
    can_check_for_updates, can_exit_after_install_failure, can_retry_host_install,
    settings_install_step,
};
use kerminal_application::updates::UpdateAvailability;

/// Semantic color classification of the top-bar update icon, mapped by the workbench to `ThemeTokens` tokens, avoiding bare color values crossing modules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TitlebarUpdateTone {
    Accent,
    Error,
}

/// Read-only view projection of the on-demand update icon at the top-right of the top bar; returns `None` when no hint is needed to keep the top bar free of resident noise.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TitlebarUpdateIndicator {
    pub(crate) tooltip: String,
    pub(crate) accessibility_label: String,
    pub(crate) tone: TitlebarUpdateTone,
}

/// The About page only consumes visible copy and available actions, never copying update transactions or download handles.
#[derive(Clone, Debug)]
pub(crate) struct AboutUpdateState {
    pub(crate) status: String,
    pub(crate) detail: String,
    pub(crate) can_check: bool,
    pub(crate) checking: bool,
    pub(crate) available: bool,
    pub(crate) can_install: bool,
    pub(crate) restarting: bool,
    pub(crate) failed: bool,
    pub(crate) up_to_date: bool,
    pub(crate) can_cancel: bool,
    pub(crate) cancelling: bool,
    pub(crate) can_retry_install: bool,
    pub(crate) can_exit_app: bool,
}

/// The About page only requests transactions the update panel already supports; restart and terminal-state recovery are delegated to the existing host install flow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AboutUpdateAction {
    Check,
    Install,
    Cancel,
    RetryInstall,
    ExitAfterFailure,
}

impl UpdatesPanel {
    /// Generates the state projection of the on-demand update button at the top-right of the top bar.
    ///
    /// Returns `Some` only when an update is available, a download/preparation/install is in progress, or an update exception needs handling;
    /// hidden in idle, foreground manual check, up-to-date, or unconfigured update source states, avoiding resident noise in the top bar.
    /// The 24-hour background silent recheck runs in an independent in-flight slot without tampering with an already discovered `Available` state, naturally flicker-free.
    ///
    /// @author kongweiguang
    pub(crate) fn titlebar_indicator(&self) -> Option<TitlebarUpdateIndicator> {
        let build = |zh: String, en: String, tone: TitlebarUpdateTone| TitlebarUpdateIndicator {
            tooltip: localized(&zh, &en),
            accessibility_label: localized(&zh, &en),
            tone,
        };
        let has_error = self.has_error_status();
        match &self.state {
            UpdatePanelState::Idle
            | UpdatePanelState::Checking
            | UpdatePanelState::NoUpdate
            | UpdatePanelState::Discarding(_) => None,
            UpdatePanelState::Available(candidate) => {
                let version = version_label(&candidate.version);
                if has_error {
                    Some(build(
                        format!("更新下载失败（{version}），点击前往关于页重试"),
                        format!("Update download failed ({version}) — click to open About"),
                        TitlebarUpdateTone::Error,
                    ))
                } else {
                    Some(build(
                        format!("发现新版本 {version}，点击前往关于页更新"),
                        format!("Update {version} available — click to open About"),
                        TitlebarUpdateTone::Accent,
                    ))
                }
            }
            UpdatePanelState::Downloading(candidate) => {
                let detail = download_detail(self.progress, &candidate.version);
                Some(build(
                    format!("正在下载更新 {detail}，点击查看进度"),
                    format!("Downloading update {detail} — click to view progress"),
                    TitlebarUpdateTone::Accent,
                ))
            }
            UpdatePanelState::ReadyToInstall(update) => {
                let version = version_label(&update.version);
                let tone = if has_error {
                    TitlebarUpdateTone::Error
                } else {
                    TitlebarUpdateTone::Accent
                };
                Some(build(
                    format!("新版本 {version} 已就绪，点击前往关于页安装"),
                    format!("Update {version} is ready to install — click to open About"),
                    tone,
                ))
            }
            UpdatePanelState::AwaitingInstallGuard(update) => {
                let version = version_label(&update.version);
                Some(build(
                    format!("正在准备安装更新 {version}"),
                    format!("Preparing update {version}"),
                    TitlebarUpdateTone::Accent,
                ))
            }
            UpdatePanelState::Installing(update) => {
                let version = version_label(&update.version);
                Some(build(
                    format!("正在安装更新 {version}"),
                    format!("Installing update {version}"),
                    TitlebarUpdateTone::Accent,
                ))
            }
            UpdatePanelState::RestartPending(update) => {
                let version = version_label(&update.version);
                Some(build(
                    format!("更新 {version} 已安装，等待重启"),
                    format!("Update {version} installed — restart pending"),
                    TitlebarUpdateTone::Accent,
                ))
            }
            UpdatePanelState::RestartFailed(update)
            | UpdatePanelState::HostRecoveryFailed { update, .. }
            | UpdatePanelState::StoppedUpdateFailed { update, .. } => {
                let version = version_label(&update.version);
                Some(build(
                    format!("更新安装需要处理（{version}），点击查看详情"),
                    format!("Update {version} requires attention — click for details"),
                    TitlebarUpdateTone::Error,
                ))
            }
        }
    }

    /// The About page keeps version, progress, and actionable failure information; details never repeat the status label.
    pub(crate) fn settings_projection(&self) -> AboutUpdateState {
        let idle_detail = if self.auto_check_enabled {
            localized(
                "后台自动检查已开启，也可随时手动检查更新。",
                "Automatic background checks are enabled; you can also check manually.",
            )
        } else {
            localized("手动检查更新。", "Check for updates manually.")
        };
        let mut projection = AboutUpdateState {
            status: localized("可检查", "Ready to check"),
            detail: idle_detail,
            can_check: false,
            checking: false,
            available: false,
            can_install: false,
            restarting: false,
            failed: false,
            up_to_date: false,
            can_cancel: matches!(
                &self.state,
                UpdatePanelState::Checking
                    | UpdatePanelState::Downloading(_)
                    | UpdatePanelState::ReadyToInstall(_)
                    | UpdatePanelState::Discarding(_)
            ),
            cancelling: self.cancel_requested
                || matches!(&self.state, UpdatePanelState::Discarding(_)),
            can_retry_install: can_retry_host_install(&self.state),
            can_exit_app: can_exit_after_install_failure(&self.state),
        };
        let updater_configured = self
            .service
            .as_ref()
            .is_some_and(|service| service.availability() == UpdateAvailability::Configured);
        let status_text = self.status_text();
        let has_error = self.has_error_status();

        match &self.state {
            UpdatePanelState::Idle => {
                if let Some(status) = status_text {
                    projection.status = idle_update_status_label(updater_configured, has_error);
                    projection.detail = status;
                    projection.failed = has_error;
                }
            }
            UpdatePanelState::Checking => {
                projection.status = localized("检查中", "Checking");
                projection.detail = status_text.unwrap_or_else(|| {
                    localized("正在检查 GitHub Releases。", "Checking GitHub Releases.")
                });
                projection.checking = true;
            }
            UpdatePanelState::NoUpdate => {
                projection.up_to_date = true;
                projection.status = localized("已是最新", "Up to date");
                projection.detail = status_text.unwrap_or_else(|| {
                    localized("已是最新版本。", "You are using the latest version.")
                });
            }
            UpdatePanelState::Available(candidate) => {
                projection.available = true;
                projection.status = if has_error {
                    localized("下载失败", "Download failed")
                } else {
                    localized("可更新", "Update available")
                };
                projection.detail =
                    status_text.unwrap_or_else(|| version_label(&candidate.version));
                projection.can_install = true;
                projection.failed = has_error;
            }
            UpdatePanelState::Downloading(candidate) => {
                projection.available = true;
                projection.status = localized("下载中", "Downloading");
                projection.detail = if self.cancel_requested {
                    status_text.unwrap_or_else(|| localized("正在取消…", "Cancelling…"))
                } else {
                    download_detail(self.progress, &candidate.version)
                };
            }
            UpdatePanelState::ReadyToInstall(update) => {
                projection.available = true;
                projection.status = localized("可安装", "Ready to install");
                projection.detail = status_text.unwrap_or_else(|| {
                    format!(
                        "{} {}。",
                        localized("已下载并验证版本", "Verified version"),
                        version_label(&update.version)
                    )
                });
                projection.can_install = true;
                projection.failed = has_error;
            }
            UpdatePanelState::AwaitingInstallGuard(update) => {
                projection.status = localized("准备安装", "Preparing install");
                projection.detail = status_text.unwrap_or_else(|| update.version.clone());
            }
            UpdatePanelState::Installing(update) => {
                projection.status = localized("安装中", "Installing");
                projection.detail = status_text.unwrap_or_else(|| update.version.clone());
            }
            UpdatePanelState::Discarding(update) => {
                projection.status = localized("清理中", "Discarding");
                projection.detail = status_text.unwrap_or_else(|| update.version.clone());
            }
            UpdatePanelState::RestartPending(update) => {
                projection.status = localized("等待重启", "Restart pending");
                projection.detail = status_text.unwrap_or_else(|| {
                    format!(
                        "{} {}。",
                        localized("版本已安装", "Installed version"),
                        version_label(&update.version)
                    )
                });
                projection.restarting = true;
            }
            UpdatePanelState::RestartFailed(update) => {
                projection.status = localized("重启失败", "Restart failed");
                projection.detail = status_text.unwrap_or_else(|| {
                    format!(
                        "{} {}。",
                        localized(
                            "版本已安装，请手动重新打开应用",
                            "Version installed; reopen the app manually:"
                        ),
                        version_label(&update.version)
                    )
                });
                projection.failed = true;
            }
            UpdatePanelState::HostRecoveryFailed { safe_message, .. } => {
                projection.status = localized("需要重新打开", "Reopen required");
                projection.detail = match status_text {
                    Some(status) => format!("{safe_message} {status}"),
                    None => safe_message.clone(),
                };
                projection.failed = true;
            }
            UpdatePanelState::StoppedUpdateFailed { update, .. } => {
                projection.status = localized("安装失败", "Install failed");
                projection.detail = status_text.unwrap_or_else(|| {
                    format!(
                        "{} {}。",
                        localized("版本", "Version"),
                        version_label(&update.version)
                    )
                });
                projection.failed = true;
            }
        }

        projection.can_check =
            settings_check_allowed(&self.state, updater_configured, self.is_busy());
        projection
    }

    /// Single-click install follows the original flow; cancel only affects checks, downloads, or signed packages not yet handed over; terminal-state recovery directly offers safe retry and exit entries.
    pub(crate) fn settings_action(&mut self, action: AboutUpdateAction, cx: &mut Context<Self>) {
        match action {
            AboutUpdateAction::Check => self.check_for_updates(cx),
            AboutUpdateAction::Cancel => match self.state {
                UpdatePanelState::Checking | UpdatePanelState::Downloading(_) => {
                    self.cancel_active_operation(cx)
                }
                UpdatePanelState::ReadyToInstall(_) => self.discard_download(cx),
                _ => {}
            },
            AboutUpdateAction::Install => match settings_install_step(&self.state) {
                SettingsInstallStep::DownloadThenInstall => {
                    let updater_configured = self.service.as_ref().is_some_and(|service| {
                        service.availability() == UpdateAvailability::Configured
                    });
                    if updater_configured {
                        self.settings_auto_install = true;
                        self.download_update(cx);
                    }
                }
                SettingsInstallStep::InstallVerified => self.request_install(cx),
                SettingsInstallStep::Ignore => {}
            },
            AboutUpdateAction::RetryInstall => self.retry_host_install(cx),
            AboutUpdateAction::ExitAfterFailure => self.exit_after_update_failure(cx),
        }
    }
}

/// Version numbers are uniformly prefixed with v, avoiding different presentation formats between candidate and current Cargo versions.
fn version_label(version: &str) -> String {
    if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    }
}

/// The status label already names the download phase; details only add the target version and current progress.
fn download_detail(
    progress: kerminal_application::updates::UpdateProgress,
    version: &str,
) -> String {
    let progress_text = match progress.total_bytes.filter(|total| *total > 0) {
        Some(total) => format!(
            "{}%",
            progress
                .received_bytes
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100)
        ),
        None => format!("{} B", progress.received_bytes),
    };
    format!("{} · {progress_text}", version_label(version))
}

/// Copy is generated in the current UI language at call time, with no stale-language cache surviving a language switch.
fn localized(zh: &str, en: &str) -> String {
    crate::locale::text(zh, en).to_string()
}

/// With a configured update source, check failure and retryable states are distinguished; network errors must never display as capability unavailable.
pub(super) fn idle_update_status_label(updater_configured: bool, failed: bool) -> String {
    match (updater_configured, failed) {
        (false, _) => localized("不可用", "Unavailable"),
        (true, true) => localized("失败", "Failed"),
        (true, false) => localized("可检查", "Ready to check"),
    }
}

/// Only for the About row to display the real running version and SPDX identifier, never freezing screenshot versions into configuration.
pub(crate) fn about_identity() -> (String, String) {
    (version_label(APP_VERSION), LICENSE_SPDX.to_owned())
}

/// The About page reuses the HTTPS repository URL already validated by the update panel, never trusting arbitrary package metadata URIs.
pub(crate) fn about_repository_url() -> Option<&'static str> {
    super::about::repository_url()
}

/// The check button only appears in idle states where no signed package would be discarded and no terminal state overwritten.
pub(super) fn settings_check_allowed(
    state: &UpdatePanelState,
    updater_configured: bool,
    busy: bool,
) -> bool {
    updater_configured && !busy && can_check_for_updates(state)
}

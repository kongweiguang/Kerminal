//! The update panel only submits application update use cases and hands install and restart intents back to the workbench root view.
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{Context, EventEmitter, Task};
use kerminal_application::{
    AppError, ApplicationTaskExecutor, PublicErrorCode,
    platform::{DesktopNotificationEvent, DesktopNotificationService, NotificationDisposition},
    updates::{
        DownloadedUpdate, DownloadedUpdateId, UpdateAvailability, UpdateCandidate,
        UpdateInstallDisposition, UpdateInstallResult, UpdateProgress, UpdateService,
    },
};
use tokio_util::sync::CancellationToken;

mod about;
mod auto_check;
mod render;
mod settings;

pub use auto_check::{AUTO_UPDATE_CHECK_INTERVAL, AUTO_UPDATE_CHECK_STARTUP_DELAY};
pub(crate) use settings::{
    AboutUpdateAction, TitlebarUpdateIndicator, TitlebarUpdateTone, about_identity,
    about_repository_url,
};

/// Independent in-flight handle for background silent auto checks, decoupled from foreground `UpdatePanelState::Checking`,
/// so the 24-hour periodic refresh never alters the candidate already shown on About, disables "Install", or erases manual check errors.
#[derive(Clone, Debug)]
struct InFlightAutoCheck {
    generation: u64,
    cancel: CancellationToken,
}

/// Stores update panel state and diagnostic reasons as a structured semantic enum, generating copy on demand in the current UI language at render and projection time,
/// eliminating stale-language strings when startup locale is not ready or when switching between Chinese and English at runtime, and keeping `is_error` always consistent with copy.
#[derive(Clone, Debug, Eq, PartialEq)]
enum UpdateStatusMessage {
    ServiceMissing,
    Unavailable(&'static str),
    Checking,
    DownloadingAndVerifying,
    Cancelling,
    CheckCancelled,
    UpToDate,
    DownloadVerified,
    DownloadCancelled,
    AwaitingInstallGuard,
    InstallCancelled,
    ServiceCurrentlyUnavailable,
    ClosingSessionsForInstall,
    Restarting,
    StoppedUpdateFailed {
        code: PublicErrorCode,
        outcome_unknown: bool,
    },
    RestartFailed {
        safe_message: String,
    },
    HostListenerRecoveryFailed,
    RetryingStoppedInstall,
    DiscardingStagedUpdate,
    StagedUpdateDiscarded,
    OperationError(PublicErrorCode),
}

impl UpdateStatusMessage {
    /// Reports whether this state carries an error semantic requiring warning or user intervention.
    ///
    /// @author kongweiguang
    pub(super) const fn is_error(&self) -> bool {
        matches!(
            self,
            Self::ServiceMissing
                | Self::Unavailable(_)
                | Self::ServiceCurrentlyUnavailable
                | Self::StoppedUpdateFailed { .. }
                | Self::RestartFailed { .. }
                | Self::HostListenerRecoveryFailed
                | Self::OperationError(_)
        )
    }

    /// Generates user-visible status copy on demand in the current global UI language.
    ///
    /// @author kongweiguang
    pub(super) fn text(&self) -> String {
        match self {
            Self::ServiceMissing => {
                localized("更新服务尚未装配。", "The update service is unavailable.")
            }
            Self::Unavailable(reason) => localized_unavailable(reason),
            Self::Checking => localized("正在检查更新…", "Checking for updates…"),
            Self::DownloadingAndVerifying => localized(
                "正在下载并验证更新包…",
                "Downloading and verifying the update…",
            ),
            Self::Cancelling => localized(
                "正在取消；等待当前请求收尾并释放资源…",
                "Cancelling; waiting for the current request to clean up…",
            ),
            Self::CheckCancelled => localized("更新检查已取消。", "Update check cancelled."),
            Self::UpToDate => localized("当前已是最新版本。", "Kerminal is up to date."),
            Self::DownloadVerified => localized(
                "更新包已下载并通过签名验证。",
                "The update was downloaded and its signature verified.",
            ),
            Self::DownloadCancelled => localized(
                "下载已取消，可以重新下载。",
                "Download cancelled. You can try again.",
            ),
            Self::AwaitingInstallGuard => localized(
                "正在等待工作区检查未保存内容…",
                "Waiting for the workspace unsaved-changes check…",
            ),
            Self::InstallCancelled => localized(
                "安装请求已取消，已下载的更新包仍可稍后处理。",
                "Installation was cancelled. The downloaded update is still available.",
            ),
            Self::ServiceCurrentlyUnavailable => localized(
                "更新服务当前不可用。",
                "The update service is currently unavailable.",
            ),
            Self::ClosingSessionsForInstall => localized(
                "已通过退出保护，正在关闭会话并准备安装…",
                "Exit checks passed. Closing sessions and preparing installation…",
            ),
            Self::Restarting => localized("应用正在重新启动。", "Kerminal is restarting."),
            Self::StoppedUpdateFailed {
                code,
                outcome_unknown: false,
            } => format!(
                "{} {}",
                localized_error_code(*code),
                localized(
                    "应用后台服务已停止；可重试安装，或退出并重新打开应用。",
                    "Application services are stopped. Retry installation, or exit and reopen the app.",
                )
            ),
            Self::StoppedUpdateFailed {
                code,
                outcome_unknown: true,
            } => format!(
                "{} {}",
                localized_error_code(*code),
                localized(
                    "应用后台服务已停止，更新结果未知。请退出应用，重新打开后检查更新。",
                    "Application services are stopped and the update result is unknown. Exit, reopen the app, and check for updates.",
                )
            ),
            Self::RestartFailed { safe_message } => format!(
                "{safe_message} {}",
                localized(
                    "更新已安装，请手动重新打开应用。",
                    "The update is installed. Please reopen the application manually.",
                )
            ),
            Self::HostListenerRecoveryFailed => localized(
                "单实例监听器未能恢复。请退出并人工重新打开应用。",
                "The single-instance listener could not be restored. Exit and reopen the application manually.",
            ),
            Self::RetryingStoppedInstall => localized(
                "后台服务已停止，正在请求安全重试…",
                "Application services are stopped. Requesting a safe retry…",
            ),
            Self::DiscardingStagedUpdate => {
                localized("正在释放暂存更新包…", "Discarding the staged update…")
            }
            Self::StagedUpdateDiscarded => {
                localized("暂存更新包已释放。", "The staged update was discarded.")
            }
            Self::OperationError(code) => localized_error_code(*code),
        }
    }
}

/// Install and restart actions requiring exit protection are handed to Root as typed intents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdatesEvent {
    InstallRequested {
        update_id: DownloadedUpdateId,
        version: String,
    },
    RetryInstallRequested {
        update_id: DownloadedUpdateId,
        version: String,
    },
    ExitAfterUpdateFailure {
        update_id: DownloadedUpdateId,
    },
}

#[derive(Clone, Debug)]
enum UpdatePanelState {
    Idle,
    Checking,
    NoUpdate,
    Available(UpdateCandidate),
    Downloading(UpdateCandidate),
    ReadyToInstall(DownloadedUpdate),
    AwaitingInstallGuard(DownloadedUpdate),
    Installing(DownloadedUpdate),
    Discarding(DownloadedUpdate),
    RestartPending(DownloadedUpdate),
    RestartFailed(DownloadedUpdate),
    HostRecoveryFailed {
        update: DownloadedUpdate,
        original_result: UpdateInstallResult,
        safe_message: String,
    },
    StoppedUpdateFailed {
        update: DownloadedUpdate,
        can_retry: bool,
    },
}

/// Only stores candidates and signed-package handles returned by the service; network, signature, and install logic stay in application/infra.
pub struct UpdatesPanel {
    service: Option<UpdateService>,
    notifications: Option<Arc<DesktopNotificationService>>,
    executor: ApplicationTaskExecutor,
    state: UpdatePanelState,
    progress: UpdateProgress,
    status: Option<UpdateStatusMessage>,
    notification_error_detail: Option<String>,
    pending_notification: Option<(u64, kerminal_application::updates::UpdateCandidateId)>,
    active_cancel: Option<CancellationToken>,
    cancel_requested: bool,
    /// Single-step install in the settings page awaits the current download receipt; only after signature verification succeeds does it continue to Root's install protection.
    settings_auto_install: bool,
    check_generation: u64,
    active_check_generation: Option<u64>,
    in_flight_auto_check: Option<InFlightAutoCheck>,
    /// Records candidate versions for which a system notification was already sent, avoiding repeated system notifications for the same version on periodic rechecks.
    last_notified_version: Option<String>,
    auto_check_enabled: bool,
    auto_check_startup_delay: Duration,
    auto_check_interval: Duration,
    auto_check_schedule_generation: u64,
    auto_check_task: Option<Task<()>>,
    about_license_expanded: bool,
}

impl EventEmitter<UpdatesEvent> for UpdatesPanel {}

impl UpdatesPanel {
    /// Accepts only the real service provided by the composition root; None explicitly presents the unconfigured state and never fakes "already up to date".
    pub fn new(service: Option<UpdateService>, executor: ApplicationTaskExecutor) -> Self {
        Self::with_notifications(service, executor, None)
    }

    /// Takes the shared notification service from the composition root, so the update panel never invents its own notification policy or bypasses user preferences.
    pub fn with_notifications(
        service: Option<UpdateService>,
        executor: ApplicationTaskExecutor,
        notifications: Option<Arc<DesktopNotificationService>>,
    ) -> Self {
        let status = match service.as_ref().map(UpdateService::availability) {
            Some(UpdateAvailability::Configured) => None,
            Some(UpdateAvailability::Unavailable { reason }) => {
                Some(UpdateStatusMessage::Unavailable(reason))
            }
            None => Some(UpdateStatusMessage::ServiceMissing),
        };
        Self {
            service,
            notifications,
            executor,
            state: UpdatePanelState::Idle,
            progress: UpdateProgress::default(),
            status,
            notification_error_detail: None,
            pending_notification: None,
            active_cancel: None,
            cancel_requested: false,
            settings_auto_install: false,
            check_generation: 0,
            active_check_generation: None,
            in_flight_auto_check: None,
            last_notified_version: None,
            auto_check_enabled: false,
            auto_check_startup_delay: AUTO_UPDATE_CHECK_STARTUP_DELAY,
            auto_check_interval: AUTO_UPDATE_CHECK_INTERVAL,
            auto_check_schedule_generation: 0,
            auto_check_task: None,
            about_license_expanded: false,
        }
    }

    /// Reports whether the current panel state carries an error semantic, for synchronized projection in the top bar and About page.
    ///
    /// @author kongweiguang
    pub(super) fn has_error_status(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(UpdateStatusMessage::is_error)
    }

    /// Renders status detail copy on demand in the current UI language.
    ///
    /// @author kongweiguang
    pub(super) fn status_text(&self) -> Option<String> {
        self.status.as_ref().map(UpdateStatusMessage::text)
    }

    /// Concatenates notification failure diagnostic copy on demand in the current UI language.
    ///
    /// @author kongweiguang
    pub(super) fn notification_error_text(&self) -> Option<String> {
        self.notification_error_detail.as_ref().map(|message| {
            format!(
                "{}：{message}",
                localized(
                    "系统通知发送失败，更新仍可在此面板查看",
                    "System notification failed; the update remains available in this panel",
                )
            )
        })
    }

    /// User explicitly clicked check; if a background silent check happens to be in flight, takes it over as a foreground manual check without issuing a duplicate request.
    ///
    /// @author kongweiguang
    pub fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        let Some(service) = &self.service else {
            return;
        };
        if service.availability() != UpdateAvailability::Configured {
            return;
        }
        if self.is_busy() || self.is_host_terminal() || !can_check_for_updates(&self.state) {
            return;
        }

        if let Some(in_flight) = self.in_flight_auto_check.take()
            && !in_flight.cancel.is_cancelled()
        {
            self.active_check_generation = Some(in_flight.generation);
            self.active_cancel = Some(in_flight.cancel);
            self.cancel_requested = false;
            self.notification_error_detail = None;
            self.pending_notification = None;
            self.status = Some(UpdateStatusMessage::Checking);
            self.state = UpdatePanelState::Checking;
            cx.notify();
            return;
        }

        let service = service.clone();
        let executor = self.executor.clone();
        let user_cancel = CancellationToken::new();
        self.check_generation = self.check_generation.wrapping_add(1);
        let check_generation = self.check_generation;
        self.active_check_generation = Some(check_generation);
        self.active_cancel = Some(user_cancel.clone());
        self.cancel_requested = false;
        self.notification_error_detail = None;
        self.pending_notification = None;
        self.status = Some(UpdateStatusMessage::Checking);
        self.state = UpdatePanelState::Checking;

        self.spawn_check_task(service, executor, user_cancel, check_generation, cx);
        cx.notify();
    }

    /// Performs one silent background probe without disturbing foreground UI; keeps the original `UpdatePanelState` and error context intact while in flight.
    ///
    /// @author kongweiguang
    pub(super) fn begin_automatic_check(&mut self, cx: &mut Context<Self>) {
        let Some(service) = &self.service else {
            return;
        };
        if service.availability() != UpdateAvailability::Configured {
            return;
        }
        if self.is_busy()
            || self.is_host_terminal()
            || !can_check_for_updates(&self.state)
            || self.in_flight_auto_check.is_some()
        {
            return;
        }
        if matches!(&self.state, UpdatePanelState::Available(_)) && self.has_error_status() {
            return;
        }

        let service = service.clone();
        let executor = self.executor.clone();
        let user_cancel = CancellationToken::new();
        self.check_generation = self.check_generation.wrapping_add(1);
        let check_generation = self.check_generation;
        self.in_flight_auto_check = Some(InFlightAutoCheck {
            generation: check_generation,
            cancel: user_cancel.clone(),
        });

        self.spawn_check_task(service, executor, user_cancel, check_generation, cx);
    }

    /// Dispatches check requests uniformly to the shared `ApplicationTaskExecutor`, routing completion by generation to foreground or silent receipt branches.
    ///
    /// @author kongweiguang
    fn spawn_check_task(
        &self,
        service: UpdateService,
        executor: ApplicationTaskExecutor,
        user_cancel: CancellationToken,
        check_generation: u64,
        cx: &mut Context<Self>,
    ) {
        let completion_cancel = user_cancel.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |application_cancel| async move {
                    service
                        .check_with_cancellation(user_cancel, application_cancel)
                        .await
                })
                .await;
            let was_cancelled = completion_cancel.is_cancelled();
            let _ = this.update(cx, |panel, cx| {
                panel.finish_check(result, was_cancelled, check_generation, cx);
            });
        })
        .detach();
    }

    /// Starts downloading an explicit candidate; progress is merged by the application subscription, so the UI never depends on Tokio channels.
    pub fn download_update(&mut self, cx: &mut Context<Self>) {
        let Some(service) = &self.service else {
            return;
        };
        if service.availability() != UpdateAvailability::Configured {
            return;
        }
        let UpdatePanelState::Available(candidate) = &self.state else {
            return;
        };

        let candidate = candidate.clone();
        let service = service.clone();
        let executor = self.executor.clone();
        self.cancel_in_flight_automatic_check();
        let user_cancel = CancellationToken::new();
        let operation_cancel = user_cancel.clone();
        let completion_cancel = user_cancel.clone();
        let (reporter, subscription) = UpdateService::progress_channel();
        self.active_cancel = Some(user_cancel.clone());
        self.cancel_requested = false;
        self.progress = UpdateProgress::default();
        self.status = Some(UpdateStatusMessage::DownloadingAndVerifying);
        self.state = UpdatePanelState::Downloading(candidate.clone());

        let progress_executor = executor.clone();
        let candidate_id = candidate.id;
        cx.spawn(async move |this, cx| {
            loop {
                let subscription = subscription.clone();
                let next = progress_executor
                    .run(move |cancel| async move { Ok(subscription.next(cancel).await) })
                    .await;
                let Ok(Some(progress)) = next else {
                    break;
                };
                let _ = this.update(cx, |panel, cx| {
                    panel.set_download_progress(candidate_id, progress, cx);
                });
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |application_cancel| async move {
                    service
                        .download_with_cancellation(
                            candidate.id,
                            operation_cancel,
                            application_cancel,
                            reporter,
                        )
                        .await
                })
                .await;
            let was_cancelled = completion_cancel.is_cancelled();
            let _ = this.update(cx, |panel, cx| {
                panel.finish_download(candidate, result, was_cancelled, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Cancels a check or download and keeps runtime state until the adapter finishes bounded cleanup, avoiding reporting "cancelled" in the UI while the background remains unmanaged.
    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) {
        let Some(cancel) = &self.active_cancel else {
            return;
        };
        if self.cancel_requested {
            return;
        }
        cancel.cancel();
        self.cancel_requested = true;
        self.status = Some(UpdateStatusMessage::Cancelling);
        cx.notify();
    }

    /// Install must first request dirty-editor exit protection from Root, never calling the platform installer directly inside the panel.
    pub fn request_install(&mut self, cx: &mut Context<Self>) {
        let UpdatePanelState::ReadyToInstall(update) = &self.state else {
            return;
        };
        let update = update.clone();
        self.state = UpdatePanelState::AwaitingInstallGuard(update.clone());
        self.status = Some(UpdateStatusMessage::AwaitingInstallGuard);
        cx.emit(UpdatesEvent::InstallRequested {
            update_id: update.id,
            version: update.version,
        });
        cx.notify();
    }

    /// When the user cancels in Root's dirty-state protection, returns to the installable state and preserves the signed handle for later handling.
    pub fn cancel_install_guard(&mut self, update_id: DownloadedUpdateId, cx: &mut Context<Self>) {
        let UpdatePanelState::AwaitingInstallGuard(update) = &self.state else {
            return;
        };
        if update.id != update_id {
            return;
        }
        self.state = UpdatePanelState::ReadyToInstall(update.clone());
        self.status = Some(UpdateStatusMessage::InstallCancelled);
        cx.notify();
    }

    /// Enters the desktop install state only after Root completes editor protection and workspace save, without invoking the installer.
    pub fn begin_host_install(
        &mut self,
        update_id: DownloadedUpdateId,
        cx: &mut Context<Self>,
    ) -> bool {
        let UpdatePanelState::AwaitingInstallGuard(update) = &self.state else {
            return false;
        };
        if update.id != update_id {
            return false;
        }
        let update = update.clone();
        if self.service.is_none() {
            self.state = UpdatePanelState::ReadyToInstall(update);
            self.status = Some(UpdateStatusMessage::ServiceCurrentlyUnavailable);
            cx.notify();
            return false;
        }
        self.state = UpdatePanelState::Installing(update.clone());
        self.status = Some(UpdateStatusMessage::ClosingSessionsForInstall);
        cx.notify();
        true
    }

    /// Desktop reports results after quiesce, install, and any necessary restart; failure states explicitly mark the background service as stopped.
    pub fn finish_host_install(
        &mut self,
        update_id: DownloadedUpdateId,
        result: UpdateInstallResult,
        cx: &mut Context<Self>,
    ) {
        if !listener_recovery_failure_matches(&self.state, update_id) {
            return;
        }
        let UpdatePanelState::Installing(update) = &self.state else {
            return;
        };
        let update = update.clone();
        let can_retry = result.can_retry();
        match result {
            UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired) => {
                self.state = UpdatePanelState::RestartPending(update);
                self.status = Some(UpdateStatusMessage::Restarting);
            }
            UpdateInstallResult::NotStarted(error) | UpdateInstallResult::FailedNoEffect(error) => {
                self.state = UpdatePanelState::StoppedUpdateFailed { update, can_retry };
                self.status = Some(UpdateStatusMessage::StoppedUpdateFailed {
                    code: error.public_code(),
                    outcome_unknown: false,
                });
            }
            UpdateInstallResult::OutcomeUnknown(error) => {
                self.state = UpdatePanelState::StoppedUpdateFailed {
                    update,
                    can_retry: false,
                };
                self.status = Some(UpdateStatusMessage::StoppedUpdateFailed {
                    code: error.public_code(),
                    outcome_unknown: true,
                });
            }
        }
        cx.notify();
    }

    /// When install completed but launching the new process failed, binds to the original download identity, never misreporting as install failure or safe retry.
    pub fn report_host_restart_failure(
        &mut self,
        update_id: DownloadedUpdateId,
        safe_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        if !restart_failure_matches(&self.state, update_id) {
            return;
        }
        let UpdatePanelState::RestartPending(update) = &self.state else {
            return;
        };
        self.state = UpdatePanelState::RestartFailed(update.clone());
        self.status = Some(UpdateStatusMessage::RestartFailed {
            safe_message: safe_message.into(),
        });
        cx.notify();
    }

    /// If the listener cannot recover after the Windows installer keeps the original process, keeps the install receipt and closes retry entry for the same handle.
    pub fn report_host_listener_recovery_failure(
        &mut self,
        update_id: DownloadedUpdateId,
        original_result: UpdateInstallResult,
        safe_message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let UpdatePanelState::Installing(update) = &self.state else {
            return;
        };
        if update.id != update_id {
            return;
        }
        let update = update.clone();
        self.finish_host_install(update_id, original_result.clone(), cx);
        self.state = UpdatePanelState::HostRecoveryFailed {
            update,
            original_result,
            safe_message: safe_message.into(),
        };
        self.status = Some(UpdateStatusMessage::HostListenerRecoveryFailed);
        cx.notify();
    }

    /// Reuse of the original handle is allowed only for failures that the port proves side-effect-free; retry goes straight to the already-quiesced desktop host.
    pub fn retry_host_install(&mut self, cx: &mut Context<Self>) {
        if !can_retry_host_install(&self.state) {
            return;
        }
        let UpdatePanelState::StoppedUpdateFailed { update, .. } = &self.state else {
            return;
        };
        let update = update.clone();
        self.state = UpdatePanelState::Installing(update.clone());
        self.status = Some(UpdateStatusMessage::RetryingStoppedInstall);
        cx.emit(UpdatesEvent::RetryInstallRequested {
            update_id: update.id,
            version: update.version,
        });
        cx.notify();
    }

    /// When the outcome is unknown, only allows exiting for manual handling, preventing the user from resending an uncertain commit to the installer.
    pub fn exit_after_update_failure(&mut self, cx: &mut Context<Self>) {
        if !can_exit_after_install_failure(&self.state) {
            return;
        }
        let update = match &self.state {
            UpdatePanelState::StoppedUpdateFailed { update, .. }
            | UpdatePanelState::HostRecoveryFailed { update, .. } => update,
            _ => return,
        };
        cx.emit(UpdatesEvent::ExitAfterUpdateFailure {
            update_id: update.id,
        });
        cx.notify();
    }

    /// Releases the staged signed package; on failure keeps visible state and lets the user retry discarding or re-requesting install.
    pub fn discard_download(&mut self, cx: &mut Context<Self>) {
        let UpdatePanelState::ReadyToInstall(update) = &self.state else {
            return;
        };
        let update = update.clone();
        let Some(service) = &self.service else {
            return;
        };
        let service = service.clone();
        let executor = self.executor.clone();
        self.state = UpdatePanelState::Discarding(update.clone());
        self.status = Some(UpdateStatusMessage::DiscardingStagedUpdate);

        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { service.discard(update.id).await })
                .await;
            let _ = this.update(cx, |panel, cx| panel.finish_discard(update, result, cx));
        })
        .detach();
        cx.notify();
    }

    /// Provides a busy check so rapid GPUI clicks cannot submit the same updater transition twice.
    fn is_busy(&self) -> bool {
        matches!(
            &self.state,
            UpdatePanelState::Checking
                | UpdatePanelState::Downloading(_)
                | UpdatePanelState::AwaitingInstallGuard(_)
                | UpdatePanelState::Installing(_)
                | UpdatePanelState::Discarding(_)
        )
    }

    /// Once desktop has taken over install or stopped background service, no further operations requiring the application executor may be submitted.
    fn is_host_terminal(&self) -> bool {
        matches!(
            &self.state,
            UpdatePanelState::RestartPending(_)
                | UpdatePanelState::RestartFailed(_)
                | UpdatePanelState::HostRecoveryFailed { .. }
                | UpdatePanelState::StoppedUpdateFailed { .. }
        )
    }

    /// Consumes a matching generation only once; handles foreground manual checks and background silent probes separately, so offline/refresh in the background never tampers with foreground operation context.
    ///
    /// @author kongweiguang
    fn finish_check(
        &mut self,
        result: kerminal_application::AppResult<Option<UpdateCandidate>>,
        was_cancelled: bool,
        check_generation: u64,
        cx: &mut Context<Self>,
    ) {
        if take_check_operation(
            &mut self.active_check_generation,
            &self.state,
            check_generation,
        ) {
            let was_cancelled = was_cancelled || self.cancel_requested;
            let notification_candidate = notification_candidate_for_check(&result, was_cancelled);
            self.active_cancel = None;
            self.cancel_requested = false;

            let should_notify = match result {
                Ok(_) if was_cancelled => {
                    self.state = UpdatePanelState::Idle;
                    self.status = Some(UpdateStatusMessage::CheckCancelled);
                    false
                }
                Ok(Some(candidate)) => {
                    self.last_notified_version = Some(candidate.version.clone());
                    self.state = UpdatePanelState::Available(candidate);
                    self.status = None;
                    true
                }
                Ok(None) => {
                    self.state = UpdatePanelState::NoUpdate;
                    self.status = Some(UpdateStatusMessage::UpToDate);
                    false
                }
                Err(error)
                    if was_cancelled && error.public_code() == PublicErrorCode::Cancelled =>
                {
                    self.state = UpdatePanelState::Idle;
                    self.status = Some(UpdateStatusMessage::CheckCancelled);
                    false
                }
                Err(error) => {
                    self.state = UpdatePanelState::Idle;
                    self.status = Some(UpdateStatusMessage::OperationError(error.public_code()));
                    false
                }
            };
            if should_notify && let Some(candidate) = notification_candidate {
                self.send_update_available_notification(candidate, check_generation, cx);
            }
            cx.notify();
            return;
        }

        if self
            .in_flight_auto_check
            .as_ref()
            .is_some_and(|probe| probe.generation == check_generation)
        {
            let in_flight = self.in_flight_auto_check.take();
            let was_cancelled =
                was_cancelled || in_flight.is_some_and(|probe| probe.cancel.is_cancelled());
            if was_cancelled
                || !self.auto_check_enabled
                || self.is_busy()
                || self.is_host_terminal()
                || !can_check_for_updates(&self.state)
                || (matches!(&self.state, UpdatePanelState::Available(_))
                    && self.has_error_status())
            {
                return;
            }

            match result {
                Ok(Some(candidate)) => {
                    let is_new_version =
                        self.last_notified_version.as_deref() != Some(candidate.version.as_str());
                    self.last_notified_version = Some(candidate.version.clone());
                    self.notification_error_detail = None;
                    self.pending_notification = None;
                    self.state = UpdatePanelState::Available(candidate.clone());
                    self.status = None;
                    if is_new_version {
                        self.send_update_available_notification(candidate, check_generation, cx);
                    }
                    cx.notify();
                }
                Ok(None) => {
                    self.notification_error_detail = None;
                    self.pending_notification = None;
                    self.state = UpdatePanelState::NoUpdate;
                    self.status = Some(UpdateStatusMessage::UpToDate);
                    cx.notify();
                }
                Err(_) => {
                    // On offline or transient errors, background silent probes leave everything untouched: preserving both the already discovered candidate and any earlier manual check error hint.
                }
            }
        }
    }

    /// Delivers notifications to the application's shared runtime; OS adapter failures only write separate diagnostics, never changing the candidate or check result.
    fn send_update_available_notification(
        &mut self,
        candidate: UpdateCandidate,
        check_generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(notifications) = self.notifications.clone() else {
            return;
        };
        let executor = self.executor.clone();
        let candidate_id = candidate.id;
        self.pending_notification = Some((check_generation, candidate_id));
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    notify_update_available(&notifications, &candidate.version).await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.finish_update_notification(check_generation, candidate_id, result, cx);
            });
        })
        .detach();
    }

    /// Keeps safe public copy for notification failures while ensuring late notification results never affect another candidate.
    fn finish_update_notification(
        &mut self,
        check_generation: u64,
        candidate_id: kerminal_application::updates::UpdateCandidateId,
        result: kerminal_application::AppResult<NotificationDisposition>,
        cx: &mut Context<Self>,
    ) {
        let pending = self.pending_notification;
        if pending != Some((check_generation, candidate_id)) {
            return;
        }
        self.pending_notification = None;
        if let Some(message) =
            update_notification_diagnostic(pending, check_generation, candidate_id, &result)
        {
            self.notification_error_detail = Some(message);
            cx.notify();
        }
    }

    /// Updates download progress only for the same candidate still displayed, ignoring stale subscription notifications.
    fn set_download_progress(
        &mut self,
        candidate_id: kerminal_application::updates::UpdateCandidateId,
        progress: UpdateProgress,
        cx: &mut Context<Self>,
    ) {
        if matches!(&self.state, UpdatePanelState::Downloading(candidate) if candidate.id == candidate_id)
        {
            self.progress = progress;
            cx.notify();
        }
    }

    /// When cancel races a success receipt, releases the signed handle so automatic entry into install protection never happens.
    fn finish_download(
        &mut self,
        candidate: UpdateCandidate,
        result: kerminal_application::AppResult<DownloadedUpdate>,
        was_cancelled: bool,
        cx: &mut Context<Self>,
    ) {
        let was_cancelled = was_cancelled || self.cancel_requested;
        let continue_to_install = take_settings_auto_install_after_download(
            &mut self.settings_auto_install,
            was_cancelled,
            &result,
        );
        self.active_cancel = None;
        self.cancel_requested = false;
        self.progress = UpdateProgress::default();
        match result {
            Ok(update) if was_cancelled => {
                self.state = UpdatePanelState::ReadyToInstall(update);
                self.discard_download(cx);
            }
            Ok(update) => {
                self.state = UpdatePanelState::ReadyToInstall(update);
                self.status = Some(UpdateStatusMessage::DownloadVerified);
            }
            Err(error) if was_cancelled && error.public_code() == PublicErrorCode::Cancelled => {
                self.state = UpdatePanelState::Available(candidate);
                self.status = Some(UpdateStatusMessage::DownloadCancelled);
            }
            Err(error) => {
                self.state = UpdatePanelState::Available(candidate);
                self.status = Some(UpdateStatusMessage::OperationError(error.public_code()));
            }
        }
        if continue_to_install {
            self.request_install(cx);
        }
        cx.notify();
    }

    /// Clears the package handle only when release succeeds; failure results keep a retryable reference.
    fn finish_discard(
        &mut self,
        update: DownloadedUpdate,
        result: kerminal_application::AppResult<()>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                self.state = UpdatePanelState::Idle;
                self.status = Some(UpdateStatusMessage::StagedUpdateDiscarded);
            }
            Err(error) => {
                self.state = UpdatePanelState::ReadyToInstall(update);
                self.status = Some(UpdateStatusMessage::OperationError(error.public_code()));
            }
        }
        cx.notify();
    }
}

impl Drop for UpdatesPanel {
    /// On panel close, cooperatively cancels foreground checks/downloads and any in-flight background silent probe; the shared executor still supervises background task cleanup.
    fn drop(&mut self) {
        if let Some(cancel) = &self.active_cancel {
            cancel.cancel();
        }
        if let Some(in_flight) = &self.in_flight_auto_check {
            in_flight.cancel.cancel();
        }
    }
}

/// Selects bilingual copy for the update UI via the workbench's shared locale, never probing the system language inside the feature.
fn localized(zh_cn: &str, en_us: &str) -> String {
    crate::locale::text(zh_cn, en_us).to_string()
}

/// Maps adapter unavailability reasons to concise bilingual hints without exposing source URLs or keys.
fn localized_unavailable(reason: &'static str) -> String {
    match reason {
        "此构建没有有效的更新源或签名公钥" => localized(
            "此构建没有有效的更新源或签名公钥。",
            "This build has no valid update feed or signing key.",
        ),
        "当前安装形态不支持应用内自动更新" => localized(
            "当前安装形态不支持应用内更新；可使用正式安装包或系统包管理器。",
            "Use an official installer or system package manager to update this installation.",
        ),
        "当前系统无法确定更新目标" => localized(
            "当前系统无法确定更新目标。",
            "The updater cannot determine this platform target.",
        ),
        _ => localized("当前更新能力不可用。", "Updates are currently unavailable."),
    }
}

/// Allows only one completion of the current checking generation; late or duplicate callbacks cannot emit another notification task.
fn take_check_operation(
    active_generation: &mut Option<u64>,
    state: &UpdatePanelState,
    requested_generation: u64,
) -> bool {
    if *active_generation != Some(requested_generation)
        || !matches!(state, UpdatePanelState::Checking)
    {
        return false;
    }
    *active_generation = None;
    true
}

/// Only an uncancelled check that actually returns a candidate may produce one update notification.
fn notification_candidate_for_check(
    result: &kerminal_application::AppResult<Option<UpdateCandidate>>,
    was_cancelled: bool,
) -> Option<UpdateCandidate> {
    if was_cancelled {
        return None;
    }
    result.as_ref().ok()?.as_ref().cloned()
}

/// Uses the notification service's own window state and policy, never duplicating settings filtering or blocking system calls in the UI.
async fn notify_update_available(
    notifications: &DesktopNotificationService,
    version: &str,
) -> kerminal_application::AppResult<NotificationDisposition> {
    let visibility = notifications.window_visibility()?;
    notifications
        .notify(
            DesktopNotificationEvent::UpdateAvailable {
                version: version.to_owned(),
                current_version: None,
                importance: None,
            },
            visibility,
        )
        .await
}

/// Keeps notification errors only for the same candidate still displayed, leaving check results and candidate state read-only.
fn update_notification_diagnostic(
    pending: Option<(u64, kerminal_application::updates::UpdateCandidateId)>,
    requested_generation: u64,
    candidate_id: kerminal_application::updates::UpdateCandidateId,
    result: &kerminal_application::AppResult<NotificationDisposition>,
) -> Option<String> {
    if pending != Some((requested_generation, candidate_id)) {
        return None;
    }
    result
        .as_ref()
        .err()
        .map(|error| error.public_message().to_owned())
}

/// Accepts only the download identity currently restarting, ignoring late or duplicate old install receipts from the host.
fn restart_failure_matches(state: &UpdatePanelState, requested: DownloadedUpdateId) -> bool {
    matches!(state, UpdatePanelState::RestartPending(update) if update.id == requested)
}

/// Listener-failure receipts may only override the same in-progress install, never late or unrelated receipts.
fn listener_recovery_failure_matches(
    state: &UpdatePanelState,
    requested: DownloadedUpdateId,
) -> bool {
    matches!(state, UpdatePanelState::Installing(update) if update.id == requested)
}

/// Allows retry with the same signed handle only for explicitly side-effect-free install failures.
fn can_retry_host_install(state: &UpdatePanelState) -> bool {
    matches!(
        state,
        UpdatePanelState::StoppedUpdateFailed {
            can_retry: true,
            ..
        }
    )
}

/// Update checks are allowed only in idle, no-update, and candidate states, preserving signed packages and all install terminal-state handles.
fn can_check_for_updates(state: &UpdatePanelState) -> bool {
    matches!(
        state,
        UpdatePanelState::Idle | UpdatePanelState::NoUpdate | UpdatePanelState::Available(_)
    )
}

/// Root's exit gate should accept exit requests only from failure states; other states expose no failure recovery actions.
fn can_exit_after_install_failure(state: &UpdatePanelState) -> bool {
    matches!(
        state,
        UpdatePanelState::StoppedUpdateFailed { .. } | UpdatePanelState::HostRecoveryFailed { .. }
    )
}

/// One click in the settings page accepts only candidate download or signed-package install; other states cannot override running transactions.
fn settings_install_step(state: &UpdatePanelState) -> SettingsInstallStep {
    match state {
        UpdatePanelState::Available(_) => SettingsInstallStep::DownloadThenInstall,
        UpdatePanelState::ReadyToInstall(_) => SettingsInstallStep::InstallVerified,
        _ => SettingsInstallStep::Ignore,
    }
}

/// Consumes a one-shot auto-install intent; after cancel or failure the intent is cleared and the next attempt must come from a new user action.
fn take_settings_auto_install_after_download(
    settings_install_requested: &mut bool,
    cancellation_requested: bool,
    result: &kerminal_application::AppResult<DownloadedUpdate>,
) -> bool {
    std::mem::take(settings_install_requested) && !cancellation_requested && result.is_ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettingsInstallStep {
    DownloadThenInstall,
    InstallVerified,
    Ignore,
}

/// Maps stable error categories to bilingual safe hints for the update scenario, never showing underlying URLs or paths.
fn localized_error_code(code: PublicErrorCode) -> String {
    let (zh_cn, en_us) = match code {
        PublicErrorCode::Invalid => ("更新请求无效。", "The update request is invalid."),
        PublicErrorCode::NotFound => (
            "更新包已不存在，请重新检查。",
            "The update package is no longer available. Check again.",
        ),
        PublicErrorCode::Unsupported => (
            "当前更新方式不受支持。",
            "This update method is not supported.",
        ),
        PublicErrorCode::Conflict => (
            "更新状态已变化，请重新检查。",
            "The update state changed. Check again.",
        ),
        PublicErrorCode::Cancelled => ("更新操作已取消。", "The update operation was cancelled."),
        PublicErrorCode::Timeout => (
            "更新操作超时，请重试。",
            "The update operation timed out. Try again.",
        ),
        _ => (
            "更新操作失败，请重试。",
            "The update operation failed. Try again.",
        ),
    };
    localized(zh_cn, en_us)
}

/// Extracts the public error code from `AppError` and generates a bilingual safe hint.
fn localized_error(error: &AppError) -> String {
    localized_error_code(error.public_code())
}

/// Keeps the original install classification after listener recovery failure, so the safe hint never hides the installer's actual receipt.
fn install_result_summary(result: &UpdateInstallResult) -> String {
    match result {
        UpdateInstallResult::Installed(_) => localized(
            "安装器报告更新已安装。",
            "The installer reported the update as installed.",
        ),
        UpdateInstallResult::NotStarted(error) => format!(
            "{} {}",
            localized("安装未启动。", "Installation did not start."),
            localized_error(error)
        ),
        UpdateInstallResult::FailedNoEffect(error) => format!(
            "{} {}",
            localized(
                "安装失败且未更改目标文件。",
                "Installation failed without changing the target."
            ),
            localized_error(error)
        ),
        UpdateInstallResult::OutcomeUnknown(error) => format!(
            "{} {}",
            localized("安装结果未知。", "The installation result is unknown."),
            localized_error(error)
        ),
    }
}

/// Projects byte counts into a UI summary without assuming the server always supplies package size.
fn format_progress(progress: UpdateProgress) -> String {
    match progress.total_bytes {
        Some(total) if total > 0 => {
            let percent = progress
                .received_bytes
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100);
            format!(
                "{percent}% · {} / {}",
                format_bytes(progress.received_bytes),
                format_bytes(total)
            )
        }
        _ => format!(
            "{} {}",
            localized("已接收", "Received"),
            format_bytes(progress.received_bytes)
        ),
    }
}

/// Displays progress in human-readable binary units, avoiding unnecessary raw byte counts in the UI.
fn format_bytes(value: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    match value {
        value if value >= GIB => format!("{:.1} GiB", value as f64 / GIB as f64),
        value if value >= MIB => format!("{:.1} MiB", value as f64 / MIB as f64),
        value if value >= KIB => format!("{:.1} KiB", value as f64 / KIB as f64),
        value => format!("{value} B"),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/updates.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/updates_cancel.rs"]
mod cancel_tests;

#[cfg(test)]
#[path = "../../../tests/unit/updates_auto_check.rs"]
mod auto_check_tests;

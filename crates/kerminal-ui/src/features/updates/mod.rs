//! 更新面板只提交 application 更新用例，并把安装与重启意图交还工作台根视图。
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

/// 后台静默自动检查的独立在途句柄；与前台 `UpdatePanelState::Checking` 解耦，
/// 确保 24 小时周期刷新不会篡改关于页已展示的可用更新、禁用「安装」按钮或抹掉手动检查错误。
#[derive(Clone, Debug)]
struct InFlightAutoCheck {
    generation: u64,
    cancel: CancellationToken,
}

/// 以结构化语义枚举保存更新面板状态与诊断原因，渲染与投影时按当前界面语言即时生成文案，
/// 从根源消除启动语言未就绪或运行期切换中英文后残留旧语言字符串，并保证 `is_error` 与文案恒一致。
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
    /// 判断该状态是否代表需要警示或用户介入的错误语义。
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

    /// 按当前全局界面语言即时生成用户可见状态文案。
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

/// 需要退出保护的安装和重启动作作为类型化意图交给 Root 处理。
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

/// 仅保存服务返回的候选与已验签包句柄；网络、签名和安装逻辑都留在 application/infra。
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
    /// 设置页单步安装等待当前下载回执；只在签名验证成功后继续 Root 安装保护。
    settings_auto_install: bool,
    check_generation: u64,
    active_check_generation: Option<u64>,
    in_flight_auto_check: Option<InFlightAutoCheck>,
    /// 记录已发送过系统通知的候选版本号，避免周期复检对同一版本重复弹出系统通知。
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
    /// 只接收组合根提供的真实服务；None 明确呈现未配置状态且绝不伪造“已是最新版”。
    pub fn new(service: Option<UpdateService>, executor: ApplicationTaskExecutor) -> Self {
        Self::with_notifications(service, executor, None)
    }

    /// 接收组合根共享的通知 service，避免更新面板另建通知策略或绕过用户偏好。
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

    /// 判断当前面板状态是否携带错误语义，供顶栏与关于页同步投影。
    ///
    /// @author kongweiguang
    pub(super) fn has_error_status(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(UpdateStatusMessage::is_error)
    }

    /// 按当前界面语言即时渲染状态详情文案。
    ///
    /// @author kongweiguang
    pub(super) fn status_text(&self) -> Option<String> {
        self.status.as_ref().map(UpdateStatusMessage::text)
    }

    /// 按当前界面语言即时拼接系统通知失败诊断文案。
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

    /// 用户显式点击检查；若恰逢后台静默检查在途，直接接管为前台手动检查而不重复发起请求。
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

    /// 发起一次不干扰前台 UI 的后台静默探测；在途期间保持原 `UpdatePanelState` 与错误现场不变。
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

    /// 统一投递检查请求至共享 `ApplicationTaskExecutor`，完成时按代次归属分发给前台或静默回执分支。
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

    /// 开始下载一个明确候选；进度由 application subscription 合并，UI 不依赖 Tokio 通道。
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

    /// 取消检查或下载并保留运行态直到适配器完成有界收尾，避免 UI 报已取消而后台仍无人管理。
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

    /// 安装必须先向 Root 请求 dirty-editor 退出保护，不在面板内直接调用平台安装器。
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

    /// 用户在 Root 脏状态保护中取消时退回可安装状态，保留已验签句柄供后续处理。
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

    /// 仅在 Root 完成编辑器保护和 workspace 保存后进入 desktop 安装状态，不调用安装器。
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

    /// desktop 完成 quiesce、安装及必要重启后回报结果；失败状态明确标记后台服务已停止。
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

    /// 安装已完成但新进程启动失败时绑定原下载身份，禁止误报成安装失败或安全重试。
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

    /// Windows 安装器保持原进程后若 listener 无法恢复，保留安装回执并关闭同句柄重试入口。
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

    /// 只允许对端口证明无副作用的失败复用原句柄；重试直达已quiesce的桌面宿主。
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

    /// 结果未知时只允许退出人工处理，避免用户误把不确定提交再次发送给安装器。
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

    /// 释放已验签暂存包；失败时保留可见状态并允许用户重试丢弃或重新请求安装。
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

    /// 提供 busy 检查以防 GPUI 连续点击重复提交同一个 updater transition。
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

    /// desktop 已接管安装或停止后台服务后禁止再次提交需要 application executor 的操作。
    fn is_host_terminal(&self) -> bool {
        matches!(
            &self.state,
            UpdatePanelState::RestartPending(_)
                | UpdatePanelState::RestartFailed(_)
                | UpdatePanelState::HostRecoveryFailed { .. }
                | UpdatePanelState::StoppedUpdateFailed { .. }
        )
    }

    /// 只消费匹配代次一次；分别处理前台手动检查与后台静默探测，避免后台离线或刷新篡改前台操作上下文。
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
                    // 后台静默探测遭遇离线或瞬时错误时完全保持原状：既保留已发现的候选版本，也不抹掉此前手动检查的错误提示。
                }
            }
        }
    }

    /// 将通知投递到应用共享 runtime；OS adapter 的失败只写单独诊断，不改候选或检查结果。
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

    /// 保留通知失败的安全公开文案，同时确保迟到通知结果不影响另一条候选。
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

    /// 只更新仍对应同一候选的下载进度，忽略过期订阅通知。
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

    /// 取消与成功回执竞争时释放已验签句柄，确保不会自动进入安装保护。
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

    /// 只有释放成功才清除包句柄；失败结果保留可重试引用。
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
    /// 面板关闭时协作取消前台检查/下载以及仍在途的后台静默探测；共享 executor 仍负责监督后台任务收尾。
    fn drop(&mut self) {
        if let Some(cancel) = &self.active_cancel {
            cancel.cancel();
        }
        if let Some(in_flight) = &self.in_flight_auto_check {
            in_flight.cancel.cancel();
        }
    }
}

/// 通过工作台共用 locale 选择更新界面的双语文案，不在 feature 内探测系统语言。
fn localized(zh_cn: &str, en_us: &str) -> String {
    crate::locale::text(zh_cn, en_us).to_string()
}

/// 把 adapter 的不可用原因映射成简洁双语提示，不暴露源地址或密钥。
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

/// 只允许当前 checking 代次完成一次；迟到或重复回调不能再发出通知任务。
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

/// 只有未取消且真实返回候选的检查才可产生一次更新提醒。
fn notification_candidate_for_check(
    result: &kerminal_application::AppResult<Option<UpdateCandidate>>,
    was_cancelled: bool,
) -> Option<UpdateCandidate> {
    if was_cancelled {
        return None;
    }
    result.as_ref().ok()?.as_ref().cloned()
}

/// 使用通知 service 自己的窗口状态和策略，不在 UI 复制设置过滤或阻塞系统调用。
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

/// 只为仍显示的同一候选保留通知错误；检查结果和候选状态保持只读不变。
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

/// 只接收当前正在重启的下载身份，忽略宿主迟到或重复的旧安装回执。
fn restart_failure_matches(state: &UpdatePanelState, requested: DownloadedUpdateId) -> bool {
    matches!(state, UpdatePanelState::RestartPending(update) if update.id == requested)
}

/// listener 失效回执只允许覆盖同一正在处理的安装，不接收迟到或无关回执。
fn listener_recovery_failure_matches(
    state: &UpdatePanelState,
    requested: DownloadedUpdateId,
) -> bool {
    matches!(state, UpdatePanelState::Installing(update) if update.id == requested)
}

/// 只对明确无副作用安装失败开放同一已验签句柄的重试。
fn can_retry_host_install(state: &UpdatePanelState) -> bool {
    matches!(
        state,
        UpdatePanelState::StoppedUpdateFailed {
            can_retry: true,
            ..
        }
    )
}

/// 更新检查只允许空闲、无更新和候选态，保留已验签包及所有安装终态句柄。
fn can_check_for_updates(state: &UpdatePanelState) -> bool {
    matches!(
        state,
        UpdatePanelState::Idle | UpdatePanelState::NoUpdate | UpdatePanelState::Available(_)
    )
}

/// Root 退出门禁只应从失败状态接受退出请求，其他状态不暴露失败恢复动作。
fn can_exit_after_install_failure(state: &UpdatePanelState) -> bool {
    matches!(
        state,
        UpdatePanelState::StoppedUpdateFailed { .. } | UpdatePanelState::HostRecoveryFailed { .. }
    )
}

/// 设置页一次点击只接受候选下载或已验签包安装，其他状态不能覆盖运行中的事务。
fn settings_install_step(state: &UpdatePanelState) -> SettingsInstallStep {
    match state {
        UpdatePanelState::Available(_) => SettingsInstallStep::DownloadThenInstall,
        UpdatePanelState::ReadyToInstall(_) => SettingsInstallStep::InstallVerified,
        _ => SettingsInstallStep::Ignore,
    }
}

/// 消费单次自动安装意图；取消或失败后清空意图，下一次尝试必须来自新的用户操作。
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

/// 把稳定错误类别映射成更新场景的双语安全提示，不展示底层 URL 或路径。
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

/// 从 `AppError` 提取公开错误码并生成双语安全提示。
fn localized_error(error: &AppError) -> String {
    localized_error_code(error.public_code())
}

/// 在 listener 恢复失败后保留原安装分类，避免安全提示遮住安装器的实际回执。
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

/// 把字节数投影为界面摘要，不依赖包大小一定可由服务端提供。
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

/// 使用人类可读的二进制单位显示进度，避免在界面暴露不必要的原始 byte 数。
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

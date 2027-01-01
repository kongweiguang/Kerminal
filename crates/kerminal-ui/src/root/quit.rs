//! The Root process exits, and the transaction is restarted for updates. The desktop combination root still responsible for actually closing resources.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, SharedString, Window,
    base::StyledExt as _,
    component::{
        Disableable as _,
        button::{Button, ButtonVariants as _},
        spinner::Spinner,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::{
    AppError,
    updates::{DownloadedUpdateId, UpdateInstallDisposition, UpdateInstallResult},
};

use super::updates::{GuardRequestResult, UpdateInstallRequest};
use super::{RootView, terminal_open};

#[path = "plugin_shutdown.rs"]
mod plugin_shutdown;

/// The total budget for exiting the service once is shared among all users; explicit retries are allowed to reallocate new deadlines.
const HOST_SHUTDOWN_BUDGET: Duration = Duration::from_secs(12);

/// Desired behavior when exiting the desktop, or after updates/rebootings. RootView handles both drafting and editing files with ease, ensuring no corrupted states are left behind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuitIntent {
    Exit,
    /// To make any changes, it is necessary to completely shut down the service first, and then restart it with the same configuration.
    RestartForExtensions,
    RestartForUpdate {
        version: String,
    },
}

/// The root window only reports to the desktop combination root after all users’ drafts and file editor gate operations are completed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RootViewEvent {
    /// Window creation is only performed by the desktop host, to prevent the Root from holding control over the platform factory.
    OpenNewWindow,
    /// The load is retained from the source window to the target. If it fails, the original session can be rolled back.
    DetachTabToNewWindow(super::DetachedTabTransfer),
    /// When the secondary window is moved back, it still requires confirmation by the host before the main window can receive it.
    MergeTabToPrimaryWindow(super::DetachedTabTransfer),
    /// The sub-window can only be destroyed after completing its own dirty state and resource management tasks.
    SecondaryWindowCloseReady {
        window_id: u64,
    },
    /// If the user cancels, the global exit for this round will be revoked, instead of waiting for a closure receipt that won’t actually occur.
    SecondaryWindowCloseCancelled {
        window_id: u64,
    },
    /// Global exit receipts are per-round. After cancellation, the old window receipts cannot be released for the next round of exits.
    SecondaryWindowCloseReadyForRound {
        window_id: u64,
        round_id: u64,
    },
    SecondaryWindowCloseCancelledForRound {
        window_id: u64,
        round_id: u64,
    },
    /// After any window submits the configuration changes, it will notify the desktop host to broadcast the changes to the remaining active windows, so that they can synchronize the snapshot and revision with each other.
    PreferencesCommitted,
    /// After any window submits changes to the host/group/import, it will notify the desktop host to broadcast the updates to all remaining active windows, so that the directories can be updated accordingly.
    HostDirectoryCommitted,
    /// The main window requests the host to coordinate the cleanup of the secondary window before it can be cleaned up irreversibly.
    CoordinateGlobalQuit {
        intent: QuitIntent,
        update_id: Option<DownloadedUpdateId>,
    },
    QuitReady {
        intent: QuitIntent,
        deadline: Instant,
    },
    InstallReady {
        update_id: DownloadedUpdateId,
        version: String,
        deadline: Instant,
    },
    RetryInstallReady {
        update_id: DownloadedUpdateId,
        version: String,
        deadline: Instant,
    },
}

/// The service lifecycle of the root window; after entry or shutdown attempts fail, only querying, cleaning up, and retrying are allowed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootHostLifecycle {
    Running,
    Stopping,
    StopFailed,
    StoppedUpdateFailed,
    OutcomeUnknown,
    RestartFailed,
    ListenerRecoveryFailed,
    Stopped,
}

/// Only those Running tasks that have not yet been completed can continue with the gate process from the regular receipts. Stopping tasks is driven by the CAS owner of the original workspace.
///
/// @author kongweiguang
pub(super) fn quit_preparation_is_running(
    lifecycle: RootHostLifecycle,
    host_shutdown_requested: bool,
) -> bool {
    lifecycle == RootHostLifecycle::Running && !host_shutdown_requested
}

/// Stopping before the host distributes it means that the original CAS still has the preparation process in progress. Any public emit entry can only wait for its receipt.
///
/// @author kongweiguang
fn workspace_quit_preparation_in_flight(
    lifecycle: RootHostLifecycle,
    host_shutdown_requested: bool,
) -> bool {
    lifecycle == RootHostLifecycle::Stopping && !host_shutdown_requested
}

/// It only projects the existing lifecycle; the cleanup requests and failure descriptions do not constitute a second set of business state machines.
struct HostShutdownPresentation {
    title: SharedString,
    detail: Option<SharedString>,
    retry_exit: bool,
    retry_restart: bool,
}

/// The cleanup of the hosts that have been distributed may be partially completed. To exit and retry, it is necessary to reuse the existing paths; normal services cannot be restored.
///
/// @author kongweiguang
fn can_retry_exit(lifecycle: RootHostLifecycle) -> bool {
    matches!(
        lifecycle,
        RootHostLifecycle::StopFailed
            | RootHostLifecycle::StoppedUpdateFailed
            | RootHostLifecycle::OutcomeUnknown
            | RootHostLifecycle::RestartFailed
            | RootHostLifecycle::ListenerRecoveryFailed
    )
}

/// Only the existing failed updates are projected; actual retries still involve dual checks for the panel and Root’s typed gate status.
///
/// @author kongweiguang
fn retryable_update_request(
    lifecycle: RootHostLifecycle,
    request: Option<&UpdateInstallRequest>,
) -> Option<&UpdateInstallRequest> {
    request.filter(|_| {
        matches!(
            lifecycle,
            RootHostLifecycle::StopFailed | RootHostLifecycle::StoppedUpdateFailed
        )
    })
}

/// Determine success or failure based on the host confirmation message. Retry the process, and avoid repeating the same mistakes from previous attempts, so that operations that have already been carried out are not marked as failures.
///
/// @author kongweiguang
/// It is necessary to distinguish between the exit caused by the main window being closed, and the stoppage caused by the closure of secondary windows. This helps prevent situations where the closure of secondary windows leads to an overall exit from the application.
///
/// @author kongweiguang
fn host_shutdown_presentation_for_role(
    requested: bool,
    lifecycle: RootHostLifecycle,
    intent: Option<&QuitIntent>,
    failure: Option<&SharedString>,
    is_secondary: bool,
) -> Option<HostShutdownPresentation> {
    use crate::locale::text;

    if !requested {
        return None;
    }
    let retry_exit = can_retry_exit(lifecycle);
    let title = if is_secondary {
        if retry_exit {
            text("窗口未能关闭", "Could not close window")
        } else {
            text("正在关闭窗口", "Closing window")
        }
    } else {
        match (lifecycle, intent) {
            (RootHostLifecycle::OutcomeUnknown, _) => {
                text("更新结果待确认", "Update result unknown")
            }
            (RootHostLifecycle::RestartFailed, _) => {
                text("Kerminal 未能重启", "Kerminal could not restart")
            }
            (_, Some(QuitIntent::RestartForUpdate { .. })) if retry_exit => {
                text("未能完成更新", "Could not update Kerminal")
            }
            (_, Some(QuitIntent::RestartForExtensions)) if retry_exit => {
                text("Kerminal 未能重启", "Kerminal could not restart")
            }
            (_, _) if retry_exit => text("Kerminal 未能退出", "Kerminal could not quit"),
            (_, Some(QuitIntent::RestartForUpdate { .. })) => {
                text("正在更新 Kerminal", "Updating Kerminal")
            }
            (_, Some(QuitIntent::RestartForExtensions)) => {
                text("正在重启 Kerminal", "Restarting Kerminal")
            }
            _ => text("正在退出 Kerminal", "Quitting Kerminal"),
        }
    };
    Some(HostShutdownPresentation {
        title,
        detail: failure.filter(|_| retry_exit).cloned(),
        retry_exit,
        retry_restart: !is_secondary
            && lifecycle == RootHostLifecycle::StopFailed
            && intent == Some(&QuitIntent::RestartForExtensions),
    })
}

/// Those who have been handed over to the host or those who clearly plan to fail cannot be hidden anymore; normal operations and user cancellations still follow the original tray policy.
///
/// @author kongweiguang
fn window_close_policy(
    requested: bool,
    tray_owner_installed: bool,
    preparation_blocked: bool,
) -> kerminal_application::platform::window_state::ClosePolicy {
    use kerminal_application::platform::window_state::{ClosePolicy, close_policy};
    if requested || preparation_blocked {
        ClosePolicy::RequestQuit
    } else {
        close_policy(tray_owner_installed)
    }
}

/// If the preparation fails, it only prevents the hidden status and retains the original error.
/// This does not mean that the host has stopped, nor does it indicate any intention to cancel the
/// delivery due to being late. In case of a successful result, a clear message will be displayed,
/// and the actual distribution still requires the usual confirmation process and the host's gate
/// control.
///
/// @author kongweiguang
fn workspace_quit_preparation_failure(
    result: &terminal_open::WorkspaceSnapshotSaveCompletion,
) -> Option<SharedString> {
    Some(match result {
        terminal_open::WorkspaceSnapshotSaveCompletion::Conflict => crate::locale::text(
            "工作区与另一窗口的修改冲突，退出或更新已取消。",
            "Workspace changes conflict with another window; exit or update was cancelled.",
        ),
        terminal_open::WorkspaceSnapshotSaveCompletion::ReadbackConfirmedUncommitted => {
            crate::locale::text(
                "工作区写入尚未提交，退出或更新已取消。",
                "Workspace changes were not committed; exit or update was cancelled.",
            )
        }
        terminal_open::WorkspaceSnapshotSaveCompletion::OutcomeUnknown => crate::locale::text(
            "无法确认工作区保存结果，退出或更新已取消。",
            "The workspace save result is unknown; exit or update was cancelled.",
        ),
        terminal_open::WorkspaceSnapshotSaveCompletion::Busy => crate::locale::text(
            "工作区仍有操作未完成，退出或更新已取消。",
            "Workspace operations are still pending; exit or update was cancelled.",
        ),
        terminal_open::WorkspaceSnapshotSaveCompletion::Failed(message) => message.clone(),
        terminal_open::WorkspaceSnapshotSaveCompletion::NoChanges
        | terminal_open::WorkspaceSnapshotSaveCompletion::Saved => return None,
    })
}

impl RootView {
    /// Reject this exit instead of canceling the original write: drafts, CAS operations, and
    /// unknown results are still held by the connection panel. After processing, users must
    /// re-enter to complete the operation. If the host editing dialog box is currently suspended
    /// due to a redirect to the settings page, immediately remove the suspension, hide the return
    /// button, and restore the dialog box’s focus. Ensure that any draft transactions that cause
    /// interruptions in exiting do not remain invisible. Do not create automatic renewal exit
    /// transactions to prevent the window being closed suddenly when the save receipt is delayed.
    ///
    /// @author kongweiguang
    fn cancel_quit_for_connection_changes(&mut self, cx: &mut Context<Self>) -> bool {
        let reason = self
            .connections_panel
            .as_ref()
            .and_then(|panel| panel.read(cx).quit_block_reason(cx));
        let Some(reason) = reason else {
            return false;
        };
        if self.connections_modal_suspended_for_preferences {
            self.connections_modal_suspended_for_preferences = false;
            self.preferences_panel
                .update(cx, |panel, cx| panel.set_return_to_host_editor(false, cx));
            if self.connections_modal_open {
                let window_handle = self.window_handle;
                cx.spawn(async move |this, cx| {
                    let _ = cx.update_window(window_handle, |_, window, app| {
                        let _ = this.update(app, |root, cx| {
                            if root.connections_modal_is_active()
                                && !root.connection_prompt_modal_open
                            {
                                let modal = root.connections_modal_focus_handle.clone();
                                window.focus(&modal, cx);
                                root.focus_connection_editor(window, cx);
                            }
                        });
                    });
                })
                .detach();
            }
        }
        self.cancel_pending_update_install(cx);
        self.pending_quit_intent = None;
        self.status = Some(reason.into());
        self.cancel_secondary_close(cx);
        cx.notify();
        true
    }

    /// Extract the verified handle from the accurate update intention. Cross-window coordination cannot rely solely on version strings.
    ///
    /// @author kongweiguang
    fn coordinated_update_id(&self, intent: &QuitIntent) -> Option<DownloadedUpdateId> {
        match intent {
            QuitIntent::RestartForUpdate { version } => self
                .pending_update_install
                .as_ref()
                .filter(|request| &request.version == version)
                .map(|request| request.update_id),
            QuitIntent::Exit | QuitIntent::RestartForExtensions => None,
        }
    }

    /// The update initiated by the secondary window must carry the same verified handle, and only after all gate closures are completed can it be handed over to the host.
    ///
    /// @author kongweiguang
    pub fn request_coordinated_quit(
        &mut self,
        intent: QuitIntent,
        update_id: Option<DownloadedUpdateId>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let QuitIntent::RestartForUpdate { version } = &intent {
            let Some(update_id) = update_id else {
                self.report_host_status("更新请求缺少已验证的安装包，请重新发起。", cx);
                return false;
            };
            if self.pending_update_install.as_ref().is_some_and(|request| {
                request.update_id != update_id || request.version != *version
            }) || self.update_install_guard.pending().is_some()
            {
                self.report_host_status("已有其他更新请求，请先完成或取消。", cx);
                return false;
            }
            self.pending_update_install = Some(UpdateInstallRequest {
                update_id,
                version: version.clone(),
            });
            self.delegated_update_install = true;
        }
        let accepted = self.request_quit(intent, cx);
        if !accepted && self.pending_quit_intent.is_none() && !self.host_shutdown_requested {
            self.cancel_pending_update_install(cx);
        }
        accepted
    }

    /// The source sub-window will release its own panel gate after submitting the request to the main window; canceling will not delete the downloaded installation package.
    ///
    /// @author kongweiguang
    pub fn finish_forwarded_quit(
        &mut self,
        update_id: Option<DownloadedUpdateId>,
        accepted: bool,
        cx: &mut Context<Self>,
    ) {
        if update_id.is_some_and(|id| {
            self.pending_update_install
                .as_ref()
                .is_some_and(|request| request.update_id == id)
        }) {
            self.cancel_pending_update_install(cx);
        }
        let message = if accepted {
            "退出请求已交由主窗口协调。"
        } else {
            "主窗口无法接收退出请求，请重试。"
        };
        self.report_host_status(message, cx);
    }

    /// Canceling the secondary window will retract the update handle that has not been distributed in the main window, preventing the panel from staying in a waiting state for confirmation.
    ///
    /// @author kongweiguang
    pub fn cancel_coordinated_quit(&mut self, intent: &QuitIntent, cx: &mut Context<Self>) {
        if matches!(intent, QuitIntent::RestartForUpdate { .. }) {
            self.cancel_pending_update_install(cx);
        }
        self.report_host_status("已取消退出，副窗口仍在使用。", cx);
    }

    /// When the cleanup is in progress, it should retain the intention to exit. The results written
    /// by the host or in the draft must be processed first. The results cannot be discarded by
    /// closing the window. For failed cleanup operations that have already been submitted, only
    /// existing exit attempts will be carried out, and the stopped services will not be re-called.
    ///
    /// @author kongweiguang
    pub fn request_quit(&mut self, intent: QuitIntent, cx: &mut Context<Self>) -> bool {
        if self.window_transfer_preparing.is_some() || self.pending_window_transfer.is_some() {
            self.status = Some("正在转移终端标签，请稍候再退出。".into());
            cx.notify();
            return false;
        }
        if self.custom_agent_manager.is_some() {
            self.request_close_custom_agent_manager(cx);
            self.status = Some(
                if self
                    .custom_agent_manager
                    .as_ref()
                    .is_some_and(|manager| manager.read(cx).is_busy())
                {
                    "请等待自定义 Agent 保存或读回完成，再退出"
                } else {
                    "请先处理自定义 Agent 草稿，再退出"
                }
                .into(),
            );
            cx.notify();
            return false;
        }
        if self.quit_ready_emitted || self.pending_quit_intent.is_some() {
            return false;
        }
        // The exit retry mechanism should remain in the current window’s cleanup path when the
        // running process is terminated (for example, when a secondary window stops due to
        // StopFailed). It must not be misinterpreted as leading to a CoordinateGlobalQuit, thereby
        // closing the entire application due to the cleanup performed by secondary_close.
        if self.host_lifecycle != RootHostLifecycle::Running {
            if can_retry_exit(self.host_lifecycle) && intent == QuitIntent::Exit {
                if matches!(self.window_role, super::WindowRole::Secondary { .. }) {
                    return self.retry_host_shutdown(cx);
                }
                self.pending_quit_intent = Some(QuitIntent::Exit);
                self.emit_quit_ready(cx);
                return true;
            }
            return false;
        }
        if matches!(self.window_role, super::WindowRole::Secondary { .. })
            && self.secondary_close.is_none()
        {
            let update_id = self.coordinated_update_id(&intent);
            cx.emit(RootViewEvent::CoordinateGlobalQuit { intent, update_id });
            return true;
        }
        if self.window_role == super::WindowRole::Primary
            && self
                .window_coordinator
                .as_ref()
                .is_some_and(|coordinator| coordinator.borrow().has_secondaries())
        {
            let update_id = self.coordinated_update_id(&intent);
            cx.emit(RootViewEvent::CoordinateGlobalQuit { intent, update_id });
            return true;
        }
        self.failed_quit_intent = None;
        if self.cancel_quit_for_connection_changes(cx) {
            return false;
        }
        self.cancel_plugin_host_open();
        self.pending_quit_intent = Some(intent);
        let preferences = self.preferences_panel.clone();
        if preferences.read(cx).is_workbench_layout_save_in_flight() {
            cx.notify();
            return false;
        }
        if !preferences.update(cx, |panel, cx| panel.request_quit(cx)) {
            return false;
        }
        self.continue_quit_after_preferences(cx)
    }

    /// Failure retains irreversible cleanup actions and independent errors. The status of ordinary tasks being delayed cannot cover up the entry points for retry exits.
    ///
    /// @author kongweiguang
    pub fn report_quit_failure(
        &mut self,
        intent: QuitIntent,
        safe_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if !self.quit_ready_emitted || self.quit_ready_intent.as_ref() != Some(&intent) {
            return;
        }
        self.quit_ready_emitted = false;
        self.quit_ready_intent = None;
        self.pending_quit_intent = None;
        self.failed_quit_intent = Some(intent);
        self.host_lifecycle = RootHostLifecycle::StopFailed;
        let safe_message = safe_message.into();
        self.host_failure_message = Some(safe_message.clone());
        self.status = Some(safe_message);
        cx.notify();
    }

    /// Provide a read-only view of the desktop’s lifecycle, so that we can avoid relying on text in the status bar to determine whether the service is still available.
    pub fn host_lifecycle(&self) -> RootHostLifecycle {
        self.host_lifecycle
    }

    /// When the StopFailed occurs, if the same cleanup intention is attempted again, the request details will be retained, and normal service calls will not be reopened.
    ///
    /// @author kongweiguang
    pub fn retry_host_shutdown(&mut self, cx: &mut Context<Self>) -> bool {
        if self.host_lifecycle != RootHostLifecycle::StopFailed {
            return false;
        }
        let Some(intent) = self.failed_quit_intent.clone() else {
            return false;
        };
        if !self.content_host.scopes().is_empty()
            || !self.plugin_tools.all_instance_contexts().is_empty()
        {
            self.begin_content_shutdown(intent, Instant::now() + HOST_SHUTDOWN_BUDGET, cx);
            return true;
        }
        if let QuitIntent::RestartForUpdate { version } = &intent {
            let Some(update) = self
                .pending_update_install
                .clone()
                .filter(|request| &request.version == version)
            else {
                return false;
            };
            if self.update_install_guard.pending().is_some() {
                self.finish_quit_after_content_shutdown(
                    QuitIntent::RestartForUpdate {
                        version: update.version,
                    },
                    Instant::now() + HOST_SHUTDOWN_BUDGET,
                    cx,
                );
                return true;
            }
            self.host_lifecycle = RootHostLifecycle::Stopping;
            self.plugin_commands.cancel();
            self.host_shutdown_requested = true;
            cx.emit(RootViewEvent::InstallReady {
                update_id: update.update_id,
                version: update.version,
                deadline: Instant::now() + HOST_SHUTDOWN_BUDGET,
            });
            cx.notify();
            return true;
        }
        self.pending_quit_intent = Some(intent);
        self.emit_quit_ready(cx);
        true
    }

    /// The cleanup before installation failed. The same verification handle and the original error remain intact. Retry the cleanup process instead of proceeding with the installation directly.
    ///
    /// @author kongweiguang
    pub fn report_update_quiesce_failure(
        &mut self,
        update_id: DownloadedUpdateId,
        version: &str,
        safe_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self.pending_update_install.as_ref() else {
            return;
        };
        if request.update_id != update_id || request.version != version {
            return;
        }
        let safe_message = safe_message.into();
        self.host_lifecycle = RootHostLifecycle::StopFailed;
        self.failed_quit_intent = Some(QuitIntent::RestartForUpdate {
            version: request.version.clone(),
        });
        self.status = Some(safe_message.clone());
        self.host_failure_message = Some(safe_message);
        self.quit_ready_emitted = false;
        self.quit_ready_intent = None;
        let error = AppError::infrastructure("更新安装前的应用服务收尾未完成");
        self.updates_panel.update(cx, |panel, cx| {
            panel.finish_host_install(update_id, UpdateInstallResult::NotStarted(error), cx);
        });
        cx.notify();
    }

    /// The installation receipt only updates the matching handle; those that have been stopped or with unknown results are still retained for separate reasons, and will never be marked as ready for continued operation.
    ///
    /// @author kongweiguang
    pub fn complete_update_install(
        &mut self,
        update_id: DownloadedUpdateId,
        result: UpdateInstallResult,
        cx: &mut Context<Self>,
    ) {
        if !self
            .pending_update_install
            .as_ref()
            .is_some_and(|request| request.update_id == update_id)
        {
            return;
        }
        self.host_failure_message = match &result {
            UpdateInstallResult::Installed(_) => None,
            UpdateInstallResult::NotStarted(error)
            | UpdateInstallResult::FailedNoEffect(error)
            | UpdateInstallResult::OutcomeUnknown(error) => {
                Some(error.public_message().to_owned().into())
            }
        };
        self.host_lifecycle = match &result {
            UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired) => {
                RootHostLifecycle::Stopping
            }
            UpdateInstallResult::NotStarted(_) | UpdateInstallResult::FailedNoEffect(_) => {
                RootHostLifecycle::StoppedUpdateFailed
            }
            UpdateInstallResult::OutcomeUnknown(_) => RootHostLifecycle::OutcomeUnknown,
        };
        self.updates_panel.update(cx, |panel, cx| {
            panel.finish_host_install(update_id, result, cx)
        });
        cx.notify();
    }

    /// The launch of the new process failed. It is necessary to document the exact circumstances and perform independent diagnostics. The results of regular task executions cannot be used to override the manual recovery procedures.
    ///
    /// @author kongweiguang
    pub fn report_update_restart_failure(
        &mut self,
        update_id: DownloadedUpdateId,
        version: &str,
        safe_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .pending_update_install
            .as_ref()
            .is_some_and(|request| request.update_id == update_id && request.version == version)
        {
            return;
        }
        self.host_lifecycle = RootHostLifecycle::RestartFailed;
        let safe_message = safe_message.into();
        self.host_failure_message = Some(safe_message.clone());
        self.status = Some(safe_message.clone());
        self.updates_panel.update(cx, |panel, cx| {
            panel.report_host_restart_failure(update_id, safe_message.to_string(), cx);
        });
        cx.notify();
    }

    /// When the update is rejected due to the gate being closed, the verification package must be returned to the panel. Only requests that actually start the cleanup process will remain in the host's recovery process.
    ///
    /// @author kongweiguang
    pub(super) fn handle_updates_event(
        &mut self,
        event: &crate::features::updates::UpdatesEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            crate::features::updates::UpdatesEvent::InstallRequested { update_id, version } => {
                let intent = QuitIntent::RestartForUpdate {
                    version: version.clone(),
                };
                if self.pending_quit_intent.as_ref() == Some(&intent)
                    && self
                        .pending_update_install
                        .as_ref()
                        .is_some_and(|request| request.update_id == *update_id)
                {
                    return;
                }
                if !quit_preparation_is_running(self.host_lifecycle, self.host_shutdown_requested)
                    || self.pending_quit_intent.is_some()
                {
                    self.updates_panel
                        .update(cx, |panel, cx| panel.cancel_install_guard(*update_id, cx));
                    return;
                }
                match self.update_install_guard.begin(*update_id, version.clone()) {
                    GuardRequestResult::Started | GuardRequestResult::AlreadyPending => {
                        self.delegated_update_install = false;
                        self.pending_update_install = self.update_install_guard.pending().cloned();
                        if !self.request_quit(intent, cx) && self.pending_quit_intent.is_none() {
                            self.cancel_pending_update_install(cx);
                        }
                    }
                    GuardRequestResult::Busy => {
                        self.updates_panel
                            .update(cx, |panel, cx| panel.cancel_install_guard(*update_id, cx));
                        self.status = Some(crate::locale::text(
                            "另一个更新请求正在处理，请稍后再试。",
                            "Another update request is already being handled. Try again shortly.",
                        ));
                    }
                }
            }
            crate::features::updates::UpdatesEvent::RetryInstallRequested {
                update_id,
                version,
            } => {
                let Some(request) = self.pending_update_install.as_ref() else {
                    return;
                };
                if request.update_id != *update_id || request.version != *version {
                    return;
                }
                match self.host_lifecycle {
                    RootHostLifecycle::StopFailed => {
                        if self.failed_quit_intent.as_ref()
                            == Some(&QuitIntent::RestartForUpdate {
                                version: version.clone(),
                            })
                        {
                            self.retry_host_shutdown(cx);
                        }
                    }
                    RootHostLifecycle::StoppedUpdateFailed => {
                        self.host_lifecycle = RootHostLifecycle::Stopping;
                        self.plugin_commands.cancel();
                        self.host_shutdown_requested = true;
                        cx.emit(RootViewEvent::RetryInstallReady {
                            update_id: *update_id,
                            version: version.clone(),
                            deadline: Instant::now() + HOST_SHUTDOWN_BUDGET,
                        });
                    }
                    _ => return,
                }
            }
            crate::features::updates::UpdatesEvent::ExitAfterUpdateFailure { update_id } => {
                if self
                    .pending_update_install
                    .as_ref()
                    .is_none_or(|request| request.update_id != *update_id)
                    || !matches!(
                        self.host_lifecycle,
                        RootHostLifecycle::StopFailed
                            | RootHostLifecycle::StoppedUpdateFailed
                            | RootHostLifecycle::OutcomeUnknown
                            | RootHostLifecycle::RestartFailed
                            | RootHostLifecycle::ListenerRecoveryFailed
                    )
                {
                    return;
                }
                self.pending_quit_intent = Some(QuitIntent::Exit);
                self.emit_quit_ready(cx);
            }
        }
        cx.notify();
        let _ = window;
    }

    /// Canceling only applies before the host distributes it; late confirmation cannot clear updates that have already been cleaned up or re-label applications as Running.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending_update_install(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested {
            return;
        }
        self.delegated_update_install = false;
        let Some(request) = self.pending_update_install.take() else {
            return;
        };
        self.update_install_guard.cancel(request.update_id);
        self.updates_panel.update(cx, |panel, cx| {
            panel.cancel_install_guard(request.update_id, cx)
        });
        self.pending_quit_intent = None;
        if self.host_lifecycle == RootHostLifecycle::Stopping && !self.quit_ready_emitted {
            self.host_lifecycle = RootHostLifecycle::Running;
        }
    }

    /// Only during the Running preparation phase can the layout be flushed after the gate is set
    /// up. The host drafts generated during the waiting period also need to be rechecked. If there
    /// are any failures, read-only issues, or conflicts, the process will be aborted, and the
    /// update requests will be retained. Users can check these requests again before proceeding
    /// further.
    ///
    /// @author kongweiguang
    pub(super) fn continue_quit_after_preferences(&mut self, cx: &mut Context<Self>) -> bool {
        if !quit_preparation_is_running(self.host_lifecycle, self.host_shutdown_requested) {
            return false;
        }
        if self.cancel_quit_for_connection_changes(cx) {
            return false;
        }
        let preferences = self.preferences_panel.clone();
        preferences.update(cx, |panel, cx| panel.flush_pending_workbench_layout(cx));
        let owner_has_pending = preferences.read(cx).has_pending_workbench_layout();
        if !super::workbench::workbench_layout_receipts_complete(
            &self.workbench_layout_intent,
            owner_has_pending,
        ) {
            if owner_has_pending && !preferences.read(cx).is_workbench_layout_save_in_flight() {
                self.cancel_pending_update_install(cx);
                self.pending_quit_intent = None;
                self.workbench_layout_save_error = Some(crate::locale::text(
                    "布局尚未保存；请通过状态栏在设置中读回、核对或明确重试后再次退出。",
                    "Layout is unsaved. Use the status bar to reload, verify or explicitly retry, then quit again.",
                ));
            }
            cx.notify();
            return false;
        }
        let Some(editor) = self.file_editor_workspace.as_ref() else {
            self.emit_quit_ready(cx);
            return true;
        };
        if editor.update(cx, |workspace, cx| workspace.request_quit(cx)) {
            self.emit_quit_ready(cx);
            true
        } else {
            false
        }
    }

    /// After the layout is completed, the editing tool cannot interrupt the original CAS intent
    /// during the stopping process. The host ownership will still be reviewed during the running
    /// phase until the layout is finalized. Retries after a failure to stop will not call the
    /// stopped services again.
    ///
    /// @author kongweiguang
    pub(super) fn emit_quit_ready(&mut self, cx: &mut Context<Self>) {
        if workspace_quit_preparation_in_flight(self.host_lifecycle, self.host_shutdown_requested) {
            return;
        }
        if self.host_lifecycle == RootHostLifecycle::Running
            && self.pending_quit_intent.is_some()
            && self.cancel_quit_for_connection_changes(cx)
        {
            return;
        }
        if self.host_lifecycle == RootHostLifecycle::Running
            && self.pending_quit_intent.is_some()
            && !super::workbench::workbench_layout_receipts_complete(
                &self.workbench_layout_intent,
                self.preferences_panel
                    .read(cx)
                    .has_pending_workbench_layout(),
            )
        {
            let _ = self.continue_quit_after_preferences(cx);
            return;
        }
        let Some(intent) = self.pending_quit_intent.take() else {
            return;
        };
        let update_request = match &intent {
            QuitIntent::RestartForUpdate { version } => self
                .pending_update_install
                .clone()
                .filter(|request| &request.version == version),
            QuitIntent::Exit | QuitIntent::RestartForExtensions => None,
        };
        if matches!(&intent, QuitIntent::RestartForUpdate { .. }) && update_request.is_none() {
            let message = crate::locale::text(
                "更新请求已失效，请重新发起更新。",
                "The update request is no longer valid. Start the update again.",
            );
            if self.host_shutdown_requested {
                self.fail_content_shutdown(intent, message, cx);
            } else {
                self.host_lifecycle = RootHostLifecycle::Running;
                self.status = Some(message);
                self.cancel_pending_update_install(cx);
                cx.notify();
            }
            return;
        }

        // Desktop retries after a failed/partial shutdown must not call application services again.
        if self.host_lifecycle != RootHostLifecycle::Running {
            let deadline = Instant::now() + HOST_SHUTDOWN_BUDGET;
            if self.content_host.scopes().is_empty()
                && self.plugin_tools.all_instance_contexts().is_empty()
            {
                self.emit_quit_ready_event(intent, deadline, cx);
            } else {
                self.begin_content_shutdown(intent, deadline, cx);
            }
            return;
        }
        // During the preparation for CAS, the original exit intention is retained. If the layout fails or the cancel operation is performed, it can be undone. However, if the exit is successful after being delayed, it cannot be recovered.
        self.pending_quit_intent = Some(intent.clone());
        if self.services.workspace_sessions.is_none() {
            let has_extension_tab =
                self.workspace_controller
                    .as_ref()
                    .is_some_and(|controller| {
                        controller.snapshot().terminal_tabs.iter().any(|tab| {
                        matches!(
                            tab,
                            kerminal_application::workspace::WorkspaceSessionTab::Extension { .. }
                        )
                    })
                    })
                    || self.content_host.scopes().iter().any(|scope| {
                        matches!(scope, crate::plugins::content::ContentScope::Tab(_))
                    });
            if has_extension_tab {
                self.finish_quit_after_workspace_save(
                    intent,
                    terminal_open::WorkspaceSnapshotSaveCompletion::Failed(crate::locale::text(
                        "扩展标签尚未保存，工作区持久化服务不可用。",
                        "Extension tabs are unsaved because workspace persistence is unavailable.",
                    )),
                    cx,
                );
                return;
            }
            self.finish_quit_after_workspace_save(
                intent,
                terminal_open::WorkspaceSnapshotSaveCompletion::NoChanges,
                cx,
            );
            return;
        }
        if self.workspace_load_pending {
            self.finish_quit_after_workspace_save(
                intent,
                terminal_open::WorkspaceSnapshotSaveCompletion::Busy,
                cx,
            );
            return;
        }

        self.host_lifecycle = RootHostLifecycle::Stopping;
        self.persist_workspace_snapshot_with_completion(
            move |root, result, cx| root.finish_quit_after_workspace_save(intent, result, cx),
            cx,
        );
    }

    /// The workspace CAS does not freeze the mouse pointer during cleanup. Before submitting to the
    /// host, review the host draft and layout to avoid delays in successful bypassing of
    /// user-written ownership. Only modify the lifecycle when the cleanup is still pending; do not
    /// disguise partially stopped applications as running ones.
    ///
    /// @author kongweiguang
    fn finish_quit_after_workspace_save(
        &mut self,
        intent: QuitIntent,
        result: terminal_open::WorkspaceSnapshotSaveCompletion,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested {
            return;
        }
        if self.pending_quit_intent.as_ref() != Some(&intent) {
            // This CAS is only in the preparation stage; after cancellation, it will not restart with a successful completion of the host cleanup.
            self.host_lifecycle = RootHostLifecycle::Running;
            cx.notify();
            return;
        }
        match result {
            terminal_open::WorkspaceSnapshotSaveCompletion::NoChanges
            | terminal_open::WorkspaceSnapshotSaveCompletion::Saved => {
                if self.cancel_quit_for_connection_changes(cx) {
                    self.host_lifecycle = RootHostLifecycle::Running;
                    return;
                }
                if !super::workbench::workbench_layout_receipts_complete(
                    &self.workbench_layout_intent,
                    self.preferences_panel
                        .read(cx)
                        .has_pending_workbench_layout(),
                ) {
                    self.host_lifecycle = RootHostLifecycle::Running;
                    self.pending_quit_intent = None;
                    // The new layout operation can still continue. If there is a real failure, the already verified update package will be returned to the panel.
                    if self.workbench_layout_save_error.is_none() {
                        if !self.request_quit(intent, cx) && self.pending_quit_intent.is_none() {
                            self.cancel_pending_update_install(cx);
                        }
                    } else {
                        self.cancel_pending_update_install(cx);
                    }
                    cx.notify();
                    return;
                }
                self.pending_quit_intent = None;
                self.begin_content_shutdown(intent, Instant::now() + HOST_SHUTDOWN_BUDGET, cx);
            }
            result => {
                let is_update = matches!(&intent, QuitIntent::RestartForUpdate { .. });
                let message = workspace_quit_preparation_failure(&result).unwrap_or_else(|| {
                    crate::locale::text(
                        "退出准备未完成，请核对未保存更改后重试。",
                        "Quit preparation did not finish; review unsaved changes and retry.",
                    )
                });
                self.pending_quit_intent = None;
                self.quit_ready_emitted = false;
                self.quit_ready_intent = None;
                self.failed_quit_intent = None;
                self.host_lifecycle = RootHostLifecycle::Running;
                if is_update {
                    self.cancel_pending_update_install(cx);
                }
                self.quit_preparation_failure = Some(message.clone());
                self.workspace_persistence_notice_dismissed = false;
                self.status = Some(message);
                self.cancel_secondary_close(cx);
                cx.notify();
            }
        }
    }

    /// After all owners have confirmed, the handle is updated and the same deadline is handed over to the desktop for cleanup.
    ///
    /// @author kongweiguang
    fn finish_quit_after_content_shutdown(
        &mut self,
        intent: QuitIntent,
        deadline: Instant,
        cx: &mut Context<Self>,
    ) {
        if let QuitIntent::RestartForUpdate { version } = &intent {
            let Some(request) = self
                .pending_update_install
                .clone()
                .filter(|request| &request.version == version)
            else {
                self.fail_update_after_content_shutdown(intent, cx);
                return;
            };
            if let Some(pending) = self.update_install_guard.pending() {
                if pending != &request {
                    self.fail_update_after_content_shutdown(intent, cx);
                    return;
                }
                let started = self.updates_panel.update(cx, |panel, cx| {
                    panel.begin_host_install(request.update_id, cx)
                });
                if !started {
                    self.fail_update_after_content_shutdown(intent, cx);
                    return;
                }
                if self.update_install_guard.approve(request.update_id) != Some(request.clone()) {
                    self.fail_update_after_content_shutdown(intent, cx);
                    return;
                }
            }
            self.pending_update_install = Some(request.clone());
            self.quit_ready_emitted = false;
            self.quit_ready_intent = None;
            self.host_lifecycle = RootHostLifecycle::Stopping;
            self.plugin_commands.cancel();
            self.host_shutdown_requested = true;
            self.quit_preparation_failure = None;
            cx.emit(RootViewEvent::InstallReady {
                update_id: request.update_id,
                version: request.version,
                deadline,
            });
            cx.notify();
            return;
        }
        self.emit_quit_ready_event(intent, deadline, cx);
    }

    /// The update request can be revoked before the cleanup is completed. When the content is closed, the failed state should be retained, and it cannot be assumed that the application is still running properly.
    ///
    /// @author kongweiguang
    fn fail_update_after_content_shutdown(&mut self, intent: QuitIntent, cx: &mut Context<Self>) {
        let message = crate::locale::text(
            "更新请求已失效，请退出后重新发起更新。",
            "The update request is no longer valid. Quit and start the update again.",
        );
        if self.host_shutdown_requested {
            self.fail_content_shutdown(intent, message, cx);
        } else {
            self.cancel_pending_update_install(cx);
            self.host_lifecycle = RootHostLifecycle::Running;
            self.status = Some(message);
            cx.notify();
        }
    }

    /// During distribution, it is necessary to record the fact that the task has been handed over to the host. Even if the cleanup fails, the canceled services cannot be reused again.
    ///
    /// @author kongweiguang
    fn emit_quit_ready_event(
        &mut self,
        intent: QuitIntent,
        deadline: Instant,
        cx: &mut Context<Self>,
    ) {
        self.quit_preparation_failure = None;
        self.host_lifecycle = RootHostLifecycle::Stopping;
        self.plugin_commands.cancel();
        self.host_shutdown_requested = true;
        self.quit_ready_emitted = true;
        self.quit_ready_intent = Some(intent.clone());
        cx.emit(RootViewEvent::QuitReady { intent, deadline });
    }

    /// The hidden panel may still contain the draft from the failed operation. The confirmation
    /// message must be visible, and the original identity of the user should be retained. Other
    /// modal windows or input fields will prevent this exit attempt. Only the cancel event from the
    /// queue will clear the previous intent, preventing old receipts from canceling new requests.
    ///
    /// @author kongweiguang
    pub(super) fn show_preferences_quit_confirmation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !quit_preparation_is_running(self.host_lifecycle, self.host_shutdown_requested)
            || self.pending_quit_intent.is_none()
        {
            return;
        }
        if self.connections_modal_is_active()
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
            || self.snippet_editor_modal_open
            || self.quick_open_modal_open
            || self.custom_agent_manager.is_some()
            || self.split_target_picker.read(cx).is_open()
            || self
                .workspace_tabs_view
                .read(cx)
                .is_create_target_picker_open()
        {
            self.preferences_panel
                .update(cx, |panel, cx| panel.cancel_quit(cx));
            self.status = Some(crate::locale::text(
                "请先处理当前弹框，再退出并检查设置草稿。",
                "Finish the current dialog, then quit again to review unsaved settings.",
            ));
            cx.notify();
            return;
        }
        self.open_preferences_tab(window, cx);
    }

    /// The decision to cancel the submission will only continue under the gate until the host distributes it. The cancellation receipt for late submissions cannot be revoked, and the cleanup of the resources already incurred cannot be undone.
    ///
    /// @author kongweiguang
    pub(super) fn handle_preferences_quit_result(
        &mut self,
        confirmed: bool,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested {
            return;
        }
        if !confirmed {
            self.cancel_pending_update_install(cx);
            self.pending_quit_intent = None;
            self.quit_preparation_failure = None;
            self.cancel_secondary_close(cx);
            return;
        }
        let _ = self.continue_quit_after_preferences(cx);
    }

    /// In the case of actual cleanup or preparation failures, explicit exit retries are performed for X times; the original errors cannot be hidden in the tray and thus remain accessible.
    ///
    /// @author kongweiguang
    pub(super) fn handle_window_close_request(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.window_role, super::WindowRole::Secondary { .. }) {
            self.request_secondary_window_close(None, window, cx);
            return;
        }
        let policy = window_close_policy(
            self.host_shutdown_requested,
            self.tray_owner_installed,
            self.quit_preparation_failure.is_some(),
        );
        if matches!(
            policy,
            kerminal_application::platform::window_state::ClosePolicy::HideToTray
        ) && window.supports_visibility_control()
        {
            if window.set_window_visibility(false).is_ok() {
                return;
            }
            self.report_host_status("窗口无法隐藏到托盘，正在检查是否可以安全退出", cx);
        }
        let _ = self.request_quit(QuitIntent::Exit, cx);
    }

    /// Only when the workspace is saved after a clear failure, the user can explicitly abandon the
    /// persistence of the workspace and continue with the normal cleanup process. In no case should
    /// the shutdown processes of content hosts, sessions, or desktop services be skipped, to avoid
    /// permanent inability to exit the application due to abnormal workspace saving.
    ///
    /// @author kongweiguang
    pub(super) fn quit_without_saving_workspace(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quit_preparation_failure.is_none()
            || self.host_shutdown_requested
            || self.quit_ready_emitted
            || self.pending_quit_intent.is_some()
        {
            return false;
        }
        if self.window_transfer_preparing.is_some() || self.pending_window_transfer.is_some() {
            self.status = Some("正在转移终端标签，请稍候再退出。".into());
            cx.notify();
            return false;
        }
        if self.host_lifecycle != RootHostLifecycle::Running {
            return self.request_quit(QuitIntent::Exit, cx);
        }
        if matches!(self.window_role, super::WindowRole::Secondary { .. })
            && self.secondary_close.is_none()
        {
            cx.emit(RootViewEvent::CoordinateGlobalQuit {
                intent: QuitIntent::Exit,
                update_id: None,
            });
            return true;
        }
        if self.window_role == super::WindowRole::Primary
            && self
                .window_coordinator
                .as_ref()
                .is_some_and(|coordinator| coordinator.borrow().has_secondaries())
        {
            cx.emit(RootViewEvent::CoordinateGlobalQuit {
                intent: QuitIntent::Exit,
                update_id: None,
            });
            return true;
        }
        self.cancel_pending_update_install(cx);
        self.quit_preparation_failure = None;
        self.failed_quit_intent = None;
        self.pending_quit_intent = None;
        self.begin_content_shutdown(QuitIntent::Exit, Instant::now() + HOST_SHUTDOWN_BUDGET, cx);
        true
    }

    /// Preparation failed. The regular workspace will be retained to handle the original close/save
    /// errors. Three options are provided: retry, abandon the save and exit, or continue using the
    /// system. The notification is displayed below the title bar (without overlapping with the
    /// macOS traffic light or window controls). It does not become modal, nor is it reused during
    /// the host lifecycle.
    ///
    /// @author kongweiguang
    pub(super) fn render_quit_preparation_failure(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let message = self.quit_preparation_failure.clone()?;
        let theme = crate::theme::ThemeTokens::current(window, cx);
        let actions_disabled = self.pending_quit_intent.is_some();
        Some(
            div()
                .id("quit-preparation-failure")
                .bg(theme.materials.panel)
                .text_color(theme.foreground)
                .border_b_1()
                .border_color(theme.border)
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(160.))
                        .text_size(theme.text_sm)
                        .text_color(theme.error)
                        .child(message),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            Button::new("quit-preparation-retry")
                                .compact()
                                .label(crate::locale::text("重试退出", "Retry quitting"))
                                .disabled(actions_disabled)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.request_quit(QuitIntent::Exit, cx);
                                })),
                        )
                        .child(
                            Button::new("quit-preparation-force-exit")
                                .compact()
                                .danger()
                                .label(crate::locale::text("放弃保存并退出", "Quit without saving"))
                                .disabled(actions_disabled)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.quit_without_saving_workspace(cx);
                                })),
                        )
                        .child(
                            Button::new("quit-preparation-cancel")
                                .compact()
                                .ghost()
                                .label(crate::locale::text("继续使用", "Keep working"))
                                .disabled(actions_disabled)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.quit_preparation_failure = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The cleanup phase only displays the operations that the user has selected and the recovery actions that can be performed. In reality, the actual resources are still handled by the original owner.
    ///
    /// @author kongweiguang
    pub(super) fn render_host_shutdown(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.host_shutdown_requested {
            return None;
        }
        let update_intent =
            self.pending_update_install
                .as_ref()
                .map(|request| QuitIntent::RestartForUpdate {
                    version: request.version.clone(),
                });
        let intent = self
            .quit_ready_intent
            .as_ref()
            .or(self.failed_quit_intent.as_ref())
            .or(update_intent.as_ref());
        let is_secondary = matches!(self.window_role, super::WindowRole::Secondary { .. });
        let presentation = host_shutdown_presentation_for_role(
            self.host_shutdown_requested,
            self.host_lifecycle,
            intent,
            self.host_failure_message.as_ref(),
            is_secondary,
        )?;
        if !self.host_shutdown_view_shown {
            window.focus(&self.focus_handle, cx);
            self.keybinding_runtime.clear_pending();
            self.host_shutdown_view_shown = true;
        }
        let theme = crate::theme::ThemeTokens::current(window, cx);
        let title_content = div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .px_3()
            .flex()
            .items_center()
            .text_color(theme.foreground)
            .child("Kerminal")
            .into_any_element();
        #[cfg(target_os = "windows")]
        let title_bar = super::windows_title_bar::windows_workbench_title_bar(
            title_content,
            None,
            theme.materials.chrome,
            theme,
            window,
        );
        #[cfg(not(target_os = "windows"))]
        let title_bar = {
            let root = cx.entity();
            gpui_kit::component::TitleBar::new()
                .h(px(36.))
                .bg(theme.materials.chrome)
                .on_close_window(move |_: &ClickEvent, window, app| {
                    root.update(app, |root, cx| root.handle_window_close_request(window, cx));
                })
                .child(title_content)
                .into_any_element()
        };
        let retry_update = if self.host_lifecycle == RootHostLifecycle::StopFailed
            && !matches!(intent, Some(QuitIntent::RestartForUpdate { .. }))
        {
            None
        } else {
            retryable_update_request(self.host_lifecycle, self.pending_update_install.as_ref())
                .cloned()
        };
        let has_operation_retry = presentation.retry_restart || retry_update.is_some();
        let mut actions = div().flex().flex_wrap().gap_2();
        if presentation.retry_restart {
            actions = actions.child(
                Button::new("host-shutdown-retry-restart")
                    .label(crate::locale::text("重试重启", "Retry restart"))
                    .tab_stop(true)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        if root.failed_quit_intent == Some(QuitIntent::RestartForExtensions) {
                            root.retry_host_shutdown(cx);
                        }
                    })),
            );
        }
        if let Some(request) = retry_update {
            actions = actions.child(
                Button::new("host-shutdown-retry-update")
                    .label(crate::locale::text("重试更新", "Retry update"))
                    .tab_stop(true)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if retryable_update_request(
                            root.host_lifecycle,
                            root.pending_update_install.as_ref(),
                        ) != Some(&request)
                        {
                            return;
                        }
                        if root.host_lifecycle == RootHostLifecycle::StopFailed {
                            if root.failed_quit_intent.as_ref()
                                != Some(&QuitIntent::RestartForUpdate {
                                    version: request.version.clone(),
                                })
                            {
                                return;
                            }
                            root.retry_host_shutdown(cx);
                            return;
                        }
                        if root.delegated_update_install
                            && root.host_lifecycle == RootHostLifecycle::StoppedUpdateFailed
                        {
                            root.host_lifecycle = RootHostLifecycle::Stopping;
                            cx.emit(RootViewEvent::RetryInstallReady {
                                update_id: request.update_id,
                                version: request.version.clone(),
                                deadline: Instant::now() + HOST_SHUTDOWN_BUDGET,
                            });
                            cx.notify();
                            return;
                        }
                        root.updates_panel
                            .update(cx, |panel, cx| panel.retry_host_install(cx));
                    })),
            );
        }
        if presentation.retry_exit {
            let exit = Button::new("host-shutdown-retry-exit").on_click(cx.listener(
                |root, _: &ClickEvent, _, cx| {
                    root.request_quit(QuitIntent::Exit, cx);
                },
            ));
            actions = actions.child(if has_operation_retry {
                exit.ghost().label(crate::locale::text("退出", "Quit"))
            } else if is_secondary {
                exit.label(crate::locale::text("重试关闭", "Retry closing"))
            } else {
                exit.label(crate::locale::text("重试退出", "Retry quitting"))
            });
        }
        Some(
            div()
                .id("host-shutdown-view")
                .size_full()
                .track_focus(&self.focus_handle)
                .key_context(crate::keybindings::KeybindingContext::App.as_gpui_identifier())
                .on_key_down(cx.listener(|root, event: &gpui_kit::KeyDownEvent, _, cx| {
                    if event.prefer_character_input {
                        root.keybinding_runtime.clear_pending();
                        return;
                    }
                    use super::keybindings::{KeybindingDispatch, KeybindingFocusScope};
                    match root.keybinding_runtime.dispatch(
                        &event.keystroke,
                        KeybindingFocusScope::App,
                        false,
                        false,
                        event.is_held,
                    ) {
                        KeybindingDispatch::Action(
                            crate::keybindings::KeybindingAction::ApplicationQuit,
                        ) => {
                            root.request_quit(QuitIntent::Exit, cx);
                            cx.stop_propagation();
                        }
                        KeybindingDispatch::Pending => cx.stop_propagation(),
                        _ => {}
                    }
                }))
                .flex()
                .flex_col()
                .bg(theme.materials.panel)
                .text_color(theme.foreground)
                .child(title_bar)
                .child(
                    div()
                        .id("host-shutdown-notice")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_6()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(rems(26.))
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .when(!presentation.retry_exit, |row| {
                                            row.child(div().flex_none().child(Spinner::new()))
                                        })
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_lg()
                                                .font_semibold()
                                                .child(presentation.title),
                                        ),
                                )
                                .when_some(presentation.detail, |body, detail| {
                                    body.child(
                                        div().text_sm().text_color(theme.muted).child(detail),
                                    )
                                })
                                .when(presentation.retry_exit, |body| body.child(actions)),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_quit_recovery.rs"]
mod tests;

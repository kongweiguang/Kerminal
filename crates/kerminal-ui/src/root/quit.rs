//! Root 退出与更新重启事务；桌面组合根仍负责实际资源关闭。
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

/// 内容与桌面服务共享一次退出的总预算；显式重试再分配新的绝对截止时间。
const HOST_SHUTDOWN_BUDGET: Duration = Duration::from_secs(12);

/// 桌面退出或更新重启的意图；RootView 统一完成草稿和编辑文件的脏状态保护。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuitIntent {
    Exit,
    /// 扩展变更需要完整关闭服务后以同一配置根重新启动。
    RestartForExtensions,
    RestartForUpdate {
        version: String,
    },
}

/// 根窗口仅在全部用户草稿与文件编辑器门禁完成后向桌面组合根报告。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RootViewEvent {
    /// 窗口创建只由桌面宿主执行，避免 Root 持有平台工厂。
    OpenNewWindow,
    /// 载荷由源窗口保留到目标确认，失败时可回滚原始会话。
    DetachTabToNewWindow(super::DetachedTabTransfer),
    /// 副窗口移回时仍由宿主确认主窗口接收。
    MergeTabToPrimaryWindow(super::DetachedTabTransfer),
    /// 副窗口完成自己的脏状态和资源门禁后才允许宿主销毁窗口。
    SecondaryWindowCloseReady {
        window_id: u64,
    },
    /// 用户取消会撤销本轮全局退出，而不是等待一个不会到达的关闭回执。
    SecondaryWindowCloseCancelled {
        window_id: u64,
    },
    /// 全局退出回执带轮次，取消后旧窗口回执不能放行新一轮退出。
    SecondaryWindowCloseReadyForRound {
        window_id: u64,
        round_id: u64,
    },
    SecondaryWindowCloseCancelledForRound {
        window_id: u64,
        round_id: u64,
    },
    /// 任一窗口提交设置变更后通知桌面宿主广播给其余存活窗口同步快照与 revision。
    PreferencesCommitted,
    /// 任一窗口提交主机/分组/导入变更后通知桌面宿主广播给其余存活窗口刷新目录。
    HostDirectoryCommitted,
    /// 主窗口在自身不可逆收尾之前请求宿主协调副窗口。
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

/// 根窗口的服务生命周期；进入停止失败后只允许查询、清理和安全重试。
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

/// 只有尚未派发收尾的 Running 可以从普通回执继续门禁；Stopping 由原 workspace CAS owner 驱动。
///
/// @author kongweiguang
pub(super) fn quit_preparation_is_running(
    lifecycle: RootHostLifecycle,
    host_shutdown_requested: bool,
) -> bool {
    lifecycle == RootHostLifecycle::Running && !host_shutdown_requested
}

/// Stopping 在宿主派发前表示原 CAS 仍拥有准备流程，任何公共 emit 入口都只能等待其回执。
///
/// @author kongweiguang
fn workspace_quit_preparation_in_flight(
    lifecycle: RootHostLifecycle,
    host_shutdown_requested: bool,
) -> bool {
    lifecycle == RootHostLifecycle::Stopping && !host_shutdown_requested
}

/// 只投影既有生命周期；收尾请求事实与失败正文不构成第二套业务状态机。
struct HostShutdownPresentation {
    title: SharedString,
    detail: Option<SharedString>,
    retry_exit: bool,
    retry_restart: bool,
}

/// 已派发的宿主收尾可能部分完成，退出重试必须复用既有路径，不能恢复普通服务。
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

/// 仅投影既有确定失败的原更新身份；真正重试仍交面板和 Root 的双重 typed 门禁判断。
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

/// 以宿主回执判断成功或失败。重试期间收起上次错误，避免将已经开始的操作仍显示为失败。
///
/// @author kongweiguang
/// 区分主窗口应用退出与副窗口单窗关闭的停止页文案，避免副窗口关闭失败误导为全局退出。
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

/// 已交给 host 或明确准备失败的退出不能再隐藏；普通运行和用户取消仍使用原托盘策略。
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

/// 准备失败只阻止隐藏并保留原错，不表示 host 已停止，也不持有可被迟到回执重放的退出意图。
/// 成功结果清空提示，实际派发仍须走原有确认和宿主门禁。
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
    /// 拒绝本次退出而不是取消原写入：草稿、CAS 与未知结果仍由连接面板持有，处理后须由用户重新退出。
    /// 若主机编辑弹框当前因跳转设置页而被挂起，立即解除挂起、隐藏返回条并聚焦恢复弹框，绝不让阻断退出的草稿停在不可见状态。
    /// 不创建自动续跑的退出事务，防止迟到保存回执突然关闭用户正在操作的窗口。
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

    /// 从准确的更新意图提取已验证句柄，跨窗口协调不能只传版本字符串。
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

    /// 副窗口发起的更新携带同一已验证句柄，主窗口才能在所有关闭门禁完成后交给宿主。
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

    /// 源副窗口将更新请求交给主窗口后释放自己的面板门禁；取消不会删除已下载的安装包。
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

    /// 副窗口取消会撤回主窗口尚未派发的更新句柄，避免下载面板停在等待确认状态。
    ///
    /// @author kongweiguang
    pub fn cancel_coordinated_quit(&mut self, intent: &QuitIntent, cx: &mut Context<Self>) {
        if matches!(intent, QuitIntent::RestartForUpdate { .. }) {
            self.cancel_pending_update_install(cx);
        }
        self.report_host_status("已取消退出，副窗口仍在使用。", cx);
    }

    /// 布局真正在途时保留退出意图等收据；主机写入或草稿须先处理，不能以关闭窗口丢弃结果核对所有权。
    /// 已提交收尾的失败终态只走既有退出重试，不重新调用已停服务。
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
        // 已离开 Running（例如副窗口 StopFailed）时的退出重试必须留在当前窗口收尾路径，
        // 绝不能因 secondary_close 已清空而误升级为 CoordinateGlobalQuit 关闭整个应用。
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

    /// 失败保留不可逆的收尾事实和独立原错，普通任务迟到状态不能掩盖重试退出入口。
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

    /// 给 desktop 一个只读生命周期视图，避免它从状态栏文字推断服务是否仍可用。
    pub fn host_lifecycle(&self) -> RootHostLifecycle {
        self.host_lifecycle
    }

    /// StopFailed 后重试同一收尾意图时保留请求事实，不重新开放普通服务调用。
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

    /// 安装前收尾失败保留同一验签句柄及独立原错，Retry 重新收尾而非直接安装。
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

    /// 安装回执只更新匹配句柄；已停止和结果未知仍保留独立原因，绝不投影为可继续工作。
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

    /// 新进程启动失败保留确定事实和独立诊断，普通任务回执不能覆盖手动恢复指引。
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

    /// 更新被准备门禁拒绝时将验签包交还面板；只有实际开始收尾的请求才留在宿主恢复流程。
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

    /// 取消只适用于宿主派发前；迟到确认不能清除已进入收尾的更新身份或将应用重新标为 Running。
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

    /// 只有 Running 准备阶段可在设置门禁通过后 flush 布局；等待确认期间产生的主机草稿也须重新检查。
    /// 无法发送的失败/只读/冲突队列中止本次退出并保留更新请求，用户核对后再次退出。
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

    /// 编辑器等迟到确认不能在 Stopping 抢走原 CAS 意图；Running 仍复查主机所有权并等布局末收据。
    /// 停止失败后的重试不再调用已停止的服务。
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
        // CAS 准备期间保留原退出意图；布局失败/明确取消可以撤销它，迟到成功不能复活退出。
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

    /// workspace CAS 不冻结鼠标回执；提交宿主前复查主机草稿与布局，避免迟到成功绕过用户写入所有权。
    /// 只在尚未派发宿主收尾时修改生命周期，不能将部分停止的应用伪装成 Running。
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
            // 本次 CAS 仅属准备阶段；取消后不以迟到成功重新开始 host 收尾。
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
                    // 新布局操作仍可继续等待，真实失败则把已验签的更新包交还面板。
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

    /// 内容 owner 全部确认后才消费更新句柄，并把同一截止时间交给桌面收尾。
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

    /// 收尾前可撤销更新请求；内容已关闭时保留停止失败态，不能假装应用仍完整运行。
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

    /// 派发时单调记录已交给宿主的事实；即使收尾失败，也不能重新使用已取消的服务。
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

    /// 隐藏面板仍可能持有失败后的草稿，退出确认必须可见且保留原退出身份。
    /// 其它模态占用呈现或按键入口时取消本次退出；只由排队的取消事件清理原意图，防止旧回执撤销新请求。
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

    /// 丢稿决定只在宿主派发前继续门禁；迟到的取消回执不能撤销已经发生的资源收尾。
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

    /// 实际收尾或准备失败后的 X 只走显式退出重试；失败原错不能因隐藏到托盘而失去入口。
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

    /// 仅在退出准备工作区保存已明确失败时，由用户显式放弃工作区持久化并继续正常资源收尾；
    /// 绝不跳过内容宿主、会话或桌面服务的停机流程，避免工作区保存异常导致应用永久无法退出。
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

    /// 准备失败保留普通工作台以处理原关闭/保存错误；提供重试、放弃保存并退出和继续使用三条出口。
    /// 提示挂载于标题栏下方（不与 macOS 交通灯或窗口控制重叠），不挂模态也不重用 host lifecycle。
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

    /// 停止视图只展示用户原本选择的操作及可执行的恢复动作；实际资源仍由原 owner 收尾。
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

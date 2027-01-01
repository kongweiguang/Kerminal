//! Bounded serial host coordinator for unified exit, update installation, and single-instance resource cleanup.
//!
//! @author kongweiguang

#[cfg(any(target_os = "macos", test))]
use std::ffi::OsStr;
#[cfg(any(windows, test))]
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

use kerminal_core::{
    AppError, AppResult,
    updates::{DownloadedUpdateId, UpdateInstallDisposition, UpdateInstallResult, UpdateService},
};
use kerminal_ui::QuitIntent;
#[cfg(any(windows, test))]
use single_application::SingleApplication;
use single_application::{PrimaryInstance, PrimaryInstanceShutdownHandle};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::composition::DesktopComposition;
use crate::external_activation::{ActivationQueueSender, decode_message};
use crate::plugins::arguments::PluginStartupOptions;

const HOST_QUEUE_CAPACITY: usize = 8;
#[cfg(not(target_os = "windows"))]
const UPDATE_RESTART_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(feature = "acceptance-metrics")]
pub(crate) mod quit_diagnostics;

/// State transitions received at the host boundary; install retries explicitly bypass a completed composition shutdown.
#[derive(Clone, Debug)]
pub(crate) enum HostCommand {
    Quit {
        intent: QuitIntent,
        deadline: Instant,
    },
    Restart {
        deadline: Instant,
    },
    Install {
        update_id: DownloadedUpdateId,
        version: String,
        deadline: Instant,
        retry: bool,
    },
    Finalize {
        deadline: Instant,
    },
}

/// Minimal result returned to GPUI after command execution; the UI only shows state and exits, never touching host resources.
pub(crate) enum HostResponse {
    Quit {
        intent: QuitIntent,
        result: Result<(), String>,
    },
    UpdateQuiesceFailed {
        update_id: DownloadedUpdateId,
        version: String,
        message: String,
    },
    UpdateCompleted {
        update_id: DownloadedUpdateId,
        version: String,
        result: UpdateInstallResult,
        action: UpdateHostAction,
    },
    Finalized(Result<(), String>),
}

/// Update results decide whether the UI stays retryable, exits, or shows the definite installed-but-cannot-auto-restart state.
pub(crate) enum UpdateHostAction {
    KeepOpen,
    Quit,
    #[cfg(not(target_os = "windows"))]
    RestartFailed(&'static str),
    #[cfg(windows)]
    ListenerRecovery(PrimaryListenerRecovery),
}

/// After a side-effect-free Windows update failure, the single-instance entry must recover or explicitly report that another primary instance holds it.
#[cfg(any(windows, test))]
pub(crate) enum PrimaryListenerRecovery {
    Restored,
    Occupied,
    Failed(AppError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UpdateCompletionPath {
    KeepOpen,
    Restart,
}

struct HostRequest {
    command: HostCommand,
    completion: oneshot::Sender<HostResponse>,
}

/// Bounded command sender held by Root; when capacity is exhausted it waits for queue consumption and never silently drops exit intents.
#[derive(Clone)]
pub(crate) struct HostCoordinatorSender {
    sender: mpsc::Sender<HostRequest>,
}

/// Desktop still holds the actual composition and coordinator JoinHandle so cleanup can continue after failure.
pub(crate) struct HostCoordinator {
    sender: HostCoordinatorSender,
    task: JoinHandle<()>,
    composition: std::sync::Arc<AsyncMutex<DesktopComposition>>,
    listener: std::sync::Arc<AsyncMutex<PrimaryListener>>,
    finalize_receiver: Option<oneshot::Receiver<HostResponse>>,
    task_done: bool,
}

/// Primary instance listener task and cancellation token keep the same owner; JoinHandle is not dropped when the deadline expires.
/// Windows update recovery metadata is kept only in Windows product builds; cross-platform unit tests still cover the recovery state path.
pub(crate) struct PrimaryListener {
    #[cfg(any(windows, test))]
    instance_id: String,
    #[cfg(any(windows, test))]
    activation_sender: ActivationQueueSender,
    #[cfg(any(windows, test))]
    runtime: tokio::runtime::Handle,
    cancellation: CancellationToken,
    task: Option<JoinHandle<()>>,
    package_listener: Option<PrimaryInstanceShutdownHandle>,
}

impl HostCoordinator {
    /// The serial worker holds the same cleanup owner and effective launch options; restart cannot restore from original args a dev package disabled by safe mode.
    pub(crate) fn start(
        handle: tokio::runtime::Handle,
        composition: std::sync::Arc<AsyncMutex<DesktopComposition>>,
        update_service: Option<UpdateService>,
        listener: PrimaryListener,
        restart_options: PluginStartupOptions,
        config_root: Option<PathBuf>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(HOST_QUEUE_CAPACITY);
        let sender = HostCoordinatorSender { sender };
        let listener = std::sync::Arc::new(AsyncMutex::new(listener));
        // Freeze the current process entry path before any in-place update moves the old package, for safe restart after macOS `.app` in-place replacement.
        let startup_executable = std::env::current_exe().ok();
        let task = handle.spawn(run_host_coordinator(
            receiver,
            composition.clone(),
            update_service,
            listener.clone(),
            restart_options,
            startup_executable,
            config_root,
        ));
        Self {
            sender,
            task,
            composition,
            listener,
            finalize_receiver: None,
            task_done: false,
        }
    }

    /// Clone a lightweight sender for Root subscription; queue ownership stays with the host wrapper.
    pub(crate) fn sender(&self) -> HostCoordinatorSender {
        self.sender.clone()
    }

    /// After the GPUI loop ends, reuse the same owner to finish shutdown; fixed commit events distinguish final compensation from in-window active exit.
    ///
    /// @author kongweiguang
    pub(crate) async fn finalize(&mut self, deadline: Instant) -> AppResult<()> {
        if !self.task_done && self.finalize_receiver.is_none() {
            tracing::info!(event = "HOST_FINALIZE_SUBMITTED");
            let (completion, receiver) = oneshot::channel();
            let request = HostRequest {
                command: HostCommand::Finalize { deadline },
                completion,
            };
            match timeout_at(deadline, self.sender.sender.send(request)).await {
                Ok(Ok(())) => self.finalize_receiver = Some(receiver),
                Ok(Err(_)) if self.task.is_finished() => {}
                Ok(Err(_)) => return Err(AppError::infrastructure("桌面宿主协调器已停止")),
                Err(_) => return Err(AppError::timeout("等待宿主收尾进入有界队列")),
            }
        }

        let mut result = if let Some(receiver) = self.finalize_receiver.as_mut() {
            match timeout_at(deadline, receiver).await {
                Ok(Ok(HostResponse::Finalized(result))) => {
                    self.finalize_receiver = None;
                    result.map_err(|message| {
                        AppError::infrastructure_with_source(
                            "桌面宿主最终收尾失败",
                            std::io::Error::other(message),
                        )
                    })
                }
                Ok(Ok(_)) => {
                    self.finalize_receiver = None;
                    Err(AppError::infrastructure("宿主收尾返回了不匹配的结果"))
                }
                Ok(Err(_)) => {
                    self.finalize_receiver = None;
                    Err(AppError::infrastructure("桌面宿主未返回收尾结果"))
                }
                Err(_) => return Err(AppError::timeout("等待桌面宿主收尾回执")),
            }
        } else {
            Err(AppError::infrastructure("桌面宿主协调器已完成"))
        };

        if !self.task_done {
            match timeout_at(deadline, &mut self.task).await {
                Ok(Ok(())) => self.task_done = true,
                Ok(Err(join_error)) => {
                    self.task_done = true;
                    if result.is_ok() {
                        result = Err(AppError::infrastructure_with_source(
                            "宿主协调器异常终止",
                            join_error,
                        ));
                    }
                }
                Err(_) => return Err(AppError::timeout("等待宿主协调器完成退出")),
            }
        }

        if result.is_err() {
            let mut composition = timeout_at(deadline, self.composition.lock())
                .await
                .map_err(|_| AppError::timeout("等待桌面资源收尾锁"))?;
            let cleanup = timeout_at(deadline, composition.shutdown_until(deadline))
                .await
                .map_err(|_| AppError::timeout("重试桌面资源收尾"))?;
            let mut listener = timeout_at(deadline, self.listener.lock())
                .await
                .map_err(|_| AppError::timeout("等待单实例监听器收尾锁"))?;
            let listener_result = listener.stop_until(deadline).await;
            if cleanup.is_ok() && listener_result.is_ok() {
                return Ok(());
            }
        }
        result
    }
}

impl HostCoordinatorSender {
    /// Queueing and receipts record only fixed events, preserving original error semantics and distinguishing not-queued from receipt lost after queueing.
    ///
    /// @author kongweiguang
    pub(crate) async fn submit(&self, command: HostCommand) -> AppResult<HostResponse> {
        match &command {
            HostCommand::Quit { .. } => tracing::info!(event = "HOST_QUIT_SUBMITTED"),
            HostCommand::Restart { .. } => tracing::info!(event = "HOST_RESTART_SUBMITTED"),
            HostCommand::Install { .. } => tracing::info!(event = "HOST_INSTALL_SUBMITTED"),
            HostCommand::Finalize { .. } => tracing::info!(event = "HOST_FINALIZE_SUBMITTED"),
        }
        let (completion, receiver) = oneshot::channel();
        self.sender
            .send(HostRequest {
                command,
                completion,
            })
            .await
            .map_err(|_| {
                tracing::warn!(event = "HOST_COMMAND_SEND_FAILED", code = "infrastructure");
                AppError::infrastructure("桌面宿主协调器已停止")
            })?;
        receiver.await.map_err(|_| {
            tracing::warn!(event = "HOST_COMMAND_RECEIPT_LOST", code = "infrastructure");
            AppError::infrastructure("桌面宿主协调器未返回结果")
        })
    }
}

impl PrimaryListener {
    /// Use the same instance ID and activation queue; only Windows update failure recovery needs to keep these states after shutdown.
    pub(crate) fn new(
        _instance_id: String,
        activation_sender: ActivationQueueSender,
        runtime: tokio::runtime::Handle,
        primary: PrimaryInstance<String>,
    ) -> Self {
        let package_listener = primary.shutdown_handle();
        let cancellation = CancellationToken::new();
        let task = spawn_message_forwarder(
            &runtime,
            cancellation.clone(),
            primary,
            activation_sender.clone(),
        );
        Self {
            #[cfg(any(windows, test))]
            instance_id: _instance_id,
            #[cfg(any(windows, test))]
            activation_sender,
            #[cfg(any(windows, test))]
            runtime,
            cancellation,
            task: Some(task),
            package_listener: Some(package_listener),
        }
    }

    /// Stop the consumer and package accept loop within the same absolute deadline; any timeout keeps the original owner for retry.
    async fn stop_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.cancellation.cancel();
        let consumer_result = if let Some(task) = self.task.as_mut() {
            match timeout_at(deadline, task).await {
                Ok(Ok(())) => {
                    self.task = None;
                    Ok(())
                }
                Ok(Err(error)) => {
                    self.task = None;
                    Err(AppError::infrastructure_with_source(
                        "主实例消息转发任务异常终止",
                        error,
                    ))
                }
                Err(_) => Err(AppError::timeout("等待主实例消息转发任务退出")),
            }
        } else {
            Ok(())
        };
        let package_result = if let Some(package_listener) = self.package_listener.as_ref() {
            match package_listener.shutdown_until(deadline).await {
                Ok(()) => {
                    self.package_listener = None;
                    Ok(())
                }
                Err(error) => Err(AppError::infrastructure_with_source(
                    "关闭单实例 socket listener",
                    error,
                )),
            }
        } else {
            Ok(())
        };

        match (consumer_result, package_result) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    /// Re-contend for the original identity only after the old listener fully joins, and forward new messages to the original activation queue.
    /// Needed by the Windows product path; Linux/macOS unit tests keep the same state machine coverage, and product builds omit this method.
    #[cfg(any(windows, test))]
    async fn restore_until(&mut self, deadline: Instant) -> PrimaryListenerRecovery {
        if Instant::now() >= deadline {
            return PrimaryListenerRecovery::Failed(AppError::timeout(
                "等待更新后恢复单实例监听器",
            ));
        }
        if self.task.is_some() || self.package_listener.is_some() {
            return PrimaryListenerRecovery::Failed(AppError::conflict(
                "旧单实例监听器尚未完成关闭，不能并行恢复",
            ));
        }

        let acquired = catch_unwind(AssertUnwindSafe(|| {
            SingleApplication::<String>::new(&self.instance_id)
        }));
        let primary = match acquired {
            Ok(SingleApplication::PrimaryInstance(primary)) => primary,
            Ok(SingleApplication::SecondaryInstance(_)) => {
                return PrimaryListenerRecovery::Occupied;
            }
            Err(_) => {
                return PrimaryListenerRecovery::Failed(AppError::infrastructure(
                    "无法恢复 Kerminal 单实例监听器",
                ));
            }
        };

        self.package_listener = Some(primary.shutdown_handle());
        self.cancellation = CancellationToken::new();
        self.task = Some(spawn_message_forwarder(
            &self.runtime,
            self.cancellation.clone(),
            primary,
            self.activation_sender.clone(),
        ));

        // The listener was successfully rebuilt and taken over by the same owner; receipts must reflect actual state, and the timeout check runs only before acquisition.
        PrimaryListenerRecovery::Restored
    }
}

/// Each recovery creates one forwarding task on the sole runtime, joinable by PrimaryListener on stop.
fn spawn_message_forwarder(
    runtime: &tokio::runtime::Handle,
    cancellation: CancellationToken,
    primary: PrimaryInstance<String>,
    activation_sender: ActivationQueueSender,
) -> JoinHandle<()> {
    runtime.spawn(async move {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {},
            _ = forward_primary_messages(primary, activation_sender) => {},
        }
    })
}

/// Receive single-instance messages for this process and forward them to the bounded Root queue; error logs contain no wire content.
async fn forward_primary_messages(
    mut primary: PrimaryInstance<String>,
    queue: ActivationQueueSender,
) {
    while let Some(wire) = primary.recv().await {
        let request = match decode_message(&wire) {
            Ok(request) => request,
            Err(_) => {
                tracing::warn!(event = "SINGLE_INSTANCE_MESSAGE_INVALID");
                continue;
            }
        };
        if queue.submit(request).await.is_err() {
            tracing::warn!(event = "ACTIVATION_QUEUE_STOPPED");
            break;
        }
    }
}

/// Serially handle shutdown and extension restart for the same owner; start the next process only after resources and listener are reclaimed.
/// Record Quit completion and receipt send return separately; the latter only confirms delivery and sync wakeup returned, not that GPUI consumed it.
/// Acceptance builds sample twice in the background after a successful receipt without waiting for diagnostics or adding them to the business shutdown owner.
/// @author kongweiguang
async fn run_host_coordinator(
    mut receiver: mpsc::Receiver<HostRequest>,
    composition: std::sync::Arc<AsyncMutex<DesktopComposition>>,
    update_service: Option<UpdateService>,
    listener: std::sync::Arc<AsyncMutex<PrimaryListener>>,
    restart_options: PluginStartupOptions,
    startup_executable: Option<PathBuf>,
    config_root: Option<PathBuf>,
) {
    let mut quiesced = false;
    while let Some(request) = receiver.recv().await {
        match request.command {
            HostCommand::Quit { intent, deadline } => {
                tracing::info!(event = "HOST_QUIT_BEGIN");
                let result = match ensure_quiesced(&composition, &mut quiesced, deadline).await {
                    Ok(()) => stop_listener_until(&listener, deadline)
                        .await
                        .map_err(|error| error.public_message().to_owned()),
                    Err(error) => Err(error.public_message().to_owned()),
                };
                let shutdown_complete = result.is_ok();
                if shutdown_complete {
                    tracing::info!(event = "HOST_QUIT_COMPLETE");
                } else {
                    tracing::warn!(event = "HOST_QUIT_FAILED");
                }
                if request
                    .completion
                    .send(HostResponse::Quit { intent, result })
                    .is_ok()
                {
                    tracing::info!(event = "HOST_QUIT_RECEIPT_SENT");
                    #[cfg(feature = "acceptance-metrics")]
                    if shutdown_complete {
                        quit_diagnostics::sample_after_successful_quit();
                    }
                }
            }
            HostCommand::Restart { deadline } => {
                tracing::info!(event = "HOST_RESTART_BEGIN");
                let result: AppResult<()> = async {
                    ensure_quiesced(&composition, &mut quiesced, deadline).await?;
                    stop_listener_until(&listener, deadline).await?;
                    restart_extensions_until(
                        deadline,
                        &restart_options,
                        startup_executable.as_deref(),
                        config_root.as_deref(),
                    )
                }
                .await;
                match &result {
                    Ok(()) => tracing::info!(event = "HOST_RESTART_COMPLETE"),
                    Err(error) => tracing::warn!(
                        event = "HOST_RESTART_FAILED",
                        code = error.public_code().as_str()
                    ),
                }
                let _ = request.completion.send(HostResponse::Quit {
                    intent: QuitIntent::RestartForExtensions,
                    result: result.map_err(|error| error.public_message().to_owned()),
                });
            }
            HostCommand::Install {
                update_id,
                version,
                deadline,
                retry,
            } => {
                tracing::info!(event = "HOST_INSTALL_BEGIN");
                let response = install_update(
                    update_id,
                    version,
                    deadline,
                    retry,
                    InstallUpdateContext {
                        quiesced: &mut quiesced,
                        composition: &composition,
                        update_service: update_service.as_ref(),
                        listener: &listener,
                        restart_options: &restart_options,
                        startup_executable: startup_executable.as_deref(),
                        config_root: config_root.as_deref(),
                    },
                )
                .await;
                match &response {
                    HostResponse::UpdateQuiesceFailed { .. } => {
                        tracing::warn!(event = "HOST_INSTALL_QUIESCE_FAILED");
                    }
                    HostResponse::UpdateCompleted { result, .. } => match result {
                        UpdateInstallResult::Installed(_) => {
                            tracing::info!(event = "HOST_INSTALL_COMPLETE");
                        }
                        UpdateInstallResult::NotStarted(error)
                        | UpdateInstallResult::FailedNoEffect(error) => {
                            tracing::warn!(
                                event = "HOST_INSTALL_FAILED",
                                code = error.public_code().as_str()
                            );
                        }
                        UpdateInstallResult::OutcomeUnknown(error) => {
                            tracing::warn!(
                                event = "HOST_INSTALL_OUTCOME_UNKNOWN",
                                code = error.public_code().as_str()
                            );
                        }
                    },
                    _ => {}
                }
                let _ = request.completion.send(response);
            }
            HostCommand::Finalize { deadline } => {
                tracing::info!(event = "HOST_FINALIZE_BEGIN");
                let shutdown = ensure_quiesced(&composition, &mut quiesced, deadline)
                    .await
                    .map_err(|error| error.public_message().to_owned());
                let listener_result = stop_listener_until(&listener, deadline)
                    .await
                    .map_err(|error| error.public_message().to_owned());
                let result = shutdown.and(listener_result);
                if result.is_ok() {
                    tracing::info!(event = "HOST_FINALIZE_COMPLETE");
                } else {
                    tracing::warn!(event = "HOST_FINALIZE_FAILED");
                }
                let _ = request.completion.send(HostResponse::Finalized(result));
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/host_coordinator_unit.rs"]
mod tests;

/// Keep the original owner/deadline and error category; fixed events report only the composition phase and do not leak dynamic aggregated error text.
///
/// @author kongweiguang
async fn ensure_quiesced(
    composition: &std::sync::Arc<AsyncMutex<DesktopComposition>>,
    quiesced: &mut bool,
    deadline: Instant,
) -> AppResult<()> {
    if *quiesced {
        return Ok(());
    }
    tracing::info!(event = "HOST_COMPOSITION_STOP_BEGIN");
    let result: AppResult<()> = async {
        let mut composition = timeout_at(deadline, composition.lock())
            .await
            .map_err(|_| AppError::timeout("等待桌面资源收尾锁"))?;
        composition.shutdown_until(deadline).await?;
        *quiesced = true;
        Ok(())
    }
    .await;
    match &result {
        Ok(()) => tracing::info!(event = "HOST_COMPOSITION_STOP_COMPLETE"),
        Err(error) => tracing::warn!(
            event = "HOST_COMPOSITION_STOP_FAILED",
            code = error.public_code().as_str()
        ),
    }
    result
}

/// Stop the listener within the same deadline; record only stable error codes, and timeouts keep real retry ability in the same owner.
///
/// @author kongweiguang
async fn stop_listener_until(
    listener: &std::sync::Arc<AsyncMutex<PrimaryListener>>,
    deadline: Instant,
) -> AppResult<()> {
    tracing::info!(event = "HOST_LISTENER_STOP_BEGIN");
    let result: AppResult<()> = async {
        let mut listener = timeout_at(deadline, listener.lock())
            .await
            .map_err(|_| AppError::timeout("等待单实例监听器收尾锁"))?;
        listener.stop_until(deadline).await
    }
    .await;
    match &result {
        Ok(()) => tracing::info!(event = "HOST_LISTENER_STOP_COMPLETE"),
        Err(error) => tracing::warn!(
            event = "HOST_LISTENER_STOP_FAILED",
            code = error.public_code().as_str()
        ),
    }
    result
}

/// Install cases share the host resource context, retaining the same owner needed for exit retry and listener recovery.
/// @author kongweiguang
struct InstallUpdateContext<'a> {
    quiesced: &'a mut bool,
    composition: &'a std::sync::Arc<AsyncMutex<DesktopComposition>>,
    update_service: Option<&'a UpdateService>,
    listener: &'a std::sync::Arc<AsyncMutex<PrimaryListener>>,
    restart_options: &'a PluginStartupOptions,
    startup_executable: Option<&'a Path>,
    config_root: Option<&'a Path>,
}

/// Install retries reuse the cleaned-up host; Unix keeps the single-instance entry until install confirmation succeeds, while Windows lets the installer schedule the new version.
/// @author kongweiguang
async fn install_update(
    update_id: DownloadedUpdateId,
    version: String,
    deadline: Instant,
    retry: bool,
    context: InstallUpdateContext<'_>,
) -> HostResponse {
    let InstallUpdateContext {
        quiesced,
        composition,
        update_service,
        listener,
        restart_options,
        startup_executable,
        config_root,
    } = context;
    if retry {
        if !*quiesced {
            return HostResponse::UpdateCompleted {
                update_id,
                version,
                result: UpdateInstallResult::NotStarted(AppError::conflict(
                    "更新重试前宿主尚未完成资源收尾",
                )),
                action: UpdateHostAction::KeepOpen,
            };
        }
    } else if let Err(error) = ensure_quiesced(composition, quiesced, deadline).await {
        return HostResponse::UpdateQuiesceFailed {
            update_id,
            version,
            message: error.public_message().to_owned(),
        };
    }

    let Some(update_service) = update_service.cloned() else {
        return HostResponse::UpdateCompleted {
            update_id,
            version,
            result: UpdateInstallResult::NotStarted(AppError::unsupported(
                "当前构建没有可用的更新安装服务",
            )),
            action: UpdateHostAction::KeepOpen,
        };
    };

    #[cfg(target_os = "windows")]
    if let Err(error) = stop_listener_until(listener, deadline).await {
        return HostResponse::UpdateQuiesceFailed {
            update_id,
            version,
            message: error.public_message().to_owned(),
        };
    }

    let result = match tokio::spawn(async move { update_service.install(update_id).await }).await {
        Ok(result) => result,
        Err(error) => UpdateInstallResult::OutcomeUnknown(AppError::outcome_unknown_with_source(
            "更新安装调用的最终结果未知",
            error,
        )),
    };

    let action = match classify_install_result(&result) {
        UpdateCompletionPath::KeepOpen => {
            #[cfg(target_os = "windows")]
            {
                let recovery = match restore_listener_until(listener, deadline).await {
                    Ok(recovery) => recovery,
                    Err(error) => PrimaryListenerRecovery::Failed(error),
                };
                UpdateHostAction::ListenerRecovery(recovery)
            }
            #[cfg(not(target_os = "windows"))]
            {
                UpdateHostAction::KeepOpen
            }
        }
        UpdateCompletionPath::Restart => {
            #[cfg(target_os = "windows")]
            {
                let _ = listener;
                UpdateHostAction::Quit
            }
            #[cfg(not(target_os = "windows"))]
            {
                restart_after_install(listener, || {
                    restart_current_process(restart_options, startup_executable, config_root)
                })
                .await
            }
        }
    };

    let _ = (deadline, restart_options, startup_executable, config_root);
    HostResponse::UpdateCompleted {
        update_id,
        version,
        result,
        action,
    }
}

/// Install and elevation waits may exhaust the old cleanup budget. After install confirmation, time restart separately and start the new version only after closing the listener.
#[cfg(not(target_os = "windows"))]
async fn restart_after_install(
    listener: &std::sync::Arc<AsyncMutex<PrimaryListener>>,
    spawn: impl FnOnce() -> std::io::Result<()>,
) -> UpdateHostAction {
    if stop_listener_until(listener, Instant::now() + UPDATE_RESTART_BUDGET)
        .await
        .is_err()
    {
        return UpdateHostAction::RestartFailed(
            "安装已完成，但单实例监听器未能关闭；请确认进程退出后重新打开 Kerminal。",
        );
    }
    match spawn() {
        Ok(()) => UpdateHostAction::Quit,
        Err(error) => {
            tracing::warn!(event = "UPDATE_RESTART_SPAWN_FAILED", kind = ?error.kind());
            UpdateHostAction::RestartFailed(
                "安装已完成，但新版进程未能启动；请手动重新打开 Kerminal。",
            )
        }
    }
}

/// Only a Windows update failure needs to recover the closed listener; on other platforms the listener stays running after a side-effect-free failure.
///
/// Recover the listener serially on the same host owner; on timeout keep its inner task handle and do not create a second accept loop.
#[cfg(windows)]
async fn restore_listener_until(
    listener: &std::sync::Arc<AsyncMutex<PrimaryListener>>,
    deadline: Instant,
) -> AppResult<PrimaryListenerRecovery> {
    let mut listener = timeout_at(deadline, listener.lock())
        .await
        .map_err(|_| AppError::timeout("等待单实例恢复 owner"))?;
    Ok(listener.restore_until(deadline).await)
}

/// Keep Root's manual confirmation state when the result is unknown; start a new process only for a definite install result.
fn classify_install_result(result: &UpdateInstallResult) -> UpdateCompletionPath {
    match result {
        UpdateInstallResult::NotStarted(_)
        | UpdateInstallResult::FailedNoEffect(_)
        | UpdateInstallResult::OutcomeUnknown(_) => UpdateCompletionPath::KeepOpen,
        UpdateInstallResult::Installed(UpdateInstallDisposition::RestartRequired) => {
            UpdateCompletionPath::Restart
        }
    }
}

/// Extension restart has no installer to launch the process; all platforms must explicitly start the current program within the original deadline.
/// On failure report only the launch result; Root offers retries based on the original operation so error copy does not steer users to quit.
///
/// @author kongweiguang
fn restart_extensions_until(
    deadline: Instant,
    options: &PluginStartupOptions,
    startup_executable: Option<&Path>,
    config_root: Option<&Path>,
) -> AppResult<()> {
    if Instant::now() >= deadline {
        return Err(AppError::timeout("等待扩展变更重启"));
    }
    restart_current_process(options, startup_executable, config_root).map_err(|source| {
        AppError::infrastructure_with_source("应用服务已停止，但未能启动 Kerminal。", source)
    })
}

/// Call only after the old listener is synchronously closed and app resources reclaimed; Windows also spawns explicitly, then GPUI exits in order.
/// Linux AppImage launches the new version from the outer package; macOS `.app` restarts via LaunchServices using the package path frozen at startup
/// (avoiding `current_exe()` pointing to a deleted temporary backup path after in-place updates move the old package); other forms reuse the original entry.
/// Pass only frozen plugin arguments; do not replay external activation.
///
/// @author kongweiguang
fn restart_current_process(
    options: &PluginStartupOptions,
    startup_executable: Option<&Path>,
    config_root: Option<&Path>,
) -> std::io::Result<()> {
    restart_command(options, startup_executable, config_root)?
        .spawn()
        .map(|_| ())
}

/// Build the restart command without spawning a process, to verify all platforms keep the current active config root.
///
/// @author kongweiguang
fn restart_command(
    options: &PluginStartupOptions,
    startup_executable: Option<&Path>,
    config_root: Option<&Path>,
) -> std::io::Result<Command> {
    let executable = match startup_executable {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe()?,
    };
    let working_directory = std::env::current_dir()?;
    let arguments = restart_arguments(options)?;
    restart_command_for_paths(&executable, &working_directory, arguments, config_root)
}

/// Assemble the command for the current platform; the explicit active root wins over inherited env, and a relative root is made absolute against the restart working directory.
///
/// @author kongweiguang
fn restart_command_for_paths(
    executable: &Path,
    working_directory: &Path,
    arguments: Vec<OsString>,
    config_root: Option<&Path>,
) -> std::io::Result<Command> {
    #[cfg(target_os = "linux")]
    if let Some(mut command) = kerminal_storage::os_env::appimage::restart_command(
        executable,
        std::env::var_os("APPIMAGE").as_deref(),
        working_directory,
    )? {
        if let Some(root) = config_root {
            set_restart_config_root(&mut command, root, working_directory);
        } else if let Some(inherited_root) =
            std::env::var_os(kerminal_storage::config_root::CONFIG_ROOT_ENV).map(PathBuf::from)
            && inherited_root.is_relative()
        {
            command.env(
                kerminal_storage::config_root::CONFIG_ROOT_ENV,
                inherited_root.canonicalize()?,
            );
        }
        command.args(arguments);
        return Ok(command);
    }
    #[cfg(target_os = "macos")]
    if let Some(bundle_path) = macos_app_bundle_path(executable) {
        let config_root = config_root
            .map(|root| root.as_os_str().to_os_string())
            .or_else(|| std::env::var_os(kerminal_storage::config_root::CONFIG_ROOT_ENV));
        return macos_bundle_restart_command(
            &bundle_path,
            &arguments,
            config_root.as_deref(),
            working_directory,
        );
    }
    let mut command = Command::new(executable);
    command.args(arguments).current_dir(working_directory);
    if let Some(root) = config_root {
        set_restart_config_root(&mut command, root, working_directory);
    }
    Ok(command)
}

/// Write the absolute active root into regular and AppImage restart commands so the child process does not fall back to the original protected root.
///
/// @author kongweiguang
fn set_restart_config_root(command: &mut Command, root: &Path, working_directory: &Path) {
    let absolute_root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        working_directory.join(root)
    };
    command.env(
        kerminal_storage::config_root::CONFIG_ROOT_ENV,
        absolute_root,
    );
}

/// Recognize the standard macOS `<App>.app/Contents/MacOS/<bin>` bundle root from the executable path; return `None` for non-bundle forms.
///
/// @author kongweiguang
#[cfg(any(target_os = "macos", test))]
fn macos_app_bundle_path(executable: &Path) -> Option<PathBuf> {
    let macos_dir = executable.parent()?;
    if macos_dir.file_name()? != OsStr::new("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()? != OsStr::new("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let is_app_bundle = bundle_dir
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
    is_app_bundle.then(|| bundle_dir.to_path_buf())
}

/// Build the command that restarts a macOS `.app` via `/usr/bin/open -n`; an explicit isolated `KERMINAL_CONFIG_ROOT`
/// is converted to an absolute path and forwarded via `--env`, avoiding LaunchServices dropping the isolated root or changing the relative path base.
///
/// @author kongweiguang
#[cfg(any(target_os = "macos", test))]
fn macos_bundle_restart_command(
    bundle_path: &Path,
    arguments: &[OsString],
    config_root: Option<&OsStr>,
    working_directory: &Path,
) -> std::io::Result<Command> {
    let mut command = Command::new("/usr/bin/open");
    command.arg("-n");
    if let Some(raw_root) = config_root {
        let root_path = PathBuf::from(raw_root);
        let absolute_root = if root_path.is_absolute() {
            root_path
        } else {
            working_directory.join(root_path)
        };
        let mut env_assignment = OsString::from(kerminal_storage::config_root::CONFIG_ROOT_ENV);
        env_assignment.push("=");
        env_assignment.push(absolute_root.as_os_str());
        command.arg("--env").arg(env_assignment);
    }
    command.arg(bundle_path);
    if !arguments.is_empty() {
        command.arg("--args").args(arguments);
    }
    Ok(command)
}

/// Project only frozen plugin switches; safe mode clears dev targets first, and paths keep native encoding and must be absolute.
fn restart_arguments(options: &PluginStartupOptions) -> std::io::Result<Vec<OsString>> {
    if options.safe_mode {
        return Ok(vec![OsString::from("--safe-mode")]);
    }
    match &options.dev_plugin {
        Some(path) if path.is_absolute() => Ok(vec![
            OsString::from("--dev-plugin"),
            path.as_os_str().to_owned(),
        ]),
        Some(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "开发插件重启路径必须为绝对路径",
        )),
        None => Ok(Vec::new()),
    }
}

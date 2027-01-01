//! The native RDP client on the platform is designed to adapt to the lifecycle of child processes and temporary files.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        RdpClientLifecycle, RdpLaunchReceipt, RdpLaunchStatus, RdpLaunchStatusService,
        RdpLaunchTarget, RdpPlatformLauncher,
    },
};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod artifact;
mod launch_status;
mod platform;

pub use launch_status::{RdpLaunchStatusHub, RdpLaunchStatusReporter};

#[cfg(target_os = "windows")]
#[path = "rdp/windows.rs"]
mod windows_security;

use crate::process_tree::ProcessTreeGuard;
use crate::process_tree::spawn::{ManagedTokioChild, ProcessSpawnOptions};
use artifact::TemporaryRdpArtifact;
use platform::build_launch_plan;

/// The RDP test conducted on this machine can confirm the level of startup. The system launcher is not equivalent to the verified RDP client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RdpProbeAvailability {
    /// The MSTSC client for the Windows platform is available for use.
    #[cfg(target_os = "windows")]
    WindowsMstsc,
    /// The FreeRDP client is available for use on Linux platforms.
    #[cfg(target_os = "linux")]
    LinuxFreeRdp,
    /// The macOS platform system opener is available for use (no need to associate it with an RDP client).
    #[cfg(target_os = "macos")]
    MacSystemLauncher,
}

/// It only checks whether the platform client or system launcher is present. No temporary files are created, no clients are launched, and no connections to remote servers are established.
pub(super) fn probe_client_availability() -> AppResult<RdpProbeAvailability> {
    platform::probe_client_availability()
}

/// The RDP client launched this time is managed exclusively by this process. No user-manual opened client processes will be taken over.
pub struct SystemRdpPlatformLauncher {
    runtime_directory: PathBuf,
    lifetime: CancellationToken,
    shutting_down: AtomicBool,
    clients: Mutex<HashMap<Uuid, ManagedClient>>,
    status_hub: Arc<RdpLaunchStatusHub>,
}

impl SystemRdpPlatformLauncher {
    /// Inject the private runtime directory into the application lifecycle, to prevent the adapter from guessing the persistence location on its own.
    pub fn new(runtime_directory: PathBuf) -> AppResult<Self> {
        let status_hub = Arc::new(RdpLaunchStatusHub::new(128, 64)?);
        Self::with_status_hub(runtime_directory, status_hub)
    }

    /// It shares the bounded launch directory with the status query port used for desktop injections. This prevents the composition process from splitting into two separate state sources.
    pub fn with_status_hub(
        runtime_directory: PathBuf,
        status_hub: Arc<RdpLaunchStatusHub>,
    ) -> AppResult<Self> {
        if runtime_directory.as_os_str().is_empty() {
            return Err(AppError::invalid("RDP 临时文件目录不能为空"));
        }
        Ok(Self {
            runtime_directory,
            lifetime: CancellationToken::new(),
            shutting_down: AtomicBool::new(false),
            clients: Mutex::new(HashMap::new()),
            status_hub,
        })
    }

    /// The same launch state service instance used for injecting UI elements into the application assembly layer is provided here.
    pub fn status_service(&self) -> Arc<dyn RdpLaunchStatusService> {
        self.status_hub.clone()
    }

    /// It involves transitioning to an absolute deadline for closure during a fixed grace period, allowing for retry capabilities when using standard exit paths.
    ///
    /// @author kongweiguang
    pub async fn shutdown(&self) -> AppResult<usize> {
        self.shutdown_until(tokio::time::Instant::now() + Duration::from_secs(5))
            .await
    }

    /// Cancel all managed children and join within the same deadline; unfinished tasks will be retained for subsequent retries if the timeout occurs.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<usize> {
        self.shutting_down.store(true, Ordering::Release);
        let mut registry = tokio::time::timeout_at(deadline, self.clients.lock())
            .await
            .map_err(|_| AppError::timeout("RDP 关闭等待客户端 registry"))?;
        let count = registry.len();
        let client_ids = registry.keys().copied().collect::<Vec<_>>();
        for client in registry.values() {
            client.cleanup_deadline.send_replace(Some(deadline));
        }
        for client in registry.values() {
            client.cancellation.cancel();
        }
        self.lifetime.cancel();

        let mut failure = None;
        for id in client_ids {
            let Some(mut managed) = registry.remove(&id) else {
                continue;
            };
            match tokio::time::timeout_at(deadline, &mut managed.task).await {
                Err(_) => {
                    registry.insert(id, managed);
                    return Err(AppError::timeout("RDP 客户端退出与临时文件清理"));
                }
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => {
                    let _ = managed.status.publish(RdpLaunchStatus::Failed {
                        code: error.public_code(),
                    });
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
                Ok(Err(error)) => {
                    let failure_error = AppError::infrastructure_with_source(
                        "RDP 客户端 owner task 异常退出",
                        error,
                    );
                    let _ = managed.status.publish(RdpLaunchStatus::Failed {
                        code: failure_error.public_code(),
                    });
                    if failure.is_none() {
                        failure = Some(failure_error);
                    }
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(count),
        }
    }
}

impl Drop for SystemRdpPlatformLauncher {
    /// Even if the composition root forgets to explicitly shut down, a cancel signal will still be sent first, allowing the owner to try their best to reclaim it.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for client in self.clients.get_mut().values() {
            client.cleanup_deadline.send_replace(Some(deadline));
            client.cancellation.cancel();
        }
        self.lifetime.cancel();
    }
}

#[async_trait]
impl RdpPlatformLauncher for SystemRdpPlatformLauncher {
    /// The request for a token only applies to initialization and registration in the registry. After registration, the client becomes part of the application’s lifecycle.
    ///
    /// @author kongweiguang
    async fn launch(
        &self,
        target: RdpLaunchTarget,
        cancel: CancellationToken,
    ) -> AppResult<RdpLaunchReceipt> {
        artifact::validate_endpoint(&target.endpoint)?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("RDP 客户端启动已取消"));
        }
        if self.shutting_down.load(Ordering::Acquire) || self.lifetime.is_cancelled() {
            return Err(AppError::conflict("RDP 客户端管理器正在关闭"));
        }

        let lifecycle = current_platform_lifecycle()?;
        let (launch_id, reporter) = self.status_hub.register(lifecycle)?;
        let mut plan = match build_launch_plan(&self.runtime_directory, target).await {
            Ok(plan) => plan,
            Err(error) => return Err(publish_prelaunch_failure(&reporter, error)),
        };
        if cancel.is_cancelled()
            || self.lifetime.is_cancelled()
            || self.shutting_down.load(Ordering::Acquire)
        {
            let error = match plan.cleanup().await {
                Ok(()) => AppError::cancelled("RDP 客户端启动已取消"),
                Err(error) => error,
            };
            return Err(publish_prelaunch_failure(&reporter, error));
        }

        // The registry lock spans between spawning and registration, preventing process leaks during shutdown. Requests can still be responded to during the lock period.
        let registry = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            _ = self.lifetime.cancelled() => None,
            registry = self.clients.lock() => Some(registry),
        };
        let Some(mut registry) = registry else {
            let error = match plan.cleanup().await {
                Ok(()) => AppError::cancelled("RDP 客户端启动已取消"),
                Err(error) => error,
            };
            return Err(publish_prelaunch_failure(&reporter, error));
        };
        if let Err(error) = reap_failed_clients(&mut registry).await {
            drop(registry);
            let error = match plan.cleanup().await {
                Ok(()) => error,
                Err(cleanup_error) => AppError::infrastructure_with_source(
                    "RDP 客户端回收失败且本次临时文件清理失败",
                    RdpShutdownFailure {
                        process: error,
                        cleanup: cleanup_error,
                    },
                ),
            };
            return Err(publish_prelaunch_failure(&reporter, error));
        }
        if cancel.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            drop(registry);
            let error = match plan.cleanup().await {
                Ok(()) => AppError::cancelled("RDP 客户端启动已取消"),
                Err(error) => error,
            };
            return Err(publish_prelaunch_failure(&reporter, error));
        }

        let command = plan.command();
        let spawn_options: ProcessSpawnOptions = plan.spawn_options();
        let child = match ProcessTreeGuard::spawn_tokio(command, spawn_options) {
            Ok(child) => child,
            Err(error) => {
                drop(registry);
                let launch_error = if let Err(cleanup_error) = plan.cleanup().await {
                    AppError::infrastructure_with_source(
                        "RDP 客户端启动失败且临时文件清理失败",
                        cleanup_error,
                    )
                } else {
                    AppError::infrastructure_with_source("无法启动 RDP 客户端", error)
                };
                return Err(publish_prelaunch_failure(&reporter, launch_error));
            }
        };
        let endpoint = plan.endpoint.clone();
        let (process_id, lifecycle) = match plan.lifecycle {
            RdpClientLifecycle::ManagedProcess => (child.id(), RdpClientLifecycle::ManagedProcess),
            RdpClientLifecycle::DelegatedToSystem => (None, RdpClientLifecycle::DelegatedToSystem),
        };
        let id = launch_id.as_uuid();
        let owner_cancellation = self.lifetime.child_token();
        let (cleanup_deadline, cleanup_deadline_rx) = watch::channel(None);
        let task = tokio::spawn(supervise_client(
            child,
            plan.artifact.take(),
            owner_cancellation.clone(),
            cleanup_deadline_rx,
            lifecycle,
            reporter.clone(),
        ));
        registry.insert(
            id,
            ManagedClient {
                cancellation: owner_cancellation,
                cleanup_deadline,
                task,
                status: reporter,
            },
        );
        if cancel.is_cancelled()
            || self.lifetime.is_cancelled()
            || self.shutting_down.load(Ordering::Acquire)
        {
            if let Some(managed) = registry.get(&id) {
                managed
                    .cleanup_deadline
                    .send_replace(Some(tokio::time::Instant::now() + Duration::from_secs(5)));
                managed.cancellation.cancel();
            }
            drop(registry);
            return Err(AppError::cancelled("RDP 客户端启动已取消"));
        }
        drop(registry);

        // The receipt indicates whether the process is managed locally or delegated by the system. Local request results are not considered as proof of remote login.
        Ok(RdpLaunchReceipt {
            launch_id,
            endpoint,
            process_id,
            lifecycle,
        })
    }
}

/// Keep the subsystem processes and temporary files active until the system client exits or the application closes.
struct ManagedClient {
    cancellation: CancellationToken,
    cleanup_deadline: watch::Sender<Option<tokio::time::Instant>>,
    task: JoinHandle<AppResult<()>>,
    status: RdpLaunchStatusReporter,
}

/// The supervision platform child will reclaim sub-procedures and temporary files after exiting or canceling. The system-appointed app does not gain ownership of this child.
///
/// @author kongweiguang
async fn supervise_client(
    mut child: ManagedTokioChild,
    artifact: Option<TemporaryRdpArtifact>,
    cancellation: CancellationToken,
    cleanup_deadline: watch::Receiver<Option<tokio::time::Instant>>,
    lifecycle: RdpClientLifecycle,
    reporter: RdpLaunchStatusReporter,
) -> AppResult<()> {
    let process_result = match wait_or_terminate_child(&mut child, &cancellation, cleanup_deadline)
        .await
    {
        Ok(ChildCompletion::Exited) => Ok(()),
        Ok(ChildCompletion::Cancelled) if lifecycle == RdpClientLifecycle::DelegatedToSystem => {
            Err(AppError::cancelled("RDP 系统打开请求已取消"))
        }
        Ok(ChildCompletion::Cancelled) => Ok(()),
        Err(error) => Err(error),
    };
    let cleanup_result = match artifact {
        Some(artifact) => artifact.cleanup().await,
        None => Ok(()),
    };
    let result = match (process_result, cleanup_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(process), Err(cleanup)) => Err(AppError::infrastructure_with_source(
            "RDP 客户端进程回收与临时文件清理均失败",
            RdpShutdownFailure { process, cleanup },
        )),
    };
    let status = match &result {
        Ok(()) => match lifecycle {
            RdpClientLifecycle::ManagedProcess => RdpLaunchStatus::Closed,
            RdpClientLifecycle::DelegatedToSystem => RdpLaunchStatus::DelegatedToSystem,
        },
        Err(error) => RdpLaunchStatus::Failed {
            code: error.public_code(),
        },
    };
    match (result, reporter.publish(status)) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(error), Ok(_)) => Err(error),
        (Ok(()), Err(status_error)) => Err(status_error),
        (Err(error), Err(status_error)) => Err(error.with_source(status_error)),
    }
}

/// Terminate the child process initiated by this adapter when the application exits, and wait for the kernel to confirm that the process has been reclaimed.
///
/// @author kongweiguang
async fn wait_or_terminate_child(
    child: &mut ManagedTokioChild,
    cancellation: &CancellationToken,
    mut cleanup_deadline: watch::Receiver<Option<tokio::time::Instant>>,
) -> AppResult<ChildCompletion> {
    loop {
        let completed = tokio::select! {
            biased;
            result = child.wait() => Some(result),
            _ = cancellation.cancelled() => None,
        };
        match completed {
            Some(Ok(status)) => return child_exit_result(status.success()),
            Some(Err(_wait_error)) => {
                if let Ok(Some(status)) = child.try_wait() {
                    return child_exit_result(status.success());
                }
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        return terminate_and_reap_child(child, &mut cleanup_deadline).await;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
            None => return terminate_and_reap_child(child, &mut cleanup_deadline).await,
        }
    }
}

/// Direct client exits that have been confirmed by wait/try_wait are now represented as status codes. The failure codes do not include any path or parameter information.
///
/// @author kongweiguang
fn child_exit_result(success: bool) -> AppResult<ChildCompletion> {
    if success {
        Ok(ChildCompletion::Exited)
    } else {
        Err(AppError::infrastructure("RDP 客户端已退出并报告失败"))
    }
}

/// Terminate and reclaim the process tree within the absolute deadline provided for each shutdown operation; if the timeout occurs, retain the child process for retrying with a new deadline.
///
/// @author kongweiguang
async fn terminate_and_reap_child(
    child: &mut ManagedTokioChild,
    cleanup_deadline: &mut watch::Receiver<Option<tokio::time::Instant>>,
) -> AppResult<ChildCompletion> {
    let mut deadline_sender_open = cleanup_deadline.has_changed().is_ok();
    let mut fallback_deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    loop {
        let published_deadline = *cleanup_deadline.borrow_and_update();
        let deadline = if deadline_sender_open {
            published_deadline.unwrap_or(fallback_deadline)
        } else {
            fallback_deadline
        };

        let terminate_result = if deadline_sender_open {
            tokio::select! {
                biased;
                result = child.terminate_tree_until(deadline) => Some(result),
                changed = cleanup_deadline.changed() => {
                    if changed.is_err() {
                        deadline_sender_open = false;
                    }
                    None
                }
            }
        } else {
            Some(child.terminate_tree_until(deadline).await)
        };
        let Some(_terminate_result) = terminate_result else {
            continue;
        };

        let wait_result = if deadline_sender_open {
            tokio::select! {
                biased;
                result = tokio::time::timeout_at(deadline, child.wait()) => Some(result),
                changed = cleanup_deadline.changed() => {
                    if changed.is_err() {
                        deadline_sender_open = false;
                    }
                    None
                }
            }
        } else {
            Some(tokio::time::timeout_at(deadline, child.wait()).await)
        };
        match wait_result {
            None => continue,
            Some(Ok(Ok(_status))) => return Ok(ChildCompletion::Cancelled),
            Some(Ok(Err(_wait_error))) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return Ok(ChildCompletion::Cancelled);
                }
                retry_backoff_or_deadline_update(cleanup_deadline, &mut deadline_sender_open).await;
            }
            Some(Err(_elapsed)) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return Ok(ChildCompletion::Cancelled);
                }
            }
        }

        // The deadline has passed; the system will either exit naturally or proceed to the next shutdown period. There is no longer any need to hold onto the old deadline.
        let wait_or_update = if deadline_sender_open {
            tokio::select! {
                biased;
                result = child.wait() => Some(result),
                changed = cleanup_deadline.changed() => {
                    if changed.is_err() {
                        deadline_sender_open = false;
                    }
                    None
                }
            }
        } else {
            tokio::select! {
                biased;
                result = child.wait() => Some(result),
                _ = tokio::time::sleep(Duration::from_millis(250)) => None,
            }
        };
        match wait_or_update {
            Some(Ok(_status)) => return Ok(ChildCompletion::Cancelled),
            Some(Err(_wait_error)) => {
                fallback_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                retry_backoff_or_deadline_update(cleanup_deadline, &mut deadline_sender_open).await;
            }
            None => {
                fallback_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            }
        }
    }
}

/// Wait for the next polling interval, or immediately receive a new deadline to avoid short-term system waits that could lead to a busy cycle.
///
/// @author kongweiguang
async fn retry_backoff_or_deadline_update(
    cleanup_deadline: &mut watch::Receiver<Option<tokio::time::Instant>>,
    deadline_sender_open: &mut bool,
) {
    if *deadline_sender_open {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            changed = cleanup_deadline.changed() => {
                if changed.is_err() {
                    *deadline_sender_open = false;
                }
            }
        }
    } else {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// It is necessary to distinguish between clients exiting on their own and adapters canceling the broker operation, to avoid misrecording system assignments as being open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChildCompletion {
    Exited,
    Cancelled,
}

/// Retain the double reclaim errors within the internal source chain, while returning a fixed message to the UI that does not contain any paths or credentials.
#[derive(Debug)]
struct RdpShutdownFailure {
    process: AppError,
    cleanup: AppError,
}

impl std::fmt::Display for RdpShutdownFailure {
    /// The source of the error remains unchanged; no details about platform command lines or temporary file paths are provided.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "process cleanup error: {}; artifact cleanup error: {}",
            self.process.public_message(),
            self.cleanup.public_message()
        )
    }
}

impl std::error::Error for RdpShutdownFailure {}

/// Delete the entries of owners whose operations have been completed but still failed to be reclaimed. This ensures that any failures will not be ignored during subsequent silent startups.
async fn reap_failed_clients(registry: &mut HashMap<Uuid, ManagedClient>) -> AppResult<()> {
    let finished_ids = registry
        .iter()
        .filter_map(|(id, client)| client.task.is_finished().then_some(*id))
        .collect::<Vec<_>>();
    for id in finished_ids {
        let Some(client) = registry.remove(&id) else {
            continue;
        };
        let ManagedClient { task, status, .. } = client;
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = status.publish(RdpLaunchStatus::Failed {
                    code: error.public_code(),
                });
                return Err(error);
            }
            Err(error) => {
                let failure =
                    AppError::infrastructure_with_source("RDP 客户端 owner task 异常退出", error);
                let _ = status.publish(RdpLaunchStatus::Failed {
                    code: failure.public_code(),
                });
                return Err(failure);
            }
        }
    }
    Ok(())
}

/// Select the final state semantics based on the actual ownership model of the current platform. Do not treat the LaunchServices broker as a RDP client.
fn current_platform_lifecycle() -> AppResult<RdpClientLifecycle> {
    if cfg!(any(target_os = "windows", target_os = "linux")) {
        Ok(RdpClientLifecycle::ManagedProcess)
    } else if cfg!(target_os = "macos") {
        Ok(RdpClientLifecycle::DelegatedToSystem)
    } else {
        Err(AppError::unsupported("当前平台没有可用的 RDP 客户端适配器"))
    }
}

/// Let all the errors that occur before spawning also be captured during the final state of the launch process. The UI watcher doesn’t need to wait until the next startup to notice these errors.
fn publish_prelaunch_failure(reporter: &RdpLaunchStatusReporter, error: AppError) -> AppError {
    match reporter.publish(RdpLaunchStatus::Failed {
        code: error.public_code(),
    }) {
        Ok(_) => error,
        Err(status_error) => error.with_source(status_error),
    }
}

#[cfg(test)]
#[path = "../../tests/support/rdp_tests.rs"]
mod tests;

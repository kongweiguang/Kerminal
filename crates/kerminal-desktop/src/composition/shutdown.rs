//! Three-phase graceful shutdown with a shared absolute deadline for the desktop composition root.
//!
//! @author kongweiguang

use std::{error::Error, fmt, future::Future};

use kerminal_application::{AppError, AppResult};
use kerminal_infrastructure::{
    configuration_changes::ConfigurationChangeWatcher, connections::SystemRdpPlatformLauncher,
};
use tokio::{
    task::JoinHandle,
    time::{Instant, timeout_at},
};

use super::{DesktopComposition, notification_bridge::NotificationBridge};

impl DesktopComposition {
    /// Gracefully shut down all desktop services in the order "1. MCP -> 2. Plugins -> 3. Core Services" using the same absolute `deadline`.
    ///
    /// - Phase 1 stops the MCP listener and in-flight requests, then closes Agent intake, so no new external plugin calls can enter;
    /// - Phase 2 stops external plugin runtimes (Sidecar and in-flight Oneshot processes plus plugin background tasks) so they can still clean up using the shared executor;
    /// - Phase 3 finally reclaims Core Services (executor, sessions, SSH, transfers, RDP, and logs); any subsystem timeout or failure is reported truthfully.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        let mcp_runtime = &self.mcp_runtime;
        let agent_manager = &self.agent_manager;
        let external_plugins = &mut self.external_plugins;
        let settings_refresh_cancellation = &self.settings_refresh_cancellation;
        let notification_bridge = &mut self.notification_bridge;
        let task_executor = &self.task_executor;
        let operations = &self.operations;
        let transfers = &self.transfers;
        let watcher = &mut self.watcher;
        let settings_refresh_task = &mut self.settings_refresh_task;
        let remote_command_suggestions = &self.remote_command_suggestions;
        let auto_sync = &mut self.auto_sync;
        let remote_connection_backend = &self.remote_connection_backend;
        let pooled_remote_connections = &self.pooled_remote_connections;
        let connection_probe_backend = &self.connection_probe_backend;
        let sessions = &self.sessions;
        let rdp_platform = self.rdp_platform.as_deref();
        let rdp_embedded_factory = &self.rdp_embedded_factory;
        let session_logs = &self.session_logs;

        shutdown_mcp_then_plugins_then_core(
            async move {
                mcp_runtime.begin_shutdown();
                shutdown_mcp_before_agent_shutdown(mcp_runtime.shutdown_until(deadline), || {
                    agent_manager.begin_shutdown()
                })
                .await
            },
            async move {
                match external_plugins.as_mut() {
                    Some(plugins) => plugins.shutdown_until(deadline.into_std()).await,
                    None => Ok(()),
                }
            },
            async move {
                settings_refresh_cancellation.cancel();
                if let Some(bridge) = notification_bridge.as_ref() {
                    bridge.begin_shutdown();
                }
                let mut core_failures = Vec::new();
                record_shutdown_result(
                    &mut core_failures,
                    "task_executor",
                    task_executor.begin_shutdown(),
                );
                operations.begin_shutdown(deadline);

                let (
                    agent_result,
                    operations_result,
                    notification_result,
                    transfer_result,
                    watcher_result,
                    suggestion_result,
                    auto_sync_result,
                    (ssh_pool_result, ssh_result),
                    connection_probe_result,
                    (task_executor_result, session_result, rdp_result, embedded_rdp_result),
                ) = tokio::join!(
                    agent_manager.wait_for_shutdown_operations_until(deadline),
                    operations.shutdown_until(deadline),
                    stop_notification_bridge(notification_bridge, deadline),
                    transfers.shutdown_until(deadline),
                    stop_configuration_watcher(watcher, settings_refresh_task, deadline),
                    remote_command_suggestions.shutdown_until(deadline),
                    async {
                        match auto_sync.as_mut() {
                            Some(coordinator) => {
                                coordinator.shutdown_until(deadline.into_std()).await
                            }
                            None => Ok(()),
                        }
                    },
                    // Finish connection pool teardown first (cancel in-flight single-flight and close pooled connections), then let the underlying SSH drain its cleanup queue.
                    async {
                        let pool_result = pooled_remote_connections.shutdown_until(deadline).await;
                        let backend_result =
                            remote_connection_backend.shutdown_until(deadline).await;
                        (pool_result, backend_result)
                    },
                    connection_probe_backend.shutdown_until(deadline),
                    join_session_dependent_shutdowns(
                        task_executor.shutdown_until(deadline),
                        sessions.close_all_until(deadline),
                        shutdown_rdp(rdp_platform, deadline),
                        async {
                            rdp_embedded_factory
                                .shutdown_until(deadline)
                                .await
                                .map(|_| ())
                        },
                    ),
                );
                for (resource, result) in [
                    ("agent", agent_result),
                    ("operations", operations_result),
                    ("notifications", notification_result),
                    ("transfer", transfer_result),
                    ("configuration_watcher", watcher_result),
                    ("command_suggestions", suggestion_result),
                    ("auto_sync", auto_sync_result),
                    ("ssh_pool", ssh_pool_result),
                    ("ssh", ssh_result),
                    ("connection_probe", connection_probe_result),
                    ("task_executor", task_executor_result),
                    ("terminal_sessions", session_result),
                    ("rdp", rdp_result),
                    ("embedded_rdp", embedded_rdp_result),
                    (
                        "session_logs",
                        session_logs.shutdown_until(deadline.into_std()).await,
                    ),
                ] {
                    record_shutdown_result(&mut core_failures, resource, result);
                }
                core_failures
            },
        )
        .await?;

        // Clear staged passwords only after MCP, plugins, and all core services have exited cleanly; on failure keep the owner that still needs a retry.
        let mut final_failures = Vec::new();
        record_shutdown_result(
            &mut final_failures,
            "temporary_targets",
            self.external_launch
                .clear_temporary_targets_on_shutdown()
                .await,
        );
        if final_failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::infrastructure_with_source(
                "桌面退出时有资源未能完成收尾",
                ShutdownFailures(final_failures),
            ))
        }
    }
}

/// On timeout, keep the notification worker handle so later exit retries keep waiting on the same bridge task.
async fn stop_notification_bridge(
    bridge: &mut Option<NotificationBridge>,
    deadline: Instant,
) -> AppResult<()> {
    match bridge.as_mut() {
        Some(bridge) => bridge.shutdown_until(deadline).await,
        None => Ok(()),
    }
}

/// Stop the watcher and wait for settings consumers; on timeout keep the still-running join owner.
async fn stop_configuration_watcher(
    watcher: &mut Option<ConfigurationChangeWatcher>,
    settings_task: &mut Option<JoinHandle<AppResult<()>>>,
    deadline: Instant,
) -> AppResult<()> {
    let (watcher_result, task_result) = tokio::join!(
        stop_watcher(watcher, deadline),
        join_settings_refresh_task(settings_task, deadline),
    );
    let mut failures = Vec::new();
    append_failure(&mut failures, watcher_result);
    append_failure(&mut failures, task_result);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::infrastructure_with_source(
            "配置变更监听器未能全部退出",
            ShutdownFailures(failures),
        ))
    }
}

/// Stop system file observation and keep the timed-out worker handle for retry cleanup within the shared deadline.
async fn stop_watcher(
    watcher: &mut Option<ConfigurationChangeWatcher>,
    deadline: Instant,
) -> AppResult<()> {
    let Some(active) = watcher.as_mut() else {
        return Ok(());
    };
    active.shutdown_until(deadline.into_std()).await?;
    *watcher = None;
    Ok(())
}

/// Wait for the settings refresh task to truly finish; do not drop its JoinHandle on timeout.
async fn join_settings_refresh_task(
    task: &mut Option<JoinHandle<AppResult<()>>>,
    deadline: Instant,
) -> AppResult<()> {
    let Some(active) = task.as_mut() else {
        return Ok(());
    };
    let result = match timeout_at(deadline, active).await {
        Ok(result) => result,
        Err(_) => return Err(AppError::timeout("等待配置策略刷新任务退出")),
    };
    *task = None;
    result.map_err(|source| {
        AppError::infrastructure_with_source("配置策略刷新任务异常终止", source)
    })?
}

/// Bring the RDP supervised client process under the same absolute exit budget as other services; nothing to reclaim when not constructed.
pub(super) async fn shutdown_rdp(
    rdp: Option<&SystemRdpPlatformLauncher>,
    deadline: Instant,
) -> AppResult<()> {
    match rdp {
        Some(rdp) => rdp.shutdown_until(deadline).await.map(|_| ()),
        None => Ok(()),
    }
}

/// In parallel, wait for background tasks sharing the same session resources, PTYs, and both RDP owners to avoid mutual waiting that causes timeouts.
///
/// @author kongweiguang
pub(super) async fn join_session_dependent_shutdowns<E, S, R, I>(
    task_executor_shutdown: E,
    session_shutdown: S,
    rdp_shutdown: R,
    embedded_rdp_shutdown: I,
) -> (AppResult<()>, AppResult<()>, AppResult<()>, AppResult<()>)
where
    E: Future<Output = AppResult<()>>,
    S: Future<Output = AppResult<()>>,
    R: Future<Output = AppResult<()>>,
    I: Future<Output = AppResult<()>>,
{
    tokio::join!(
        task_executor_shutdown,
        session_shutdown,
        rdp_shutdown,
        embedded_rdp_shutdown
    )
}

/// Close the Agent write entry only after the MCP listener stops and clears the active endpoint; on failure keep the retryable order.
pub(super) async fn shutdown_mcp_before_agent_shutdown<F, B>(
    mcp_shutdown: F,
    begin_agent_shutdown: B,
) -> AppResult<()>
where
    F: Future<Output = AppResult<()>>,
    B: FnOnce(),
{
    mcp_shutdown.await?;
    begin_agent_shutdown();
    Ok(())
}

/// Advance graceful shutdown strictly in the three-phase order "1. MCP -> 2. Plugins -> 3. Core Services", sharing one absolute deadline.
///
/// Return early if Phase 1 MCP fails or times out, preserving Agent endpoint cleanup and retry; never close plugins before MCP is drained;
/// On Phase 2 plugin failure or timeout, record the real error and continue closing Phase 3 core services to avoid leaking core PTY/SSH handles, without faking success.
///
/// @author kongweiguang
pub(super) async fn shutdown_mcp_then_plugins_then_core<M, P, C>(
    mcp_phase: M,
    plugins_phase: P,
    core_phase: C,
) -> AppResult<()>
where
    M: Future<Output = AppResult<()>>,
    P: Future<Output = AppResult<()>>,
    C: Future<Output = Vec<AppError>>,
{
    let mut failures = Vec::new();
    if let Err(mcp_error) = mcp_phase.await {
        record_shutdown_result(&mut failures, "mcp", Err(mcp_error));
        return Err(AppError::infrastructure_with_source(
            "MCP 运行时尚未完成退出，保留 Agent endpoint 清理能力以供重试",
            ShutdownFailures(failures),
        ));
    }
    record_shutdown_result(&mut failures, "plugins", plugins_phase.await);
    failures.extend(core_phase.await);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::infrastructure_with_source(
            "桌面退出时有资源未能完成收尾",
            ShutdownFailures(failures),
        ))
    }
}

/// On cleanup failure keep the original error while also recording a fixed resource name for locating it.
fn record_shutdown_result(
    failures: &mut Vec<AppError>,
    resource: &'static str,
    result: AppResult<()>,
) {
    if let Err(error) = &result {
        log_shutdown_failure(resource, error);
    }
    append_failure(failures, result);
}

/// Diagnostics expose only product-defined resource names and error codes, never write paths, session identities, or underlying error text.
fn log_shutdown_failure(resource: &'static str, error: &AppError) {
    tracing::warn!(
        event = "HOST_RESOURCE_STOP_FAILED",
        shutdown_resource = resource,
        code = error.public_code().as_str(),
    );
}

/// Record one subsystem error and continue closing the remaining resources so the first failure does not skip later cleanup.
fn append_failure(failures: &mut Vec<AppError>, result: AppResult<()>) {
    if let Err(error) = result {
        failures.push(error);
    }
}

/// Keep all async exit errors as the source of a single safe error so diagnostics can inspect the original cause.
#[derive(Debug)]
pub(super) struct ShutdownFailures(pub(super) Vec<AppError>);

impl fmt::Display for ShutdownFailures {
    /// Show only the failure count; do not put protocol endpoints, file paths, or underlying error text into user prompts.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} 个桌面资源清理步骤失败", self.0.len())
    }
}

impl Error for ShutdownFailures {
    /// Keep the first typed failure in the standard error chain; the remaining failures stay in the aggregated source.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.first().map(|error| error as &(dyn Error + 'static))
    }
}

//! 桌面组合根的三段式绝对截止时间优雅关闭逻辑。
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
    /// 按「1. MCP -> 2. Plugins -> 3. Core Services」顺序使用同一绝对 `deadline` 优雅关闭全部桌面服务。
    ///
    /// - 第 1 阶段先停止 MCP listener 与在途请求并随后关闭 Agent intake，确保不再有新外部插件调用进入；
    /// - 第 2 阶段再停止外部插件运行时（Sidecar 与在途 Oneshot 进程及插件后台任务），保证其仍可使用共享执行器清理；
    /// - 第 3 阶段最后回收 Core Services（执行器、会话、SSH、传输、RDP 与日志），任何子系统超时或失败均如实返回。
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
                    // 先完成连接池收尾（取消在途 single-flight 并关闭池化连接），再由底层 SSH 统一排空清理队列。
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

        // 只在 MCP、插件与所有核心服务都已干净退出后才清除暂存密码，失败时保留仍需重试的 owner。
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

/// 超时保留 notification worker handle，后续退出重试继续等待同一桥接任务。
async fn stop_notification_bridge(
    bridge: &mut Option<NotificationBridge>,
    deadline: Instant,
) -> AppResult<()> {
    match bridge.as_mut() {
        Some(bridge) => bridge.shutdown_until(deadline).await,
        None => Ok(()),
    }
}

/// 停止 watcher 并等待 settings 消费者；超时保留仍在运行的 join owner。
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

/// 停止系统文件观察并保留超时 worker 的句柄，便于共享截止时间内的重试收尾。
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

/// 等待 settings refresh task 真正完成；超时时不丢弃其 JoinHandle。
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

/// 将 RDP 正在监管的客户端进程纳入与其它服务相同的绝对退出预算；未构造时无资源可回收。
pub(super) async fn shutdown_rdp(
    rdp: Option<&SystemRdpPlatformLauncher>,
    deadline: Instant,
) -> AppResult<()> {
    match rdp {
        Some(rdp) => rdp.shutdown_until(deadline).await.map(|_| ()),
        None => Ok(()),
    }
}

/// 并行等待依赖同一会话资源的后台任务、PTY 和两种 RDP owner，避免互相等待导致超时。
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

/// MCP listener 停止并清除活动 endpoint 后才关闭 Agent 写入口，失败时保留可重试顺序。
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

/// 严格按「1. MCP -> 2. Plugins -> 3. Core Services」三段顺序推进优雅关闭，共享同一绝对截止时间。
///
/// 第 1 阶段 MCP 失败或超时时提前返回，保留 Agent endpoint 清理与重试能力，禁止在 MCP 未排空前关闭插件；
/// 第 2 阶段插件失败或超时时记录真实错误并继续关闭第 3 阶段核心服务，避免核心 PTY/SSH 句柄泄漏，且不伪造成功。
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

/// 收尾失败时保留原始错误，同时留下可用于定位的固定资源名。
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

/// 诊断只公开产品定义的资源名和错误码，避免写入路径、会话身份或底层错误正文。
fn log_shutdown_failure(resource: &'static str, error: &AppError) {
    tracing::warn!(
        event = "HOST_RESOURCE_STOP_FAILED",
        shutdown_resource = resource,
        code = error.public_code().as_str(),
    );
}

/// 记录一个子系统错误并继续关闭其余资源，避免首个失败跳过后续清理。
fn append_failure(failures: &mut Vec<AppError>, result: AppResult<()>) {
    if let Err(error) = result {
        failures.push(error);
    }
}

/// 保留全部异步退出错误作为单一安全错误的 source，供诊断继续检查原始 cause。
#[derive(Debug)]
pub(super) struct ShutdownFailures(pub(super) Vec<AppError>);

impl fmt::Display for ShutdownFailures {
    /// 只展示失败数量，不把协议端点、文件路径或底层错误文本写入用户提示。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} 个桌面资源清理步骤失败", self.0.len())
    }
}

impl Error for ShutdownFailures {
    /// 将首个有类型的失败保留在标准错误链中；其余失败仍留在聚合 source 中。
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.first().map(|error| error as &(dyn Error + 'static))
    }
}

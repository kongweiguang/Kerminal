//! MCP stdio 无窗口传输宿主；stdin/stdout 仅承载 JSON-RPC 帧，退出遵循有界回收。
//!
//! @author kongweiguang

use std::{error::Error, time::Duration};

use kerminal_application::{AppError, AppResult};
use rmcp::{
    RoleServer,
    service::{QuitReason, ServerInitializeError, ServiceExt as _},
    transport::{IntoTransport, io::stdio},
};
use tokio::time::{Instant, timeout_at};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{McpServices, McpTransportMode, protocol::KerminalMcpHandler};

const STDIO_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 以标准输入输出运行无窗口 MCP 服务；外部关闭信号或 stdin EOF 均触发有序收尾。
///
/// 生产 stdio 入口先强制校验无头依赖完整，拒绝半装配对外发布完整工具目录。
///
/// @author kongweiguang
pub async fn serve_stdio(services: McpServices, shutdown: CancellationToken) -> AppResult<()> {
    services
        .validate_headless()
        .map_err(|error| AppError::infrastructure_with_source("MCP stdio 服务装配不完整", error))?;
    serve_transport(services, stdio(), shutdown).await
}

/// 面向任意 RMCP 传输运行同一套无头工具路由，供生产 stdio 与内存 duplex 协议测试共用。
///
/// 若客户端在握手前直接关闭管道或进程收到取消信号，按正常收尾退出而不是上报误导性初始化错误。
///
/// @author kongweiguang
pub async fn serve_transport<T, E, A>(
    services: McpServices,
    transport: T,
    shutdown: CancellationToken,
) -> AppResult<()>
where
    T: IntoTransport<RoleServer, E, A> + 'static,
    E: Error + Send + Sync + 'static,
{
    let services = services.with_transport_mode(McpTransportMode::HeadlessStdio);

    let service_lifetimes = TaskTracker::new();
    let service_cancellation = shutdown.child_token();
    let handler = KerminalMcpHandler::new(
        services,
        service_cancellation.clone(),
        service_lifetimes.token(),
    );
    let running = match handler
        .serve_with_ct(transport, service_cancellation.clone())
        .await
    {
        Ok(running) => running,
        Err(ServerInitializeError::Cancelled | ServerInitializeError::ConnectionClosed(_)) => {
            service_lifetimes.close();
            service_lifetimes.wait().await;
            return Ok(());
        }
        Err(error) => {
            service_lifetimes.close();
            service_lifetimes.wait().await;
            return Err(AppError::infrastructure_with_source(
                "MCP stdio 初始化失败",
                error,
            ));
        }
    };

    let mut wait_task = tokio::spawn(async move { running.waiting().await });
    let shutdown_deadline = tokio::select! {
        biased;
        join_result = &mut wait_task => {
            handle_wait_result(join_result)?;
            Instant::now() + STDIO_SHUTDOWN_TIMEOUT
        }
        _ = shutdown.cancelled() => {
            service_cancellation.cancel();
            let deadline = Instant::now() + STDIO_SHUTDOWN_TIMEOUT;
            match timeout_at(deadline, &mut wait_task).await {
                Ok(join_result) => {
                    handle_wait_result(join_result)?;
                }
                Err(_) => {
                    wait_task.abort();
                    return Err(AppError::timeout("等待 MCP stdio 会话退出"));
                }
            }
            deadline
        }
    };

    service_lifetimes.close();
    timeout_at(shutdown_deadline, service_lifetimes.wait())
        .await
        .map_err(|_| AppError::timeout("等待 MCP stdio 处理器回收"))?;
    Ok(())
}

/// 将 RMCP 循环退出原因映射为统一应用错误，避免静默吞掉 worker panic。
///
/// @author kongweiguang
fn handle_wait_result(
    join_result: Result<Result<QuitReason, tokio::task::JoinError>, tokio::task::JoinError>,
) -> AppResult<()> {
    match join_result {
        Ok(Ok(QuitReason::Closed | QuitReason::Cancelled)) => Ok(()),
        Ok(Ok(QuitReason::JoinError(error))) => Err(AppError::infrastructure_with_source(
            "MCP stdio 服务任务异常终止",
            error,
        )),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) | Err(error) => Err(AppError::infrastructure_with_source(
            "MCP stdio 服务等待任务异常终止",
            error,
        )),
    }
}

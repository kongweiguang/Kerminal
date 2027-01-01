//! Headless MCP stdio transport host; stdin/stdout carry only JSON-RPC frames, and exit follows
//! bounded reclamation.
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

/// Run the headless MCP service over standard input/output; an external shutdown signal or
/// stdin EOF triggers orderly wind-down.
///
/// The production stdio entry first enforces that headless dependencies are complete, refusing
/// to publish the full tool catalog from a half-wired setup.
///
/// @author kongweiguang
pub async fn serve_stdio(services: McpServices, shutdown: CancellationToken) -> AppResult<()> {
    services
        .validate_headless()
        .map_err(|error| AppError::infrastructure_with_source("MCP stdio 服务装配不完整", error))?;
    serve_transport(services, stdio(), shutdown).await
}

/// Run the same headless tool routing over any RMCP transport, shared by production stdio and
/// in-memory duplex protocol tests.
///
/// If the client closes the pipe before handshake or the process receives a cancellation signal,
/// exit as a normal wind-down rather than reporting a misleading initialization error.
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

/// Map the RMCP loop exit reason to a unified application error, avoiding silently swallowing a
/// worker panic.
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

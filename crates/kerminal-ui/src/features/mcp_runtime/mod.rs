//! MCP listener status and lifecycle control panel.
//!
//! @author kongweiguang

use std::{future::Future, sync::Arc, task::Poll, time::Duration};

use gpui_kit::{Context, IntoElement, Render, Window};
use kerminal_application::{
    AppError, ApplicationTaskExecutor,
    mcp_runtime::{Instant, McpRuntimeControl, McpRuntimeSnapshot, McpRuntimeState},
};
use tokio_util::sync::CancellationToken;

mod render;

/// The MCP service panel only manages the application ports. The synchronization and retry mechanisms for listeners and endpoints are handled by the runtime adapter.
pub struct McpRuntimePanel {
    runtime: Arc<dyn McpRuntimeControl>,
    executor: ApplicationTaskExecutor,
    snapshot: McpRuntimeSnapshot,
    operation: Option<RuntimeOperation>,
    start_cancellation: Option<CancellationToken>,
    status: Option<String>,
    generation: u64,
}

/// The generation number of each UI operation. This helps ensure that the results of older tasks do not overwrite new operations initiated later.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RuntimeOperation {
    Start,
    Stop,
}

impl McpRuntimePanel {
    /// Use the unique runtime control provided by the desktop setup to create panels. Avoid launching listeners simply by opening pages.
    pub fn new(runtime: Arc<dyn McpRuntimeControl>, executor: ApplicationTaskExecutor) -> Self {
        let snapshot = runtime.snapshot();
        Self {
            runtime,
            executor,
            snapshot,
            operation: None,
            start_cancellation: None,
            status: None,
            generation: 0,
        }
    }

    /// The Root can refresh the actual status of resources belonging to the same owner after the Agent process is completed, without requiring the server or service graph to be reconstructed.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.snapshot = self.runtime.snapshot();
        if self.operation.is_none() {
            self.status = self
                .snapshot
                .failure_reason
                .clone()
                .or_else(|| self.snapshot.unavailable_reason.clone());
        }
        cx.notify();
    }

    /// Explicitly start the MCP listener; even after the request is canceled, the controller remains responsible for terminating or retaining the original owner.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.operation.is_some()
            || !matches!(
                self.snapshot.state,
                McpRuntimeState::Stopped | McpRuntimeState::Synchronizing | McpRuntimeState::Failed
            )
        {
            return;
        }
        let user_cancellation = CancellationToken::new();
        self.start_cancellation = Some(user_cancellation.clone());
        self.begin_operation(RuntimeOperation::Start, cx);

        let runtime = Arc::clone(&self.runtime);
        let executor = self.executor.clone();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |task_cancellation| async move {
                    let operation_cancellation = CancellationToken::new();
                    let operation = runtime.start(operation_cancellation.clone());
                    await_operation_with_cooperative_cancellation(
                        operation,
                        operation_cancellation,
                        user_cancellation,
                        task_cancellation,
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.finish_operation(generation, result, cx)
            });
        })
        .detach();
    }

    /// Cancel the pending start; after the adapter receives the cancellation request, it still waits for the listener/context to complete the cleanup process.
    pub fn cancel_start(&mut self, cx: &mut Context<Self>) {
        if let Some(cancellation) = self.start_cancellation.as_ref() {
            cancellation.cancel();
            self.status = Some(
                crate::locale::text(
                    "正在请求取消启动并等待资源收尾…",
                    "Requesting start cancellation and waiting for cleanup…",
                )
                .to_string(),
            );
            cx.notify();
        }
    }

    /// Stop the listener using a bounded deadline; retain the controller owner in case of timeout, and allow the interface to be clicked again for retrying.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if self.operation.is_some()
            || self.snapshot.state == McpRuntimeState::Unavailable
            || (self.snapshot.endpoint.is_none() && !self.snapshot.endpoint_sync_pending)
        {
            return;
        }
        self.begin_operation(RuntimeOperation::Stop, cx);

        let runtime = Arc::clone(&self.runtime);
        let executor = self.executor.clone();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_task_cancellation| async move {
                    runtime
                        .stop_until(Instant::now() + Duration::from_secs(5))
                        .await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.finish_operation(generation, result, cx)
            });
        })
        .detach();
    }

    /// The replication only applies to the client JSON data published when the service is fully running. Invalid addresses in the “stopped/pending” state will not be replicated.
    pub fn copy_client_config(&mut self, cx: &mut Context<Self>) {
        let Some(client_json) = self.snapshot.client_json.clone() else {
            self.status = Some(
                crate::locale::text(
                    "服务运行并完成 Agent 同步后才能复制配置。",
                    "Start the server and finish Agent synchronization before copying the config.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(client_json));
        self.status =
            Some(crate::locale::text("客户端配置已复制。", "Client config copied.").to_string());
        cx.notify();
    }

    /// Create a new generation for asynchronous operations and clear the state from the previous round, to prevent duplicate operations from affecting the same resource.
    fn begin_operation(&mut self, operation: RuntimeOperation, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.operation = Some(operation);
        self.status = None;
        cx.notify();
    }

    /// It only accepts the results of the current operation and rereads the state from the controller. It does not consider the local results as part of the listener’s data.
    fn finish_operation(
        &mut self,
        generation: u64,
        result: Result<McpRuntimeSnapshot, AppError>,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation {
            return;
        }
        let completed_operation = self.operation.take();
        self.start_cancellation = None;
        self.snapshot = self.runtime.snapshot();
        self.status = match result {
            Ok(snapshot) => {
                self.snapshot = snapshot;
                match completed_operation {
                    Some(RuntimeOperation::Start) => Some(
                        crate::locale::text("MCP 服务已启动。", "MCP server started.").to_string(),
                    ),
                    Some(RuntimeOperation::Stop) => Some(
                        crate::locale::text("MCP 服务已停止。", "MCP server stopped.").to_string(),
                    ),
                    None => None,
                }
            }
            Err(error) => Some(error.public_message().to_owned()),
        }
        .or_else(|| self.snapshot.failure_reason.clone())
        .or_else(|| self.snapshot.unavailable_reason.clone());
        cx.notify();
    }
}

impl Render for McpRuntimePanel {
    /// Light colors, dark colors, and system-specific tokens share the same semantic theme. Both states and replicable endpoints always come from the actual owner.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_panel(window, cx)
    }
}

/// When canceling, only the running use cases are notified, and the system continues to wait for their cleanup results. This prevents the listener from being discarded during the cleanup process.
async fn await_operation_with_cooperative_cancellation<T, Fut>(
    operation: Fut,
    operation_cancellation: CancellationToken,
    user_cancellation: CancellationToken,
    task_cancellation: CancellationToken,
) -> T
where
    T: Send,
    Fut: Future<Output = T> + Send,
{
    let mut operation = Box::pin(operation);
    let mut user_cancelled = Box::pin(user_cancellation.cancelled());
    let mut task_cancelled = Box::pin(task_cancellation.cancelled());
    let mut cancellation_sent = false;

    std::future::poll_fn(|context| {
        if let Poll::Ready(result) = operation.as_mut().poll(context) {
            return Poll::Ready(result);
        }
        if !cancellation_sent
            && (user_cancelled.as_mut().poll(context).is_ready()
                || task_cancelled.as_mut().poll(context).is_ready())
        {
            cancellation_sent = true;
            operation_cancellation.cancel();
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
#[path = "../../../tests/unit/mcp_runtime_cancellation.rs"]
mod cancellation_tests;

//! Retain the Agent endpoint update task handle, ensuring cancellation and retry do not slip
//! away from the resource owner.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{AppError, AppResult, agents::AgentService};
use tokio::{
    sync::Mutex,
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::McpRuntimeController;

/// Shared background task slot with re-entrant waiting; after a timeout it is still held by the
/// same owner for another wait.
///
/// @author kongweiguang
pub(super) type PendingEndpointSyncTask = Arc<Mutex<Option<JoinHandle<AppResult<()>>>>>;

/// The desired target and JoinHandle of the Agent context update task; kept after the deadline
/// elapses for another wait.
///
/// @author kongweiguang
pub(super) struct PendingEndpointSync {
    pub(super) desired_endpoint: Option<String>,
    pub(super) task_endpoint: Option<Option<String>>,
    pub(super) cancellation: Option<CancellationToken>,
    pub(super) task: Option<PendingEndpointSyncTask>,
}

/// Result of waiting for the Agent endpoint update; a timeout only ends the wait and does not
/// lose the underlying task.
pub(super) enum SyncTaskOutcome {
    Completed(AppResult<()>),
    DeadlineElapsed,
}

impl McpRuntimeController {
    /// Sync the Agent endpoint without holding the listener owner lock across application use
    /// case calls.
    ///
    /// @author kongweiguang
    pub(super) async fn progress_endpoint_sync(
        &self,
        desired_endpoint: Option<String>,
        request_cancellation: Option<CancellationToken>,
        deadline: Option<Instant>,
    ) -> AppResult<()> {
        let Some(agent_service) = self.agent_service.as_ref().cloned() else {
            return Err(AppError::unsupported(
                "Agent endpoint synchronization is unavailable",
            ));
        };

        let (task_owner, task_endpoint, cancellation) = {
            let mut owner = self.owner.lock().await;
            let pending = owner
                .pending_sync
                .get_or_insert_with(|| PendingEndpointSync {
                    desired_endpoint: desired_endpoint.clone(),
                    task_endpoint: None,
                    cancellation: None,
                    task: None,
                });
            pending.desired_endpoint = desired_endpoint.clone();
            (
                pending.task.clone(),
                pending.task_endpoint.clone(),
                pending.cancellation.clone(),
            )
        };

        if let Some(task_owner) = task_owner.as_ref()
            && task_endpoint.as_ref() != Some(&desired_endpoint)
        {
            if let Some(cancellation) = cancellation.as_ref() {
                cancellation.cancel();
            }
            match await_sync_task(task_owner, deadline).await {
                SyncTaskOutcome::Completed(_) => {
                    let mut owner = self.owner.lock().await;
                    if let Some(pending) = owner.pending_sync.as_mut()
                        && pending
                            .task
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, task_owner))
                    {
                        pending.task = None;
                        pending.task_endpoint = None;
                        pending.cancellation = None;
                    }
                }
                SyncTaskOutcome::DeadlineElapsed => {
                    return Err(AppError::timeout("MCP endpoint synchronization"));
                }
            }
        }

        let (task_owner, task_endpoint) = {
            let mut owner = self.owner.lock().await;
            let pending = owner
                .pending_sync
                .get_or_insert_with(|| PendingEndpointSync {
                    desired_endpoint: desired_endpoint.clone(),
                    task_endpoint: None,
                    cancellation: None,
                    task: None,
                });
            pending.desired_endpoint = desired_endpoint.clone();
            if pending.task.is_none() {
                let task_cancellation = CancellationToken::new();
                let task_token = task_cancellation.clone();
                let request_token = request_cancellation.clone();
                let shutdown_token = self.active_controller_cancellation().unwrap_or_default();
                let endpoint = desired_endpoint.clone();
                let cancel_on_shutdown = endpoint.is_some();
                let task_owner = Arc::new(Mutex::new(None));
                let task_slot = Arc::clone(&task_owner);
                let agent_service = Arc::clone(&agent_service);
                let task = self.runtime.spawn(async move {
                    run_endpoint_sync(
                        agent_service,
                        endpoint,
                        task_token,
                        request_token,
                        shutdown_token,
                        cancel_on_shutdown,
                    )
                    .await
                });
                *task_owner.lock().await = Some(task);
                pending.task_endpoint = Some(desired_endpoint.clone());
                pending.cancellation = Some(task_cancellation);
                pending.task = Some(task_slot);
            }
            (pending.task.clone(), pending.task_endpoint.clone())
        };

        let Some(task_owner) = task_owner else {
            return Err(AppError::infrastructure(
                "MCP endpoint sync task is missing",
            ));
        };
        if task_endpoint.as_ref() != Some(&desired_endpoint) {
            return Err(AppError::conflict(
                "MCP endpoint synchronization target changed",
            ));
        }

        match await_sync_task(&task_owner, deadline).await {
            SyncTaskOutcome::Completed(Ok(())) => {
                let mut owner = self.owner.lock().await;
                if owner.pending_sync.as_ref().is_some_and(|pending| {
                    pending
                        .task
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &task_owner))
                }) {
                    owner.pending_sync = None;
                }
                Ok(())
            }
            SyncTaskOutcome::Completed(Err(error)) => {
                self.clear_completed_sync_task(&task_owner).await;
                Err(error)
            }
            SyncTaskOutcome::DeadlineElapsed => {
                Err(AppError::timeout("MCP endpoint synchronization"))
            }
        }
    }

    /// Remove the handle once the task has finished, but keep the desired endpoint for a later
    /// CAS retry.
    async fn clear_completed_sync_task(
        &self,
        task_owner: &Arc<Mutex<Option<JoinHandle<AppResult<()>>>>>,
    ) {
        let mut owner = self.owner.lock().await;
        if let Some(pending) = owner.pending_sync.as_mut()
            && pending
                .task
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, task_owner))
        {
            pending.task = None;
            pending.task_endpoint = None;
            pending.cancellation = None;
        }
    }

    /// Clone the controller shutdown token, avoiding holding the standard lock during async work.
    fn active_controller_cancellation(&self) -> Option<CancellationToken> {
        self.active_shutdown
            .lock()
            .ok()
            .and_then(|active| active.as_ref().map(|owner| owner.cancellation.clone()))
    }
}

/// Wait on a mutable JoinHandle; after a timeout leave the handle in the shared owner so the
/// caller can retry.
async fn await_sync_task(
    task_owner: &Arc<Mutex<Option<JoinHandle<AppResult<()>>>>>,
    deadline: Option<Instant>,
) -> SyncTaskOutcome {
    let mut task_owner = task_owner.lock().await;
    let Some(task) = task_owner.as_mut() else {
        return SyncTaskOutcome::Completed(Err(AppError::infrastructure(
            "MCP endpoint sync task is missing",
        )));
    };
    let outcome = match deadline {
        Some(deadline) => match timeout_at(deadline, &mut *task).await {
            Ok(result) => SyncTaskOutcome::Completed(join_result(result)),
            Err(_) => SyncTaskOutcome::DeadlineElapsed,
        },
        None => SyncTaskOutcome::Completed(join_result((&mut *task).await)),
    };
    if matches!(&outcome, SyncTaskOutcome::Completed(_)) {
        task_owner.take();
    }
    outcome
}

/// Convert an endpoint worker panic into a safe application error while keeping the diagnostic
/// source.
fn join_result(result: Result<AppResult<()>, tokio::task::JoinError>) -> AppResult<()> {
    result.map_err(|error| {
        AppError::infrastructure_with_source("Agent endpoint synchronization task failed", error)
    })?
}

/// After cancellation, tell the Agent use case to exit cooperatively and wait for it to keep or
/// commit the actual workspace state.
async fn run_endpoint_sync(
    agent_service: Arc<dyn AgentService>,
    endpoint: Option<String>,
    task_token: CancellationToken,
    request_token: Option<CancellationToken>,
    shutdown_token: CancellationToken,
    cancel_on_shutdown: bool,
) -> AppResult<()> {
    let mut operation =
        Box::pin(agent_service.configure_mcp_endpoint(endpoint, task_token.clone()));
    match (request_token, cancel_on_shutdown) {
        (Some(request), true) => tokio::select! {
            biased;
            result = operation.as_mut() => result,
            _ = request.cancelled() => {
                task_token.cancel();
                operation.await
            }
            _ = shutdown_token.cancelled() => {
                task_token.cancel();
                operation.await
            }
        },
        (Some(request), false) => tokio::select! {
            biased;
            result = operation.as_mut() => result,
            _ = request.cancelled() => {
                task_token.cancel();
                operation.await
            }
        },
        (None, true) => tokio::select! {
            biased;
            result = operation.as_mut() => result,
            _ = shutdown_token.cancelled() => {
                task_token.cancel();
                operation.await
            }
        },
        (None, false) => operation.await,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/runtime_control.rs"]
mod tests;

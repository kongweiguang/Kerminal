//! Unified 12s absolute-deadline cleanup queue and async shutdown coordinators.
//!
//! @author kongweiguang

use super::*;

/// Post-assembly cleanup does not occupy the GPUI thread and still uses the unified absolute shutdown budget.
///
/// @author kongweiguang
pub(crate) fn spawn_composition_cleanup(
    mut composition: DesktopComposition,
    runtime: tokio::runtime::Handle,
    deadline: TokioInstant,
) -> tokio::task::JoinHandle<AppResult<()>> {
    runtime.spawn(async move {
        let result = composition.shutdown_until(deadline).await;
        if let Err(error) = &result {
            tracing::error!(
                event = "DESKTOP_COMPOSITION_CLEANUP_FAILED",
                code = error.public_code().as_str()
            );
        }
        result
    })
}

/// A successful assembly for a stale generation cannot enter the workbench but is fully reclaimed in the background, avoiding leaked services on cancel/rapid recovery clicks.
///
/// @author kongweiguang
pub(crate) fn spawn_prepared_cleanup(
    prepared: PreparedComposition,
    shared: &UiShared,
) -> tokio::task::JoinHandle<AppResult<()>> {
    let runtime = shared.runtime_handle.clone();
    let deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
    runtime.spawn(async move {
        let PreparedComposition {
            composition,
            reacquired_primary,
            ..
        } = prepared;
        let mut composition = composition;
        let mut first_error: Option<AppError> = None;
        if let Some(primary) = reacquired_primary
            && let Err(error) = primary.shutdown_handle().shutdown_until(deadline).await
        {
            tracing::warn!(event = "STALE_RECOVERY_PRIMARY_CLEANUP_FAILED", error = %error);
            first_error = Some(AppError::infrastructure_with_source(
                "失效恢复主实例收尾失败",
                error,
            ));
        }
        if let Err(error) = composition.shutdown_until(deadline).await {
            tracing::warn!(
                event = "STALE_RECOVERY_COMPOSITION_CLEANUP_FAILED",
                code = error.public_code().as_str()
            );
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

/// Shut down the listener asynchronously on the shared runtime; GPUI does not block_on, and failures propagate via the tracking task.
///
/// @author kongweiguang
pub(crate) fn spawn_primary_cleanup(
    runtime: &tokio::runtime::Handle,
    primary: PrimaryInstance<String>,
    context: &'static str,
) -> CleanupTask {
    let deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
    runtime.spawn(async move {
        let result = primary
            .shutdown_handle()
            .shutdown_until(deadline)
            .await
            .map_err(|error| AppError::infrastructure_with_source(context, error));
        if let Err(error) = &result {
            tracing::warn!(event = "PRIMARY_INSTANCE_CLEANUP_FAILED", error = %error);
        }
        result
    })
}

/// Register a listener cleanup task, retaining errors for the next recovery gate or final cleanup check.
///
/// @author kongweiguang
pub(super) fn track_primary_cleanup(
    shared: &UiShared,
    primary: PrimaryInstance<String>,
    context: &'static str,
) {
    let task = spawn_primary_cleanup(&shared.runtime_handle, primary, context);
    shared.launch_state.borrow_mut().cleanup_tasks.push(task);
}

/// Compute the cleanup deadline once per startup instance so failure retries and final exit do not separately extend the wait budget for the same resource.
///
/// @author kongweiguang
pub(super) fn shared_cleanup_deadline(shared: &UiShared) -> TokioInstant {
    let mut state = shared.launch_state.borrow_mut();
    *state
        .cleanup_deadline
        .get_or_insert_with(|| TokioInstant::now() + SHUTDOWN_TIMEOUT)
}

/// Cleanup handles are shareable between GPUI and Tokio; the join gate itself stays in the queue so cancellation receipts do not lose unfinished work.
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub(super) struct CleanupTaskQueue {
    tasks: Arc<Mutex<Vec<CleanupTask>>>,
    failures: Arc<Mutex<Vec<AppError>>>,
}

impl CleanupTaskQueue {
    /// Register a cleanup or join gate handle; the lock only protects the queue and is never held across await.
    ///
    /// @author kongweiguang
    pub(super) fn push(&self, task: CleanupTask) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(task);
    }

    /// Take handles to wait for, optionally excluding the current gate to avoid the gate waiting on itself and deadlocking.
    ///
    /// @author kongweiguang
    pub(super) fn take(&self, exclude: Option<tokio::task::Id>) -> Vec<CleanupTask> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(exclude) = exclude else {
            return std::mem::take(&mut *tasks);
        };
        let mut taken = Vec::new();
        let mut index = 0;
        while index < tasks.len() {
            if tasks[index].id() == exclude {
                index += 1;
            } else {
                taken.push(tasks.remove(index));
            }
        }
        taken
    }

    /// Return timed-out or unpolled handles to the queue, retaining ownership for later retries and final cleanup.
    ///
    /// @author kongweiguang
    pub(super) fn requeue(&self, tasks: Vec<CleanupTask>) {
        if tasks.is_empty() {
            return;
        }
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(tasks);
    }

    /// Keep already-reported cleanup failures so final cleanup can still return them and they are not lost when gate handles are reclaimed.
    ///
    /// @author kongweiguang
    pub(super) fn record_failure(&self, error: AppError) {
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if failures.is_empty() {
            failures.push(error);
        }
    }

    /// Take the first cleanup failure to propagate in final cleanup.
    ///
    /// @author kongweiguang
    pub(super) fn take_failures(&self) -> Vec<AppError> {
        std::mem::take(
            &mut *self
                .failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// Remove a completed gate after receiving its receipt; on cancellation this is not done and the queue keeps the handle.
    ///
    /// @author kongweiguang
    pub(super) fn reap(&self, gate_id: tokio::task::Id) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|task| task.id() != gate_id);
    }
}

pub(super) struct CleanupJoinOutcome {
    pub(super) tasks: Vec<CleanupTask>,
    pub(super) failure: Option<AppError>,
}

/// Actual waiting logic is only invoked inside the Tokio runtime; timed-out handles remain in inputs for the caller to re-enqueue.
///
/// @author kongweiguang
pub(super) async fn join_cleanup_tasks_inner(
    tasks: &mut Vec<CleanupTask>,
    deadline: TokioInstant,
) -> Option<AppError> {
    let mut failure = None;
    let mut index = 0;
    while index < tasks.len() {
        match tokio::time::timeout_at(deadline, &mut tasks[index]).await {
            Ok(Ok(Ok(()))) => {
                tasks.remove(index);
            }
            Ok(Ok(Err(error))) => {
                tasks.remove(index);
                if failure.is_none() {
                    failure = Some(error);
                }
            }
            Ok(Err(error)) => {
                tasks.remove(index);
                if failure.is_none() {
                    failure = Some(AppError::infrastructure_with_source(
                        "桌面后台清理任务失败",
                        error,
                    ));
                }
            }
            Err(_) => {
                if failure.is_none() {
                    failure = Some(AppError::timeout("桌面后台清理任务"));
                }
                index += 1;
            }
        }
    }
    failure
}

/// Wait inside the runtime for initial handles and work re-enqueued by prior gates; the gate itself is never taken again.
///
/// @author kongweiguang
pub(super) async fn join_cleanup_queue(
    queue: &CleanupTaskQueue,
    mut tasks: Vec<CleanupTask>,
    own_gate: Option<tokio::task::Id>,
    deadline: TokioInstant,
) -> CleanupJoinOutcome {
    let mut failure = None;
    loop {
        tasks.extend(queue.take(own_gate));
        if tasks.is_empty() {
            break;
        }
        let next_failure = join_cleanup_tasks_inner(&mut tasks, deadline).await;
        if failure.is_none() {
            failure = next_failure;
        }
        if !tasks.is_empty() {
            break;
        }
    }
    CleanupJoinOutcome { tasks, failure }
}

/// Start a cleanup wait from any thread; both timer and JoinHandle polling happen on the shared Tokio runtime.
///
/// @author kongweiguang
pub(super) fn join_cleanup_tasks(
    runtime: &tokio::runtime::Handle,
    queue: CleanupTaskQueue,
    tasks: Vec<CleanupTask>,
    own_gate: Option<tokio::task::Id>,
    deadline: TokioInstant,
) -> tokio::task::JoinHandle<CleanupJoinOutcome> {
    runtime.spawn(async move { join_cleanup_queue(&queue, tasks, own_gate, deadline).await })
}

/// Run the cleanup gate on the shared runtime; GPUI only awaits a oneshot, while the queue keeps the gate handle to resist cancellation.
///
/// @author kongweiguang
pub(super) fn spawn_cleanup_gate(
    runtime: &tokio::runtime::Handle,
    queue: CleanupTaskQueue,
    deadline: TokioInstant,
) -> (oneshot::Receiver<Option<AppError>>, tokio::task::Id) {
    let tasks = queue.take(None);
    let (sender, receiver) = oneshot::channel();
    let gate_queue = queue.clone();
    let gate = runtime.spawn(async move {
        let own_gate = tokio::task::id();
        let outcome = join_cleanup_queue(&gate_queue, tasks, Some(own_gate), deadline).await;
        gate_queue.requeue(outcome.tasks);
        let failure = outcome.failure;
        let result = match failure.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        };
        let _ = sender.send(failure);
        result
    });
    let gate_id = gate.id();
    queue.push(gate);
    (receiver, gate_id)
}

/// Uniformly reclaim the workbench host, recovery-state main instance, and background cleanup tasks against the same absolute deadline.
///
/// @author kongweiguang
pub(super) fn finalize_desktop_launch(
    shared: &UiShared,
    runtime: &ApplicationRuntime,
) -> AppResult<()> {
    let deadline = shared_cleanup_deadline(shared);
    let queue = shared.launch_state.borrow().cleanup_tasks.clone();
    let (host, primary) = {
        let mut state = shared.launch_state.borrow_mut();
        state.activation_target = None;
        (state.host.take(), state.primary.take())
    };
    let tasks = queue.take(None);
    let cleanup_runtime = runtime.handle();
    let failure = runtime.block_on(async move {
        let mut failure = None;
        if let Some(mut host) = host {
            tracing::info!(event = "DESKTOP_HOST_FINALIZE_BEGIN");
            if let Err(error) = host.finalize(deadline).await {
                failure = Some(error);
            }
            tracing::info!(event = "DESKTOP_HOST_FINALIZE_COMPLETE");
        } else if let Some(primary) = primary
            && let Err(error) = primary.shutdown_handle().shutdown_until(deadline).await
        {
            failure = Some(AppError::infrastructure_with_source(
                "恢复窗口的单实例监听器收尾失败",
                error,
            ));
        }
        match join_cleanup_tasks(&cleanup_runtime, queue.clone(), tasks, None, deadline).await {
            Ok(outcome) => {
                queue.requeue(outcome.tasks);
                if failure.is_none() {
                    failure = outcome.failure;
                }
            }
            Err(error) => {
                if failure.is_none() {
                    failure = Some(AppError::infrastructure_with_source(
                        "桌面清理等待任务失败",
                        error,
                    ));
                }
            }
        }
        if failure.is_none() {
            failure = queue.take_failures().into_iter().next();
        }
        failure
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Reclaim the host asynchronously after the workbench fails to open; the recovery window can still show the error, and later retries reacquire the single instance.
///
/// @author kongweiguang
pub(crate) fn spawn_host_cleanup(shared: &UiShared) -> tokio::task::JoinHandle<AppResult<()>> {
    shared.launch_state.borrow_mut().activation_target = None;
    let host = shared.launch_state.borrow_mut().host.take();
    let runtime = shared.runtime_handle.clone();
    let Some(mut host) = host else {
        return runtime.spawn(async { Ok(()) });
    };
    // Allocate the shared deadline only when the real workbench host begins closing.
    let deadline = shared_cleanup_deadline(shared);
    runtime.spawn(async move {
        let result = host.finalize(deadline).await;
        if let Err(error) = &result {
            tracing::error!(
                event = "DESKTOP_HOST_CLEANUP_FAILED",
                code = error.public_code().as_str()
            );
        }
        result
    })
}

/// Register the host cleanup task, retaining the inner AppError for final cleanup and the next recovery action check.
///
/// @author kongweiguang
pub(super) fn track_host_cleanup(shared: &UiShared) {
    let task = spawn_host_cleanup(shared);
    shared.launch_state.borrow_mut().cleanup_tasks.push(task);
}

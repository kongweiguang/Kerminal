//! Deliver use cases initiated by external executors such as GPUI to the application's unique Tokio runtime.
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    runtime::Handle,
    sync::{oneshot, watch},
    time::{Instant, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{AppError, AppResult};

/// Wait within the shared executor task for existing resources to be reclaimed; the caller retains
/// the resource owner and recovery entry after a timeout occurs. The timeout implementation is left
/// at the application layer, and the UI does not need to rely on the asynchronous runtime or create
/// its own timers.
///
/// @author kongweiguang
pub async fn await_until<T>(
    deadline: std::time::Instant,
    operation: &'static str,
    future: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    if std::time::Instant::now() >= deadline {
        return Err(AppError::Timeout { operation });
    }
    timeout_at(Instant::from_std(deadline), future)
        .await
        .map_err(|_| AppError::Timeout { operation })?
}

/// Clonable asynchronous execution entry points; all submitted tasks enter a shared tracker and support collaborative cancellation.
#[derive(Clone)]
pub struct ApplicationTaskExecutor {
    runtime: Handle,
    supervisor: Arc<TaskSupervisor>,
}

/// The number of tasks reported to external parties compared to the number of managed tasks; all idle executors have been correctly identified and removed from the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApplicationTaskSnapshot {
    /// False indicates that the application is closed and will no longer accept new backend use cases.
    pub accepting: bool,
    /// The number of background use cases currently held by the supervisor and not yet returned.
    pub active_tasks: usize,
}

/// The shared supervisor can close the intake or register tasks during a short lock interval, thereby eliminating race conditions that arise from exit and submission operations.
struct TaskSupervisor {
    lifecycle: Arc<Mutex<ApplicationTaskSnapshot>>,
    updates: watch::Sender<ApplicationTaskSnapshot>,
    cancellation: CancellationToken,
    tasks: TaskTracker,
}

/// When the waiting party is discarded, the corresponding business token is canceled. The Tokio task is still handled by the tracker for cleanup and joining.
struct CancelOnDrop {
    cancellation: CancellationToken,
    armed: bool,
}

impl ApplicationTaskExecutor {
    /// It only accepts the runtime handle held by the composition root, to avoid creating thread
    /// pools for each interface or service. It also publishes the initial snapshot of inactive
    /// tasks, allowing the host to retrieve service status from the same executor.
    ///
    /// @author kongweiguang
    pub fn new(runtime: Handle) -> Self {
        let initial_snapshot = ApplicationTaskSnapshot {
            accepting: true,
            active_tasks: 0,
        };
        let (updates, _) = watch::channel(initial_snapshot);
        Self {
            runtime,
            supervisor: Arc::new(TaskSupervisor {
                lifecycle: Arc::new(Mutex::new(initial_snapshot)),
                updates,
                cancellation: CancellationToken::new(),
                tasks: TaskTracker::new(),
            }),
        }
    }

    /// Subscribe to real-time changes in intake/task count, so that the host interface can remove the active workbench when it is first turned off.
    ///
    /// @author kongweiguang
    pub fn subscribe_state(&self) -> watch::Receiver<ApplicationTaskSnapshot> {
        self.supervisor.updates.subscribe()
    }

    /// Execute and register the task in the application runtime; the waiting party will only trigger the token, without detaching or abruptly aborting the task.
    pub async fn run<T, Build, Fut>(&self, build: Build) -> AppResult<T>
    where
        T: Send + 'static,
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = AppResult<T>> + Send + 'static,
    {
        self.run_inner(None, build).await
    }

    /// Allow the caller to request cancellation of the service, but retain the task until the use case indicates that the task has been successfully completed or an unknown result is reported.
    pub async fn run_cancellable<T, Build, Fut>(
        &self,
        caller_cancellation: CancellationToken,
        build: Build,
    ) -> AppResult<T>
    where
        T: Send + 'static,
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = AppResult<T>> + Send + 'static,
    {
        self.run_inner(Some(caller_cancellation), build).await
    }

    /// There is a shared supervision mechanism for execution paths; additional cancellations only notify the business token, without discarding the currently submitted write operations.
    ///
    /// @author kongweiguang
    async fn run_inner<T, Build, Fut>(
        &self,
        caller_cancellation: Option<CancellationToken>,
        build: Build,
    ) -> AppResult<T>
    where
        T: Send + 'static,
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = AppResult<T>> + Send + 'static,
    {
        let cancellation = self.supervisor.cancellation.child_token();
        let task_cancellation = cancellation.clone();
        let (result_sender, result_receiver) = oneshot::channel();
        let task = async move {
            if caller_cancellation
                .as_ref()
                .is_some_and(|cancellation| cancellation.is_cancelled())
            {
                task_cancellation.cancel();
            }
            let operation = build(task_cancellation.clone());
            let result = if let Some(caller_cancellation) = caller_cancellation {
                tokio::pin!(operation);
                tokio::select! {
                    biased;
                    _ = caller_cancellation.cancelled() => {
                        task_cancellation.cancel();
                        operation.await
                    },
                    result = &mut operation => result,
                }
            } else {
                operation.await
            };
            let _ = result_sender.send(result);
        };

        self.supervisor.spawn(&self.runtime, task)?;
        let mut cancel_on_drop = CancelOnDrop::new(cancellation);
        let result = result_receiver
            .await
            .map_err(|_| AppError::outcome_unknown("后台用例任务终止且未返回结果"))?;
        cancel_on_drop.disarm();
        result
    }

    /// Close the new task entry and collaborate to cancel the existing tasks. The resources will be cleared during a waiting phase with a unified deadline.
    pub fn begin_shutdown(&self) -> AppResult<()> {
        let close_result = self.supervisor.close_intake();
        self.supervisor.cancellation.cancel();
        self.supervisor.tasks.close();
        close_result
    }

    /// Wait for the registered tasks to be cleaned up before the application-level deadline. If a timeout occurs, retain the tracker for eventual reclaim by the runtime.
    pub async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        let close_result = self.begin_shutdown();
        let wait_result = timeout_at(deadline, self.supervisor.tasks.wait())
            .await
            .map_err(|_| AppError::timeout("后台任务收尾"));
        close_result?;
        wait_result
    }

    /// It is a default setting that allows for compatibility with independent callers. The desktop combination root should specify an absolute deadline for sharing.
    pub async fn shutdown(&self) -> AppResult<()> {
        self.shutdown_until(Instant::now() + Duration::from_secs(5))
            .await
    }
}

impl TaskSupervisor {
    /// Reentrancy is verified within the same lock interval, and registered with the tracker. After
    /// releasing the lock, scheduling can proceed. The stopped runtime may synchronously discard
    /// the future, preventing the RAII counter from being updated to reflect the lifetime of the
    /// still-reentrant lock.
    ///
    /// @author kongweiguang
    fn spawn<F>(&self, runtime: &Handle, task: F) -> AppResult<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| AppError::infrastructure("后台任务 supervisor 锁不可用"))?;
        if !lifecycle.accepting {
            return Err(AppError::cancelled("应用正在关闭，拒绝新后台任务"));
        }
        lifecycle.active_tasks = lifecycle
            .active_tasks
            .checked_add(1)
            .ok_or_else(|| AppError::infrastructure("后台任务计数耗尽"))?;
        self.updates.send_replace(*lifecycle);

        let completion = TaskCompletion {
            lifecycle: Arc::clone(&self.lifecycle),
            updates: self.updates.clone(),
        };
        let tracked = self.tasks.track_future(async move {
            let _completion = completion;
            task.await;
        });
        drop(lifecycle);
        // JoinHandle does not hold any ownership rights. It is registered within the “seal lock” mechanism, and its role is to ensure that the system can continue to function even after the process is completed.
        drop(runtime.spawn(tracked));
        Ok(())
    }

    /// Synchronously shut down the intake system. When lock poisoning occurs, restore both copyable status fields to ensure that the system can still be shut down upon exit.
    ///
    /// @author kongweiguang
    fn close_intake(&self) -> AppResult<()> {
        let mut lifecycle = self
            .lifecycle
            .lock()
            // The state contains only two copyable counters/marks. Even if the thread that previously held the lock experiences a panic, the process can still be completed safely.
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lifecycle.accepting = false;
        self.updates.send_replace(*lifecycle);
        Ok(())
    }
}

/// When the system returns normal results or triggers a panic recovery scenario, it will provide an accurate count of tasks that have been managed. This information can then be used to refresh the interface without any issues.
struct TaskCompletion {
    lifecycle: Arc<Mutex<ApplicationTaskSnapshot>>,
    updates: watch::Sender<ApplicationTaskSnapshot>,
}

impl Drop for TaskCompletion {
    /// RAII statistics cover both panic and cancel paths, preventing tasks still managed by the tracker from being missed when in a “closed” state.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lifecycle.active_tasks = lifecycle.active_tasks.saturating_sub(1);
        self.updates.send_replace(*lifecycle);
    }
}

impl CancelOnDrop {
    /// Create new wait guards for unfinished tasks. This ensures that when the corresponding `future` objects are discarded, the relevant tasks are notified accordingly.
    fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            armed: true,
        }
    }

    /// After receiving the task results, the guard will be removed to prevent false reports of normal completion from being mistaken for cancellations.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    /// When switching views or exiting GPUI, only the cancellation of the collaboration will be sent. The background tasks remain under the management of the supervisor.
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
    }
}

//! Unified 12s absolute-deadline cleanup queue and async shutdown coordinators.
//!
//! @author kongweiguang

use super::*;

/// 装配失败后的清理不占用 GPUI 线程，且仍使用统一的绝对关闭预算。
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

/// 失效代次的成功装配不能进入工作台，但在后台完整回收，避免取消/连点恢复动作泄漏服务。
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

/// 在共享 runtime 上异步关闭监听器，GPUI 不 block_on，失败由跟踪任务向后传播。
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

/// 登记监听器清理任务，保留错误供下一次恢复门禁或最终收尾检查。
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

/// 整个启动实例只计算一次清理截止时间，失败重试与最终退出不会分别延长同一资源的等待预算。
///
/// @author kongweiguang
pub(super) fn shared_cleanup_deadline(shared: &UiShared) -> TokioInstant {
    let mut state = shared.launch_state.borrow_mut();
    *state
        .cleanup_deadline
        .get_or_insert_with(|| TokioInstant::now() + SHUTDOWN_TIMEOUT)
}

/// 清理句柄可在 GPUI 与 Tokio 之间共享；join gate 自身也留在队列中，取消回执不会丢失未完成工作。
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub(super) struct CleanupTaskQueue {
    tasks: Arc<Mutex<Vec<CleanupTask>>>,
    failures: Arc<Mutex<Vec<AppError>>>,
}

impl CleanupTaskQueue {
    /// 登记一个清理或 join gate 句柄；锁只保护队列，绝不跨 await 持有。
    ///
    /// @author kongweiguang
    pub(super) fn push(&self, task: CleanupTask) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(task);
    }

    /// 取出待等待句柄，并可排除当前 gate，避免 gate 等待自己形成死锁。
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

    /// 把超时或尚未轮询的句柄交还队列，保留后续重试和最终收尾的所有权。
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

    /// 保留已展示的清理失败，最终收尾仍能返回，不会因 gate 句柄回收而丢失。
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

    /// 取出待最终收尾传播的首个清理失败。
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

    /// 正常收到 gate 回执后移除已完成 gate；取消时不执行此操作，句柄仍由队列保留。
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

/// 真正的等待逻辑只在 Tokio runtime 内调用；超时句柄留在 inputs 中由调用方重新入队。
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

/// 在 runtime 内等待初始句柄及先前 gate 重新入队的工作；自己 gate 不会被再次取出。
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

/// 从任意线程发起清理等待；timer 和 JoinHandle 轮询均发生在共享 Tokio runtime 中。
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

/// 在共享 runtime 中运行清理 gate，GPUI 只等待 oneshot；gate 句柄仍由队列持有以抵抗取消。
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

/// 统一回收工作台宿主、恢复态主实例和后台清理任务，全部使用同一个绝对截止时间。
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

/// 工作台打开失败后异步回收宿主；恢复窗口仍可显示错误，后续重试会重新取得单实例。
///
/// @author kongweiguang
pub(crate) fn spawn_host_cleanup(shared: &UiShared) -> tokio::task::JoinHandle<AppResult<()>> {
    shared.launch_state.borrow_mut().activation_target = None;
    let host = shared.launch_state.borrow_mut().host.take();
    let runtime = shared.runtime_handle.clone();
    let Some(mut host) = host else {
        return runtime.spawn(async { Ok(()) });
    };
    // 只有真实工作台宿主开始关闭时才分配共享截止时间。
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

/// 登记宿主清理任务，保留内部 AppError 供最终收尾和下一次恢复动作检查。
///
/// @author kongweiguang
pub(super) fn track_host_cleanup(shared: &UiShared) {
    let task = spawn_host_cleanup(shared);
    shared.launch_state.borrow_mut().cleanup_tasks.push(task);
}

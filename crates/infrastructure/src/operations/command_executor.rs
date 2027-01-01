//! Adapt structured operation and maintenance commands to local child processes or through shared SSH exec channels.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::RemoteConnectionService,
    operations::{
        CommandExecutionLimits, CommandExecutionResult, CommandExecutionTarget, CommandInvocation,
        CommandStreamEvent, CommandStreamState, ContainerStageCleanupCapability,
        ContainerStageCleanupRequest, OperationsCommandExecutor, OperationsCommandStream,
        StageCreationResult,
    },
};
use kerminal_domain::files::FileEndpoint;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

const MAX_COMMAND_INPUT_BYTES: usize = 64 * 1024 * 1024;
const LOCAL_CLEANUP_FALLBACK: std::time::Duration = std::time::Duration::from_secs(5);

/// This local command uses the same structured port as the saved SSH host. It does not support shell command strings.
pub struct StructuredOperationsCommandExecutor {
    remote_connections: Arc<dyn RemoteConnectionService>,
    lifecycle: Arc<StdMutex<ExecutorLifecycle>>,
    active_count: watch::Sender<usize>,
    shutdown_ceiling: watch::Sender<Option<Instant>>,
}

struct ExecutorLifecycle {
    accepting: bool,
    next_id: u64,
    active: HashMap<u64, ActiveCommand>,
    stage_cleanup_reservations: HashSet<u64>,
}

struct ActiveCommand {
    cancellation: CancellationToken,
    cleanup_deadline: watch::Sender<Option<Instant>>,
    cancel_on_shutdown: bool,
}

struct CommandPermit {
    id: u64,
    lifecycle: Arc<StdMutex<ExecutorLifecycle>>,
    active_count: watch::Sender<usize>,
    cancel: CancellationToken,
    cleanup_deadline: watch::Receiver<Option<Instant>>,
    cleanup_deadline_sender: watch::Sender<Option<Instant>>,
    shutdown_ceiling: watch::Receiver<Option<Instant>>,
}

/// Uploading a single pre-signed cleanup license; the status determines whether it is possible to prove that staging environment was never established at all.
struct ContainerStageCleanupCapabilityImpl {
    id: u64,
    staging_endpoint: FileEndpoint,
    owner: String,
    remote_connections: Arc<dyn RemoteConnectionService>,
    lifecycle: Arc<StdMutex<ExecutorLifecycle>>,
    active_count: watch::Sender<usize>,
    shutdown_ceiling: watch::Sender<Option<Instant>>,
    phase: StdMutex<StageCapabilityPhase>,
    operation: tokio::sync::Mutex<()>,
    pending_command: tokio::sync::Mutex<Option<OperationsCommandStream>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StageCapabilityPhase {
    Reserved,
    CreationMayHaveStarted,
    Created,
    Cleaned,
    NotCreated,
}

impl StructuredOperationsCommandExecutor {
    /// Inject the connection service to reuse the authentication lease. The local commands are still initiated by Tokio, without going through the shell.
    pub fn new(remote_connections: Arc<dyn RemoteConnectionService>) -> Self {
        let (active_count, _) = watch::channel(0);
        let (shutdown_ceiling, _) = watch::channel(None);
        Self {
            remote_connections,
            lifecycle: Arc::new(StdMutex::new(ExecutorLifecycle {
                accepting: true,
                next_id: 1,
                active: HashMap::new(),
                stage_cleanup_reservations: HashSet::new(),
            })),
            active_count,
            shutdown_ceiling,
        }
    }

    /// The cancel token will be included in a unified exit directory, ensuring that the shutdown process can interrupt connections, pipelines, and child processes.
    fn begin_command(&self, caller_cancel: &CancellationToken) -> AppResult<CommandPermit> {
        let mut lifecycle = lock_recover(&self.lifecycle);
        if !lifecycle.accepting {
            return Err(AppError::cancelled("应用正在退出，已停止接收运维命令"));
        }
        let id = lifecycle.next_id;
        lifecycle.next_id = lifecycle.next_id.wrapping_add(1).max(1);
        let cancel = caller_cancel.child_token();
        let (cleanup_deadline_sender, cleanup_deadline) = watch::channel(None);
        lifecycle.active.insert(
            id,
            ActiveCommand {
                cancellation: cancel.clone(),
                cleanup_deadline: cleanup_deadline_sender.clone(),
                cancel_on_shutdown: true,
            },
        );
        self.active_count
            .send_replace(tracked_resources(&lifecycle));
        Ok(CommandPermit {
            id,
            lifecycle: self.lifecycle.clone(),
            active_count: self.active_count.clone(),
            cancel,
            cleanup_deadline,
            cleanup_deadline_sender,
            shutdown_ceiling: self.shutdown_ceiling.subscribe(),
        })
    }
}

impl Drop for CommandPermit {
    /// When the command “future” ends normally, fails, or is canceled, it will be removed from the in-transit directory.
    fn drop(&mut self) {
        let mut lifecycle = lock_recover(&self.lifecycle);
        lifecycle.active.remove(&self.id);
        self.active_count
            .send_replace(tracked_resources(&lifecycle));
    }
}

/// When lock poisoning occurs, the existing command directory is still used to avoid blocking the cleanup process of other commands due to one already terminated task.
fn lock_recover<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// During shutdown, it is necessary to wait for workers to complete the issuance of two types of resources: cleanup capabilities. It’s not possible to simply count the number of commands that are currently in transit.
fn tracked_resources(lifecycle: &ExecutorLifecycle) -> usize {
    lifecycle
        .active
        .len()
        .saturating_add(lifecycle.stage_cleanup_reservations.len())
}

#[async_trait]
impl OperationsCommandExecutor for StructuredOperationsCommandExecutor {
    /// Execute a single argv request; canceling only terminates the current subprocess or remote exec channel.
    async fn execute(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        let mut stream = <Self as OperationsCommandExecutor>::execute_stream(
            self, target, invocation, limits, cancel,
        )
        .await?;
        collect_buffered_stream(
            &mut stream,
            None,
            limits.max_output_bytes,
            CleanupDeadline::CommandBudget,
        )
        .await
        .result
    }

    /// Send bounded binary data via stdin, avoiding the need to paste the file content into command lines or shell scripts.
    async fn execute_with_input(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        input: Vec<u8>,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        if input.len() > MAX_COMMAND_INPUT_BYTES {
            return Err(AppError::invalid("运维命令输入超过安全上限"));
        }
        let mut stream = <Self as OperationsCommandExecutor>::execute_stream(
            self, target, invocation, limits, cancel,
        )
        .await?;
        collect_buffered_stream(
            &mut stream,
            Some(input),
            limits.max_output_bytes,
            CleanupDeadline::CommandBudget,
        )
        .await
        .result
    }

    /// Start a bounded bidirectional stream and move the permit to the worker. The caller should also handle the reclaiming of processes and SSH leases in the background before dropping them.
    async fn execute_stream(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> AppResult<OperationsCommandStream> {
        validate_invocation(&invocation, limits)?;
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("运维命令已取消"));
        }
        let permit = self.begin_command(&cancel)?;
        Ok(spawn_command_stream(
            self.remote_connections.clone(),
            target,
            invocation,
            limits,
            permit,
        ))
    }

    /// The number of cleanup workers is reserved for a single staging endpoint. After the regular intake process is stopped, no new capabilities will be issued anymore.
    fn reserve_container_stage_cleanup(
        &self,
        request: ContainerStageCleanupRequest,
    ) -> AppResult<Arc<dyn ContainerStageCleanupCapability>> {
        let owner = super::container_transfer::stage_owner_marker(&request.transfer_id);
        super::container_transfer::stage_cleanup_invocation(
            &request.staging_endpoint,
            &owner,
            super::container_transfer::CREATE_STAGE_SCRIPT,
        )?;

        let mut lifecycle = lock_recover(&self.lifecycle);
        if !lifecycle.accepting {
            return Err(AppError::cancelled(
                "应用正在退出，已停止签发容器 staging 清理能力",
            ));
        }
        let id = lifecycle.next_id;
        lifecycle.next_id = lifecycle.next_id.wrapping_add(1).max(1);
        lifecycle.stage_cleanup_reservations.insert(id);
        self.active_count
            .send_replace(tracked_resources(&lifecycle));
        Ok(Arc::new(ContainerStageCleanupCapabilityImpl {
            id,
            staging_endpoint: request.staging_endpoint,
            owner,
            remote_connections: self.remote_connections.clone(),
            lifecycle: self.lifecycle.clone(),
            active_count: self.active_count.clone(),
            shutdown_ceiling: self.shutdown_ceiling.clone(),
            phase: StdMutex::new(StageCapabilityPhase::Reserved),
            operation: tokio::sync::Mutex::new(()),
            pending_command: tokio::sync::Mutex::new(None),
        }))
    }

    /// Close the regular execution entry and cancel the regular command; the pre-signed cleanup worker only receives new deadlines and is not canceled.
    fn begin_shutdown(&self, deadline: Instant) {
        let mut lifecycle = lock_recover(&self.lifecycle);
        lifecycle.accepting = false;
        self.shutdown_ceiling.send_replace(Some(deadline));
        for active in lifecycle.active.values() {
            active.cleanup_deadline.send_replace(Some(deadline));
            if active.cancel_on_shutdown {
                active.cancellation.cancel();
            }
        }
        self.active_count
            .send_replace(tracked_resources(&lifecycle));
    }

    /// The deadline for reusing the composition root has passed, and commands are still waiting. Additionally, the cleanup capabilities have not been released yet.
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()> {
        let mut active_count = self.active_count.subscribe();
        self.begin_shutdown(deadline);
        loop {
            if *active_count.borrow_and_update() == 0 {
                return Ok(());
            }
            tokio::select! {
                _ = sleep_until(deadline) => {
                    return Err(AppError::timeout("运维命令退出清理"));
                }
                changed = active_count.changed() => {
                    if changed.is_err() {
                        return Err(AppError::infrastructure("运维命令在途状态订阅已关闭"));
                    }
                }
            }
        }
    }
}

struct BufferedStreamOutcome {
    result: AppResult<CommandExecutionResult>,
    resources_released: bool,
}

#[derive(Clone, Copy)]
enum CleanupDeadline {
    /// Regular commands only start calculating the budget after a cleanup is performed, thereby avoiding situations where long commands exceed the expiration time.
    CommandBudget,
    /// The pre-issuing staging operation uses an absolute time limit provided by the caller. It is not possible to extend the submission/cleanup window on one’s own.
    Fixed(Instant),
}

impl CleanupDeadline {
    /// Anchor the regular command budgets at the beginning of the cleanup process, ensuring that the absolute deadline for staging operations is maintained.
    fn resolve(self) -> Instant {
        match self {
            Self::CommandBudget => Instant::now() + LOCAL_CLEANUP_FALLBACK,
            Self::Fixed(deadline) => deadline,
        }
    }
}

/// Converge structured short commands to the same workers as long streams, so that the output reclaim timeout still retains the process and cleanup owner.
///
/// @author kongweiguang
fn spawn_command_stream(
    remote_connections: Arc<dyn RemoteConnectionService>,
    target: CommandExecutionTarget,
    invocation: CommandInvocation,
    limits: CommandExecutionLimits,
    permit: CommandPermit,
) -> OperationsCommandStream {
    let cancellation = permit.cancel.clone();
    // When a worker terminates, its own token will be canceled. The parent token only represents the cancellation by the caller, to avoid natural EOF pretending to be a user’s cancellation.
    let worker_cancellation = cancellation.child_token();
    let cleanup_deadline = permit.cleanup_deadline.clone();
    let (event_sender, event_receiver) = tokio::sync::mpsc::channel(8);
    let (input_sender, input_receiver) = tokio::sync::mpsc::channel(8);
    let (completion_sender, completion_receiver) =
        watch::channel(CommandStreamState::Running { attempt: 0 });
    let stream = OperationsCommandStream::new(
        event_receiver,
        input_sender,
        completion_receiver,
        cancellation.clone(),
        permit.cleanup_deadline_sender.clone(),
        permit.shutdown_ceiling.clone(),
    );
    tokio::spawn(async move {
        let completion =
            super::command_stream::run_stream_worker(super::command_stream::StreamWorkerRequest {
                remote_connections,
                target,
                invocation,
                limits,
                input: input_receiver,
                output: event_sender,
                cancellation: worker_cancellation,
                cleanup_deadline,
                completion_state: completion_sender.clone(),
            })
            .await;
        completion_sender.send_replace(CommandStreamState::Complete(completion));
        drop(permit);
    });
    stream
}

/// Send stdin data concurrently, while collecting bounded amounts of output. If there are unacknowledged errors, an error will be returned; however, the stream worker remains available for retry operations during shutdown.
async fn collect_buffered_stream(
    stream: &mut OperationsCommandStream,
    input: Option<Vec<u8>>,
    max_output_bytes: usize,
    cleanup_deadline: CleanupDeadline,
) -> BufferedStreamOutcome {
    let input_handle = stream.input();
    let input_expected = input.is_some();
    let mut writer = Box::pin(async move {
        if let Some(input) = input {
            if input.is_empty() {
                // An empty payload still requires a real-time acknowledgment from the writer. This is necessary to distinguish between cases where “no input commands were provided” and cases where an empty file was requested.
                input_handle.write(Vec::new()).await?;
            } else {
                for chunk in input.chunks(32 * 1024) {
                    input_handle.write(chunk.to_vec()).await?;
                }
            }
        }
        input_handle.close().await
    });
    let mut input_result = None;
    let mut input_error = None;
    let mut output_closed = false;
    let mut output_error = None;
    let mut input_incomplete = false;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;

    while input_result.is_none() || !output_closed {
        tokio::select! {
            result = &mut writer, if input_result.is_none() => {
                if let Err(error) = &result {
                    if input_expected && error.public_code() != kerminal_application::PublicErrorCode::Cancelled {
                        input_incomplete = true;
                    } else if !input_expected && error.public_code() != kerminal_application::PublicErrorCode::Cancelled {
                        // When no request is made to input, the exit of the child process can cause a redundant EOF failure; only actual calls to cancel need to be propagated.
                    } else {
                        input_error = Some(error.clone());
                    }
                }
                input_result = Some(result);
            }
            event = stream.next_event(), if !output_closed => match event {
                Ok(Some(CommandStreamEvent::Stdout(bytes))) => {
                    append_bounded(&mut stdout, bytes, &mut used, max_output_bytes, &mut truncated);
                }
                Ok(Some(CommandStreamEvent::Stderr(bytes))) => {
                    append_bounded(&mut stderr, bytes, &mut used, max_output_bytes, &mut truncated);
                }
                Ok(None) => output_closed = true,
                Err(error) => {
                    output_error = Some(error);
                    break;
                }
            }
        }
    }

    let primary_error = output_error.or(input_error);
    if let Some(primary_error) = primary_error {
        let cleanup = stream.close_until(cleanup_deadline.resolve()).await;
        return BufferedStreamOutcome {
            resources_released: cleanup.is_ok(),
            result: combine_cleanup(Err(primary_error), cleanup),
        };
    }

    match stream.finish().await {
        Ok(exit) => BufferedStreamOutcome {
            result: Ok(CommandExecutionResult {
                stdout,
                stderr,
                exit_code: exit.exit_code,
                truncated,
                input_complete: !input_incomplete && exit.input_complete,
            }),
            resources_released: true,
        },
        Err(primary_error) => {
            let cleanup = stream.close_until(cleanup_deadline.resolve()).await;
            BufferedStreamOutcome {
                resources_released: cleanup.is_ok(),
                result: combine_cleanup(Err(primary_error), cleanup),
            }
        }
    }
}

#[async_trait]
impl ContainerStageCleanupCapability for ContainerStageCleanupCapabilityImpl {
    /// The unique creation command is fixed to the pre-signed endpoint; the status snapshot first
    /// releases the synchronization lock, and subsequent conversions and asynchronous commands are
    /// protected in a serial manner by operation. Any uncertain failures will retain the capability
    /// for safe retry operations.
    ///
    /// @author kongweiguang
    async fn create_stage_until(&self, deadline: Instant) -> AppResult<StageCreationResult> {
        let _operation = self.operation.lock().await;
        self.close_pending_command(deadline).await?;
        let phase = *lock_recover(&self.phase);
        match phase {
            StageCapabilityPhase::Created => return Ok(StageCreationResult::Created),
            StageCapabilityPhase::Reserved => {
                *lock_recover(&self.phase) = StageCapabilityPhase::CreationMayHaveStarted;
            }
            StageCapabilityPhase::CreationMayHaveStarted => {
                return Err(AppError::conflict(
                    "容器 staging 创建结果未知，必须先清理后才能重试",
                ));
            }
            StageCapabilityPhase::Cleaned | StageCapabilityPhase::NotCreated => {
                return Err(AppError::conflict("容器 staging 清理能力已结束"));
            }
        }

        let result = self
            .run_bound_command(super::container_transfer::CREATE_STAGE_SCRIPT, deadline)
            .await?;
        match result.exit_code {
            Some(0) if !result.truncated => {
                *lock_recover(&self.phase) = StageCapabilityPhase::Created;
                Ok(StageCreationResult::Created)
            }
            // The script only returns 41 when a valid path is found. It seems that this branch does not attempt to create its own staging environment.
            Some(41) if !result.truncated => {
                *lock_recover(&self.phase) = StageCapabilityPhase::NotCreated;
                release_stage_reservation(self.id, &self.lifecycle, &self.active_count);
                Ok(StageCreationResult::AlreadyExists)
            }
            _ => Err(stage_command_error(&result, "容器 staging 创建失败")),
        }
    }

    /// The shutdown reservation count is released only when the resource no longer exists in the staging environment, or when the marker matching condition is satisfied, and it can be confirmed that the resource has indeed disappeared.
    async fn cleanup_until(&self, deadline: Instant) -> AppResult<()> {
        let _operation = self.operation.lock().await;
        self.close_pending_command(deadline).await?;
        match *lock_recover(&self.phase) {
            StageCapabilityPhase::Cleaned => return Ok(()),
            StageCapabilityPhase::NotCreated => {
                return Err(AppError::conflict("staging 路径属于其他资源，拒绝清理"));
            }
            StageCapabilityPhase::Reserved
            | StageCapabilityPhase::CreationMayHaveStarted
            | StageCapabilityPhase::Created => {}
        }
        let result = self
            .run_bound_command(super::container_transfer::CLEANUP_STAGE_SCRIPT, deadline)
            .await?;
        if result.truncated || result.exit_code != Some(0) {
            return Err(stage_command_error(
                &result,
                "容器 staging 所有权校验或清理失败",
            ));
        }
        *lock_recover(&self.phase) = StageCapabilityPhase::Cleaned;
        release_stage_reservation(self.id, &self.lifecycle, &self.active_count);
        Ok(())
    }
}

impl ContainerStageCleanupCapabilityImpl {
    /// Retry the same stream owner used in the previous command. Only after confirmation can the next command be issued.
    async fn close_pending_command(&self, deadline: Instant) -> AppResult<()> {
        let mut pending = self.pending_command.lock().await;
        if let Some(stream) = pending.as_mut() {
            stream.close_until(deadline).await?;
            pending.take();
        }
        Ok(())
    }

    /// Only those endpoints/markers that have been pre-authorized by the caller can be used. If the command is not confirmed to be cleared, the same stream will remain available for subsequent retries within the specified deadline.
    async fn run_bound_command(
        &self,
        script: &'static str,
        deadline: Instant,
    ) -> AppResult<CommandExecutionResult> {
        if deadline <= Instant::now() {
            return Err(AppError::timeout("容器 staging 清理"));
        }
        let (target, invocation) = super::container_transfer::stage_cleanup_invocation(
            &self.staging_endpoint,
            &self.owner,
            script,
        )?;
        let permit = begin_reserved_command(
            self.id,
            deadline,
            &self.lifecycle,
            &self.active_count,
            &self.shutdown_ceiling,
        )?;
        let limits = CommandExecutionLimits {
            timeout: deadline.saturating_duration_since(Instant::now()),
            max_output_bytes: 64 * 1024,
        };
        let mut stream = spawn_command_stream(
            self.remote_connections.clone(),
            target,
            invocation,
            limits,
            permit,
        );
        let outcome = collect_buffered_stream(
            &mut stream,
            None,
            limits.max_output_bytes,
            CleanupDeadline::Fixed(deadline),
        )
        .await;
        if !outcome.resources_released {
            let mut pending = self.pending_command.lock().await;
            if pending.is_some() {
                return Err(AppError::conflict(
                    "staging 清理命令已有待重试 stream，拒绝覆盖其资源 owner",
                ));
            }
            *pending = Some(stream);
        }
        outcome.result
    }
}

impl Drop for ContainerStageCleanupCapabilityImpl {
    /// Failed to release empty reservations when attempting to create the staging environment. This may have adverse effects, so it’s necessary to assign a responsible person to handle any resulting issues.
    fn drop(&mut self) {
        if *lock_recover(&self.phase) == StageCapabilityPhase::Reserved {
            release_stage_reservation(self.id, &self.lifecycle, &self.active_count);
        }
    }
}

/// Register the cleanup command using the reservation ID; it is not affected by the regular intake switch or cancellation procedures.
fn begin_reserved_command(
    reservation_id: u64,
    deadline: Instant,
    lifecycle: &Arc<StdMutex<ExecutorLifecycle>>,
    active_count: &watch::Sender<usize>,
    shutdown_ceiling: &watch::Sender<Option<Instant>>,
) -> AppResult<CommandPermit> {
    let mut lifecycle_guard = lock_recover(lifecycle);
    if !lifecycle_guard
        .stage_cleanup_reservations
        .contains(&reservation_id)
    {
        return Err(AppError::cancelled("容器 staging 清理许可已释放"));
    }
    let id = lifecycle_guard.next_id;
    lifecycle_guard.next_id = lifecycle_guard.next_id.wrapping_add(1).max(1);
    let cancellation = CancellationToken::new();
    let (cleanup_deadline_sender, cleanup_deadline) = watch::channel(Some(deadline));
    lifecycle_guard.active.insert(
        id,
        ActiveCommand {
            cancellation: cancellation.clone(),
            cleanup_deadline: cleanup_deadline_sender.clone(),
            cancel_on_shutdown: false,
        },
    );
    active_count.send_replace(tracked_resources(&lifecycle_guard));
    Ok(CommandPermit {
        id,
        lifecycle: lifecycle.clone(),
        active_count: active_count.clone(),
        cancel: cancellation,
        cleanup_deadline,
        cleanup_deadline_sender,
        shutdown_ceiling: shutdown_ceiling.subscribe(),
    })
}

/// The staging reservation of the executor will only be released after successful cleanup operations, or when it is clear that no results were generated at all.
fn release_stage_reservation(
    id: u64,
    lifecycle: &Arc<StdMutex<ExecutorLifecycle>>,
    active_count: &watch::Sender<usize>,
) {
    let mut lifecycle = lock_recover(lifecycle);
    lifecycle.stage_cleanup_reservations.remove(&id);
    active_count.send_replace(tracked_resources(&lifecycle));
}

/// Convert the non-zero status of the staging control commands into a security error. Missing exit codes will not be interpreted as successful results.
fn stage_command_error(result: &CommandExecutionResult, context: &'static str) -> AppError {
    if result.truncated {
        AppError::infrastructure("容器 staging 控制命令输出不完整")
    } else {
        AppError::infrastructure_with_source(context, AppError::remote_exit(result.exit_code))
    }
}

/// Rejecting unsafe argv values and reading operations. Only fixed-tagged reasons will be recorded, while command values and paths will not be stored.
fn validate_invocation(
    invocation: &CommandInvocation,
    limits: CommandExecutionLimits,
) -> AppResult<()> {
    if invocation.program.trim().is_empty() {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [program_empty]",
        ));
    }
    if invocation.program.chars().any(char::is_control) {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [program_control_character]",
        ));
    }
    if invocation.arguments.len() > 256 {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [argument_count_over_limit]",
        ));
    }
    if invocation
        .arguments
        .iter()
        .any(|value| value.contains('\0'))
    {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [argument_nul_byte]",
        ));
    }
    if invocation.environment.iter().any(|(key, value)| {
        key.is_empty()
            || key.contains('=')
            || key.chars().any(char::is_control)
            || value.chars().any(char::is_control)
    }) {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [environment_invalid]",
        ));
    }
    if invocation
        .working_directory
        .as_ref()
        .is_some_and(|path| path.is_empty() || path.chars().any(char::is_control))
    {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [working_directory_invalid]",
        ));
    }
    if limits.timeout.is_zero() {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [timeout_zero]",
        ));
    }
    if limits.max_output_bytes == 0 {
        return Err(AppError::invalid(
            "运维命令参数或读取预算无效 [output_budget_zero]",
        ));
    }
    let total_chars = invocation
        .program
        .chars()
        .count()
        .saturating_add(
            invocation
                .arguments
                .iter()
                .map(|value| value.chars().count())
                .fold(0usize, usize::saturating_add),
        )
        .saturating_add(
            invocation
                .environment
                .iter()
                .map(|(key, value)| key.chars().count().saturating_add(value.chars().count()))
                .fold(0usize, usize::saturating_add),
        )
        .saturating_add(
            invocation
                .working_directory
                .as_ref()
                .map_or(0, |path| path.chars().count()),
        );
    if total_chars > 64_000 {
        return Err(AppError::invalid(
            "运维命令参数总长度超出限制 [argument_total_length_over_limit]",
        ));
    }
    Ok(())
}

/// Attempted to close the stream or lease while retaining the main error message; failed, and the system is now suspended for diagnosis.
fn combine_cleanup<T>(result: AppResult<T>, cleanup: AppResult<()>) -> AppResult<T> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(error), Err(cleanup_error)) => Err(error.with_source(cleanup_error)),
    }
}

/// Events from different streams are processed in a loop, allowing for the maintenance of a unique total budget.
fn append_bounded(
    target: &mut Vec<u8>,
    input: Vec<u8>,
    used: &mut usize,
    max_output_bytes: usize,
    truncated: &mut bool,
) {
    let accepted = max_output_bytes.saturating_sub(*used).min(input.len());
    target.extend_from_slice(&input[..accepted]);
    *used = (*used).saturating_add(accepted);
    *truncated |= accepted != input.len();
}

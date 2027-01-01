//! Structured command ports and service assembly shared by operations use cases.
//!
//! This module never concatenates shell text; local and remote command adapters handle process spawning and safe dialect encoding respectively.
//!
//! @author kongweiguang

mod containers;
mod port_forward;
mod server_info;
mod terminal_proxy;
mod tmux;

pub use containers::{ContainerLogs, ContainerRuntimeService};
pub use port_forward::{
    ManagedPortForwardSnapshot, PortForwardDefinition, PortForwardDefinitionRepository,
    PortForwardRuntime, PortForwardRuntimeHandle, PortForwardService, PortForwardSnapshot,
};
pub use server_info::{ServerInfoCollector, ServerInfoQuery, ServerInfoService, ServerInfoTier};
pub use terminal_proxy::{
    CurrentTerminalProxyRequest, FutureProxyApplyRequest, FutureProxyApplyState,
    FutureProxyAttemptResult, FutureProxyPolicyStore, FutureProxyRetryIntent,
    ProxyScriptExecutionContext, ReviewableProxyScript, TerminalProxyApplication,
    TerminalProxyApplyOutcome, TerminalProxyApplyResult, TerminalProxyReconcileOutcome,
    TerminalProxyReconcileResult, TerminalProxyUnavailableReason,
};
pub use tmux::{TmuxCapability, TmuxCreateRequest, TmuxService};

use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_domain::{
    files::FileEndpoint,
    identity::{HostId, TransferId},
    operations::ContainerRuntime,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

const COMMAND_STREAM_INPUT_CHUNK_MAX_BYTES: usize = 64 * 1024;

use crate::{
    AppError, AppResult, commands::CommandsService, connections::RemoteConnectionService,
    preferences::ProfileRepository, sessions::SessionService,
};

/// Command execution targets explicitly distinguish local CLI from saved SSH hosts, carrying no credentials or transient connection state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandExecutionTarget {
    Local,
    Host(HostId),
}

/// Structured program invocation; arguments stay as independent elements — user input is never carried in shell command strings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandInvocation {
    pub program: String,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub working_directory: Option<String>,
}

impl CommandInvocation {
    /// Construct a command without environment overrides or working directory, reducing misconfiguration opportunities for common read-only operations.
    pub fn new(program: impl Into<String>, arguments: Vec<String>) -> Self {
        Self {
            program: program.into(),
            arguments,
            environment: BTreeMap::new(),
            working_directory: None,
        }
    }
}

/// Read budget for one command execution; uniformly bounds duration and total output so logs and container listings cannot inflate memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandExecutionLimits {
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

/// Command results preserve exit code and truncation state; callers must not treat incomplete or truncated JSON as complete success.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandExecutionResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
    pub truncated: bool,
    /// True only after actual stdin ACKs arrive for all input bytes and EOF; false must be treated as unknown outcome.
    pub input_complete: bool,
}

/// Only forwards raw stdout/stderr chunks; callers are not required to buffer whole files or archives in memory first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandStreamEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

/// Command completion receipts preserve exit status and a bounded stderr tail; long-running stdout is consumed via the event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStreamExit {
    pub exit_code: Option<i32>,
    pub stderr: Vec<u8>,
    pub stderr_truncated: bool,
    /// Input is fully written with EOF confirmed when the caller requests delivery; natural exit and actual input delivery are reported separately.
    pub input_complete: bool,
}

/// Bounded input messages carry ACKs; the producer can only report success after the writer completes real I/O.
pub enum CommandStreamInputMessage {
    Data {
        bytes: Vec<u8>,
        acknowledgement: oneshot::Sender<AppResult<()>>,
    },
    Close {
        acknowledgement: oneshot::Sender<AppResult<()>>,
    },
}

/// The worker reports execution results and resource cleanup results separately before releasing the in-flight command permit.
#[derive(Debug, Clone)]
pub struct CommandStreamCompletion {
    pub execution: AppResult<CommandStreamExit>,
    pub cleanup: AppResult<()>,
}

/// The worker surfaces every failure before finishing cleanup, letting callers retain the same resource handle and retry with a new deadline.
#[derive(Debug, Clone)]
pub enum CommandStreamState {
    Running { attempt: u64 },
    CleanupPending { attempt: u64, error: AppError },
    Complete(CommandStreamCompletion),
}

/// Cloneable stdin handle serializing writes and EOF, responsive to command cancellation while awaiting sends.
#[derive(Clone)]
pub struct CommandStreamInput {
    sender: mpsc::Sender<CommandStreamInputMessage>,
    closed: Arc<Mutex<bool>>,
    cancellation: CancellationToken,
    delivery: Arc<CommandStreamInputDelivery>,
}

/// Records whether this input was ever requested for delivery and whether its data and EOF received writer receipts.
struct CommandStreamInputDelivery {
    required: AtomicBool,
    failed: AtomicBool,
    eof_acknowledged: AtomicBool,
}

/// Records the unacknowledged state when the producer is dropped before ACK, preventing later EOF from mislabeling the request as complete.
struct InputDeliveryAttempt {
    delivery: Arc<CommandStreamInputDelivery>,
    acknowledged: bool,
}

impl InputDeliveryAttempt {
    /// Each data write has its own completion guard, so cancelling tasks never leaves shared state that could falsely report success.
    fn new(delivery: Arc<CommandStreamInputDelivery>) -> Self {
        Self {
            delivery,
            acknowledged: false,
        }
    }

    /// Clears the Drop-time failure flag only after the caller genuinely received the writer ACK.
    fn acknowledge(&mut self) {
        self.acknowledged = true;
    }
}

impl Drop for InputDeliveryAttempt {
    /// An interrupted producer future means there is no provable delivery receipt; subsequent command results must be handled conservatively.
    fn drop(&mut self) {
        if !self.acknowledged {
            self.delivery.failed.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum InputDeliveryStage {
    Data,
    Eof,
}

#[derive(Debug)]
struct InputDeliveryUnconfirmed {
    stage: InputDeliveryStage,
}

impl fmt::Display for InputDeliveryUnconfirmed {
    /// `source` is for internal diagnostics only and contains no command arguments, input bodies, or host information.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.stage {
            InputDeliveryStage::Data => formatter.write_str("stdin 数据未收到 writer 确认"),
            InputDeliveryStage::Eof => formatter.write_str("stdin EOF 未收到 writer 确认"),
        }
    }
}

impl Error for InputDeliveryUnconfirmed {}

/// Pre-registered container staging cleanup scope; runtime and container identity come from the immutable file endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerStageCleanupRequest {
    pub transfer_id: TransferId,
    pub staging_endpoint: FileEndpoint,
}

/// Deterministic result of container staging creation; conflict means this run did not create the target directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageCreationResult {
    Created,
    AlreadyExists,
}

/// Permits creation/cleanup only for operations pre-bound to a single transfer ID and staging endpoint.
#[async_trait]
pub trait ContainerStageCleanupCapability: Send + Sync + 'static {
    /// Creates the unique staging directory and owner marker within the capability issued before resource creation.
    async fn create_stage_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> AppResult<StageCreationResult>;

    /// Deletes staging only when the path is absent or the marker confirms ownership by this transfer, then re-verifies the path is gone.
    async fn cleanup_until(&self, deadline: tokio::time::Instant) -> AppResult<()>;
}

impl CommandStreamInput {
    /// Constructs writer clones sharing one EOF state, preventing multiple producers from violating input ordering.
    pub fn new(
        sender: mpsc::Sender<CommandStreamInputMessage>,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            sender,
            closed: Arc::new(Mutex::new(false)),
            cancellation,
            delivery: Arc::new(CommandStreamInputDelivery {
                required: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                eof_acknowledged: AtomicBool::new(false),
            }),
        }
    }

    /// Waits for the writer to confirm the raw chunk was actually written; channel enqueue alone is not delivery, so the transport layer cannot report success early.
    pub async fn write(&self, bytes: Vec<u8>) -> AppResult<()> {
        if bytes.len() > COMMAND_STREAM_INPUT_CHUNK_MAX_BYTES {
            return Err(AppError::invalid("运维命令输入块超过安全上限"));
        }
        let closed = self.closed.lock().await;
        if *closed {
            return Err(AppError::conflict("运维命令 stdin 已关闭"));
        }
        if self.delivery.failed.load(Ordering::Acquire) {
            return Err(input_delivery_unconfirmed(InputDeliveryStage::Data));
        }
        self.delivery.required.store(true, Ordering::Release);
        self.delivery
            .eof_acknowledged
            .store(false, Ordering::Release);
        let mut delivery_attempt = InputDeliveryAttempt::new(self.delivery.clone());
        let (acknowledgement, acknowledged) = oneshot::channel();
        tokio::select! {
            _ = self.cancellation.cancelled() => {
                self.delivery.failed.store(true, Ordering::Release);
                Err(AppError::cancelled("运维命令输入已取消"))
            }
            result = self.sender.send(CommandStreamInputMessage::Data { bytes, acknowledgement }) => {
                if result.is_err() {
                    self.delivery.failed.store(true, Ordering::Release);
                    return if self.cancellation.is_cancelled() {
                        Err(AppError::cancelled("运维命令输入已取消"))
                    } else {
                        Err(input_delivery_unconfirmed(InputDeliveryStage::Data))
                    };
                }
                match tokio::select! {
                    _ = self.cancellation.cancelled() => Err(AppError::cancelled("运维命令输入已取消")),
                    acknowledgement = acknowledged => acknowledgement
                        .unwrap_or_else(|_| Err(input_delivery_unconfirmed(InputDeliveryStage::Data))),
                } {
                    Ok(()) => {
                        delivery_attempt.acknowledge();
                        Ok(())
                    }
                    Err(error) => {
                        self.delivery.failed.store(true, Ordering::Release);
                        if self.cancellation.is_cancelled() {
                            Err(AppError::cancelled("运维命令输入已取消"))
                        } else if error.public_code() == crate::PublicErrorCode::Cancelled {
                            Err(input_delivery_unconfirmed(InputDeliveryStage::Data))
                        } else {
                            Err(error)
                        }
                    }
                }
            }
        }
    }

    /// Sends an ordered EOF and waits for the real shutdown receipt; results stay incomplete when data exists but EOF is unconfirmed.
    pub async fn close(&self) -> AppResult<()> {
        let mut closed = self.closed.lock().await;
        if *closed {
            return if self.delivery.required.load(Ordering::Acquire)
                && !self.delivery.eof_acknowledged.load(Ordering::Acquire)
            {
                Err(input_delivery_unconfirmed(InputDeliveryStage::Eof))
            } else {
                Ok(())
            };
        }
        if self.cancellation.is_cancelled() {
            *closed = true;
            self.delivery.failed.store(true, Ordering::Release);
            return Err(AppError::cancelled("运维命令 stdin 关闭已取消"));
        }
        *closed = true;
        let (acknowledgement, acknowledged) = oneshot::channel();
        tokio::select! {
            _ = self.cancellation.cancelled() => {
                self.delivery.failed.store(true, Ordering::Release);
                Err(AppError::cancelled("运维命令 stdin 关闭已取消"))
            }
            result = self.sender.send(CommandStreamInputMessage::Close { acknowledgement }) => {
                if result.is_err() {
                    if self.delivery.required.load(Ordering::Acquire) {
                        self.delivery.failed.store(true, Ordering::Release);
                    }
                    return if self.cancellation.is_cancelled() {
                        Err(AppError::cancelled("运维命令 stdin 关闭已取消"))
                    } else {
                        Err(input_delivery_unconfirmed(InputDeliveryStage::Eof))
                    };
                }
                match tokio::select! {
                    _ = self.cancellation.cancelled() => Err(AppError::cancelled("运维命令 stdin 关闭已取消")),
                    acknowledgement = acknowledged => acknowledgement
                        .unwrap_or_else(|_| Err(input_delivery_unconfirmed(InputDeliveryStage::Eof))),
                } {
                    Ok(()) => {
                        self.delivery.eof_acknowledged.store(true, Ordering::Release);
                        Ok(())
                    }
                    Err(error) => {
                        if self.delivery.required.load(Ordering::Acquire) {
                            self.delivery.failed.store(true, Ordering::Release);
                        }
                        if self.cancellation.is_cancelled() {
                            Err(AppError::cancelled("运维命令 stdin 关闭已取消"))
                        } else if error.public_code() == crate::PublicErrorCode::Cancelled {
                            Err(input_delivery_unconfirmed(InputDeliveryStage::Eof))
                        } else {
                            Err(error)
                        }
                    }
                }
            }
        }
    }

    /// Read the reliable input state; when no input was requested, natural command exit is never misjudged as missing content.
    pub fn input_complete(&self) -> bool {
        !self.delivery.required.load(Ordering::Acquire)
            || (!self.delivery.failed.load(Ordering::Acquire)
                && self.delivery.eof_acknowledged.load(Ordering::Acquire))
    }
}

/// Provides a stable identifier for internal state checks, letting callers distinguish writer non-acknowledgment from active user cancellation.
/// Generates a typed unconfirmed error carrying no input body or command arguments.
fn input_delivery_unconfirmed(stage: InputDeliveryStage) -> AppError {
    AppError::conflict("运维命令 stdin 未确认完整送达")
        .with_source(InputDeliveryUnconfirmed { stage })
}

/// Long-lived stream handle owning input, output, and worker completion; Drop requests cancellation while the worker completes reclamation itself.
pub struct OperationsCommandStream {
    events: mpsc::Receiver<CommandStreamEvent>,
    input: CommandStreamInput,
    completion: watch::Receiver<CommandStreamState>,
    cancellation: CancellationToken,
    cleanup_deadline: watch::Sender<Option<tokio::time::Instant>>,
    shutdown_ceiling: watch::Receiver<Option<tokio::time::Instant>>,
}

impl OperationsCommandStream {
    /// Boundary channels assembled only by infrastructure, retaining a unified shutdown ceiling to bound subsequent cleanup requests.
    ///
    /// `cancellation` must be the stream's own child token; the command executor derives it from the caller's token
    /// so that dropping this stream never back-propagates local cleanup into cancellation of the entire transfer.
    pub fn new(
        events: mpsc::Receiver<CommandStreamEvent>,
        input_sender: mpsc::Sender<CommandStreamInputMessage>,
        completion: watch::Receiver<CommandStreamState>,
        cancellation: CancellationToken,
        cleanup_deadline: watch::Sender<Option<tokio::time::Instant>>,
        shutdown_ceiling: watch::Receiver<Option<tokio::time::Instant>>,
    ) -> Self {
        Self {
            events,
            input: CommandStreamInput::new(input_sender, cancellation.clone()),
            completion,
            cancellation,
            cleanup_deadline,
            shutdown_ceiling,
        }
    }

    /// Clone the input side so independent producers can write stdin concurrently while stdout/stderr keep being read.
    pub fn input(&self) -> CommandStreamInput {
        self.input.clone()
    }

    /// Fetches the next raw output chunk while observing cleanup failures, so callers never miss retry signals while the output queue is still open.
    pub async fn next_event(&mut self) -> AppResult<Option<CommandStreamEvent>> {
        loop {
            let state = { self.completion.borrow_and_update().clone() };
            match state {
                CommandStreamState::CleanupPending { error, .. } => return Err(error),
                // The worker closes the output sender before publishing Complete; this branch still drains already queued data.
                CommandStreamState::Complete(_) => return Ok(self.events.recv().await),
                CommandStreamState::Running { .. } => {}
            }
            tokio::select! {
                event = self.events.recv() => return Ok(event),
                changed = self.completion.changed() => {
                    if changed.is_err() {
                        match self.completion.borrow_and_update().clone() {
                            CommandStreamState::Complete(_) => continue,
                            CommandStreamState::CleanupPending { error, .. } => return Err(error),
                            CommandStreamState::Running { .. } => {
                                return Err(AppError::infrastructure("运维命令 worker 状态通道提前关闭"));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Closes stdin and drains events and cleanup state in parallel; cleanup failure returns first while the handle is retained for same-worker retry.
    pub async fn finish(&mut self) -> AppResult<CommandStreamExit> {
        let input = self.input.clone();
        let mut input_close = Box::pin(input.close());
        let mut input_close_result = None;
        let mut events_drained = false;
        let mut completed_report = None;
        while input_close_result.is_none() || !events_drained {
            let state = { self.completion.borrow_and_update().clone() };
            match state {
                CommandStreamState::CleanupPending { error, .. } => return Err(error),
                CommandStreamState::Complete(report) => completed_report = Some(report),
                CommandStreamState::Running { .. } => {}
            }
            tokio::select! {
                result = &mut input_close, if input_close_result.is_none() => {
                    input_close_result = Some(result);
                }
                event = self.events.recv(), if !events_drained => {
                    if event.is_none() {
                        events_drained = true;
                    }
                }
                changed = self.completion.changed(), if completed_report.is_none() => {
                    if changed.is_err() {
                        match self.completion.borrow_and_update().clone() {
                            CommandStreamState::Complete(report) => completed_report = Some(report),
                            CommandStreamState::CleanupPending { error, .. } => return Err(error),
                            CommandStreamState::Running { .. } => {
                                return Err(AppError::infrastructure("运维命令 worker 状态通道提前关闭"));
                            }
                        }
                    } else {
                        match self.completion.borrow_and_update().clone() {
                            CommandStreamState::Complete(report) => completed_report = Some(report),
                            CommandStreamState::CleanupPending { error, .. } => return Err(error),
                            CommandStreamState::Running { .. } => {}
                        }
                    }
                }
            }
        }
        let completion = match completed_report {
            Some(report) => report,
            None => self.wait_for_report(None, None).await?,
        };
        combine_stream_completion(
            completion,
            input_close_result.unwrap_or(Ok(())),
            self.input.input_complete(),
            self.input.delivery.required.load(Ordering::Acquire),
        )
    }

    /// Returns the most recent cleanup failure error so callers can identify the exact stuck cleanup step.
    ///
    /// `close_until`'s deadline and the worker publishing `CleanupPending` may expire simultaneously, in which case it only
    /// returns its own timeout copy; callers need to read the real error the worker already published to preserve
    /// step information like "process tree kill / child reap / pipe reclamation / stdin worker reclamation" in the final timeout.
    ///
    /// @author kongweiguang
    pub fn cleanup_pending_error(&self) -> Option<AppError> {
        match &*self.completion.borrow() {
            CommandStreamState::CleanupPending { error, .. } => Some(error.clone()),
            _ => None,
        }
    }

    /// Stops receiving output after cancellation and waits for resource cleanup; request deadlines are bounded by the shared shutdown ceiling.
    pub async fn close_until(&mut self, requested_deadline: tokio::time::Instant) -> AppResult<()> {
        let shutdown_ceiling = { *self.shutdown_ceiling.borrow() };
        let deadline = shutdown_ceiling.map_or(requested_deadline, |ceiling| {
            requested_deadline.min(ceiling)
        });
        let previous_attempt = match &*self.completion.borrow_and_update() {
            CommandStreamState::Running { attempt }
            | CommandStreamState::CleanupPending { attempt, .. } => *attempt,
            CommandStreamState::Complete(report) => return report.cleanup.clone(),
        };
        self.cleanup_deadline.send_replace(Some(deadline));
        self.cancellation.cancel();
        self.events.close();
        let report = tokio::time::timeout_at(
            deadline,
            self.wait_for_report(Some(deadline), Some(previous_attempt)),
        )
        .await
        .map_err(|_| AppError::timeout("运维命令流清理"))??;
        report.cleanup
    }

    /// Returns only cleanup results newer than this call; deadline timeouts or previous failures retain the watch receiver.
    async fn wait_for_report(
        &mut self,
        deadline: Option<tokio::time::Instant>,
        after_attempt: Option<u64>,
    ) -> AppResult<CommandStreamCompletion> {
        loop {
            let state = self.completion.borrow_and_update().clone();
            match state {
                CommandStreamState::Complete(report) => return Ok(report),
                CommandStreamState::CleanupPending { attempt, error }
                    if after_attempt.is_none_or(|previous| attempt > previous) =>
                {
                    return Err(error);
                }
                CommandStreamState::Running { .. } | CommandStreamState::CleanupPending { .. } => {}
            }
            match deadline {
                Some(deadline) => {
                    tokio::time::timeout_at(deadline, self.completion.changed())
                        .await
                        .map_err(|_| AppError::timeout("运维命令流清理"))?
                        .map_err(|_| AppError::infrastructure("运维命令 worker 状态通道已关闭"))?;
                }
                None => self
                    .completion
                    .changed()
                    .await
                    .map_err(|_| AppError::infrastructure("运维命令 worker 状态通道已关闭"))?,
            }
        }
    }
}

impl Drop for OperationsCommandStream {
    /// Cancels the stream's own child token; the caller's token must never be passed directly, avoiding reverse cancellation of the parent task when releasing the stream.
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// Preserves business errors by execution-result priority while attaching worker cleanup and stdin close evidence.
fn combine_stream_completion(
    completion: CommandStreamCompletion,
    input_close: AppResult<()>,
    input_complete: bool,
    input_required: bool,
) -> AppResult<CommandStreamExit> {
    let execution = match (completion.execution, input_close) {
        (Ok(mut exit), Ok(())) => {
            exit.input_complete = input_complete;
            Ok(exit)
        }
        (Ok(mut exit), Err(error))
            if !input_complete
                && input_required
                && error.public_code() != crate::PublicErrorCode::Cancelled =>
        {
            exit.input_complete = false;
            Ok(exit)
        }
        (Ok(mut exit), Err(error))
            if !input_required && error.public_code() != crate::PublicErrorCode::Cancelled =>
        {
            // Without a requested payload, early child exit can make the redundant EOF fail; this must not override the genuine exit receipt.
            exit.input_complete = true;
            Ok(exit)
        }
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Err(operation), Err(close)) => Err(operation.with_source(close)),
    };
    match (execution, completion.cleanup) {
        (Ok(exit), Ok(())) => Ok(exit),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(operation), Err(cleanup)) => Err(operation.with_source(cleanup)),
    }
}

/// Port shared by local PTY-free commands and remote exec; implementations must honor output budgets and respond to cancellation.
#[async_trait]
pub trait OperationsCommandExecutor: Send + Sync + 'static {
    /// Run one non-interactive command; remote implementations must execute structured argv through RemoteConnectionService.
    async fn execute(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult>;

    /// Feeds bounded binary input to command stdin; mocks/adapters without streaming input capability must explicitly reject writes.
    async fn execute_with_input(
        &self,
        _target: CommandExecutionTarget,
        _invocation: CommandInvocation,
        _input: Vec<u8>,
        _limits: CommandExecutionLimits,
        _cancel: CancellationToken,
    ) -> AppResult<CommandExecutionResult> {
        Err(AppError::unsupported("当前命令执行器不支持 stdin 数据流"))
    }

    /// Executes commands as a bounded bidirectional chunk stream; implementations must derive their own cancellation tokens for stream and worker — stream Drop must never cancel the caller's token.
    /// Adapters without genuine streaming capability must reject explicitly instead of buffering to fake it.
    async fn execute_stream(
        &self,
        target: CommandExecutionTarget,
        invocation: CommandInvocation,
        limits: CommandExecutionLimits,
        cancel: CancellationToken,
    ) -> AppResult<OperationsCommandStream>;

    /// Reserves safe creation and retried cleanup capability for individual container staging before the ordinary command intake closes.
    fn reserve_container_stage_cleanup(
        &self,
        request: ContainerStageCleanupRequest,
    ) -> AppResult<Arc<dyn ContainerStageCleanupCapability>>;

    /// Synchronously stop ordinary command intake and cancel regular in-flight executions; issued staging capabilities stay usable.
    fn begin_shutdown(&self, deadline: tokio::time::Instant);

    /// Wait within a unified deadline for regular commands and issued staging capabilities to finish resource cleanup.
    async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()>;
}

/// Aggregates shared application ports required by container, tmux, monitoring, and other operations use cases.
#[derive(Clone)]
pub struct OperationsService {
    pub containers: ContainerRuntimeService,
    pub tmux: TmuxService,
    pub server_info: ServerInfoService,
    pub port_forwards: PortForwardService,
    sessions: Arc<dyn SessionService>,
    future_proxy_policy: FutureProxyPolicyStore,
    terminal_proxy: Option<TerminalProxyApplication>,
    command_executor: Arc<dyn OperationsCommandExecutor>,
}

impl OperationsService {
    /// Injects pure use-case ports and establishes the unique proxy policy store, preventing profile attach from reading global configuration or building a second session registry.
    pub fn new(
        commands: Arc<dyn OperationsCommandExecutor>,
        sessions: Arc<dyn SessionService>,
        connections: Arc<dyn RemoteConnectionService>,
        profiles: Arc<dyn ProfileRepository>,
        server_info_collector: Arc<dyn ServerInfoCollector>,
        forward_runtime: Arc<dyn PortForwardRuntime>,
    ) -> Self {
        let future_proxy_policy = FutureProxyPolicyStore::new();
        let port_forwards = PortForwardService::new(forward_runtime)
            .with_future_proxy_policy_store(future_proxy_policy.clone());
        Self {
            containers: ContainerRuntimeService::new(commands.clone(), sessions.clone()),
            tmux: TmuxService::new(commands.clone(), sessions.clone(), connections, profiles),
            server_info: ServerInfoService::new(server_info_collector),
            port_forwards,
            sessions,
            future_proxy_policy,
            terminal_proxy: None,
            command_executor: commands,
        }
    }

    /// Definitions are stored separately from runtime state: closing a tunnel only reclaims resources without losing the configuration users can restart.
    ///
    /// @author kongweiguang
    pub fn with_port_forward_definition_repository(
        mut self,
        repository: Arc<dyn PortForwardDefinitionRepository>,
    ) -> Self {
        self.port_forwards = self.port_forwards.with_definition_repository(repository);
        self
    }

    /// Local tmux shares host directories and vault resolution, so profile templates never accidentally become persistent hosts.
    ///
    /// @author kongweiguang
    pub fn with_local_host_service(
        mut self,
        hosts: crate::connections::management::HostManagementService,
    ) -> Self {
        self.tmux = self.tmux.with_local_host_service(hosts);
        self
    }

    /// Assemble proxy use cases with existing commands and session service, ensuring forward shutdown cancels the same policy state.
    pub fn with_terminal_proxy(mut self, commands: Arc<CommandsService>) -> Self {
        self.terminal_proxy = Some(TerminalProxyApplication::new(
            commands,
            self.sessions.clone(),
            self.port_forwards.clone(),
            self.future_proxy_policy.clone(),
        ));
        self
    }

    /// Returns the same in-process proxy policy state shared by UI and composition root.
    pub fn future_proxy_policy_store(&self) -> FutureProxyPolicyStore {
        self.future_proxy_policy.clone()
    }

    /// Returns the assembled proxy use-case handle; stays explicitly unavailable when no CommandsService is provided.
    pub fn terminal_proxy(&self) -> Option<TerminalProxyApplication> {
        self.terminal_proxy.clone()
    }

    /// Close forwarding and commands under one shared deadline; failure of either subsystem never skips cleanup of the other side.
    pub async fn shutdown(&self, timeout: Duration) -> AppResult<()> {
        if timeout.is_zero() {
            return Err(AppError::invalid("运维退出清理时限必须大于零"));
        }
        self.shutdown_until(tokio::time::Instant::now() + timeout)
            .await
    }

    /// Close the ordinary command/forwarding intake before the composition root joins services in parallel, retaining issued staging cleanup capability.
    pub fn begin_shutdown(&self, deadline: tokio::time::Instant) {
        self.port_forwards.begin_shutdown(deadline);
        self.command_executor.begin_shutdown(deadline);
    }

    /// Accept the shared absolute deadline provided by the composition root, avoiding each subsystem extending the exit budget independently.
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.begin_shutdown(deadline);
        let (forward_result, command_result, server_info_result) = tokio::join!(
            self.port_forwards.shutdown_until(deadline),
            self.command_executor.shutdown_until(deadline),
            self.server_info.shutdown_until(deadline),
        );
        let mut failures = Vec::new();
        if let Err(error) = forward_result {
            failures.push(("端口转发退出清理失败", error));
        }
        if let Err(error) = command_result {
            failures.push(("运维命令退出清理失败", error));
        }
        if let Err(error) = server_info_result {
            failures.push(("系统监控退出清理失败", error));
        }
        let mut failures = failures.into_iter();
        match (failures.next(), failures.next()) {
            (None, _) => Ok(()),
            (Some((_, error)), None) => Err(error),
            (Some(first), Some(second)) => {
                let mut all = vec![first, second];
                all.extend(failures);
                Err(AppError::infrastructure_with_source(
                    "多个运维模块退出清理失败",
                    OperationShutdownFailure { failures: all },
                ))
            }
        }
    }
}

/// Unified funnel for cancellation, timeout, and command execution, ensuring timeouts cancel the underlying independent channel.
pub(crate) async fn execute_with_deadline(
    executor: &dyn OperationsCommandExecutor,
    target: CommandExecutionTarget,
    invocation: CommandInvocation,
    limits: CommandExecutionLimits,
    cancel: CancellationToken,
) -> AppResult<CommandExecutionResult> {
    if limits.timeout.is_zero() || limits.max_output_bytes == 0 {
        return Err(AppError::invalid("运维命令预算必须大于零"));
    }
    if cancel.is_cancelled() {
        return Err(AppError::cancelled("运维命令已取消"));
    }
    let operation_cancel = cancel.child_token();
    let mut execution =
        Box::pin(executor.execute(target, invocation, limits, operation_cancel.clone()));
    let deadline = tokio::time::Instant::now() + limits.timeout;
    tokio::select! {
        _ = cancel.cancelled() => {
            operation_cancel.cancel();
            match wait_for_command_cleanup(&mut execution).await {
                Ok(()) => Err(AppError::cancelled("运维命令已取消")),
                Err(cleanup_error) => Err(
                    AppError::cancelled("运维命令已取消").with_source(cleanup_error),
                ),
            }
        }
        _ = tokio::time::sleep_until(deadline) => {
            operation_cancel.cancel();
            match wait_for_command_cleanup(&mut execution).await {
                Ok(()) => Err(AppError::timeout("运维命令")),
                Err(cleanup_error) => {
                    Err(AppError::timeout("运维命令").with_source(cleanup_error))
                }
            }
        }
        result = &mut execution => result,
    }
}

/// Keeps driving executor finalization after issuing cancellation; child process reaping or SSH channel close must not be dropped due to cleanup timeouts.
async fn wait_for_command_cleanup<F, T>(execution: &mut F) -> AppResult<()>
where
    F: std::future::Future<Output = AppResult<T>> + Unpin,
{
    execution.await.map(|_| ())
}

/// Retains cleanup errors of all failed operations subsystems so internal diagnostics can trace multiple failure sources.
#[derive(Debug)]
struct OperationShutdownFailure {
    failures: Vec<(&'static str, AppError)>,
}

impl fmt::Display for OperationShutdownFailure {
    /// Only a fixed summary is displayed externally; concrete subsystem errors are readable via source for internal diagnostics.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, (label, error)) in self.failures.iter().enumerate() {
            if index > 0 {
                formatter.write_str("；")?;
            }
            write!(formatter, "{label}：{}", error.public_message())?;
        }
        Ok(())
    }
}

impl Error for OperationShutdownFailure {}

/// Maps runtime enums to fixed executable names, never treating configuration file strings as the program.
pub(crate) fn runtime_program(runtime: ContainerRuntime) -> &'static str {
    match runtime {
        ContainerRuntime::Docker => "docker",
        ContainerRuntime::Podman => "podman",
    }
}

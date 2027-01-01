//! Arrange the workflow state machine to connect to the terminal command port, which is associated with the OSC 133 results.
//!
//! @author kongweiguang

use std::{future::Future, pin::Pin, time::Duration};

use kerminal_domain::{
    commands::{
        CommandHistoryRecordRequest, CommandHistoryRecordResult, CommandHistorySource,
        CommandWorkflow, WorkflowRun, WorkflowRunState, WorkflowScope, WorkflowStepState,
    },
    sessions::{SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{
    AppError, AppResult, CommandsService, PublicErrorCode,
    execution::{history_target, local_shell, owner_pane, owner_tab, target_cwd, target_host},
};
use crate::sessions::{SessionFilter, ShellCommandOutcome, ShellCommandRequest, UiSessionBinding};

/// After a single-step timeout, only unknown results can be retained, which prevents the window from closing due to prolonged waiting times.
const WORKFLOW_STEP_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// When a user cancels the workflow, the current terminal lease is interrupted using the same token. This does not kill the shared session.
#[derive(Clone)]
pub struct WorkflowExecutionControl {
    cancellation: CancellationToken,
}

/// It is a snapshot of immutable inputs executed in the same round. It combines definition, execution, and precise targets into one, preventing the need to exchange target parameters during wiring.
#[derive(Clone, Debug)]
pub struct WorkflowExecutionRequest {
    pub workflow: CommandWorkflow,
    pub expected_ui_binding: UiSessionBinding,
    pub run: WorkflowRun,
    pub confirmed_current_step: bool,
}

/// Each round of execution returns information on the overall aggregated state, as well as the terminal results of each command performed in that round, along with any historical write results.
#[derive(Clone, Debug)]
pub struct WorkflowExecution {
    pub run: WorkflowRun,
    pub steps: Vec<WorkflowStepExecution>,
}

/// The snapshot of the workflow progress always fully describes the same iteration. The watch single slot will merge intermediate updates that were not read by the slow UI in time.
#[derive(Clone, Debug)]
pub struct WorkflowRunProgress {
    pub run_id: String,
    pub revision: u64,
    pub workflow_id: String,
    pub session_id: kerminal_domain::identity::SessionId,
    pub target: SessionTarget,
    pub state: WorkflowRunState,
    pub current_step_index: Option<usize>,
    pub steps: Vec<WorkflowStepProgress>,
}

/// The publisher only encapsulates the single-channel progress of the application layer; the UI does not hold Tokio-type data, nor does it participate in the determination of actual execution results.
pub struct WorkflowProgressPublisher {
    sender: watch::Sender<Option<WorkflowRunProgress>>,
}

/// The latest subscription and execution are consumed within the same UI task. The cancellation is still propagated by the shared executor.
pub struct WorkflowProgressSubscription {
    receiver: watch::Receiver<Option<WorkflowRunProgress>>,
    open: bool,
}

/// Observation of updates does not replace the final confirmation; the last snapshot is included when the execution is completed, to avoid missing the last step of the process due to rapid termination.
#[derive(Debug)]
pub enum WorkflowProgressEvent {
    Progress(WorkflowRunProgress),
    Finished {
        result: AppResult<WorkflowExecution>,
        progress: Option<WorkflowRunProgress>,
    },
}

impl WorkflowProgressPublisher {
    /// Create a bounded single-slot observation port. During continued operation, it can carry the previous snapshot to retain the revision and step command IDs.
    /// @author kongweiguang
    pub fn channel(initial: Option<WorkflowRunProgress>) -> (Self, WorkflowProgressSubscription) {
        let (sender, receiver) = watch::channel(initial);
        (
            Self { sender },
            WorkflowProgressSubscription {
                receiver,
                open: true,
            },
        )
    }
}

impl WorkflowProgressSubscription {
    /// Copy the current complete projection without exposing the watch. Also, avoid misinterpreting the progress as a successful command.
    /// @author kongweiguang
    pub fn snapshot(&self) -> Option<WorkflowRunProgress> {
        self.receiver.borrow().clone()
    }

    /// Priority is given to returning the actual execution receipt. After the channel is closed,
    /// only the original waiter needs to be waited for, avoiding loopbacks or accidental discarding
    /// of executions. No tasks or runtimes are created. Discarding this future when the UI is
    /// destroyed will still release the cancellation guardrails of the outer execution waiter.
    /// @author kongweiguang
    pub async fn next<F>(&mut self, mut execution: Pin<&mut F>) -> WorkflowProgressEvent
    where
        F: Future<Output = AppResult<WorkflowExecution>> + ?Sized,
    {
        loop {
            if !self.open {
                return WorkflowProgressEvent::Finished {
                    result: execution.await,
                    progress: self.receiver.borrow_and_update().clone(),
                };
            }
            tokio::select! {
                biased;
                result = &mut execution => {
                    return WorkflowProgressEvent::Finished {
                        result,
                        progress: self.receiver.borrow_and_update().clone(),
                    };
                }
                changed = self.receiver.changed() => {
                    match changed {
                        Ok(()) => {
                            if let Some(progress) = self.receiver.borrow_and_update().clone() {
                                return WorkflowProgressEvent::Progress(progress);
                            }
                        }
                        Err(_) => self.open = false,
                    }
                }
            }
        }
    }
}

/// The current definition step is a read-only projection in the complete snapshot, retaining the actual shell exit code and unknown states.
#[derive(Clone, Debug)]
pub struct WorkflowStepProgress {
    pub step_id: String,
    pub title: String,
    pub state: WorkflowStepState,
    pub exit_code: Option<i32>,
    pub message: Option<String>,
    pub command_id: Option<String>,
    pub error_code: Option<PublicErrorCode>,
}

/// Report the shell execution results step by step, include reasons for failure during execution, and provide any historical records of possible failures.
#[derive(Clone, Debug)]
pub struct WorkflowStepExecution {
    pub step_id: String,
    pub command_id: String,
    pub outcome: Option<ShellCommandOutcome>,
    pub error_code: Option<PublicErrorCode>,
    pub history: Option<CommandHistoryRecordResult>,
    pub history_error_code: Option<PublicErrorCode>,
}

impl WorkflowExecutionControl {
    /// Create a cancel handle that is bound to the current UI workflow, to avoid canceling actions that affect the session or the application's global tokens.
    pub fn new() -> Self {
        Self {
            cancellation: CancellationToken::new(),
        }
    }

    /// Request to stop the current workflow. The ongoing commands will be terminated after receiving an “Unknown” response from the terminal lease.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    /// Allow the UI to display an immediate cancel state before switching sessions or unmounting the panel.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

impl Default for WorkflowExecutionControl {
    /// Each execution handle uses a new token to avoid accidentally sharing the workflow cancel range with the default state.
    fn default() -> Self {
        Self::new()
    }
}

impl CommandsService {
    /// Create an aggregate by defining a snapshot based on the user's selection of immutable definitions. An empty process will not enter the executor.
    pub fn start_workflow_run(&self, workflow: &CommandWorkflow) -> AppResult<WorkflowRun> {
        WorkflowRun::start(uuid::Uuid::new_v4().to_string(), workflow)
            .map_err(|_| AppError::invalid("工作流没有可执行步骤"))
    }

    /// Only those attempts that result in a non-zero exit or confirmation from the terminal will be retried. Cases where the process fails due to unknown reasons require manual inspection before attempting to run the process again.
    pub fn retry_workflow_step(&self, run: &mut WorkflowRun) -> AppResult<()> {
        run.retry_failed_current_step()
            .map_err(|_| AppError::conflict("只有明确失败或未注入的工作流步骤可以重试"))
    }

    /// Reconnects to the same UI session step by step, capturing the bindings captured during the
    /// entire process. This prevents reconnection from switching to a new generation. The session
    /// ID is obtained only from precise bindings, avoiding two independent parameters representing
    /// different execution targets.
    /// @author kongweiguang
    pub async fn execute_workflow(
        &self,
        workflow: CommandWorkflow,
        expected_ui_binding: UiSessionBinding,
        run: WorkflowRun,
        confirmed_current_step: bool,
        control: WorkflowExecutionControl,
        cancellation: CancellationToken,
    ) -> AppResult<WorkflowExecution> {
        self.execute_workflow_inner(
            WorkflowExecutionRequest {
                workflow,
                expected_ui_binding,
                run,
                confirmed_current_step,
            },
            control,
            cancellation,
            None,
        )
        .await
    }

    /// Use immutable requests to bind definitions, targets, and original operations. The progress of a single slot does not affect the determination of execution results or cancellations.
    /// @author kongweiguang
    pub async fn execute_workflow_with_progress(
        &self,
        request: WorkflowExecutionRequest,
        control: WorkflowExecutionControl,
        cancellation: CancellationToken,
        progress: WorkflowProgressPublisher,
    ) -> AppResult<WorkflowExecution> {
        self.execute_workflow_inner(request, control, cancellation, Some(progress))
            .await
    }

    /// The executor maintains only one instance of the state machine. After collecting requests, all definitions, operations, and targets are verified uniformly. The observation ports are not incorporated into the business inputs.
    /// @author kongweiguang
    async fn execute_workflow_inner(
        &self,
        request: WorkflowExecutionRequest,
        control: WorkflowExecutionControl,
        cancellation: CancellationToken,
        progress: Option<WorkflowProgressPublisher>,
    ) -> AppResult<WorkflowExecution> {
        let WorkflowExecutionRequest {
            workflow,
            expected_ui_binding,
            run,
            confirmed_current_step,
        } = request;
        if run.workflow_id() != workflow.id
            || run.results().len() != workflow.steps.len()
            || run
                .results()
                .iter()
                .zip(&workflow.steps)
                .any(|(result, step)| result.step_id != step.id)
        {
            return Err(AppError::conflict("工作流运行实例与定义不匹配"));
        }
        let session_id = expected_ui_binding.session_id.clone();
        let session = self
            .sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .find(|session| session.session_id == session_id)
            .ok_or_else(|| AppError::not_found("指定终端会话不存在"))?;
        if session.lifecycle != SessionLifecycle::Running {
            return Err(AppError::conflict("指定终端会话当前不可执行工作流"));
        }
        if expected_ui_binding.owner != session.owner
            || !matches!(&expected_ui_binding.owner, SessionOwner::Ui { .. })
        {
            return Err(AppError::conflict(
                "工作流目标已变化，请重新选择终端并启动新的运行",
            ));
        }
        validate_workflow_target(&workflow, &session.target)?;

        let mut result = WorkflowExecution {
            run,
            steps: Vec::new(),
        };
        let previous_progress = progress
            .as_ref()
            .and_then(|publisher| publisher.sender.borrow().clone())
            .filter(|snapshot| {
                snapshot.run_id == result.run.id()
                    && snapshot.workflow_id == workflow.id
                    && snapshot.session_id == session_id
                    && snapshot.target == session.target
                    && snapshot.steps.len() == workflow.steps.len()
                    && snapshot
                        .steps
                        .iter()
                        .zip(&workflow.steps)
                        .all(|(previous, step)| previous.step_id == step.id)
            });
        let mut progress_revision = previous_progress
            .as_ref()
            .map(|snapshot| snapshot.revision)
            .unwrap_or(0);
        let mut command_ids = workflow
            .steps
            .iter()
            .enumerate()
            .map(|(index, _)| {
                previous_progress
                    .as_ref()
                    .and_then(|snapshot| snapshot.steps.get(index))
                    .and_then(|step| step.command_id.clone())
            })
            .collect::<Vec<_>>();
        let mut error_codes = workflow
            .steps
            .iter()
            .enumerate()
            .map(|(index, _)| {
                previous_progress
                    .as_ref()
                    .and_then(|snapshot| snapshot.steps.get(index))
                    .and_then(|step| step.error_code)
            })
            .collect::<Vec<_>>();
        publish_workflow_progress(
            progress.as_ref(),
            &mut progress_revision,
            &result.run,
            &workflow,
            &session,
            &command_ids,
            &error_codes,
        );
        if is_cancelled(&control, &cancellation) {
            cancel_active_run(&mut result.run);
            publish_workflow_progress(
                progress.as_ref(),
                &mut progress_revision,
                &result.run,
                &workflow,
                &session,
                &command_ids,
                &error_codes,
            );
            return Ok(result);
        }

        if result.run.state() == WorkflowRunState::AwaitingConfirmation {
            if !confirmed_current_step {
                return Ok(result);
            }
            result
                .run
                .confirm_current_step()
                .map_err(|_| AppError::conflict("工作流确认状态已经变化"))?;
            publish_workflow_progress(
                progress.as_ref(),
                &mut progress_revision,
                &result.run,
                &workflow,
                &session,
                &command_ids,
                &error_codes,
            );
        } else if result.run.state() == WorkflowRunState::Failed
            || result.run.state() == WorkflowRunState::Cancelled
            || result.run.state() == WorkflowRunState::Completed
        {
            return Ok(result);
        }

        loop {
            if is_cancelled(&control, &cancellation) {
                cancel_active_run(&mut result.run);
                publish_workflow_progress(
                    progress.as_ref(),
                    &mut progress_revision,
                    &result.run,
                    &workflow,
                    &session,
                    &command_ids,
                    &error_codes,
                );
                return Ok(result);
            }
            let index = result.run.current_step();
            let step = workflow
                .steps
                .get(index)
                .ok_or_else(|| AppError::conflict("工作流当前步骤不存在"))?;
            let current_state = result
                .run
                .current_result()
                .map(|step| step.state)
                .ok_or_else(|| AppError::conflict("工作流步骤状态不存在"))?;

            if step.requires_confirmation && current_state == WorkflowStepState::Pending {
                result
                    .run
                    .await_confirmation()
                    .map_err(|_| AppError::conflict("工作流确认状态无法推进"))?;
                publish_workflow_progress(
                    progress.as_ref(),
                    &mut progress_revision,
                    &result.run,
                    &workflow,
                    &session,
                    &command_ids,
                    &error_codes,
                );
                return Ok(result);
            }
            if current_state == WorkflowStepState::Pending {
                result
                    .run
                    .begin_current_step()
                    .map_err(|_| AppError::conflict("工作流当前步骤无法启动"))?;
            } else if current_state != WorkflowStepState::Running {
                return Err(AppError::conflict("工作流当前步骤状态不允许执行"));
            }

            let command_id = uuid::Uuid::new_v4().to_string();
            command_ids[index] = Some(command_id.clone());
            error_codes[index] = None;
            publish_workflow_progress(
                progress.as_ref(),
                &mut progress_revision,
                &result.run,
                &workflow,
                &session,
                &command_ids,
                &error_codes,
            );
            let request = ShellCommandRequest {
                session_id: session_id.clone(),
                expected_ui_binding: Some(expected_ui_binding.clone()),
                command_id: command_id.clone(),
                command: step.command.clone(),
                timeout: WORKFLOW_STEP_TIMEOUT,
            };
            let shell_cancellation = CancellationToken::new();
            let shell_execution = self
                .sessions
                .execute_shell_command(request, shell_cancellation.clone());
            tokio::pin!(shell_execution);
            let execution_result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    shell_cancellation.cancel();
                    (&mut shell_execution).await
                }
                _ = control.cancellation.cancelled() => {
                    shell_cancellation.cancel();
                    (&mut shell_execution).await
                }
                outcome = &mut shell_execution => outcome,
            };

            let execution_result = execution_result
                .and_then(|outcome| validate_workflow_receipt(outcome, &command_id));
            match execution_result {
                Ok(outcome @ ShellCommandOutcome::Finished { exit_code, .. }) => {
                    result
                        .run
                        .complete_current_step(exit_code)
                        .map_err(|_| AppError::conflict("工作流命令结果无法应用"))?;
                    publish_workflow_progress(
                        progress.as_ref(),
                        &mut progress_revision,
                        &result.run,
                        &workflow,
                        &session,
                        &command_ids,
                        &error_codes,
                    );
                    result.steps.push(
                        self.record_step_result(
                            &session,
                            &step.id,
                            &command_id,
                            step.command.clone(),
                            Some(outcome),
                            None,
                        )
                        .await,
                    );
                    if exit_code != 0 || result.run.state() == WorkflowRunState::Completed {
                        return Ok(result);
                    }
                }
                Ok(outcome @ ShellCommandOutcome::Unknown { .. }) => {
                    let was_cancelled = matches!(
                        &outcome,
                        ShellCommandOutcome::Unknown {
                            reason: crate::sessions::ShellCommandUnknownReason::Cancelled,
                            ..
                        }
                    ) && is_cancelled(&control, &cancellation);
                    if was_cancelled {
                        cancel_active_run(&mut result.run);
                    } else {
                        result
                            .run
                            .mark_current_step_unknown()
                            .map_err(|_| AppError::conflict("工作流未知结果无法应用"))?;
                    }
                    publish_workflow_progress(
                        progress.as_ref(),
                        &mut progress_revision,
                        &result.run,
                        &workflow,
                        &session,
                        &command_ids,
                        &error_codes,
                    );
                    result.steps.push(
                        self.record_step_result(
                            &session,
                            &step.id,
                            &command_id,
                            step.command.clone(),
                            Some(outcome),
                            None,
                        )
                        .await,
                    );
                    return Ok(result);
                }
                Err(error)
                    if matches!(
                        error.public_code(),
                        PublicErrorCode::CapabilityNotSupported | PublicErrorCode::Conflict
                    ) =>
                {
                    result
                        .run
                        .mark_current_step_not_started()
                        .map_err(|_| AppError::conflict("未注入的工作流步骤无法标记"))?;
                    error_codes[index] = Some(error.public_code());
                    publish_workflow_progress(
                        progress.as_ref(),
                        &mut progress_revision,
                        &result.run,
                        &workflow,
                        &session,
                        &command_ids,
                        &error_codes,
                    );
                    result.steps.push(WorkflowStepExecution {
                        step_id: step.id.clone(),
                        command_id,
                        outcome: None,
                        error_code: Some(error.public_code()),
                        history: None,
                        history_error_code: None,
                    });
                    return Ok(result);
                }
                Err(error) => {
                    result
                        .run
                        .mark_current_step_unknown()
                        .map_err(|_| AppError::conflict("工作流执行错误无法标记"))?;
                    error_codes[index] = Some(error.public_code());
                    publish_workflow_progress(
                        progress.as_ref(),
                        &mut progress_revision,
                        &result.run,
                        &workflow,
                        &session,
                        &command_ids,
                        &error_codes,
                    );
                    result.steps.push(
                        self.record_step_result(
                            &session,
                            &step.id,
                            &command_id,
                            step.command.clone(),
                            None,
                            Some(error.public_code()),
                        )
                        .await,
                    );
                    return Ok(result);
                }
            }
        }
    }

    /// Attempt to write the executed commands into the history database. If it fails, only the status of the record will be updated; the actual execution events reported by the shell remain unchanged.
    async fn record_step_result(
        &self,
        session: &kerminal_domain::sessions::SessionInfo,
        step_id: &str,
        command_id: &str,
        command: String,
        outcome: Option<ShellCommandOutcome>,
        error_code: Option<PublicErrorCode>,
    ) -> WorkflowStepExecution {
        let history = self
            .record_history(CommandHistoryRecordRequest {
                command,
                source: CommandHistorySource::Workflow,
                target: history_target(&session.target),
                record: Some(true),
                session_id: Some(session.session_id.clone()),
                pane_id: owner_pane(&session.owner),
                tab_id: owner_tab(&session.owner),
                profile_id: None,
                remote_host_id: target_host(&session.target),
                cwd: target_cwd(&session.target),
                shell: local_shell(&session.target),
            })
            .await;
        match history {
            Ok(history) => WorkflowStepExecution {
                step_id: step_id.to_owned(),
                command_id: command_id.to_owned(),
                outcome,
                error_code,
                history: Some(history),
                history_error_code: None,
            },
            Err(error) => WorkflowStepExecution {
                step_id: step_id.to_owned(),
                command_id: command_id.to_owned(),
                outcome,
                error_code,
                history: None,
                history_error_code: Some(error.public_code()),
            },
        }
    }
}

/// Returned receipts from different command IDs do not indicate whether the step was successful or not. The system will stop based on the unknown result, and automatic replay will be prohibited.
/// @author kongweiguang
fn validate_workflow_receipt(
    outcome: ShellCommandOutcome,
    expected_command_id: &str,
) -> AppResult<ShellCommandOutcome> {
    let reported_command_id = match &outcome {
        ShellCommandOutcome::Finished { command_id, .. }
        | ShellCommandOutcome::Unknown { command_id, .. } => command_id,
    };
    if reported_command_id != expected_command_id {
        return Err(AppError::outcome_unknown(
            "工作流命令回执不匹配，请核对原终端结果",
        ));
    }
    Ok(outcome)
}

/// Run snapshot of bounded business with aggregate replication; revision allows the UI to discard older projections that are late within the same run.
/// @author kongweiguang
fn publish_workflow_progress(
    sender: Option<&WorkflowProgressPublisher>,
    revision: &mut u64,
    run: &WorkflowRun,
    workflow: &CommandWorkflow,
    session: &kerminal_domain::sessions::SessionInfo,
    command_ids: &[Option<String>],
    error_codes: &[Option<PublicErrorCode>],
) {
    let Some(sender) = sender else {
        return;
    };
    *revision = (*revision).saturating_add(1);
    let steps = run
        .results()
        .iter()
        .enumerate()
        .map(|(index, result)| {
            let title = workflow
                .steps
                .get(index)
                .filter(|step| step.id == result.step_id)
                .map(|step| step.title.clone())
                .unwrap_or_else(|| result.step_id.clone());
            WorkflowStepProgress {
                step_id: result.step_id.clone(),
                title,
                state: result.state,
                exit_code: result.exit_code,
                message: result.message.clone(),
                command_id: command_ids.get(index).cloned().flatten(),
                error_code: error_codes.get(index).cloned().flatten(),
            }
        })
        .collect();
    sender.sender.send_replace(Some(WorkflowRunProgress {
        run_id: run.id().to_owned(),
        revision: *revision,
        workflow_id: run.workflow_id().to_owned(),
        session_id: session.session_id.clone(),
        target: session.target.clone(),
        state: run.state(),
        current_step_index: run.current_result().map(|_| run.current_step()),
        steps,
    }));
}

/// Check the scope of the workflow and each step’s protocol requirements. If any platform that does not support these requirements is encountered, the process should fail before any commands are executed.
fn validate_workflow_target(workflow: &CommandWorkflow, target: &SessionTarget) -> AppResult<()> {
    let supported_scope = match target {
        SessionTarget::Local(_) => Some(WorkflowScope::Local),
        SessionTarget::Ssh(_) => Some(WorkflowScope::Ssh),
        SessionTarget::Telnet(_) | SessionTarget::Serial(_) | SessionTarget::Container(_) => None,
    };
    if !scope_matches(workflow.scope, supported_scope) {
        return Err(AppError::capability_not_supported("workflow target scope"));
    }
    if workflow
        .steps
        .iter()
        .filter_map(|step| step.scope)
        .any(|scope| !scope_matches(scope, supported_scope))
    {
        return Err(AppError::capability_not_supported(
            "workflow step target scope",
        ));
    }
    Ok(())
}

/// Any workflow is suitable for all types of terminals. Local/SSH restrictions will be ignored when using Telnet, serial connections, or container-based terminals.
fn scope_matches(scope: WorkflowScope, target_scope: Option<WorkflowScope>) -> bool {
    match scope {
        WorkflowScope::Any => true,
        WorkflowScope::Local | WorkflowScope::Ssh => target_scope == Some(scope),
    }
}

/// Check the two-layer cancel tokens to ensure that the user’s exit path and the application’s exit path are the same.
fn is_cancelled(control: &WorkflowExecutionControl, cancellation: &CancellationToken) -> bool {
    control.cancellation.is_cancelled() || cancellation.is_cancelled()
}

/// The state machine only allows cancelation of non-terminal states; repeated cancellations are considered idempotent state reads.
fn cancel_active_run(run: &mut WorkflowRun) {
    if !matches!(
        run.state(),
        WorkflowRunState::Completed | WorkflowRunState::Failed | WorkflowRunState::Cancelled
    ) {
        let _ = run.cancel();
    }
}

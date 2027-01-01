//! Ordered multi-step command workflow and its execution state.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// Scope of a workflow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowScope {
    #[default]
    Any,
    Local,
    Ssh,
}

/// Reusable command step in a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandWorkflowStep {
    pub id: String,
    pub title: String,
    pub command: String,
    pub description: Option<String>,
    pub scope: Option<WorkflowScope>,
    pub requires_confirmation: bool,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Multi-step workflow definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandWorkflow {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub scope: WorkflowScope,
    pub steps: Vec<CommandWorkflowStep>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Input structure for creating or updating a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepInput {
    pub id: Option<String>,
    pub title: String,
    pub command: String,
    pub description: Option<String>,
    pub scope: Option<WorkflowScope>,
    #[serde(default)]
    pub requires_confirmation: bool,
}

/// Updates reuse the old id; the remaining fields are normalized uniformly at the application boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowUpdateRequest {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub scope: WorkflowScope,
    pub sort_order: i64,
    pub steps: Vec<WorkflowStepInput>,
}

/// List queries can combine a keyword, scope, and tags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowListRequest {
    pub query: Option<String>,
    pub scope: Option<WorkflowScope>,
    pub tag: Option<String>,
}

/// Workflow state machine; each step is driven separately by confirmation and execution results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowRunState {
    Ready,
    Running,
    AwaitingConfirmation,
    Completed,
    Failed,
    Cancelled,
}

/// Result of a step in workflow execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepResult {
    pub step_id: String,
    pub state: WorkflowStepState,
    pub exit_code: Option<i32>,
    pub message: Option<String>,
}

/// Step state preserves partial completion; a failure must not falsely report the whole workflow as successful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkflowStepState {
    Pending,
    AwaitingConfirmation,
    Running,
    Succeeded,
    Failed,
    NotStarted,
    Unknown,
    Skipped,
}

/// A concrete execution instance; state fields are private and only valid transition methods can advance the execution history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRun {
    id: String,
    workflow_id: String,
    state: WorkflowRunState,
    current_step: usize,
    results: Vec<WorkflowStepResult>,
}

impl WorkflowRun {
    /// Rejects an empty flow and starts from Ready; the first step must explicitly enter Running or a confirmation state before completing.
    pub fn start(
        id: impl Into<String>,
        workflow: &CommandWorkflow,
    ) -> Result<Self, WorkflowTransitionError> {
        if workflow.steps.is_empty() {
            return Err(WorkflowTransitionError::EmptyWorkflow);
        }
        Ok(Self {
            id: id.into(),
            workflow_id: workflow.id.clone(),
            state: WorkflowRunState::Ready,
            current_step: 0,
            results: workflow
                .steps
                .iter()
                .map(|step| WorkflowStepResult {
                    step_id: step.id.clone(),
                    state: WorkflowStepState::Pending,
                    exit_code: None,
                    message: None,
                })
                .collect(),
        })
    }

    /// Reads the execution identifier for the application layer to correlate the cancellation token and result; exposes no identity write entry.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Reads the source definition identifier; a workflow update does not change the source of an already-started instance.
    pub fn workflow_id(&self) -> &str {
        &self.workflow_id
    }

    /// Reads the lifecycle for the UI and use cases to coordinate the next action.
    pub const fn state(&self) -> WorkflowRunState {
        self.state
    }

    /// Reads the current step position; the concrete result is still accessed through a read-only slice.
    pub const fn current_step(&self) -> usize {
        self.current_step
    }

    /// Read-only results let callers render the execution history without tampering with the aggregate state.
    pub fn results(&self) -> &[WorkflowStepResult] {
        &self.results
    }

    /// The current step may not exist in a terminal or invalid state; the query always returns Option.
    pub fn current_result(&self) -> Option<&WorkflowStepResult> {
        self.results.get(self.current_step)
    }

    /// A non-confirmation step is started explicitly by the orchestrator; a Pending result cannot be directly marked successful.
    pub fn begin_current_step(&mut self) -> Result<(), WorkflowTransitionError> {
        if !matches!(
            self.state,
            WorkflowRunState::Ready | WorkflowRunState::Running
        ) {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        if result.state != WorkflowStepState::Pending {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.state = WorkflowStepState::Running;
        self.state = WorkflowRunState::Running;
        Ok(())
    }

    /// Waiting for explicit confirmation does not advance the step, rejecting subsequent execution that bypasses the risk warning.
    pub fn await_confirmation(&mut self) -> Result<(), WorkflowTransitionError> {
        if !matches!(
            self.state,
            WorkflowRunState::Ready | WorkflowRunState::Running
        ) {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        if result.state != WorkflowStepState::Pending {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.state = WorkflowStepState::AwaitingConfirmation;
        self.state = WorkflowRunState::AwaitingConfirmation;
        Ok(())
    }

    /// Confirmation only resumes the currently waiting step; the query uses get_mut to avoid a panic from a corrupted index.
    pub fn confirm_current_step(&mut self) -> Result<(), WorkflowTransitionError> {
        if self.state != WorkflowRunState::AwaitingConfirmation {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        if result.state != WorkflowStepState::AwaitingConfirmation {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.state = WorkflowStepState::Running;
        self.state = WorkflowRunState::Running;
        Ok(())
    }

    /// Accepts only the exit result of a Running step; a failure terminates subsequent execution immediately.
    pub fn complete_current_step(&mut self, exit_code: i32) -> Result<(), WorkflowTransitionError> {
        if self.state != WorkflowRunState::Running {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        if result.state != WorkflowStepState::Running {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.exit_code = Some(exit_code);
        result.state = if exit_code == 0 {
            WorkflowStepState::Succeeded
        } else {
            WorkflowStepState::Failed
        };
        if exit_code != 0 {
            self.state = WorkflowRunState::Failed;
        } else if self.current_step + 1 == self.results.len() {
            self.state = WorkflowRunState::Completed;
        } else {
            self.current_step += 1;
        }
        Ok(())
    }

    /// Records an unknown result on disconnect or a missing shell completion signal, avoiding mistaking a send confirmation for an exit status.
    pub fn mark_current_step_unknown(&mut self) -> Result<(), WorkflowTransitionError> {
        if self.state != WorkflowRunState::Running {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        if result.state != WorkflowStepState::Running {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.state = WorkflowStepState::Unknown;
        result.exit_code = None;
        result.message = Some("终端未提供可靠的命令完成结果".to_owned());
        self.state = WorkflowRunState::Failed;
        Ok(())
    }

    /// Preserves the not-executed evidence when the terminal rejects the command before writing, so the user can retry explicitly without a false exit code.
    pub fn mark_current_step_not_started(&mut self) -> Result<(), WorkflowTransitionError> {
        if self.state != WorkflowRunState::Running {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        if result.state != WorkflowStepState::Running {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.state = WorkflowStepState::NotStarted;
        result.exit_code = None;
        result.message = Some("终端在注入命令前拒绝了执行".to_owned());
        self.state = WorkflowRunState::Failed;
        Ok(())
    }

    /// Only allows the user to explicitly retry the current step with a known non-zero exit; does not automatically replay commands that may have side effects.
    pub fn retry_failed_current_step(&mut self) -> Result<(), WorkflowTransitionError> {
        if self.state != WorkflowRunState::Failed {
            return Err(WorkflowTransitionError::InvalidState);
        }
        let result = self
            .results
            .get_mut(self.current_step)
            .ok_or(WorkflowTransitionError::NoCurrentStep)?;
        let retryable = match result.state {
            WorkflowStepState::Failed => result.exit_code.is_some_and(|code| code != 0),
            WorkflowStepState::NotStarted => result.exit_code.is_none(),
            _ => false,
        };
        if !retryable {
            return Err(WorkflowTransitionError::InvalidState);
        }
        result.state = WorkflowStepState::Running;
        result.exit_code = None;
        result.message = None;
        self.state = WorkflowRunState::Running;
        Ok(())
    }

    /// User cancellation preserves successful steps; a Running step being cancelled is marked unknown, avoiding a fake failure that could be safely retried.
    pub fn cancel(&mut self) -> Result<(), WorkflowTransitionError> {
        if matches!(
            self.state,
            WorkflowRunState::Completed | WorkflowRunState::Failed | WorkflowRunState::Cancelled
        ) {
            return Err(WorkflowTransitionError::InvalidState);
        }
        self.state = WorkflowRunState::Cancelled;
        if let Some(result) = self.results.get_mut(self.current_step) {
            match result.state {
                WorkflowStepState::Running => {
                    result.state = WorkflowStepState::Unknown;
                    result.message = Some("取消时未能确认命令退出结果".to_owned());
                }
                WorkflowStepState::Pending | WorkflowStepState::AwaitingConfirmation => {
                    result.state = WorkflowStepState::Skipped;
                }
                WorkflowStepState::Succeeded
                | WorkflowStepState::Failed
                | WorkflowStepState::NotStarted
                | WorkflowStepState::Unknown
                | WorkflowStepState::Skipped => {}
            }
        }
        Ok(())
    }
}

/// Input constraint error for a workflow definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowValidationError {
    EmptyTitle,
    TitleTooLong,
    DescriptionTooLong,
    TooManyTags,
    TagTooLong,
    EmptySteps,
    TooManySteps,
    EmptyStepCommand,
    StepCommandTooLong,
    StepCommandBytesTooLong,
    StepCommandControlCharacter,
}

/// Workflow state transition error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowTransitionError {
    InvalidState,
    NoCurrentStep,
    EmptyWorkflow,
}

/// Validates the workflow and limits single-orchestration size, preventing a bad file from creating an infinite/empty flow.
pub fn validate_workflow(
    title: &str,
    description: Option<&str>,
    tags: &[String],
    steps: &[WorkflowStepInput],
) -> Result<(), WorkflowValidationError> {
    if title.trim().is_empty() {
        return Err(WorkflowValidationError::EmptyTitle);
    }
    if title.chars().count() > 80 {
        return Err(WorkflowValidationError::TitleTooLong);
    }
    if description.is_some_and(|text| text.chars().count() > 500) {
        return Err(WorkflowValidationError::DescriptionTooLong);
    }
    if tags.len() > 12 {
        return Err(WorkflowValidationError::TooManyTags);
    }
    if tags.iter().any(|tag| tag.chars().count() > 32) {
        return Err(WorkflowValidationError::TagTooLong);
    }
    if steps.is_empty() {
        return Err(WorkflowValidationError::EmptySteps);
    }
    if steps.len() > 40 {
        return Err(WorkflowValidationError::TooManySteps);
    }
    for step in steps {
        if step.command.trim().is_empty() {
            return Err(WorkflowValidationError::EmptyStepCommand);
        }
        if step.command.chars().count() > 8_000 {
            return Err(WorkflowValidationError::StepCommandTooLong);
        }
        if step.command.len() > 32_000 {
            return Err(WorkflowValidationError::StepCommandBytesTooLong);
        }
        if step
            .command
            .chars()
            .any(|character| matches!(character, '\r' | '\0' | '\u{1b}'))
        {
            return Err(WorkflowValidationError::StepCommandControlCharacter);
        }
    }
    Ok(())
}

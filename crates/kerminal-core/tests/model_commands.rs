// @author kongweiguang

use kerminal_core::model::commands::{
    CommandHistoryTarget, CommandWorkflow, CommandWorkflowStep, NormalizedCommandHistory,
    SnippetDefaultAction, SnippetDefinition, SnippetRisk, SnippetScope, SnippetVariable,
    SnippetVariableKind, SnippetVariableRenderStrategy, WorkflowRun, WorkflowRunState,
    WorkflowStepState, WorkflowTransitionError,
};

/// Creates a minimal valid snippet definition, avoiding each assertion repeating irrelevant catalog metadata.
fn snippet(command: &str, variables: Vec<SnippetVariable>) -> SnippetDefinition {
    SnippetDefinition {
        id: "snippet-1".to_owned(),
        title: "Inspect service".to_owned(),
        command: command.to_owned(),
        description: None,
        tags: Vec::new(),
        sort_order: 0,
        scope: SnippetScope::Any,
        category: None,
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables,
        context_bindings: Vec::new(),
        derived_from: None,
    }
}

/// Creates a plain text argument for placeholder validation, without introducing a sensitive default or raw rendering.
fn text_variable(name: &str) -> SnippetVariable {
    SnippetVariable {
        name: name.to_owned(),
        label: name.to_owned(),
        description: String::new(),
        kind: SnippetVariableKind::Text,
        required: true,
        default_value: None,
        suggestions: Vec::new(),
        validation: None,
        render_strategy: SnippetVariableRenderStrategy::ShellArg,
        sensitive: false,
    }
}

/// Creates a workflow with one pending step, ensuring the test only examines state machine constraints.
fn workflow(step_requires_confirmation: bool) -> CommandWorkflow {
    CommandWorkflow {
        id: "workflow-1".to_owned(),
        title: "Inspect".to_owned(),
        description: None,
        tags: Vec::new(),
        scope: Default::default(),
        steps: vec![CommandWorkflowStep {
            id: "step-1".to_owned(),
            title: "List".to_owned(),
            command: "ls".to_owned(),
            description: None,
            scope: None,
            requires_confirmation: step_requires_confirmation,
            sort_order: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }],
        sort_order: 0,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

/// Verifies command history unifies CRLF and CR, avoiding the same command splitting into multiple entries by platform newline.
#[test]
fn command_history_normalizes_line_endings() {
    let command = NormalizedCommandHistory::new("  echo one\r\necho two\r ").unwrap();
    assert_eq!(command.command, "echo one\necho two");
}

/// Verifies the container target history continues to write the legacy wire value, keeping SQLite/MCP and old-version reads compatible.
#[test]
fn container_history_target_preserves_existing_wire_value() {
    assert_eq!(
        serde_json::to_string(&CommandHistoryTarget::Container).unwrap(),
        "\"dockerContainer\""
    );
}

/// Verifies valid template variables are referenced by declared name; undeclared names and broken braces are rejected before saving.
#[test]
fn snippet_requires_well_formed_declared_placeholders() {
    assert!(
        snippet(
            "docker logs {{container}}",
            vec![text_variable("container")]
        )
        .validate()
        .is_ok()
    );
    assert!(
        snippet("docker logs {{missing}}", vec![text_variable("container")])
            .validate()
            .is_err()
    );
    assert!(
        snippet("docker logs {{container", vec![text_variable("container")])
            .validate()
            .is_err()
    );
}

/// Verifies a Pending workflow step cannot directly report completion; it must be started or explicitly confirmed first.
#[test]
fn workflow_requires_running_state_before_step_completion() {
    let mut run = WorkflowRun::start("run-1", &workflow(false)).unwrap();
    assert_eq!(run.state(), WorkflowRunState::Ready);
    assert_eq!(
        run.complete_current_step(0),
        Err(WorkflowTransitionError::InvalidState)
    );
    run.begin_current_step().unwrap();
    run.complete_current_step(0).unwrap();
    assert_eq!(run.state(), WorkflowRunState::Completed);
    assert_eq!(run.results()[0].state, WorkflowStepState::Succeeded);
}

/// Verifies an empty workflow does not enter a Running state that cannot progress or complete.
#[test]
fn workflow_start_rejects_empty_steps() {
    let mut empty = workflow(false);
    empty.steps.clear();
    assert_eq!(
        WorkflowRun::start("run-empty", &empty).err(),
        Some(WorkflowTransitionError::EmptyWorkflow)
    );
}

/// Verifies the confirmation state can only confirm the current step; repeated confirmation after completion does not cross the terminal state.
#[test]
fn workflow_confirmation_is_scoped_to_current_step() {
    let mut run = WorkflowRun::start("run-confirm", &workflow(true)).unwrap();
    run.await_confirmation().unwrap();
    assert_eq!(run.state(), WorkflowRunState::AwaitingConfirmation);
    run.confirm_current_step().unwrap();
    run.complete_current_step(0).unwrap();
    assert_eq!(
        run.confirm_current_step(),
        Err(WorkflowTransitionError::InvalidState)
    );
}

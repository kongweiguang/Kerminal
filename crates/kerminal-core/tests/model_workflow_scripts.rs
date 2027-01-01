// @author kongweiguang

use kerminal_core::model::commands::{
    WorkflowStepInput, WorkflowValidationError, validate_workflow,
};

/// Uses single-step domain input to verify script boundaries, without masking domain rules through the UI or storage layer.
fn validate_script(command: &str) -> Result<(), WorkflowValidationError> {
    validate_workflow(
        "脚本测试",
        None,
        &[],
        &[WorkflowStepInput {
            id: None,
            title: "多行脚本".to_owned(),
            command: command.to_owned(),
            description: None,
            scope: None,
            requires_confirmation: false,
        }],
    )
}

/// Multiline scripts, single quotes, heredocs, and CJK are all preserved as valid workflow input.
#[test]
fn workflow_accepts_multiline_shell_source_without_rewriting() {
    let script = "cat <<'EOF'\n单引号 ' 与双引号 \"\nEOF\nprintf '%s\\n' '重庆'";

    assert_eq!(validate_script(script), Ok(()));
    assert_eq!(script.lines().count(), 4);
}

/// Eight thousand four-byte Unicode scalars land exactly on the 32,000-byte boundary; valid scripts must not be truncated.
#[test]
fn workflow_accepts_exact_character_and_utf8_byte_limits() {
    let script = "😀".repeat(8_000);

    assert_eq!(script.len(), 32_000);
    assert_eq!(validate_script(&script), Ok(()));
}

/// Rejects the whole script when it exceeds the domain character limit, preventing silent clipping during terminal wrapping.
#[test]
fn workflow_rejects_scripts_over_character_limit() {
    assert_eq!(
        validate_script(&"x".repeat(8_001)),
        Err(WorkflowValidationError::StepCommandTooLong)
    );
}

/// Unsupported injection control characters are rejected before saving, avoiding the inability to reliably correlate shell results at runtime.
#[test]
fn workflow_rejects_cr_nul_and_escape() {
    for script in ["echo one\recho two", "echo \0", "echo \u{1b}"] {
        assert_eq!(
            validate_script(script),
            Err(WorkflowValidationError::StepCommandControlCharacter)
        );
    }
}

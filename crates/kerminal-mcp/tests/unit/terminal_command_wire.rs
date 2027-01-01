//! Regression tests for the MCP wire mapping of SSH initial commands.
//!
//! @author kongweiguang

use kerminal_core::model::sessions::SshInitialCommand;
use serde_json::json;

use super::ssh_initial_command_value;

/// Shell text is kept as the original script; wire does not misread it as an executable and argv.
#[test]
fn shell_command_keeps_script_semantics() {
    let command = SshInitialCommand::Shell("printf '%s' hello".to_owned());

    assert_eq!(
        ssh_initial_command_value(Some(&command)),
        json!({ "kind": "shell", "script": "printf '%s' hello" })
    );
}

/// A structured launch command outputs argv item by item, avoiding losing argument boundaries via
/// space joining.
#[test]
fn process_command_keeps_program_and_argument_boundaries() {
    let command = SshInitialCommand::Process {
        program: "tool with space".to_owned(),
        args: vec!["--value".to_owned(), "two words".to_owned()],
    };

    assert_eq!(
        ssh_initial_command_value(Some(&command)),
        json!({
            "kind": "process",
            "program": "tool with space",
            "args": ["--value", "two words"]
        })
    );
}

/// When no initial command is specified, keep the legacy nullable state and do not construct an
/// empty shell command.
#[test]
fn missing_command_stays_null() {
    assert!(ssh_initial_command_value(None).is_null());
}

//! Domain contract test for the SSH PTY initial command.
//!
//! @author kongweiguang

use kerminal_core::model::sessions::SshInitialCommand;

/// Shell command Debug should not echo a command body that may contain credentials or other private input.
///
/// @author kongweiguang
#[test]
fn shell_debug_redacts_command_text() {
    let command = SshInitialCommand::Shell("deploy --token secret-value".to_owned());

    assert_eq!(format!("{command:?}"), "Shell(\"[redacted]\")");
}

/// Process Debug exposes only the argument count, keeping the data boundary of the program and each argument without leaking their content.
///
/// @author kongweiguang
#[test]
fn process_debug_redacts_program_and_arguments() {
    let command = SshInitialCommand::Process {
        program: "deploy-secret-path".to_owned(),
        args: vec!["--token".to_owned(), "secret-value".to_owned()],
    };

    let debug = format!("{command:?}");
    assert!(debug.contains("argument_count: 2"));
    assert!(!debug.contains("deploy-secret-path"));
    assert!(!debug.contains("secret-value"));
}

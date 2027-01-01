//! Windows URL handler commands are generated for testing purposes, and no actual user registry entries are modified.
//!
//! @author kongweiguang

use super::{command_executable, command_targets_executable, protocol_command};

/// The Windows protocol command includes the full reference to the executable path and `%1`. Pathnames containing spaces are still kept within the allowed boundaries.
#[test]
fn protocol_command_quotes_the_executable_and_uri_argument() {
    assert_eq!(
        protocol_command(r"C:\Program Files\Kerminal\kerminal.exe").expect("valid executable path"),
        r#""C:\Program Files\Kerminal\kerminal.exe" "%1""#
    );
    assert!(protocol_command("C:\\unsafe\"path.exe").is_err());
}

/// Only the quoted command that precisely references the current executable is considered to belong to Kerminal. This ensures that no other handlers can interrupt its execution.
#[test]
fn protocol_owner_comparison_is_case_and_separator_insensitive() {
    let command = r#""C:\Program Files\Kerminal\kerminal.exe" "%1""#;
    assert_eq!(
        command_executable(command),
        Some(r"C:\Program Files\Kerminal\kerminal.exe")
    );
    assert!(command_targets_executable(
        command,
        r"c:/program files/kerminal/KERMINAL.EXE"
    ));
    assert!(!command_targets_executable(
        command,
        r"C:\Program Files\Other\kerminal.exe"
    ));
    assert!(!command_targets_executable(
        r"C:\Program Files\Kerminal\kerminal.exe %1",
        r"C:\Program Files\Kerminal\kerminal.exe"
    ));
}

//! The Fill function in the right rail and the rules for the command text after trimming.
//!
//! @author kongweiguang

use super::{terminal_fill_command_is_multiline, terminal_fill_command_is_valid};

/// If a line starts or ends with blanks, it will be removed according to the trimming semantics at the application level. Changing the tab character within a line does not affect the availability of that line for further commands.
///
/// @author kongweiguang
#[test]
fn terminal_fill_gate_matches_trimmed_single_line_rules() {
    assert!(terminal_fill_command_is_valid("  echo\tready  \r\n"));
    assert!(!terminal_fill_command_is_valid(" \t "));
    assert!(!terminal_fill_command_is_valid("echo first\necho second"));
    assert!(!terminal_fill_command_is_valid("echo first\r\necho second"));
}

/// Only when the CR/LF characters in the main text are adjusted, will the same multi-line prompts as those in the main text be displayed.
///
/// @author kongweiguang
#[test]
fn multiline_hint_tracks_only_trimmed_command_body() {
    assert!(terminal_fill_command_is_multiline(
        "echo first\necho second"
    ));
    assert!(!terminal_fill_command_is_multiline("\r\n echo ready \n"));
    assert!(!terminal_fill_command_is_multiline("echo\tready"));
}

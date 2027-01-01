//! The terminal interaction strategy involves testing the boundaries between projection and right-click functionality, ensuring compatibility with semantic standards.
//!
//! @author kongweiguang

use kerminal_application::preferences::SettingsSnapshot;

use super::TerminalInteractionPolicy;

/// The checks still involve comparing the results of production inputs with those from selected strategies. Right-clicking on tags allows for further verification, with both real Canvas and Tab-based tests being utilized for validation purposes.
///
/// @author kongweiguang
#[test]
fn projects_interaction_preferences_without_reinterpretation() {
    let mut settings = SettingsSnapshot::default();
    settings.terminal.mac_option_is_meta = true;
    settings.terminal.selection_copy = true;
    settings.terminal.show_command_block_rail = false;

    let policy = TerminalInteractionPolicy::from_snapshot(&settings);

    assert!(policy.mac_option_is_meta());
    assert!(policy.copy_on_selection());
    assert!(!policy.command_block_rail_visible(true));
    assert!(!policy.command_block_rail_visible(false));
}

/// The Command block rail can only appear when the user has enabled it and the current workspace supports shell integration.
#[test]
fn command_block_rail_requires_preference_and_shell_assist() {
    let mut settings = SettingsSnapshot::default();
    let mut policy = TerminalInteractionPolicy::from_snapshot(&settings);
    assert!(policy.command_block_rail_visible(true));
    assert!(!policy.command_block_rail_visible(false));

    settings.terminal.show_command_block_rail = false;
    policy = TerminalInteractionPolicy::from_snapshot(&settings);
    assert!(!policy.command_block_rail_visible(true));
}

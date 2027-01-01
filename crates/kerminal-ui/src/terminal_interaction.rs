//! The preferences are applied to terminal keyboard/mouse interactions and display behaviors, ensuring that event handlers do not need to repeatedly process disk settings.
//!
//! @author kongweiguang

use kerminal_application::preferences::{SettingsSnapshot, TerminalRightClickBehavior};

/// It is a pure terminal interaction-based snapshot. View switching does not affect it at all. After the settings are saved, the entire projection will be replaced by the Root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalInteractionPolicy {
    mac_option_is_meta: bool,
    right_click_behavior: TerminalRightClickBehavior,
    selection_copy: bool,
    show_command_block_rail: bool,
    show_tab_numbers: bool,
}

/// The action decisions for right-click events are handled by the event caller. The responsibility of returning focus to the terminal still lies with the event caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalRightClickAction {
    FocusOnly,
    Paste,
    Menu,
}

impl TerminalInteractionPolicy {
    /// Extract terminal event policies from the successfully loaded snapshot. Keep the original meanings of the fields, without reading any configurations or platform status information.
    pub(crate) fn from_snapshot(settings: &SettingsSnapshot) -> Self {
        Self {
            mac_option_is_meta: settings.terminal.mac_option_is_meta,
            right_click_behavior: settings.terminal.right_click_behavior,
            selection_copy: settings.terminal.selection_copy,
            show_command_block_rail: settings.terminal.show_command_block_rail,
            show_tab_numbers: settings.terminal.show_tab_numbers,
        }
    }

    /// On macOS, the boundary values are set using the old configuration values. On other platforms, no getter methods are compiled, but it’s still possible to verify the original values during testing.
    ///
    /// @author kongweiguang
    #[cfg(any(target_os = "macos", test))]
    pub(crate) const fn mac_option_is_meta(self) -> bool {
        self.mac_option_is_meta
    }

    /// Whether to automatically copy non-empty text after the selection is changed. Handling empty selections is the responsibility of the clipboard caller.
    pub(crate) const fn copy_on_selection(self) -> bool {
        self.selection_copy
    }

    /// The command block tracks are also subject to the shell integration functionality’s settings, thereby preventing the display of empty tracks when necessary.
    pub(crate) const fn command_block_rail_visible(self, shell_assist_enabled: bool) -> bool {
        self.show_command_block_rail && shell_assist_enabled
    }
}

#[cfg(test)]
#[path = "../tests/unit/terminal_interaction.rs"]
mod tests;

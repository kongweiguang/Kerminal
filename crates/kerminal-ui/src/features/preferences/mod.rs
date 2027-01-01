//! Local interaction model for native preferences, profiles, and shortcut pages.
//!
//! @author kongweiguang

pub(crate) mod color_picker;
mod draft;
pub(crate) mod layout;
pub(crate) mod legacy_terminal_theme;
mod panel;
mod render;
mod render_app_palette;
mod render_command_suggestions;
mod render_connectivity;
mod render_desktop_about;
mod render_keyword_highlights;
mod render_mcp;
mod render_profiles;
mod render_save_recovery;
mod render_settings;
mod render_sftp;
mod render_sync;
mod render_sync_setup;
mod render_terminal;
mod theme_import;
mod validation;

#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/preferences/settings_acceptance.rs"]
pub(crate) mod settings_acceptance;

#[cfg(test)]
#[path = "../../../tests/unit/preferences_settings_ui.rs"]
mod settings_ui_tests;

pub use draft::{CloseRequest, ConfigDraft, DraftSnapshot, DraftStatus, DraftTransitionError};
pub use kerminal_application::preferences::{
    BackgroundFit, InterfaceDensity, InterfaceLanguage, KeybindingScope, ProfileDraft,
    ProfileRevision, TerminalColorScheme, TerminalCursorStyle, TerminalSettings, ThemeMode,
    WindowBackdrop,
};
pub(crate) use panel::PreferencesPanelServices;
pub use panel::{PreferencesEvent, PreferencesPanel};
pub use validation::{
    KeybindingDraft, KeyboardPlatform, ProfileIssue, ProfileIssueKind, SettingsDraft,
    SettingsIssue, SettingsIssueKind, validate_profile, validate_settings,
};

#[cfg(test)]
#[path = "../../../tests/unit/preferences_draft.rs"]
mod tests;

//! Read-only state projections for the isolated native settings acceptance runner.
//!
//! @author kongweiguang

use super::DraftStatus;
use super::panel::{PreferencesPanel, PreferencesSection};
use gpui_kit::{App, FocusHandle, Focusable as _};

/// This profile is designed solely for isolating data related to native acceptance testing. There is no way to modify its settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfileAcceptanceState {
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) shell: Option<String>,
    pub(crate) dirty: bool,
    pub(crate) pending: bool,
    pub(crate) is_default: bool,
    pub(crate) name_focus: FocusHandle,
    pub(crate) shell_focus: FocusHandle,
}

/// Only the observable fields of the recorded sessions are retained, to avoid exposing mutable controllers across modules in the root view.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShortcutCaptureAcceptanceState {
    pub(crate) action: String,
    pub(crate) strokes: Vec<String>,
    pub(crate) recording: bool,
    pub(crate) focus: FocusHandle,
    pub(crate) error: Option<String>,
}

impl PreferencesPanel {
    /// During native acceptance processes, it’s important to read the draft versions of inputs as
    /// well as the actual, valid inputs. This helps prevent sending text to input fields that are
    /// still being processed. Final saving is still handled by the “Save” button and the storage
    /// system.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_acceptance_profile_state(&self, cx: &App) -> ProfileAcceptanceState {
        let draft = self.profile_draft.as_ref();
        ProfileAcceptanceState {
            id: draft.and_then(|draft| draft.value().id.clone()),
            name: draft.map(|draft| draft.value().name.clone()),
            shell: draft.map(|draft| draft.value().shell.clone()),
            dirty: draft.is_some_and(|draft| draft.is_dirty()),
            pending: self.loading_profiles
                || self.profile_operation_running
                || draft.is_some_and(|draft| draft.status() != DraftStatus::Ready),
            is_default: self.selected_profile_is_default,
            name_focus: self.profile_inputs.name.focus_handle(cx),
            shell_focus: self.profile_inputs.shell.focus_handle(cx),
        }
    }

    /// The synchronization button can be used for end-to-end clicks only when it is enabled, the local storage is available for writing, and there are no pending synchronization/key-related operations.
    pub(crate) fn settings_acceptance_sync_ready(&self) -> bool {
        self.sync_status
            .as_ref()
            .is_some_and(|status| status.configured && status.enabled && status.writable)
            && !self.settings_acceptance_sync_busy()
    }

    /// The processes of refreshing the state after synchronization, as well as key reading/writing operations, also fall within the busy period. This helps prevent the button from being disabled due to miscommunication during acceptance procedures.
    pub(crate) fn settings_acceptance_sync_busy(&self) -> bool {
        self.sync_loading
            || self.connectivity.sync_running
            || self.connectivity.key_loading
            || self.connectivity.key_saving
    }

    /// The synchronization receipt for publicly produced use cases is used for acceptance purposes. The text display is not considered as evidence of remote submission.
    pub(crate) fn settings_acceptance_sync_result(
        &self,
    ) -> Option<kerminal_application::configuration_sync::SyncRunReport> {
        self.connectivity.sync_run_result.clone()
    }

    /// The results of failed queries are displayed separately from those resulting from failures during various business stages. This makes it easier to determine the overall waiting time from start to finish.
    pub(crate) fn settings_acceptance_sync_error(&self) -> Option<String> {
        self.sync_error.clone()
    }

    /// The cut-off area comes from the production of scroll handles, to avoid misinterpreting partially intersecting fields as clickable during acceptance.
    pub(crate) fn settings_acceptance_content_bounds(&self) -> gpui_kit::Bounds<gpui_kit::Pixels> {
        self.content_scroll.bounds()
    }

    /// Wait until the real-time protocol query is completed before taking screenshots, to avoid confusing asynchronously loaded frames as the final registered state.
    pub(crate) fn settings_acceptance_protocol_settled(&self) -> bool {
        !self.external_protocol_loading
            && (self.external_protocol_status.is_some() || self.external_protocol_error.is_some())
    }

    /// Exposes the rendered section identity so acceptance can verify navigation after a real click.
    pub(crate) fn settings_acceptance_page_id(&self) -> &'static str {
        match self.section {
            PreferencesSection::Appearance => "appearance",
            PreferencesSection::Toolbar => "toolbar",
            PreferencesSection::Terminal => "terminal",
            PreferencesSection::KeywordHighlights => "keywords",
            PreferencesSection::CommandSuggestions => "suggestions",
            PreferencesSection::Sftp => "sftp",
            PreferencesSection::ExternalLaunch => "external-launch",
            PreferencesSection::Mcp => "mcp",
            PreferencesSection::ConfigurationSync => "sync",
            PreferencesSection::Desktop => "desktop",
            PreferencesSection::Shortcuts => "shortcuts",
            PreferencesSection::About => "about",
            PreferencesSection::Profiles => "profiles",
            PreferencesSection::Extensions => "extensions",
            PreferencesSection::Integrations => "integrations",
        }
    }

    /// Requires the typed draft to be idle before a persisted-value readback can be trusted.
    pub(crate) fn settings_acceptance_draft_ready(&self) -> bool {
        !self.loading_settings
            && self
                .settings
                .as_ref()
                .is_some_and(|draft| draft.status() == DraftStatus::Ready)
    }

    /// The timeout diagnosis only returns errors related to transaction stages and publicly available settings. It does not output draft fields or credentials, thereby avoiding the risk of mistaking the synchronization status for the saved results.
    /// @author kongweiguang
    pub(crate) fn settings_acceptance_draft_diagnostic(&self) -> String {
        format!(
            "status={:?}, error={:?}",
            self.settings.as_ref().map(|draft| draft.status()),
            self.settings_error,
        )
    }

    /// Keeps initial or explicit settings reload work distinct from an in-flight autosave.
    pub(crate) fn settings_acceptance_loading(&self) -> bool {
        self.loading_settings || self.settings.is_none()
    }

    /// Reports whether the current typed settings differ from their last confirmed revision.
    pub(crate) fn settings_acceptance_draft_dirty(&self) -> bool {
        self.settings.as_ref().is_some_and(|draft| draft.is_dirty())
    }

    /// Returns the draft theme mode for save and readback assertions without mutating the panel.
    pub(crate) fn settings_acceptance_draft_theme(&self) -> Option<&'static str> {
        self.settings
            .as_ref()
            .map(|draft| theme_mode_id(draft.value().theme_mode))
    }

    /// Read-back the draft palette identifier to enable native acceptance to distinguish between preview and actual persistent read-back.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_acceptance_draft_app_color_scheme(&self) -> Option<&'static str> {
        self.settings
            .as_ref()
            .map(|draft| draft.value().app_color_scheme.as_str())
    }

    /// Returns the draft density for save and readback assertions without mutating the panel.
    pub(crate) fn settings_acceptance_draft_density(&self) -> Option<&'static str> {
        self.settings
            .as_ref()
            .map(|draft| density_id(draft.value().interface_density))
    }

    /// Reads the language before and after Escape so dismissal cannot accidentally confirm a selection.
    pub(crate) fn settings_acceptance_draft_language(&self) -> Option<&'static str> {
        self.settings
            .as_ref()
            .map(|draft| interface_language_id(draft.value().interface_language))
    }

    /// Compares the Select's committed value separately from the Settings draft value.
    pub(crate) fn settings_acceptance_selected_language(&self, cx: &App) -> Option<&'static str> {
        self.interface_language_select
            .read(cx)
            .selected_value()
            .copied()
            .map(interface_language_id)
    }

    /// Returns the real Select trigger focus handle used by its Escape dismissal path.
    pub(crate) fn settings_acceptance_language_focus(&self, cx: &App) -> FocusHandle {
        self.interface_language_select.read(cx).focus_handle(cx)
    }

    /// Only the expanded state where the components still exist will be projected. The acceptance criteria are met, and the operations performed on the actual controls are consistent with those in the inventory list.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_acceptance_disclosures(&self) -> [bool; 4] {
        [
            self.sftp_advanced_open,
            self.connectivity.external_compatibility_expanded,
            self.connectivity.mcp_connection_expanded,
            self.desktop_about.advanced_expanded,
        ]
    }

    /// Reports the typed rule count so acceptance can distinguish an added rule from a rendered button.
    pub(crate) fn settings_acceptance_draft_keyword_rule_count(&self) -> Option<usize> {
        self.settings
            .as_ref()
            .map(|draft| draft.value().terminal.keyword_highlights.rules.len())
    }

    /// Exposes only the active keyword editor session so acceptance can prove local-draft cancellation.
    pub(crate) fn settings_acceptance_keyword_editor(
        &self,
    ) -> Option<KeywordEditorAcceptanceState> {
        let session = self.keyword_editor.session.as_ref()?;
        Some(KeywordEditorAcceptanceState {
            is_new: session.is_new,
            rule_id: session.draft.id.clone(),
            pattern: session.draft.pattern.clone(),
            note: session.draft.note.clone(),
            save_pending: self.keyword_editor.save_pending.is_some(),
        })
    }

    /// Focus on read-only projection recording and previewing processes. Ensure that native acceptance checks are based on actual events, rather than relying solely on manually adjusted settings.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_acceptance_shortcut_capture(
        &self,
    ) -> Option<ShortcutCaptureAcceptanceState> {
        let capture = self.shortcut_capture.as_ref()?;
        Some(ShortcutCaptureAcceptanceState {
            action: capture.action.clone(),
            strokes: capture.strokes.clone(),
            recording: capture.recording,
            focus: capture.focus.clone(),
            error: capture.error.clone(),
        })
    }
}

/// A bounded projection of unsaved editor fields used only by hidden-window acceptance.
pub(crate) struct KeywordEditorAcceptanceState {
    pub(crate) is_new: bool,
    pub(crate) rule_id: String,
    pub(crate) pattern: String,
    pub(crate) note: String,
    pub(crate) save_pending: bool,
}

/// Keeps persisted display names aligned with the product's stable preference enums.
fn theme_mode_id(mode: super::ThemeMode) -> &'static str {
    match mode {
        super::ThemeMode::System => "system",
        super::ThemeMode::Light => "light",
        super::ThemeMode::Dark => "dark",
    }
}

/// Keeps persisted density names aligned with the product's stable preference enums.
fn density_id(density: super::InterfaceDensity) -> &'static str {
    match density {
        super::InterfaceDensity::Compact => "compact",
        super::InterfaceDensity::Comfortable => "comfortable",
        super::InterfaceDensity::Spacious => "spacious",
    }
}

/// Keeps language verification independent of localized labels and the user's system locale.
fn interface_language_id(language: super::InterfaceLanguage) -> &'static str {
    match language {
        super::InterfaceLanguage::System => "system",
        super::InterfaceLanguage::ZhCn => "zh-CN",
        super::InterfaceLanguage::EnUs => "en-US",
    }
}

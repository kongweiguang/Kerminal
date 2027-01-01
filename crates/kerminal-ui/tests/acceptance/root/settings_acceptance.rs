//! Root state queries used by the isolated native settings parity runner.
//!
//! @author kongweiguang

use gpui_kit::{Context, FocusHandle};

use super::RootView;

/// A minimal live-state snapshot; persistence is verified separately through PreferencesService.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsAcceptanceState {
    modal_open: bool,
    modal_generation: u64,
    settings_ready: bool,
    settings_loading: bool,
    draft_ready: bool,
    draft_dirty: bool,
    draft_diagnostic: String,
    page_id: &'static str,
    draft_theme_mode: Option<&'static str>,
    draft_app_color_scheme: Option<&'static str>,
    applied_app_color_scheme: Option<&'static str>,
    kit_theme_matches_app_color: bool,
    kit_theme_fingerprint: String,
    terminal_palette_update_generation: u64,
    terminal_palette: kerminal_terminal::snapshot::TerminalPalette,
    rendered_terminal_palette: Option<kerminal_terminal::snapshot::TerminalPalette>,
    terminal_color_scheme: kerminal_application::preferences::TerminalColorScheme,
    terminal_font_family: String,
    terminal_font_size: u16,
    terminal_line_height_milli: u16,
    ready_local_session_ids: Vec<String>,
    workspace_ready: bool,
    snippets_tool_open: bool,
    draft_density: Option<&'static str>,
    draft_interface_language: Option<&'static str>,
    selected_interface_language: Option<&'static str>,
    language_select_focus: FocusHandle,
    draft_keyword_rule_count: Option<usize>,
    expanded_disclosures: [bool; 4],
    modal_return_focus: Option<FocusHandle>,
    keyword_editor_open: bool,
    keyword_editor_is_new: bool,
    keyword_editor_rule_id: Option<String>,
    keyword_editor_pattern: Option<String>,
    keyword_editor_note: Option<String>,
    keyword_save_pending: bool,
    shortcut_capture:
        Option<crate::features::preferences::settings_acceptance::ShortcutCaptureAcceptanceState>,
    protocol_settled: bool,
    sync_ready: bool,
    sync_busy: bool,
    sync_result: Option<kerminal_application::configuration_sync::SyncRunReport>,
    sync_error: Option<String>,
    profile: crate::features::preferences::settings_acceptance::ProfileAcceptanceState,
}

impl SettingsAcceptanceState {
    /// Return to the Editor’s Profile interface, where the entity can wait for a real confirmation before proceeding with the isolated native acceptance process.
    ///
    /// @author kongweiguang
    pub fn profile_id(&self) -> Option<&str> {
        self.profile.id.as_deref()
    }

    /// The native acceptance process involves checking both the actual input data and the state of the saved results. This ensures that the page is presented correctly, and it doesn’t mean that the persistence process is complete yet.
    /// @author kongweiguang
    pub fn profile_name(&self) -> Option<&str> {
        self.profile.name.as_deref()
    }

    /// Expose the Shell fields to confirm that the input has been entered in the typed draft format.
    /// @author kongweiguang
    pub fn profile_shell(&self) -> Option<&str> {
        self.profile.shell.as_deref()
    }

    /// It cannot be claimed that the native acceptance is successful during the saving and read-back process, or when the draft has not yet been persisted to disk.
    /// @author kongweiguang
    pub fn profile_ready(&self) -> bool {
        !self.profile.pending && !self.profile.dirty
    }

    /// The draft can contain unsaved inputs; native input is only attempted when there is no other activity occurring during data reading.
    /// @author kongweiguang
    pub fn profile_input_ready(&self) -> bool {
        !self.profile.pending && self.profile.id.is_some()
    }

    /// Return the actual focus handle entered during production, as verification cannot rely on coordinate matching to determine whether it has been focused.
    /// @author kongweiguang
    pub fn profile_name_focus(&self) -> &FocusHandle {
        &self.profile.name_focus
    }

    /// Both the Shell and the name fields have focus, ensuring that no text is entered into the previous field during validation.
    /// @author kongweiguang
    pub fn profile_shell_focus(&self) -> &FocusHandle {
        &self.profile.shell_focus
    }

    /// The default assumption is that the markers come from the read-back of the list, rather than from button clicks.
    /// @author kongweiguang
    pub fn profile_is_default(&self) -> bool {
        self.profile.is_default
    }

    /// The real button will be sent only when both the warehouse and synchronization/key status are stable.
    pub fn sync_ready(&self) -> bool {
        self.sync_ready
    }

    /// It includes background status updates to prevent any remaining acknowledgments from ongoing processes being considered as part of the current final state.
    pub fn sync_busy(&self) -> bool {
        self.sync_busy
    }

    /// Provide the complete stage results for the actual order of assertion commit/pull/push during acceptance.
    pub fn sync_result(&self) -> Option<&kerminal_application::configuration_sync::SyncRunReport> {
        self.sync_result.as_ref()
    }

    /// Keep separate records of read/startup errors to avoid the situation where timeout issues mask the real causes.
    pub fn sync_error(&self) -> Option<&str> {
        self.sync_error.as_deref()
    }

    /// It is necessary to distinguish between the final state of protocol queries and the frames that are being loaded. If the read operation fails, the actual error should still be displayed on the production page.
    pub fn protocol_settled(&self) -> bool {
        self.protocol_settled
    }

    /// Returns whether the real Root preferences modal is currently mounted.
    pub fn modal_open(&self) -> bool {
        self.modal_open
    }

    /// Returns the generation used by Root's focus and delayed-close guards.
    pub fn modal_generation(&self) -> u64 {
        self.modal_generation
    }

    /// Returns whether both Root and the PreferencesPanel have completed their initial settings read.
    pub fn settings_ready(&self) -> bool {
        self.settings_ready
    }

    /// Returns whether the panel still has an initial settings read in flight.
    pub fn settings_loading(&self) -> bool {
        self.settings_loading
    }

    /// Distinguishes a stable editable baseline from a pending or uncertain write.
    pub fn draft_ready(&self) -> bool {
        self.draft_ready
    }

    /// Returns whether the typed settings draft differs from its confirmed revision.
    pub fn draft_dirty(&self) -> bool {
        self.draft_dirty
    }

    /// The “Individual Exposure” setting allows for transaction diagnosis, enabling differentiation between failed operations, unknown results, and unfinished saves. The original waiting conditions remain unchanged.
    /// @author kongweiguang
    pub fn draft_diagnostic(&self) -> &str {
        &self.draft_diagnostic
    }

    /// Returns the selected production PreferencesSection as its stable acceptance ID.
    pub fn page_id(&self) -> &'static str {
        self.page_id
    }

    /// Returns the panel's current typed theme selection.
    pub fn draft_theme_mode(&self) -> Option<&'static str> {
        self.draft_theme_mode
    }

    /// Read the draft state and the Root state separately, to avoid falsely reporting that a page has been applied when it hasn’t.
    ///
    /// @author kongweiguang
    pub fn draft_app_color_scheme(&self) -> Option<&'static str> {
        self.draft_app_color_scheme
    }

    /// The color identification used by the Root consumer is provided by the snapshot settings, ensuring that the variable entry points of the production environment are not exposed.
    ///
    /// @author kongweiguang
    pub fn applied_app_color_scheme(&self) -> Option<&'static str> {
        self.applied_app_color_scheme
    }

    /// Checked that the global background color, text color, and main operation color of the kit are all properly applied to the selected scheme. This ensures that only the final version is verified, rather than just the draft status.
    ///
    /// @author kongweiguang
    pub fn kit_theme_matches_app_color(&self) -> bool {
        self.kit_theme_matches_app_color
    }

    /// Exports a small set of solid colors for acceptance differentiation without leaking UI implementation colors into product APIs.
    ///
    /// @author kongweiguang
    pub fn kit_theme_fingerprint(&self) -> &str {
        &self.kit_theme_fingerprint
    }

    /// The generation used for updating the terminal color palette ensures that changing the application’s color scheme does not trigger an update of the redirection engine.
    ///
    /// @author kongweiguang
    pub fn terminal_palette_update_generation(&self) -> u64 {
        self.terminal_palette_update_generation
    }

    /// When comparing ANSI, foreground, background, and cursor values using the same full color palette, it’s important to note that only the actual values are compared, not just the names of the settings.
    ///
    /// @author kongweiguang
    pub fn terminal_palette(&self) -> &kerminal_terminal::snapshot::TerminalPalette {
        &self.terminal_palette
    }

    /// Read the color palette of the rendered snapshot from the active session. Verify that the engine performs a read-back, rather than only verifying the expected projection.
    ///
    /// @author kongweiguang
    pub fn rendered_terminal_palette(
        &self,
    ) -> Option<&kerminal_terminal::snapshot::TerminalPalette> {
        self.rendered_terminal_palette.as_ref()
    }

    /// The identity of the themes that have been applied by the Root is exposed. It is necessary to verify the persistence and terminal snapshots separately.
    ///
    /// @author kongweiguang
    pub fn terminal_color_scheme(&self) -> kerminal_application::preferences::TerminalColorScheme {
        self.terminal_color_scheme
    }

    /// Read the actual font family used by the terminal, rather than simply displaying the options from the dropdown menu on the settings page.
    ///
    /// @author kongweiguang
    pub fn terminal_font_family(&self) -> &str {
        &self.terminal_font_family
    }

    /// Return the actual terminal font size for cross-verification between numerical controls and rendered projections.
    ///
    /// @author kongweiguang
    pub fn terminal_font_size(&self) -> u16 {
        self.terminal_font_size
    }

    /// The ratio is expressed in thousands of parts per thousand, ensuring that the comparison during initial acceptance is accurate without relying on floating-point precision.
    ///
    /// @author kongweiguang
    pub fn terminal_line_height_milli(&self) -> u16 {
        self.terminal_line_height_milli
    }

    /// Use the existing Ready local session authentication topic to switch without re-creating or replacing the terminal.
    ///
    /// @author kongweiguang
    pub fn ready_local_session_ids(&self) -> &[String] {
        &self.ready_local_session_ids
    }

    /// Wait for the workspace controller to be ready before clicking to create the real entrance. This helps prevent misjudging the asynchronous startup as a color-related issue.
    ///
    /// @author kongweiguang
    pub fn workspace_ready(&self) -> bool {
        self.workspace_ready
    }

    /// Verify that the real right rail tools are still displayed in the current workspace. Avoid using screenshots that only show the toolbar as evidence for the panel.
    ///
    /// @author kongweiguang
    pub fn snippets_tool_open(&self) -> bool {
        self.snippets_tool_open
    }

    /// Returns the panel's current typed interface density.
    pub fn draft_density(&self) -> Option<&'static str> {
        self.draft_density
    }

    /// Returns the stable language enum stored in the typed settings draft.
    pub fn draft_interface_language(&self) -> Option<&'static str> {
        self.draft_interface_language
    }

    /// Returns the Select's committed enum independently of its backing draft.
    pub fn selected_interface_language(&self) -> Option<&'static str> {
        self.selected_interface_language
    }

    /// Returns the current language Select trigger for verifying its Escape focus restoration.
    pub fn language_select_focus(&self) -> &FocusHandle {
        &self.language_select_focus
    }

    /// Return to the actual deployment status in the following order: SFTP, External Startup, MCP, Notifications.
    ///
    /// @author kongweiguang
    pub fn expanded_disclosures(&self) -> [bool; 4] {
        self.expanded_disclosures
    }

    /// Returns the focus target Root captured when opening the settings modal.
    pub fn modal_return_focus(&self) -> Option<&FocusHandle> {
        self.modal_return_focus.as_ref()
    }

    /// Returns the typed keyword-rule count currently shown by the panel.
    pub fn draft_keyword_rule_count(&self) -> Option<usize> {
        self.draft_keyword_rule_count
    }

    /// Reports whether the inline rule editor owns an active local session.
    pub fn keyword_editor_open(&self) -> bool {
        self.keyword_editor_open
    }

    /// Distinguishes a new local rule draft from an edit of a persisted rule.
    pub fn keyword_editor_is_new(&self) -> bool {
        self.keyword_editor_is_new
    }

    /// Returns the stable rule ID of the active editor session.
    pub fn keyword_editor_rule_id(&self) -> Option<&str> {
        self.keyword_editor_rule_id.as_deref()
    }

    /// Returns the current local pattern draft without claiming it has been saved.
    pub fn keyword_editor_pattern(&self) -> Option<&str> {
        self.keyword_editor_pattern.as_deref()
    }

    /// Returns the current local note draft without claiming it has been saved.
    pub fn keyword_editor_note(&self) -> Option<&str> {
        self.keyword_editor_note.as_deref()
    }

    /// Indicates an application settings write that must finish before cancellation is allowed.
    pub fn keyword_save_pending(&self) -> bool {
        self.keyword_save_pending
    }

    /// Accept sessions based on the identity of each action. Do not consider interface strings as binding states.
    ///
    /// @author kongweiguang
    pub fn shortcut_capture_action(&self) -> Option<&str> {
        self.shortcut_capture
            .as_ref()
            .map(|capture| capture.action.as_str())
    }

    /// Returns the actual combination of keys that was pressed by the recorder, to ensure that these keys did not end up being used for underlying terminal operations or window actions.
    ///
    /// @author kongweiguang
    pub fn shortcut_capture_strokes(&self) -> Option<&[String]> {
        self.shortcut_capture
            .as_ref()
            .map(|capture| capture.strokes.as_slice())
    }

    /// Differentiate between waiting for a button press and waiting for confirmation. This helps prevent sending input to controls whose focus has not been properly transferred yet.
    ///
    /// @author kongweiguang
    pub fn shortcut_capture_recording(&self) -> bool {
        self.shortcut_capture
            .as_ref()
            .is_some_and(|capture| capture.recording)
    }

    /// Wait for the interceptor to become available based on the actual focus of the target. As can be seen from the screenshot, the target has not been switched yet, even though the keyboard input indicates that the target has changed.
    ///
    /// @author kongweiguang
    pub fn shortcut_capture_focus(&self) -> Option<&FocusHandle> {
        self.shortcut_capture.as_ref().map(|capture| &capture.focus)
    }

    /// Provide visible errors for recording verification, to avoid conflicts being masked by timeout delays or retaining key reasons.
    ///
    /// @author kongweiguang
    pub fn shortcut_capture_error(&self) -> Option<&str> {
        self.shortcut_capture
            .as_ref()
            .and_then(|capture| capture.error.as_deref())
    }
}

impl RootView {
    /// Only the focus identity is exported for comparing window focuses. The modal state of the Root object and its focus lifecycle remain unchanged.
    ///
    /// @author kongweiguang
    pub fn settings_acceptance_focus_identities(&self) -> [gpui_kit::ElementId; 3] {
        [
            gpui_kit::ElementId::from(&self.focus_handle),
            gpui_kit::ElementId::from(&self.compact_drawer_focus_handle),
            gpui_kit::ElementId::from(&self.connections_modal_focus_handle),
        ]
    }

    /// Use the cutout areas defined in the actual host form to arrange the native scroll bars, thereby avoiding the confusion of controls that are not visible on the screen being mistaken for clickable elements.
    ///
    /// @author kongweiguang
    pub fn settings_acceptance_local_editor_bounds(
        &self,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
        self.connections_panel
            .as_ref()
            .and_then(|panel| panel.read(cx).settings_acceptance_local_editor_bounds())
    }

    /// The default template name is used only to ensure that the sidebar menu has been updated with the latest configuration changes.
    ///
    /// @author kongweiguang
    pub fn settings_acceptance_default_profile_name(&self, cx: &Context<Self>) -> Option<String> {
        self.host_navigation
            .as_ref()
            .and_then(|navigation| navigation.read(cx).display_default_profile_name())
            .map(|name| name.to_string())
    }

    /// The name of the sidebar comes from the loaded host directory. The template itself should not be misidentified as an host due to having the same name.
    ///
    /// @author kongweiguang
    pub fn settings_acceptance_local_host_name(
        &self,
        id: &str,
        cx: &Context<Self>,
    ) -> Option<String> {
        self.host_navigation
            .as_ref()
            .and_then(|navigation| navigation.read(cx).display_profile_name_for(id))
            .map(|name| name.to_string())
    }

    /// It only displays the actual cut-out area of the current text. During acceptance, the actual scroll wheel is still used, and no information about the scrolling position is displayed.
    pub fn settings_acceptance_content_bounds(
        &self,
        cx: &Context<Self>,
    ) -> gpui_kit::Bounds<gpui_kit::Pixels> {
        self.preferences_panel
            .read(cx)
            .settings_acceptance_content_bounds()
    }

    /// Read snapshots from the production Root and panel. Distinguish between draft, running states, and real terminals without changing the business state. Diagnostics only cover stage-related and public errors.
    ///
    /// @author kongweiguang
    pub fn settings_acceptance_state(&self, cx: &Context<Self>) -> SettingsAcceptanceState {
        let panel = self.preferences_panel.read(cx);
        let settings = self.settings_snapshot.as_ref();
        let draft_ready = panel.settings_acceptance_draft_ready();
        let keyword_editor = panel.settings_acceptance_keyword_editor();
        let rendered_terminal_palette = self
            .active_session_id()
            .as_ref()
            .and_then(|session_id| self.terminal_view_bindings.get(session_id))
            .and_then(|binding| self.terminal_snapshot_for_binding(binding))
            .map(|snapshot| snapshot.palette);
        let kit = cx.global::<gpui_kit::component::Theme>();
        let kit_theme_fingerprint = format!(
            "{:?}|{:?}|{:?}",
            kit.colors.background, kit.colors.foreground, kit.colors.primary
        );
        let kit_theme_matches_app_color = settings.is_some_and(|settings| {
            let expected = crate::theme::ThemeTokens::for_scheme(
                self.window_appearance,
                self.theme_mode,
                settings.app_color_scheme,
            );
            kit.colors.background == expected.background
                && kit.colors.foreground == expected.foreground
                && kit.colors.primary == expected.primary
        });
        SettingsAcceptanceState {
            modal_open: self.preferences_tab_is_selected(),
            protocol_settled: panel.settings_acceptance_protocol_settled(),
            sync_ready: panel.settings_acceptance_sync_ready(),
            sync_busy: panel.settings_acceptance_sync_busy(),
            sync_result: panel.settings_acceptance_sync_result(),
            sync_error: panel.settings_acceptance_sync_error(),
            profile: panel.settings_acceptance_profile_state(cx),
            modal_generation: self.preferences_tab_generation,
            settings_ready: settings.is_some() && draft_ready,
            settings_loading: panel.settings_acceptance_loading(),
            draft_ready,
            draft_dirty: panel.settings_acceptance_draft_dirty(),
            draft_diagnostic: panel.settings_acceptance_draft_diagnostic(),
            page_id: panel.settings_acceptance_page_id(),
            draft_theme_mode: panel.settings_acceptance_draft_theme(),
            draft_app_color_scheme: panel.settings_acceptance_draft_app_color_scheme(),
            applied_app_color_scheme: settings.map(|settings| settings.app_color_scheme.as_str()),
            kit_theme_matches_app_color,
            kit_theme_fingerprint,
            terminal_palette_update_generation: self.palette_update_generation,
            terminal_palette: self.current_terminal_palette(),
            rendered_terminal_palette,
            terminal_color_scheme: self.terminal_color_scheme,
            terminal_font_family: self.terminal_metrics.font_family.to_string(),
            terminal_font_size: self.terminal_metrics.font_size.round() as u16,
            terminal_line_height_milli: ((self.terminal_metrics.line_height
                / self.terminal_metrics.font_size)
                * 1_000.)
                .round() as u16,
            ready_local_session_ids: self.workbench_acceptance_local_state().2,
            workspace_ready: !self.workspace_load_pending && self.workspace_controller.is_some(),
            snippets_tool_open: self.right_rail_acceptance_active_tool()
                == Some(kerminal_application::preferences::ToolRailToolId::Snippets),
            draft_density: panel.settings_acceptance_draft_density(),
            draft_interface_language: panel.settings_acceptance_draft_language(),
            selected_interface_language: panel.settings_acceptance_selected_language(cx),
            language_select_focus: panel.settings_acceptance_language_focus(cx),
            draft_keyword_rule_count: panel.settings_acceptance_draft_keyword_rule_count(),
            expanded_disclosures: panel.settings_acceptance_disclosures(),
            modal_return_focus: None,
            keyword_editor_open: keyword_editor.is_some(),
            keyword_editor_is_new: keyword_editor.as_ref().is_some_and(|editor| editor.is_new),
            keyword_editor_rule_id: keyword_editor.as_ref().map(|editor| editor.rule_id.clone()),
            keyword_editor_pattern: keyword_editor.as_ref().map(|editor| editor.pattern.clone()),
            keyword_editor_note: keyword_editor.as_ref().map(|editor| editor.note.clone()),
            keyword_save_pending: keyword_editor
                .as_ref()
                .is_some_and(|editor| editor.save_pending),
            shortcut_capture: panel.settings_acceptance_shortcut_capture(),
        }
    }
}

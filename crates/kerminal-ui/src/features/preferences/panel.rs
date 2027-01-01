//! Use-case coordination, draft state, and configuration recovery boundaries of the preferences panel.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Arc};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    SharedString, Subscription, Window,
    component::{
        input::{InputEvent, InputState, TextareaState},
        searchable_list::SearchableListItem,
        select::{SelectEvent, SelectState},
        slider::{SliderEvent, SliderState, SliderValue},
    },
};
use kerminal_application::{
    AppError, ApplicationTaskExecutor, PublicErrorCode,
    configuration_changes::ConfigurationChangeService,
    configuration_directory::ConfigurationDirectoryService,
    configuration_sync::{ConfigurationSyncService, SyncStatusSnapshot},
    connections::credentials::{VaultKeyAvailability, VaultKeyManagementService},
    connections::management::HostManagementService,
    platform::ExternalProtocolService,
    preferences::{
        AgentLauncherSettings, InterfaceLanguage, PreferencesService, ProfileDraft, ProfileService,
        SettingsSnapshot, TerminalColorScheme, ThemeImportFileLoader, ToolRailToolId,
        VersionedProfile, VersionedSettings, WorkbenchLayoutSettings,
    },
};
use kerminal_domain::preferences::{
    ConfigRevision, ConfigurationIssueKind, ConfigurationRecoveryState, TerminalProfile,
};
use tokio_util::sync::CancellationToken;

use super::{ConfigDraft, DraftSnapshot, ProfileIssue, SettingsIssue};

#[path = "panel/advanced.rs"]
mod advanced;
#[path = "panel/autosave.rs"]
mod autosave;
#[path = "panel/changes.rs"]
mod changes;
#[path = "panel/close.rs"]
mod close;
#[path = "panel/color_sampling.rs"]
mod color_sampling;
#[path = "panel/connectivity.rs"]
mod connectivity;
#[path = "panel/custom_agent.rs"]
mod custom_agent;
#[path = "panel/desktop_about.rs"]
mod desktop_about;
#[path = "panel/extensions.rs"]
mod extensions;
#[path = "panel/external_plugins.rs"]
mod external_plugins;
#[path = "panel/forms.rs"]
mod forms;
#[path = "panel/mcp.rs"]
mod mcp;
pub(in crate::features::preferences) use mcp::{
    McpAccessMode, McpConfigTarget, McpStdioClient, render_stdio_client_config,
};
#[path = "panel/profile_scan.rs"]
mod profile_scan;
#[path = "panel/profiles.rs"]
mod profiles;
#[path = "panel/protocol.rs"]
pub(super) mod protocol;
#[path = "panel/recovery.rs"]
mod recovery;
#[path = "panel/settings.rs"]
mod settings;
#[path = "panel/shortcut_capture.rs"]
mod shortcut_capture;
#[path = "panel/sync.rs"]
mod sync;
#[path = "panel/terminal.rs"]
pub(super) mod terminal;
#[path = "panel/vault.rs"]
mod vault;
#[path = "panel/workbench_layout.rs"]
mod workbench_layout;
use forms::{set_input, set_textarea};

/// Preference pages only emit the saved theme and a return intent to the root view; they never reconfigure the whole workbench directly.
#[derive(Clone, Debug, PartialEq)]
pub enum PreferencesEvent {
    /// Refresh the shared directory after confirming profile configuration changes, without touching existing terminal sessions.
    ProfilesChanged,
    /// Provide the complete runtime settings to the root view once the first read completes, covering subscription timing after async construction.
    SettingsLoaded(SettingsSnapshot),
    /// Project valid input into the workbench immediately; persistence confirmation is independent of the runtime preview.
    SettingsPreview(SettingsSnapshot),
    /// Only after application confirms the settings TOML was CAS-saved does it send the full snapshot for the root view to apply incrementally.
    SettingsSaved(SettingsSnapshot),
    /// Dedicated confirmation for the custom Agent manager; only sent when CAS succeeded or nothing changed and the settings snapshot is verified.
    AgentLauncherSaved(AgentLauncherSettings),
    /// Manager save failure keeps the stable machine code; Root handles conflict, outcome-unknown, and other recovery paths.
    AgentLauncherSaveFailed {
        code: PublicErrorCode,
        message: String,
    },
    /// The manager only reads back the latest Agent launcher config touched by its own submission, never replacing other preference drafts.
    AgentLauncherReadBack {
        settings: AgentLauncherSettings,
        retry_allowed: bool,
    },
    /// Failed to read current configuration in the manager; this must not enable retrying the last unknown write.
    AgentLauncherReadBackFailed { message: String },
    /// Only confirm the persisted layout of this request; Root must not use stale receipts to roll back newer runtime layouts.
    WorkbenchLayoutPersisted {
        request_id: u64,
        layout: WorkbenchLayoutSettings,
    },
    /// Layout write failure keeps the last intent; unknown or conflict outcomes must be verified first and never auto-replayed.
    WorkbenchLayoutSaveFailed {
        request_id: u64,
        code: PublicErrorCode,
        message: String,
    },
    /// After the user finishes the dirty-close choice, request Root to restore the workspace page that was open before settings.
    CloseRequested,
    /// When jumping to settings from the host editing form, the user clicks the top context bar to request returning to the host form.
    ReturnToHostEditorRequested,
    /// The extensions page requests a restart; the settings dialog stays open while Root handles session confirmation and exit finishing.
    ExtensionsRestartRequested,
    /// Update Root's focus trap when confirmation overlays show or hide, avoiding parent and child traps being registered at once.
    LeaveConfirmationChanged,
    /// Unsaved drafts require exit confirmation; Root keeps the settings window visible and preserves the current exit intent.
    QuitConfirmationRequested,
    /// After the user confirms discarding preference drafts, the root view continues checking other editors and serializes exit.
    QuitConfirmed,
    /// When the user cancels preference draft exit confirmation, RootView keeps the current application state.
    QuitCancelled,
    /// Defer exit while background transactions or unknown receipts exist; the root view clears this intent but keeps the update request.
    QuitDeferred { message: String },
}

/// Success feedback keeps business semantics so the footer renders it in the current language instead of caching a stale-language string.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsSuccessStatus {
    Saved,
    Reloaded,
}

impl SettingsSuccessStatus {
    /// Generate feedback on the fly in the current language; save status uses main's short label and never keeps old strings after switching languages.
    ///
    /// @author kongweiguang
    pub(super) fn message(self, language: crate::locale::UiLanguage) -> &'static str {
        match (self, language) {
            (Self::Saved, crate::locale::UiLanguage::ZhCn) => "设置已保存",
            (Self::Saved, crate::locale::UiLanguage::EnUs) => "Settings saved",
            (Self::Reloaded, crate::locale::UiLanguage::ZhCn) => "设置已重新载入。",
            (Self::Reloaded, crate::locale::UiLanguage::EnUs) => "Settings reloaded.",
        }
    }
}

/// Config-root request status distinguishes not-yet-returned from merely accepted by the OS, avoiding claiming the file manager is already shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RecoveryDirectoryStatus {
    Requesting,
    Accepted,
    Failed(String),
}

/// The language dropdown keeps a stable internal enum, with display labels generated dynamically from the current global language.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct InterfaceLanguageOption {
    value: InterfaceLanguage,
}

impl SearchableListItem for InterfaceLanguageOption {
    type Value = InterfaceLanguage;

    /// Search labels follow the application's current language, while persisted values use stable enums instead of translated copy.
    ///
    /// @author kongweiguang
    fn title(&self) -> SharedString {
        match self.value {
            InterfaceLanguage::System => crate::locale::text("跟随系统", "System"),
            InterfaceLanguage::ZhCn => crate::locale::text("简体中文", "Simplified Chinese"),
            InterfaceLanguage::EnUs => crate::locale::text("英语", "English"),
        }
    }

    /// Dropdown confirmation only returns the config enum, avoiding writing localized labels back into the settings file.
    ///
    /// @author kongweiguang
    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Construct the three UI languages in a fixed order so dropdown display, search, and saving use the same enum set.
///
/// @author kongweiguang
fn interface_language_options() -> Vec<InterfaceLanguageOption> {
    [
        InterfaceLanguage::System,
        InterfaceLanguage::ZhCn,
        InterfaceLanguage::EnUs,
    ]
    .into_iter()
    .map(|value| InterfaceLanguageOption { value })
    .collect()
}

/// The current OS selects the corresponding platform shortcut-conflict validation rule, while the editing page can still configure all platforms.
///
/// @author kongweiguang
pub(super) fn keyboard_platform() -> super::KeyboardPlatform {
    #[cfg(target_os = "macos")]
    {
        super::KeyboardPlatform::Mac
    }
    #[cfg(target_os = "windows")]
    {
        super::KeyboardPlatform::Windows
    }
    #[cfg(target_os = "linux")]
    {
        super::KeyboardPlatform::Linux
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        super::KeyboardPlatform::Windows
    }
}

/// Map stable error categories to bilingual safe hints; Chinese keeps application redacted context while English does not leak the original text.
pub(super) fn localized_error(error: &AppError) -> String {
    let english = match error.public_code() {
        PublicErrorCode::Invalid => "The input is invalid. Review the field guidance.",
        PublicErrorCode::NotFound => "The item no longer exists. Reload and try again.",
        PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
            "This operation is not supported in the current context."
        }
        PublicErrorCode::Conflict => {
            "The configuration changed externally. Reload it before continuing."
        }
        PublicErrorCode::Cancelled => "The operation was cancelled.",
        PublicErrorCode::Infrastructure => {
            "A storage or system operation failed. Check availability and try again."
        }
        PublicErrorCode::OutcomeUnknown => {
            "The result is unknown. Read the affected state back before retrying."
        }
        PublicErrorCode::AuthenticationFailed => "Authentication failed.",
        PublicErrorCode::Timeout => "The operation timed out.",
        PublicErrorCode::RemoteExit => "The remote command exited.",
        PublicErrorCode::ConfigurationCorrupt => {
            "The configuration is damaged and requires recovery."
        }
    };
    crate::locale::text(error.public_message(), english).to_string()
}

/// Navigation area of the preferences page; each action invokes a configuration or credential application use case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreferencesSection {
    Appearance,
    Toolbar,
    Terminal,
    KeywordHighlights,
    CommandSuggestions,
    Sftp,
    ExternalLaunch,
    Mcp,
    Desktop,
    About,
    Shortcuts,
    Profiles,
    Extensions,
    Integrations,
    ConfigurationSync,
}

/// Domain field mapping of settings text inputs; parse failures keep the UI draft text and block saving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsTextField {
    FontFamily,
    FontFallbacks,
    MinimumContrast,
    BackgroundCommandNotifySeconds,
    FontSize,
    LineHeight,
    Scrollback,
    BackgroundPath,
    BackgroundOpacity,
    WindowOpacity,
    SftpGlobalTransfers,
    SftpHostTransfers,
    SftpPipelineDepth,
    SftpPacketBytes,
    SftpIdleTimeout,
    NotificationMinDuration,
    NotificationThrottle,
}

/// Profile form input fields; args/env are edited line by line and parsed before entering application use cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProfileTextField {
    Name,
    Shell,
    WorkingDirectory,
    Arguments,
    Environment,
}

/// Draft fields of custom launchers are validated separately before persistence, never mixed into persisted Agent definitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AgentLauncherTextField {
    Name,
    Command,
}

/// Platform shortcut fields distinguish Windows, Linux, and macOS, preserving Option's absent/explicit-empty semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ShortcutBindingField {
    Windows,
    Linux,
    Mac,
}

/// Platform binding write intent; only Linux allows clearing overrides and falling back to Windows fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::features::preferences) enum ShortcutBindingUpdate {
    /// Write an explicit key combination for this platform.
    Set(String),
    /// Linux only: remove the dedicated override and follow fallback semantics again.
    Inherit,
}

impl ShortcutBindingField {
    /// Restore the persisted field by platform from the settings page, avoiding callers guessing by string or position.
    ///
    /// @author kongweiguang
    pub(super) const fn from_editor_platform(platform: super::KeyboardPlatform) -> Self {
        match platform {
            super::KeyboardPlatform::Windows => Self::Windows,
            super::KeyboardPlatform::Linux => Self::Linux,
            super::KeyboardPlatform::Mac => Self::Mac,
        }
    }

    /// Settings page options and persisted fields share the same enum identity, avoiding separate mappings for rendering and writing.
    ///
    /// @author kongweiguang
    pub(super) const fn editor_platform(self) -> super::KeyboardPlatform {
        match self {
            Self::Windows => super::KeyboardPlatform::Windows,
            Self::Linux => super::KeyboardPlatform::Linux,
            Self::Mac => super::KeyboardPlatform::Mac,
        }
    }

    /// Recording, restoring defaults, and conflict checks must hit the same platform snapshot, avoiding cross-platform misjudgment.
    ///
    /// @author kongweiguang
    pub(super) const fn platform(self) -> crate::keybindings::KeybindingPlatform {
        match self {
            Self::Windows => crate::keybindings::KeybindingPlatform::Windows,
            Self::Linux => crate::keybindings::KeybindingPlatform::Linux,
            Self::Mac => crate::keybindings::KeybindingPlatform::Mac,
        }
    }

    /// Error keys use stable configuration field names, never changing with UI language or platform names.
    ///
    /// @author kongweiguang
    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Mac => "macos",
        }
    }
}

/// Fixed settings fields use GPUI Kit input state, keeping controls in sync after async reload/save.
pub(super) struct SettingsInputs {
    pub(super) font_family: Entity<InputState>,
    pub(super) font_fallbacks: Entity<InputState>,
    pub(super) minimum_contrast: Entity<InputState>,
    pub(super) background_command_notify_seconds: Entity<InputState>,
    pub(super) font_size: Entity<InputState>,
    pub(super) line_height: Entity<InputState>,
    pub(super) scrollback: Entity<InputState>,
    pub(super) background_path: Entity<InputState>,
    pub(super) background_opacity: Entity<InputState>,
    pub(super) window_opacity: Entity<InputState>,
    pub(super) sftp_global_transfers: Entity<InputState>,
    pub(super) sftp_host_transfers: Entity<InputState>,
    pub(super) sftp_pipeline_depth: Entity<InputState>,
    pub(super) sftp_packet_bytes: Entity<InputState>,
    pub(super) sftp_idle_timeout: Entity<InputState>,
    pub(super) notification_min_duration: Entity<InputState>,
    pub(super) notification_throttle: Entity<InputState>,
}

/// Profile form input state. Environment variables only edit plaintext config values and never contain or touch vault credentials.
pub(super) struct ProfileInputs {
    pub(super) name: Entity<InputState>,
    pub(super) shell: Entity<InputState>,
    pub(super) working_directory: Entity<InputState>,
    pub(super) arguments: Entity<TextareaState>,
    pub(super) environment: Entity<TextareaState>,
}

/// Agent Launcher's two temporary inputs do not enter the settings draft; they become savable definitions only after clicking Add.
pub(super) struct AgentLauncherInputs {
    pub(super) name: Entity<InputState>,
    pub(super) command: Entity<InputState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LeaveConfirmation {
    Close,
    ProfileSwitch,
    ProfileReload,
    ProfileDelete,
    Quit,
}

/// Delete confirmation freezes the target and revision shown to the user; watcher receipts must not transfer the same confirmation to another Profile.
pub(super) struct PendingProfileDelete {
    pub(super) id: String,
    pub(super) revision: ConfigRevision,
    pub(super) name: String,
}

/// Each confirmation kind owns its focus identity and restoration target, avoiding late callbacks overwriting later overlays.
pub(super) struct LeaveConfirmationFocus {
    pub(super) container: FocusHandle,
    pub(super) keep_editing: FocusHandle,
    pub(super) discard: FocusHandle,
    return_focus: Option<FocusHandle>,
    generation: u64,
}

impl LeaveConfirmationFocus {
    /// The focus handle stays stable across the panel lifetime, letting buttons receive focus immediately on the overlay's first paint.
    ///
    /// @author kongweiguang
    fn new(cx: &mut Context<PreferencesPanel>) -> Self {
        Self {
            container: cx.focus_handle(),
            keep_editing: cx.focus_handle().tab_stop(true),
            discard: cx.focus_handle().tab_stop(true),
            return_focus: None,
            generation: 0,
        }
    }
}

/// Settings and Profile page state only keeps typed snapshots and opaque revisions; file access is handled by application.
pub struct PreferencesPanel {
    pub(super) external_plugins: external_plugins::ExternalPreferencesState,
    /// The extensions center embeds directly into the settings content instead of holding an independent page in the central content host.
    pub(super) extensions: extensions::ExtensionsPreferencesState,
    screen_color_sampling: color_sampling::ScreenColorSamplingState,
    settings_autosave: autosave::SettingsAutosaveState,
    pub(super) keyword_editor: terminal::KeywordEditorState,
    theme_import_loader: Option<Arc<dyn ThemeImportFileLoader>>,
    pub(super) theme_import_loading: bool,
    pub(super) theme_import_generation: u64,
    pub(super) theme_import_error: Option<String>,
    pub(super) suggestion_selects: terminal::SuggestionSelects,
    pub(super) connectivity: connectivity::ConnectivityState,
    pub(super) mcp_settings: mcp::McpSettingsState,
    pub(super) desktop_about: desktop_about::DesktopAboutState,
    pub(super) shortcut_platform: super::KeyboardPlatform,
    pub(super) shortcut_capture: Option<shortcut_capture::ShortcutCapture>,
    pub(super) shortcut_capture_subscription: Option<Subscription>,
    pub(super) shortcut_field_errors: BTreeMap<String, String>,
    pub(super) inline_updates: Option<Entity<crate::features::updates::UpdatesPanel>>,
    pub(super) _inline_updates_subscription: Option<Subscription>,
    preferences: PreferencesService,
    profiles: ProfileService,
    pub(super) host_management: Option<HostManagementService>,
    pub(super) vault_keys: Option<VaultKeyManagementService>,
    pub(super) configuration_sync: Option<ConfigurationSyncService>,
    pub(super) configuration_changes: Option<ConfigurationChangeService>,
    pub(super) external_protocol: Option<ExternalProtocolService>,
    pub(super) external_protocol_status:
        Option<kerminal_application::platform::ExternalProtocolStatus>,
    pub(super) external_protocol_loading: bool,
    pub(super) external_protocol_error: Option<String>,
    pub(super) external_protocol_error_is_operation: bool,
    external_protocol_operation: Option<protocol::ExternalProtocolAction>,
    pub(super) external_protocol_requires_refresh: bool,
    pub(super) external_protocol_outcome_unknown: bool,
    external_protocol_last_result: Option<protocol::ExternalProtocolAction>,
    external_protocol_generation: u64,
    pub(super) mcp_runtime_available: bool,
    pub(super) configuration_directory: Option<ConfigurationDirectoryService>,
    pub(super) recovery_directory_status: Option<RecoveryDirectoryStatus>,
    configuration_change_cancellation: CancellationToken,
    executor: ApplicationTaskExecutor,
    pub(super) recovery: ConfigurationRecoveryState,
    pub(super) theme_mode: super::ThemeMode,
    pub(super) settings: Option<ConfigDraft<SettingsSnapshot, Option<ConfigRevision>>>,
    pub(super) profile_rows: Vec<VersionedProfile>,
    pub(super) profile_draft: Option<ConfigDraft<ProfileDraft, Option<ConfigRevision>>>,
    pub(super) selected_profile_id: Option<String>,
    pub(super) selected_profile_is_default: bool,
    pub(super) profile_operation_running: bool,
    pub(super) profile_scan: profile_scan::ProfileScanState,
    pub(super) profile_advanced_open: bool,
    pub(super) profile_default_outcome_unknown: bool,
    pub(super) profile_delete_outcome_unknown: bool,
    pub(super) profile_unknown_readback: Option<Option<VersionedProfile>>,
    pub(super) section: PreferencesSection,
    /// Display metadata of external plugin tools registered for the current window, letting the toolbar category dynamically show plugin names, descriptions, and icons.
    pub(super) registered_plugin_tools:
        Vec<(ToolRailToolId, crate::plugins::tools::ToolPresentation)>,
    /// Show a light top return bar when entering settings from the host editing form; hidden by default.
    pub(super) return_to_host_editor: bool,
    pub(super) navigation_search: Entity<InputState>,
    pub(super) navigation_search_query: String,
    pub(super) selected_navigation_target: Option<String>,
    pub(super) _navigation_search_subscription: Subscription,
    pub(super) interface_language_select: Entity<SelectState<Vec<InterfaceLanguageOption>>>,
    pub(super) background_opacity_slider: Entity<SliderState>,
    pub(super) window_opacity_slider: Entity<SliderState>,
    pub(super) _appearance_control_subscriptions: Vec<Subscription>,
    pub(super) content_scroll: gpui_kit::ScrollHandle,
    settings_window: AnyWindowHandle,
    pub(super) settings_panel_focus: FocusHandle,
    pub(super) settings_content_focus: gpui_kit::FocusHandle,
    pub(super) close_confirmation_focus: LeaveConfirmationFocus,
    pub(super) profile_switch_confirmation_focus: LeaveConfirmationFocus,
    pub(super) profile_reload_confirmation_focus: LeaveConfirmationFocus,
    pub(super) profile_delete_confirmation_focus: LeaveConfirmationFocus,
    pub(super) quit_confirmation_focus: LeaveConfirmationFocus,
    pub(super) confirm_host: crate::primitives::ConfirmHost,
    pub(super) sftp_advanced_open: bool,
    pub(super) vault_availability: Option<VaultKeyAvailability>,
    pub(super) vault_loading: bool,
    pub(super) vault_busy: bool,
    pub(super) vault_outcome_unknown: bool,
    pub(super) vault_status: Option<String>,
    pub(super) vault_error: Option<String>,
    pub(super) sync_status: Option<SyncStatusSnapshot>,
    pub(super) sync_loading: bool,
    pub(super) sync_error: Option<String>,
    pub(super) sync_outcome_unknown: bool,
    pub(super) sync_panel: sync::SyncPanelState,
    pub(super) settings_inputs: SettingsInputs,
    pub(super) profile_inputs: ProfileInputs,
    pub(super) agent_launcher_inputs: AgentLauncherInputs,
    pub(super) settings_input_errors: BTreeMap<&'static str, String>,
    pub(super) profile_input_errors: BTreeMap<&'static str, String>,
    pub(super) settings_issues: Vec<SettingsIssue>,
    pub(super) profile_issues: Vec<ProfileIssue>,
    pub(super) status: Option<String>,
    pub(super) status_is_error: bool,
    pub(super) settings_success_status: Option<SettingsSuccessStatus>,
    /// Dedicated receipt state of the manager's CAS transaction; failure read-back only projects Agent fields without resetting the shared settings draft.
    agent_launcher_manager: custom_agent::AgentLauncherManagerState,
    /// Bounded last-intent/in-flight association; does not duplicate ConfigDraft's save state machine.
    workbench_layout_requests: workbench_layout::WorkbenchLayoutRequests,
    pub(super) loading_settings: bool,
    /// Only project the busy state of the latest revision read; never replaces ConfigDraft or blocks watcher generation updates.
    pub(super) settings_readback_running: bool,
    pub(super) loading_profiles: bool,
    settings_load_generation: u64,
    profiles_load_generation: u64,
    profiles_watch_generation: u64,
    profiles_watch_in_flight: bool,
    profiles_watch_pending: bool,
    pub(super) settings_load_started: bool,
    pub(super) profiles_load_started: bool,
    pub(super) close_confirmation: bool,
    pub(super) quit_confirmation: bool,
    pub(super) profile_switch_confirmation: bool,
    pub(super) profile_reload_confirmation: bool,
    pub(super) profile_delete_confirmation: bool,
    pub(super) pending_profile_selection: Option<Option<String>>,
    pub(super) pending_profile_delete: Option<PendingProfileDelete>,
    pub(super) profile_list_error: Option<String>,
    pub(super) settings_error: Option<String>,
    /// The subscription object only keeps GPUI input listeners alive; its value does not need to be actively read.
    pub(super) _settings_subscriptions: Vec<Subscription>,
    pub(super) _profile_subscriptions: Vec<Subscription>,
    pub(super) _agent_launcher_subscriptions: Vec<Subscription>,
    pub(super) custom_agent_name: String,
    pub(super) custom_agent_command: String,
}

/// Assemble the preferences panel's long-lived dependencies in one place, avoiding constructor parameter order masking service optionality.
///
/// @author kongweiguang
pub(crate) struct PreferencesPanelServices {
    pub(crate) preferences: PreferencesService,
    pub(crate) profiles: ProfileService,
    pub(crate) vault_keys: Option<VaultKeyManagementService>,
    pub(crate) configuration_sync: Option<ConfigurationSyncService>,
    pub(crate) configuration_changes: Option<ConfigurationChangeService>,
    pub(crate) external_protocol: Option<ExternalProtocolService>,
    pub(crate) configuration_directory: Option<ConfigurationDirectoryService>,
    pub(crate) mcp_runtime_available: bool,
    pub(crate) mcp_runtime:
        Option<std::sync::Arc<dyn kerminal_application::mcp_runtime::McpRuntimeControl>>,
    pub(crate) executor: ApplicationTaskExecutor,
}

impl PreferencesPanel {
    /// Services injected by the composition root; input and confirmation focus are retained by the panel so redraws do not lose identity.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        services: PreferencesPanelServices,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let PreferencesPanelServices {
            preferences,
            profiles,
            vault_keys,
            configuration_sync,
            configuration_changes,
            external_protocol,
            configuration_directory,
            mcp_runtime_available,
            mcp_runtime,
            executor,
        } = services;
        let keyword_editor = terminal::KeywordEditorState::new(window, cx);
        let suggestion_selects = terminal::SuggestionSelects::new(window, cx);
        let mcp_settings = mcp::McpSettingsState::new(window, cx);
        let connectivity =
            connectivity::ConnectivityState::new(mcp_runtime, executor.clone(), window, cx);
        let (settings_inputs, settings_subscriptions) = Self::create_settings_inputs(window, cx);
        Self::configure_settings_number_inputs(&settings_inputs, window, cx);
        let (profile_inputs, profile_subscriptions) = Self::create_profile_inputs(window, cx);
        let (agent_launcher_inputs, agent_launcher_subscriptions) =
            Self::create_agent_launcher_inputs(window, cx);
        let interface_language_select =
            cx.new(|cx| SelectState::new(interface_language_options(), None, window, cx));
        let background_opacity_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(100.)
                .step(1.)
                .default_value(100.)
        });
        let window_opacity_slider = cx.new(|_| {
            SliderState::new()
                .min(35.)
                .max(100.)
                .step(1.)
                .default_value(100.)
        });
        let appearance_control_subscriptions = vec![
            cx.subscribe(
                &interface_language_select,
                |panel, _, event: &SelectEvent<Vec<InterfaceLanguageOption>>, cx| {
                    if let SelectEvent::Confirm(Some(language)) = event {
                        panel.edit_settings(|settings| settings.interface_language = *language, cx);
                    }
                },
            ),
            cx.subscribe(
                &background_opacity_slider,
                |panel, _, event: &SliderEvent, cx| {
                    if let SliderEvent::Change(SliderValue::Single(value)) = event {
                        let value = value.round().clamp(0., 100.) as u8;
                        panel.edit_settings(|settings| settings.background_opacity = value, cx);
                    }
                },
            ),
            cx.subscribe(
                &window_opacity_slider,
                |panel, _, event: &SliderEvent, cx| {
                    if let SliderEvent::Change(SliderValue::Single(value)) = event {
                        let value = value.round().clamp(35., 100.) as u8;
                        panel.edit_settings(|settings| settings.window_opacity = value, cx);
                    }
                },
            ),
        ];
        let navigation_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("搜索设置", "Search settings"))
        });
        let navigation_search_subscription = cx.subscribe(
            &navigation_search,
            |panel, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = input.read(cx).value().to_string();
                    if panel.navigation_search_query != query {
                        panel.update_navigation_search_query(query, cx);
                    }
                }
            },
        );
        let mut panel = Self {
            external_plugins: external_plugins::ExternalPreferencesState::default(),
            extensions: extensions::ExtensionsPreferencesState::default(),
            screen_color_sampling: color_sampling::ScreenColorSamplingState::default(),
            settings_autosave: autosave::SettingsAutosaveState::default(),
            keyword_editor,
            theme_import_loader: None,
            theme_import_loading: false,
            theme_import_generation: 0,
            theme_import_error: None,
            suggestion_selects,
            connectivity,
            desktop_about: desktop_about::DesktopAboutState::default(),
            shortcut_platform: keyboard_platform(),
            mcp_settings,
            shortcut_capture: None,
            shortcut_capture_subscription: None,
            shortcut_field_errors: BTreeMap::new(),
            inline_updates: None,
            _inline_updates_subscription: None,
            recovery: preferences.recovery_state(),
            preferences,
            profiles,
            host_management: None,
            vault_keys,
            configuration_sync,
            configuration_changes,
            external_protocol,
            external_protocol_status: None,
            external_protocol_loading: false,
            external_protocol_error: None,
            external_protocol_error_is_operation: false,
            external_protocol_operation: None,
            external_protocol_requires_refresh: false,
            external_protocol_outcome_unknown: false,
            external_protocol_last_result: None,
            external_protocol_generation: 0,
            mcp_runtime_available,
            configuration_directory,
            recovery_directory_status: None,
            configuration_change_cancellation: CancellationToken::new(),
            executor,
            settings: None,
            theme_mode: super::ThemeMode::System,
            profile_rows: Vec::new(),
            profile_draft: None,
            selected_profile_id: None,
            selected_profile_is_default: false,
            profile_operation_running: false,
            profile_scan: profile_scan::ProfileScanState::default(),
            profile_advanced_open: false,
            profile_default_outcome_unknown: false,
            profile_delete_outcome_unknown: false,
            profile_unknown_readback: None,
            section: PreferencesSection::Appearance,
            registered_plugin_tools: Vec::new(),
            return_to_host_editor: false,
            navigation_search,
            navigation_search_query: String::new(),
            selected_navigation_target: None,
            _navigation_search_subscription: navigation_search_subscription,
            interface_language_select,
            background_opacity_slider,
            window_opacity_slider,
            _appearance_control_subscriptions: appearance_control_subscriptions,
            content_scroll: gpui_kit::ScrollHandle::new(),
            settings_window: window.window_handle(),
            settings_panel_focus: cx.focus_handle(),
            settings_content_focus: cx.focus_handle(),
            close_confirmation_focus: LeaveConfirmationFocus::new(cx),
            profile_switch_confirmation_focus: LeaveConfirmationFocus::new(cx),
            profile_reload_confirmation_focus: LeaveConfirmationFocus::new(cx),
            profile_delete_confirmation_focus: LeaveConfirmationFocus::new(cx),
            quit_confirmation_focus: LeaveConfirmationFocus::new(cx),
            confirm_host: crate::primitives::ConfirmHost::new(),
            sftp_advanced_open: false,
            vault_availability: None,
            vault_loading: false,
            vault_busy: false,
            vault_outcome_unknown: false,
            vault_status: None,
            vault_error: None,
            sync_status: None,
            sync_loading: false,
            sync_error: None,
            sync_outcome_unknown: false,
            sync_panel: sync::SyncPanelState::new(window, cx),
            settings_inputs,
            profile_inputs,
            agent_launcher_inputs,
            settings_input_errors: BTreeMap::new(),
            profile_input_errors: BTreeMap::new(),
            settings_issues: Vec::new(),
            profile_issues: Vec::new(),
            status: None,
            status_is_error: false,
            settings_success_status: None,
            agent_launcher_manager: custom_agent::AgentLauncherManagerState::default(),
            workbench_layout_requests: workbench_layout::WorkbenchLayoutRequests::default(),
            loading_settings: false,
            settings_readback_running: false,
            loading_profiles: false,
            settings_load_generation: 0,
            profiles_load_generation: 0,
            profiles_watch_generation: 0,
            profiles_watch_in_flight: false,
            profiles_watch_pending: false,
            settings_load_started: false,
            profiles_load_started: false,
            close_confirmation: false,
            quit_confirmation: false,
            profile_switch_confirmation: false,
            profile_reload_confirmation: false,
            profile_delete_confirmation: false,
            pending_profile_selection: None,
            pending_profile_delete: None,
            profile_list_error: None,
            settings_error: None,
            _settings_subscriptions: settings_subscriptions,
            _profile_subscriptions: profile_subscriptions,
            _agent_launcher_subscriptions: agent_launcher_subscriptions,
            custom_agent_name: String::new(),
            custom_agent_command: String::new(),
        };
        panel.ensure_loaded(window, cx);
        panel.load_integrations(cx);
        panel.watch_configuration_changes(cx);
        panel
    }

    /// Bounded file-reading service provided by the composition root, keeping the panel responsible only for choosing files and updating drafts.
    /// @author kongweiguang
    pub fn with_theme_import_loader(mut self, loader: Arc<dyn ThemeImportFileLoader>) -> Self {
        self.theme_import_loader = Some(loader);
        self
    }

    /// Keep the composition root injection interface for the local host entry; Profile templates themselves no longer have groups.
    /// @author kongweiguang
    pub fn with_host_management_service(mut self, service: HostManagementService) -> Self {
        self.host_management = Some(service);
        self
    }

    /// Legacy entry compatibility opens ungrouped templates; group identity belongs only to hosts and must not be written back into Profile drafts.
    /// @author kongweiguang
    pub fn begin_local_profile_editor(
        &mut self,
        _group_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_section(PreferencesSection::Profiles, cx);
        self.request_profile_selection(None, window, cx);
        self.selected_navigation_target = None;
        cx.notify();
    }

    /// Read typed settings and profile snapshots together on demand; the page never accesses files or repositories on the GPUI thread.
    fn ensure_loaded(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_load_started {
            self.settings_load_started = true;
            self.spawn_settings_load(cx);
        }
        if !self.profiles_load_started {
            self.profiles_load_started = true;
            self.spawn_profile_load(cx);
        }
    }

    /// The root view syncs this value after startup settings reads and theme-save events so the panel also obeys the explicit light/dark theme.
    pub fn set_theme_mode(&mut self, mode: super::ThemeMode, cx: &mut Context<Self>) {
        if self.theme_mode != mode {
            self.theme_mode = mode;
            cx.notify();
        }
    }

    /// Input only updates the result list; as in main, pages switch and scroll only after the user picks a result.
    /// @author kongweiguang
    pub(crate) fn update_navigation_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        if self.navigation_search_query != query {
            self.navigation_search_query = query;
            cx.notify();
        }
    }

    /// Root's settings.keybindings action reuses panel navigation; it only switches display without saving or discarding any draft, and close still runs dual-draft protection.
    pub fn select_keybindings(&mut self, cx: &mut Context<Self>) {
        self.select_section(PreferencesSection::Shortcuts, cx);
    }

    /// All internal confirmations share a topmost-priority focus policy; late entries cannot override a user's existing choice inside a confirmation.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_initial_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let confirmation = if self.quit_confirmation {
            Some(&self.quit_confirmation_focus)
        } else if self.profile_delete_confirmation {
            Some(&self.profile_delete_confirmation_focus)
        } else if self.profile_reload_confirmation {
            Some(&self.profile_reload_confirmation_focus)
        } else if self.profile_switch_confirmation {
            Some(&self.profile_switch_confirmation_focus)
        } else if self.close_confirmation {
            Some(&self.close_confirmation_focus)
        } else {
            None
        };
        if let Some(focus) = confirmation {
            if !focus.container.contains_focused(window, cx) {
                window.focus(&focus.keep_editing, cx);
            }
        } else {
            window.focus(&self.settings_content_focus, cx);
        }
    }

    /// Root keeps only the innermost confirmation trap, avoiding Kit choosing arbitrarily between settings and Profile traps.
    ///
    /// @author kongweiguang
    pub(crate) fn has_leave_confirmation(&self) -> bool {
        self.close_confirmation
            || self.profile_switch_confirmation
            || self.profile_reload_confirmation
            || self.profile_delete_confirmation
            || self.quit_confirmation
    }

    /// Capture recoverable in-panel focus after creating a confirmation, transferring focus only while the same generation remains topmost.
    ///
    /// @author kongweiguang
    pub(super) fn schedule_leave_confirmation_focus(
        &mut self,
        confirmation: LeaveConfirmation,
        cx: &mut Context<Self>,
    ) {
        let focus = match confirmation {
            LeaveConfirmation::Close => &mut self.close_confirmation_focus,
            LeaveConfirmation::ProfileSwitch => &mut self.profile_switch_confirmation_focus,
            LeaveConfirmation::ProfileReload => &mut self.profile_reload_confirmation_focus,
            LeaveConfirmation::ProfileDelete => &mut self.profile_delete_confirmation_focus,
            LeaveConfirmation::Quit => &mut self.quit_confirmation_focus,
        };
        focus.generation = focus.generation.wrapping_add(1);
        let generation = focus.generation;
        cx.emit(PreferencesEvent::LeaveConfirmationChanged);
        let owner = cx.weak_entity();
        let window_handle = self.settings_window;
        cx.defer(move |app| {
            let _ = window_handle.update(app, |_, window, app| {
                let _ = owner.update(app, |panel, cx| {
                    if !panel.is_current_leave_confirmation(confirmation, generation) {
                        return;
                    }
                    let return_focus = window
                        .focused(cx)
                        .filter(|focus| panel.settings_panel_focus.contains(focus, window));
                    let focus = match confirmation {
                        LeaveConfirmation::Close => &mut panel.close_confirmation_focus,
                        LeaveConfirmation::ProfileSwitch => {
                            &mut panel.profile_switch_confirmation_focus
                        }
                        LeaveConfirmation::ProfileReload => {
                            &mut panel.profile_reload_confirmation_focus
                        }
                        LeaveConfirmation::ProfileDelete => {
                            &mut panel.profile_delete_confirmation_focus
                        }
                        LeaveConfirmation::Quit => &mut panel.quit_confirmation_focus,
                    };
                    if !focus.container.contains_focused(window, cx) {
                        focus.return_focus = return_focus;
                    }
                    cx.on_next_frame(window, move |panel, window, cx| {
                        if panel.is_current_leave_confirmation(confirmation, generation) {
                            panel.focus_initial_control(window, cx);
                        }
                    });
                });
            });
        });
    }

    /// Only handle confirmations of the same generation that are still topmost; stale-frame callbacks must not steal focus from newer overlays.
    ///
    /// @author kongweiguang
    fn is_current_leave_confirmation(
        &self,
        confirmation: LeaveConfirmation,
        generation: u64,
    ) -> bool {
        match confirmation {
            LeaveConfirmation::Close => {
                self.close_confirmation
                    && !self.quit_confirmation
                    && !self.profile_switch_confirmation
                    && !self.profile_reload_confirmation
                    && !self.profile_delete_confirmation
                    && self.close_confirmation_focus.generation == generation
            }
            LeaveConfirmation::ProfileSwitch => {
                self.profile_switch_confirmation
                    && !self.quit_confirmation
                    && !self.profile_reload_confirmation
                    && !self.profile_delete_confirmation
                    && self.profile_switch_confirmation_focus.generation == generation
            }
            LeaveConfirmation::ProfileReload => {
                self.profile_reload_confirmation
                    && !self.quit_confirmation
                    && !self.profile_delete_confirmation
                    && self.profile_reload_confirmation_focus.generation == generation
            }
            LeaveConfirmation::ProfileDelete => {
                self.profile_delete_confirmation
                    && !self.quit_confirmation
                    && self.profile_delete_confirmation_focus.generation == generation
            }
            LeaveConfirmation::Quit => {
                self.quit_confirmation && self.quit_confirmation_focus.generation == generation
            }
        }
    }

    /// Restore only when the original confirmation still holds focus, avoiding a cancel blocked by another Root modal stealing focus.
    ///
    /// @author kongweiguang
    pub(super) fn restore_leave_confirmation_focus(
        &mut self,
        confirmation: LeaveConfirmation,
        cx: &mut Context<Self>,
    ) {
        let focus = match confirmation {
            LeaveConfirmation::Close => &mut self.close_confirmation_focus,
            LeaveConfirmation::ProfileSwitch => &mut self.profile_switch_confirmation_focus,
            LeaveConfirmation::ProfileReload => &mut self.profile_reload_confirmation_focus,
            LeaveConfirmation::ProfileDelete => &mut self.profile_delete_confirmation_focus,
            LeaveConfirmation::Quit => &mut self.quit_confirmation_focus,
        };
        focus.generation = focus.generation.wrapping_add(1);
        let container = focus.container.clone();
        let return_focus = focus.return_focus.take();
        cx.emit(PreferencesEvent::LeaveConfirmationChanged);
        let window_handle = self.settings_window;
        let owner = cx.weak_entity();
        cx.defer(move |app| {
            let _ = window_handle.update(app, |_, window, app| {
                let _ = owner.update(app, |panel, cx| {
                    if !container.contains_focused(window, cx) {
                        return;
                    }
                    if panel.has_leave_confirmation() {
                        panel.focus_initial_control(window, cx);
                    } else if let Some(focus) = return_focus
                        .filter(|focus| panel.settings_panel_focus.contains(focus, window))
                    {
                        window.focus(&focus, cx);
                    } else {
                        window.focus(&panel.settings_content_focus, cx);
                    }
                });
            });
        });
    }

    /// Search shortcuts must not pass through exit confirmation; focus goes to the search box only when no confirmation is active.
    ///
    /// @author kongweiguang
    pub fn focus_navigation_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_leave_confirmation() {
            self.focus_initial_control(window, cx);
            return;
        }
        let focus = self.navigation_search.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    /// Ordinary entry resets content scroll presentation, keeps in-flight saves, and re-verifies the last unconfirmed write outcome.
    /// New sessions use a fresh scroll handle and clear old targeting requests, avoiding first-frame moves pushing top fields off-screen against unmeasured viewport bounds.
    ///
    /// @author kongweiguang
    pub(crate) fn begin_modal_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_shortcut_capture(cx);
        self.section = PreferencesSection::Appearance;
        self.navigation_search_query.clear();
        self.selected_navigation_target = None;
        self.profile_advanced_open = false;
        set_input(&self.navigation_search, String::new(), window, cx);
        self.reset_page_disclosures();
        self.content_scroll = gpui_kit::ScrollHandle::new();
        self.recover_pending_settings_on_open(cx);
        self.refresh_integrations_on_modal_open(cx);
        cx.notify();
    }

    /// main's conditional pages unmount disclosures on page switch; runtime services and save tasks are not part of those presentation states.
    ///
    /// @author kongweiguang
    pub(super) fn reset_page_disclosures(&mut self) {
        self.screen_color_sampling.cancel();
        self.sftp_advanced_open = false;
        self.desktop_about.advanced_expanded = false;
        self.connectivity.external_compatibility_expanded = false;
        self.connectivity.mcp_connection_expanded = false;
    }

    /// Refresh localized placeholders of all cached inputs in place without rebuilding entities, queries, drafts, or focus.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation_search.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索设置", "Search settings"),
                window,
                cx,
            );
        });
        self.refresh_locale_placeholders(window, cx);
        cx.notify();
    }

    /// Child controls consume overlay Escape first; when it reaches the panel, revoke confirmation and restore focus, avoiding bypassing draft protection.
    ///
    /// @author kongweiguang
    pub fn handle_escape(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.screen_color_sampling.cancel() {
            cx.notify();
            return;
        }
        // Closing the topmost confirmation takes priority over clearing search or closing the page, avoiding Escape bypassing user confirmation.
        if self.quit_confirmation {
            self.cancel_quit(cx);
            return;
        }
        if self.profile_delete_confirmation {
            self.cancel_delete_profile(cx);
            return;
        }
        if self.profile_reload_confirmation {
            self.cancel_profile_reload(cx);
            return;
        }
        if self.profile_switch_confirmation {
            self.cancel_profile_switch(cx);
            return;
        }
        if self.close_confirmation {
            self.cancel_close(cx);
            return;
        }
        self.request_close(cx);
    }

    /// Clear one-off in-page status hints (such as template-copy or file-pick hints) when switching categories, preventing stale hints leaking across pages;
    /// keep the saving-in-progress hint while settings are being written so live progress feedback is not lost.
    ///
    /// @author kongweiguang
    pub(super) fn clear_transient_status(&mut self) {
        let saving = self
            .settings
            .as_ref()
            .is_some_and(|draft| draft.status() == super::DraftStatus::Saving);
        if !saving {
            self.status = None;
            self.status_is_error = false;
            self.settings_success_status = None;
        }
    }

    /// Sidebar and root shortcut entries share navigation changes; switching only changes view selection and resets current-page fold/scroll presentation and one-off hints, without touching drafts or revisions.
    ///
    /// @author kongweiguang
    pub(super) fn select_section(&mut self, section: PreferencesSection, cx: &mut Context<Self>) {
        self.hide_external_plugin(cx);
        if self.section == section && self.selected_navigation_target.is_none() {
            return;
        }
        if section != PreferencesSection::Shortcuts {
            self.cancel_shortcut_capture(cx);
        }
        if self.section != section {
            self.reset_page_disclosures();
            self.clear_transient_status();
            if self.section == PreferencesSection::Extensions {
                self.extensions.deactivate(cx);
            }
            self.content_scroll = gpui_kit::ScrollHandle::new();
        }
        self.section = section;
        self.selected_navigation_target = None;
        cx.notify();
    }

    /// The host form's edit entry reuses settings navigation, preserving Profile drafts and revisions.
    /// @author kongweiguang
    pub(crate) fn show_profiles(&mut self, cx: &mut Context<Self>) {
        self.select_section(PreferencesSection::Profiles, cx);
    }

    /// The workbench shortcut entry reuses settings navigation to jump straight to the toolbar config page, preserving current settings and Profile drafts.
    ///
    /// @author kongweiguang
    pub fn show_toolbar(&mut self, cx: &mut Context<Self>) {
        self.select_section(PreferencesSection::Toolbar, cx);
    }

    /// The topbar update reminder entry jumps straight to the About page: clear any leftover sidebar search filter to keep the left selection consistent, without discarding settings or Profile drafts.
    ///
    /// @author kongweiguang
    pub fn show_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.navigation_search_query.is_empty() {
            self.navigation_search_query.clear();
            set_input(&self.navigation_search, String::new(), window, cx);
        }
        self.select_section(PreferencesSection::About, cx);
        self.focus_initial_control(window, cx);
    }

    /// Check whether the settings panel is currently on the built-in About section, letting the topbar update entry sync its active state.
    ///
    /// @author kongweiguang
    pub(crate) fn is_about_selected(&self) -> bool {
        self.external_plugins.selected.is_none() && self.section == PreferencesSection::About
    }

    /// Sync display info of external plugin tools registered in the current window, letting the toolbar config page show name, description, and icon.
    ///
    /// @author kongweiguang
    pub fn set_registered_plugin_tools(
        &mut self,
        tools: Vec<(ToolRailToolId, crate::plugins::tools::ToolPresentation)>,
        cx: &mut Context<Self>,
    ) {
        self.registered_plugin_tools = tools;
        cx.notify();
    }

    /// Control visibility of the top "return to host editing" lightweight context bar, without touching drafts or the current navigation category.
    ///
    /// @author kongweiguang
    pub fn set_return_to_host_editor(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.return_to_host_editor != visible {
            self.return_to_host_editor = visible;
            cx.notify();
        }
    }

    /// Read the current complete snapshot on root view initial load, avoiding assembling a second copy of runtime settings elsewhere.
    pub fn settings_snapshot(&self) -> Option<SettingsSnapshot> {
        self.settings.as_ref().map(|draft| draft.value().clone())
    }

    /// Compatible with root view call sites initializing the terminal palette by a single field.
    pub fn terminal_color_scheme(&self) -> Option<TerminalColorScheme> {
        self.settings
            .as_ref()
            .map(|draft| draft.value().terminal.color_scheme)
    }

    /// Load the typed settings snapshot on the single application runtime; downstream keeps cancellation token and task tracking semantics.
    fn spawn_settings_load(&mut self, cx: &mut Context<Self>) {
        let generation = self.begin_settings_load();
        let service = self.preferences.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(|_| async move { service.load_settings().await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_settings_load(result, generation, window, cx)
            });
        })
        .detach();
    }

    /// Profile queries go through the application service; Profile ID and file path conversion stays in infrastructure.
    fn spawn_profile_load(&mut self, cx: &mut Context<Self>) {
        let generation = self.begin_profile_load();
        let service = self.profiles.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(|_| async move { service.list_profiles().await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_profile_load(result, generation, window, cx)
            });
        })
        .detach();
    }

    /// Every configuration read advances the generation and locks the corresponding form, avoiding late results overwriting newer user input.
    fn begin_settings_load(&mut self) -> u64 {
        self.settings_load_generation = self.settings_load_generation.wrapping_add(1).max(1);
        self.loading_settings = true;
        self.settings_load_generation
    }

    /// Explicit list reads and watcher receipts are mutually exclusive; superseded watcher read-backs are re-verified after loading completes.
    ///
    /// @author kongweiguang
    fn begin_profile_load(&mut self) -> u64 {
        self.profiles_watch_pending |= self.profiles_watch_in_flight;
        self.profiles_watch_in_flight = false;
        self.profiles_watch_generation = self.profiles_watch_generation.wrapping_add(1).max(1);
        self.profiles_load_generation = self.profiles_load_generation.wrapping_add(1).max(1);
        self.loading_profiles = true;
        self.profiles_load_generation
    }

    /// The latest load releases the superseded revision read-back busy state and only tries the last intent that can be safely submitted; the failure fence is not lifted by read-back.
    ///
    /// @author kongweiguang
    fn finish_settings_load(
        &mut self,
        result: Result<VersionedSettings, AppError>,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.settings_load_generation {
            return;
        }
        let reloading = self.settings.is_some();
        self.loading_settings = false;
        self.settings_readback_running = false;
        match result {
            Ok(mut versioned) => {
                Self::resolve_legacy_terminal_theme(&mut versioned.settings, window, cx);
                let previous_theme_mode = self.theme_mode;
                let loaded_theme_mode = versioned.settings.theme_mode;
                let loaded_settings = versioned.settings.clone();
                self.install_settings(versioned, window, cx);
                self.settings_error = None;
                self.status = None;
                self.settings_success_status = reloading.then_some(SettingsSuccessStatus::Reloaded);
                if previous_theme_mode != loaded_theme_mode {
                    self.set_theme_mode(loaded_theme_mode, cx);
                }
                cx.emit(PreferencesEvent::SettingsLoaded(loaded_settings));
                self.flush_pending_workbench_layout(cx);
            }
            Err(error) => {
                self.settings_error = Some(localized_error(&error));
                self.status = None;
                self.settings_success_status = None;
            }
        }
        cx.notify();
    }

    /// Combine the values and revision returned by the application into a single draft baseline, preventing async requests from overwriting later edits with stale settings.
    ///
    /// @author kongweiguang
    fn install_settings(
        &mut self,
        mut versioned: VersionedSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        Self::resolve_legacy_terminal_theme(&mut versioned.settings, window, cx);
        let snapshot = DraftSnapshot {
            value: versioned.settings,
            revision: versioned.revision,
        };
        self.settings_autosave.reset();
        self.clear_keyword_preset_state();
        // reset cancels in-flight save tickets, so late save receipts never reach finish_settings_save,
        // leaving pending-source verification unable to ever read back; explicitly finish here and explain no switch occurred, avoiding the overlay
        // staying stuck on "Saving..." or mistaking an old source for a new one.
        if self.extensions.catalog_source_pending().is_some() {
            self.extensions.fail_catalog_source_save(
                crate::locale::text(
                    "设置已重新载入，来源未切换，请重试。",
                    "Settings were reloaded, so the source was not switched. Try again.",
                )
                .to_string(),
                cx,
            );
        }
        self.sync_settings_inputs(&snapshot.value, window, cx);
        self.mcp_settings.sync(&snapshot.value.mcp, window, cx);
        self.theme_mode = snapshot.value.theme_mode;
        self.settings_input_errors.clear();
        self.shortcut_field_errors.clear();
        self.reconcile_keyword_editor(
            &snapshot.value.terminal.keyword_highlights.rules,
            window,
            cx,
        );
        self.settings = Some(ConfigDraft::new(snapshot));
        // Reads and external reloads also go through the same GPUI parser diagnostics, avoiding invalid config only surfacing after a user edit.
        self.refresh_settings_issues();
    }

    /// Legacy light/dark config is merged by real appearance only before the CAS draft is established; reads never write disk, and later saves keep the same theme identity.
    ///
    /// @author kongweiguang
    fn resolve_legacy_terminal_theme(
        settings: &mut SettingsSnapshot,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        super::legacy_terminal_theme::resolve_legacy_terminal_theme(
            settings,
            window.appearance(),
            cx,
        );
    }

    /// List read-back verifies unknown writes by stable ID; on mismatch the draft is kept and no arbitrary list snapshot counts as success.
    /// Unknown outcomes of scan appends, default switches, and deletions require full directory read-back, never unlocking based on the old list.
    ///
    /// @author kongweiguang
    fn finish_profile_load(
        &mut self,
        result: Result<Vec<VersionedProfile>, AppError>,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.profiles_load_generation {
            return;
        }
        self.loading_profiles = false;
        match result {
            Ok(rows) => {
                self.profile_list_error = None;
                if self.profile_scan.requires_readback {
                    self.profile_scan.requires_readback = false;
                    cx.emit(PreferencesEvent::ProfilesChanged);
                    self.status = Some(
                        crate::locale::text(
                            "已读取当前 Profile 列表，未重试扫描写入。",
                            "The current profile list was read. The scan write was not retried.",
                        )
                        .to_string(),
                    );
                } else if self.profile_default_outcome_unknown {
                    if rows.iter().filter(|row| row.profile.is_default).count() > 1 {
                        self.profile_rows = rows;
                        self.profile_list_error = Some(crate::locale::text(
                            "读回发现多个默认 Profile；请修复配置后再次读取。",
                            "The readback contains multiple default profiles. Repair the configuration and reload.",
                        ).to_string());
                        self.resume_deferred_profile_revision_check(cx);
                        cx.notify();
                        return;
                    }
                    self.profile_default_outcome_unknown = false;
                    cx.emit(PreferencesEvent::ProfilesChanged);
                    self.status = Some(crate::locale::text(
                        "已核对当前默认项，原操作未被重试。",
                        "The current default was verified; the original operation was not retried.",
                    ).to_string());
                } else if self.profile_delete_outcome_unknown {
                    self.profile_delete_outcome_unknown = false;
                    cx.emit(PreferencesEvent::ProfilesChanged);
                    self.status = Some(
                        crate::locale::text(
                            "已核对 Profile 列表，原删除操作未被重试。",
                            "The profile list was verified; the original delete was not retried.",
                        )
                        .to_string(),
                    );
                } else if let Some(submitted) = self.profile_draft.as_ref().and_then(|draft| {
                    (draft.status() == super::DraftStatus::OutcomeUnknown)
                        .then(|| draft.pending_save_value().cloned())
                        .flatten()
                }) {
                    let readback = submitted
                        .id
                        .as_deref()
                        .and_then(|id| rows.iter().find(|row| row.profile.id == id).cloned());
                    if readback
                        .as_ref()
                        .is_some_and(|row| profile_to_draft(row.profile.clone()) == submitted)
                    {
                        self.selected_profile_id = submitted.id;
                        cx.emit(PreferencesEvent::ProfilesChanged);
                        self.profile_unknown_readback = None;
                        self.status = Some(
                            crate::locale::text(
                                "已核对并确认 Profile 保存结果。",
                                "The profile save was verified.",
                            )
                            .to_string(),
                        );
                    } else {
                        self.profile_rows = rows;
                        self.profile_unknown_readback = Some(readback);
                        self.profile_list_error = Some(crate::locale::text(
                            "读回内容与提交内容不同；请选择采用当前版本或保留草稿继续。",
                            "The readback differs from the submitted profile. Use the current version or keep the draft.",
                        ).to_string());
                        self.resume_deferred_profile_revision_check(cx);
                        cx.notify();
                        return;
                    }
                }
                let requested = self.selected_profile_id.clone();
                let selected = requested
                    .as_deref()
                    .and_then(|id| rows.iter().find(|row| row.profile.id == id))
                    .or_else(|| rows.iter().find(|row| row.profile.is_default))
                    .or_else(|| rows.first())
                    .cloned();
                self.profile_rows = rows;
                if let Some(profile) = selected {
                    self.install_profile(profile, window, cx);
                } else {
                    self.selected_profile_id = None;
                    self.profile_draft = None;
                    self.selected_profile_is_default = false;
                }
            }
            Err(error) => self.profile_list_error = Some(localized_error(&error)),
        }
        self.resume_deferred_profile_revision_check(cx);
        cx.notify();
    }

    /// Build a form draft from a domain Profile carrying the repository revision; all subsequent writes strictly follow CAS.
    fn install_profile(
        &mut self,
        versioned: VersionedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = versioned.profile.id.clone();
        let is_default = versioned.profile.is_default;
        let revision = versioned.revision;
        let draft = profile_to_draft(versioned.profile);
        self.selected_profile_id = Some(id);
        self.selected_profile_is_default = is_default;
        self.reset_profile_form(draft, Some(revision), is_default, window, cx);
    }

    /// Sync inputs, selections, and sliders within read receipts, avoiding mutating entities in render or letting hidden windows wait for paint to get initial values.
    /// InputState.set_value does not emit Change; confirmed Select/Slider values are synced from the same snapshot.
    fn sync_settings_inputs(
        &self,
        settings: &SettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.interface_language_select.update(cx, |select, cx| {
            select.set_selected_value(&settings.interface_language, window, cx);
        });
        for (slider, percentage, minimum) in [
            (
                &self.background_opacity_slider,
                settings.background_opacity,
                0.,
            ),
            (&self.window_opacity_slider, settings.window_opacity, 35.),
        ] {
            let next = f32::from(percentage).clamp(minimum, 100.);
            if slider.read(cx).value().end().round() != next {
                slider.update(cx, |state, cx| state.set_value(next, window, cx));
            }
        }
        self.suggestion_selects
            .sync_from_settings(settings, window, cx);
        set_input(
            &self.settings_inputs.font_family,
            settings.terminal.font_family.clone(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.font_fallbacks,
            settings.terminal.font_fallbacks.join(", "),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.minimum_contrast,
            settings.terminal.minimum_contrast.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.background_command_notify_seconds,
            settings
                .terminal
                .background_command_notify_seconds
                .to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.font_size,
            settings.terminal.font_size.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.line_height,
            settings.terminal.line_height.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.scrollback,
            settings.terminal.scrollback.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.background_path,
            settings.background_image_path.clone(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.background_opacity,
            settings.background_opacity.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.window_opacity,
            settings.window_opacity.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.sftp_global_transfers,
            settings.sftp.global_transfers.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.sftp_host_transfers,
            settings.sftp.host_transfers.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.sftp_pipeline_depth,
            settings.sftp.pipeline_depth.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.sftp_packet_bytes,
            (f64::from(settings.sftp.packet_bytes) / 1_048_576.).to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.sftp_idle_timeout,
            settings.sftp.idle_timeout_seconds.to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.notification_min_duration,
            (f64::from(settings.desktop_notifications.min_duration_ms) / 1000.).to_string(),
            window,
            cx,
        );
        set_input(
            &self.settings_inputs.notification_throttle,
            (f64::from(settings.desktop_notifications.throttle_ms) / 1000.).to_string(),
            window,
            cx,
        );
    }

    /// Set input values from the Profile typed draft; environment entries display as one KEY=VALUE per line.
    fn sync_profile_inputs(
        &self,
        draft: &ProfileDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        set_input(&self.profile_inputs.name, draft.name.clone(), window, cx);
        set_input(&self.profile_inputs.shell, draft.shell.clone(), window, cx);
        set_input(
            &self.profile_inputs.working_directory,
            draft.cwd.clone().unwrap_or_default(),
            window,
            cx,
        );
        set_textarea(
            &self.profile_inputs.arguments,
            draft.args.join("\n"),
            window,
            cx,
        );
        set_textarea(
            &self.profile_inputs.environment,
            format_environment(&draft.env),
            window,
            cx,
        );
    }

    /// Clear Profile field errors and create an immutable baseline, avoiding stale form state accumulating when switching controls.
    fn reset_profile_form(
        &mut self,
        value: ProfileDraft,
        revision: Option<ConfigRevision>,
        is_default: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_profile_inputs(&value, window, cx);
        self.profile_draft = Some(ConfigDraft::new(DraftSnapshot { value, revision }));
        self.selected_profile_is_default = is_default;
        self.profile_input_errors.clear();
        self.profile_issues.clear();
    }
}

impl EventEmitter<PreferencesEvent> for PreferencesPanel {}

/// Convert plain string lines into an environment variable map; duplicate keys or missing separators prompt the user to fix explicitly.
pub(super) fn parse_environment(source: &str) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    for (index, raw_line) in source.lines().enumerate() {
        if raw_line.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = raw_line.split_once('=') else {
            return Err(crate::locale::text(
                format!("第 {} 行需要使用 KEY=VALUE 格式。", index + 1),
                format!("Line {} must use KEY=VALUE format.", index + 1),
            )
            .to_string());
        };
        if key.trim().is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0')
        {
            return Err(crate::locale::text(
                format!("第 {} 行包含无效环境变量名或不可表示字符。", index + 1),
                format!("Line {} contains an invalid environment variable name or unsupported character.", index + 1),
            ).to_string());
        }
        if values
            .insert(key.trim().to_owned(), value.to_owned())
            .is_some()
        {
            return Err(crate::locale::text(
                format!("第 {} 行重复定义环境变量。", index + 1),
                format!(
                    "Line {} defines the same environment variable more than once.",
                    index + 1
                ),
            )
            .to_string());
        }
    }
    Ok(values)
}

/// Read-only recovery copy uses fixed reason categories and relative paths, never showing absolute directories or raw config text.
pub(super) fn recovery_issue_label(kind: ConfigurationIssueKind) -> gpui_kit::SharedString {
    match kind {
        ConfigurationIssueKind::MalformedToml => {
            crate::locale::text("TOML 格式错误", "Invalid TOML")
        }
        ConfigurationIssueKind::UnsupportedSchema => {
            crate::locale::text("配置版本暂不支持", "Unsupported configuration version")
        }
        ConfigurationIssueKind::Unreadable => {
            crate::locale::text("文件无法读取", "File could not be read")
        }
    }
}

/// Serialized environment lines are display-only; underlying values are still saved by the application typed profile API.
fn format_environment(environment: &BTreeMap<String, String>) -> String {
    environment
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Map a Profile domain entity into an input draft; default state and timestamps are managed separately by the server side.
fn profile_to_draft(profile: TerminalProfile) -> ProfileDraft {
    ProfileDraft {
        id: Some(profile.id),
        name: profile.name,
        shell: profile.shell,
        args: profile.args,
        cwd: profile.cwd,
        env: profile.env,
        sidebar_group_id: profile.sidebar_group_id,
        sort_order: profile.sort_order,
    }
}

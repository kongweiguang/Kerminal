//! RootView consumes the snapshot and persistently projects the preferences into the working station's operating state.
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_application::{
    AppResult,
    platform::DesktopNotificationService,
    preferences::{
        InterfaceDensity, InterfaceLanguage, SettingsSnapshot, TerminalColorScheme, ThemeMode,
        settings::DesktopNotificationSettings,
    },
};
use kerminal_domain::preferences::ConfigurationMode;

use super::RootView;
use crate::{
    terminal_background::TerminalBackgroundSettings,
    terminal_interaction::TerminalInteractionPolicy,
    terminal_metrics::TerminalMetrics,
    theme::{
        ActiveInterfaceDensity, BackgroundMaterialSettings, ThemeTokens, apply_app_theme,
        sync_native_window_appearance,
    },
};

/// Derive the limited running state fields used in the current workspace from the complete snapshot settings, to avoid different interpretations of configuration semantics for UI events.
struct RuntimePreferences {
    theme_mode: ThemeMode,
    interface_language: InterfaceLanguage,
    terminal_color_scheme: TerminalColorScheme,
    terminal_metrics: TerminalMetrics,
    terminal_scrollback: usize,
    cursor_blink_enabled: bool,
}

/// The spacing and height of the main workspace are determined by a density projection. The Root does not interpret the persistent enumeration itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InterfaceDensityMetrics {
    pub(crate) item_gap: f32,
    pub(crate) sidebar_padding: f32,
    pub(crate) item_padding_x: f32,
    pub(crate) item_padding_y: f32,
    pub(crate) tab_bar_height: f32,
    pub(crate) status_bar_height: f32,
    pub(crate) tool_rail_padding_y: f32,
    pub(crate) terminal_content_inset: f32,
}

impl InterfaceDensityMetrics {
    /// The terminal and the broadcast bar share a smaller outer indent, increasing the available
    /// space while maintaining the edges of both the single pane and split pane in alignment. Other
    /// spacing and bar heights remain monotonically variable with density, avoiding compression of
    /// the navigation and settings controls due to the compact layout of the terminal.
    /// @author kongweiguang
    pub(crate) fn from_density(density: InterfaceDensity) -> Self {
        match density {
            InterfaceDensity::Compact => Self {
                item_gap: 8.0,
                sidebar_padding: 12.0,
                item_padding_x: 8.0,
                item_padding_y: 5.0,
                tab_bar_height: 34.0,
                status_bar_height: 24.0,
                tool_rail_padding_y: 8.0,
                terminal_content_inset: 4.0,
            },
            InterfaceDensity::Comfortable => Self {
                item_gap: 12.0,
                sidebar_padding: 16.0,
                item_padding_x: 12.0,
                item_padding_y: 8.0,
                tab_bar_height: 38.0,
                status_bar_height: 26.0,
                tool_rail_padding_y: 12.0,
                terminal_content_inset: 6.0,
            },
            InterfaceDensity::Spacious => Self {
                item_gap: 16.0,
                sidebar_padding: 20.0,
                item_padding_x: 16.0,
                item_padding_y: 10.0,
                tab_bar_height: 46.0,
                status_bar_height: 32.0,
                tool_rail_padding_y: 16.0,
                terminal_content_inset: 8.0,
            },
        }
    }
}

impl RuntimePreferences {
    /// Only those fields of the Root consumer are projected. The terminal fonts are resolved using the installation list provided by the window text system.
    ///
    /// @author kongweiguang
    fn from_snapshot(snapshot: &SettingsSnapshot, installed_font_families: &[String]) -> Self {
        Self {
            theme_mode: snapshot.theme_mode,
            interface_language: snapshot.interface_language,
            terminal_color_scheme: snapshot.terminal.color_scheme,
            terminal_metrics: TerminalMetrics::from_settings(
                &snapshot.terminal,
                installed_font_families,
            ),
            terminal_scrollback: usize::try_from(snapshot.terminal.scrollback).unwrap_or(5_000),
            cursor_blink_enabled: snapshot.terminal.cursor_blink,
        }
    }
}

/// The snapshot of the layout only changes the geometry of the workbench. It is necessary to compare other fields thoroughly to avoid missing any business settings that were updated at the same time as the layout.
///
/// @author kongweiguang
pub(super) fn workbench_layout_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.workbench_layout = next.workbench_layout.clone();
    comparable == *next
}

/// Only when the appearance palette, background image, or window transparency changes, does
/// lightweight rendering of the channel occur. This avoids the need to repeatedly enumerate system
/// fonts, trigger PTY resizing, or reset command suggestions when adjusting transparency sliders or
/// switching between blurred materials. Ensuring that the complete snapshot is maintained ensures
/// that future additional settings will still follow the full projection method, preventing silent
/// skipping of business updates due to missing fields.
///
/// @author kongweiguang
pub(super) fn appearance_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.app_color_scheme = next.app_color_scheme;
    comparable.background_enabled = next.background_enabled;
    comparable.background_fit = next.background_fit;
    comparable.background_image_path = next.background_image_path.clone();
    comparable.background_opacity = next.background_opacity;
    comparable.window_opacity = next.window_opacity;
    comparable.window_backdrop = next.window_backdrop;
    comparable == *next
}

/// When toggling only background auto-update checks, updates just the main-window update scheduler without re-enumerating fonts, reflowing terminals, or recomputing palettes.
///
/// @author kongweiguang
pub(super) fn auto_check_updates_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.auto_check_updates = next.auto_check_updates;
    comparable == *next
}

/// Synchronize the persistent state of `autoCheckUpdates` with the main window `UpdatesPanel`. Keep the secondary window in a read-only state to avoid unnecessary background polling.
///
/// @author kongweiguang
pub(super) fn sync_update_auto_check(
    root: &RootView,
    snapshot: &SettingsSnapshot,
    cx: &mut Context<RootView>,
) {
    let enabled = root.window_role == super::WindowRole::Primary
        && root.services.preferences.recovery_state().mode == ConfigurationMode::ReadWrite
        && snapshot.auto_check_updates;
    root.updates_panel.update(cx, |panel, cx| {
        panel.set_auto_check_enabled(enabled, cx);
    });
}

/// Only when changing the switch for pure interactive/label-based behaviors, the snapshot and label
/// column states are synchronized. This avoids re-enumeration of fonts, triggering PTY resizing, or
/// repushing the terminal color palette. A complete snapshot ensures that it still maintains its
/// full projection even when other fields change simultaneously (such as due to external merges or
/// topic changes).
///
/// @author kongweiguang
pub(super) fn terminal_interaction_only_update(
    previous: Option<&SettingsSnapshot>,
    next: &SettingsSnapshot,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let mut comparable = previous.clone();
    comparable.terminal.confirm_close_tab = next.terminal.confirm_close_tab;
    comparable.terminal.show_tab_numbers = next.terminal.show_tab_numbers;
    comparable.terminal.selection_copy = next.terminal.selection_copy;
    comparable.terminal.confirm_multiline_paste = next.terminal.confirm_multiline_paste;
    comparable == *next
}

/// The profile’s saved receipts only refresh the existing directory entities; running tabs, panes, and sessions remain intact and continue to be bound to their original locations.
///
/// @author kongweiguang
pub(super) fn refresh_profile_directory(root: &mut RootView, cx: &mut Context<RootView>) {
    if let Some(navigation) = root.host_navigation.clone() {
        navigation.update(cx, |navigation, cx| navigation.reload(cx));
    }
    if let Some(connections) = root.connections_panel.clone() {
        connections.update(cx, |connections, cx| connections.reload_local_hosts(cx));
    }
}

/// Set preview and save options to share the current restored gate status; turn off notifications when the strategy is invalid, to prevent re-enabling the old value during the restoration process.
///
/// @author kongweiguang
fn apply_notification_settings(
    notifications: &DesktopNotificationService,
    snapshot: &SettingsSnapshot,
    mode: ConfigurationMode,
) -> AppResult<()> {
    let terminal_result = match mode {
        ConfigurationMode::ReadWrite => notifications.update_terminal_settings(&snapshot.terminal),
        ConfigurationMode::ReadOnlyRecovery => notifications.clear_terminal_settings(),
    };
    let desktop_settings = if mode == ConfigurationMode::ReadWrite && terminal_result.is_ok() {
        snapshot.desktop_notifications
    } else {
        DesktopNotificationSettings::default()
    };
    let desktop_result = notifications.update_settings(desktop_settings);
    terminal_result.and(desktop_result)
}

/// The same snapshot has unified drivers, density, and operational states; saved echo operations are not repeated, and the presented state does not hold transactions.
///
/// @author kongweiguang
pub(super) fn apply_snapshot(
    root: &mut RootView,
    mut snapshot: SettingsSnapshot,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    // If you want to revert back to the system’s default settings, first remove the
    // platform-related overrides. Then, synchronize the actual system colors and lighting through
    // the app layer. This will prevent the macOS `NSWindow.effectiveAppearance` values from being
    // used if they haven’t been updated yet in the same frame.
    let resolved_appearance = if snapshot.theme_mode == ThemeMode::System {
        sync_native_window_appearance(ThemeMode::System, cx);
        cx.window_appearance()
    } else {
        window.appearance()
    };
    crate::features::preferences::legacy_terminal_theme::resolve_legacy_terminal_theme(
        &mut snapshot,
        resolved_appearance,
        cx,
    );
    let appearance_only = appearance_only_update(root.settings_snapshot.as_ref(), &snapshot);
    let runtime = if appearance_only {
        None
    } else {
        let installed_font_families = window.text_system().all_font_names();
        Some(RuntimePreferences::from_snapshot(
            &snapshot,
            &installed_font_families,
        ))
    };
    if let Some(runtime) = runtime.as_ref() {
        root.theme_mode = runtime.theme_mode;
        root.terminal_color_scheme = runtime.terminal_color_scheme;
        root.terminal_metrics = runtime.terminal_metrics.clone();
        root.terminal_scrollback = runtime.terminal_scrollback;
        root.cursor_blink_enabled = runtime.cursor_blink_enabled;
        if let Some(notifications) = &root.services.notifications
            && let Err(error) = apply_notification_settings(
                notifications,
                &snapshot,
                root.services.preferences.recovery_state().mode,
            )
        {
            root.status = Some(error.public_message().into());
        }
        if let Some(navigation) = root.host_navigation.as_ref() {
            navigation.update(cx, |navigation, cx| {
                navigation.set_interface_density(snapshot.interface_density, cx);
            });
        }
        for files in root.files_pane.iter().chain(root.sftp_panel.iter()) {
            files.update(cx, |files, cx| {
                files.set_interface_density(snapshot.interface_density, cx);
            });
        }
        for files in root.workspace_files.files_panes() {
            files.update(cx, |files, cx| {
                files.set_interface_density(snapshot.interface_density, cx);
            });
        }
    }
    root.settings_snapshot = Some(snapshot.clone());
    sync_update_auto_check(root, &snapshot, cx);
    root.window_appearance = resolved_appearance;
    cx.set_global(BackgroundMaterialSettings::from_snapshot(&snapshot));
    cx.set_global(ActiveInterfaceDensity(snapshot.interface_density));
    apply_app_theme(
        root.theme_mode,
        snapshot.app_color_scheme,
        root.window_appearance,
        cx,
    );
    apply_window_background_appearance(window, ThemeTokens::current(window, cx).materials);
    if let Some(runtime) = runtime {
        let previous_locale = crate::locale::current_language();
        let applied_locale = crate::locale::apply_interface_language(
            runtime.interface_language,
            root.services.system_locale.as_deref().unwrap_or("en-US"),
        );
        if previous_locale != applied_locale {
            refresh_cached_locales(root, window, cx);
        }
        refresh_keyword_rules(root, window, cx);
        root.resize_active_terminal(window, cx);
        root.queue_terminal_palette_update(cx);
    }
    cx.refresh_windows();
    cx.notify();
}

/// Only the localized cache within the entities currently held by the Root node is refreshed. Lazy-loaded panels are not created, and any user-input state is not overwritten.
///
/// @author kongweiguang
fn refresh_cached_locales(root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
    root.preferences_panel
        .update(cx, |panel, cx| panel.refresh_locale(window, cx));

    for files in root.files_pane.iter().chain(root.sftp_panel.iter()) {
        files.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    for files in root.workspace_files.files_panes() {
        files.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    if let Some(editor) = root.file_editor_workspace.clone() {
        editor.update(cx, |workspace, cx| workspace.refresh_locale(window, cx));
    }
    if let Some(commands) = root.commands_view.clone() {
        commands.update(cx, |view, cx| view.refresh_locale(window, cx));
    }
    if let Some(logs) = root.logs_view.clone() {
        logs.update(cx, |view, cx| view.refresh_locale(window, cx));
    }
    if let Some(connections) = root.connections_panel.clone() {
        connections.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    if let Some(navigation) = root.host_navigation.clone() {
        navigation.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
    if let Some(agents) = root.agents_panel.clone() {
        agents.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }

    let operations = root
        .tool_rail_operations_views
        .values()
        .cloned()
        .chain(root.operations_view.clone())
        .collect::<Vec<_>>();
    for view in operations {
        view.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }

    let terminal_tools = root
        .workspace_tools
        .values()
        .cloned()
        .chain(root.agent_terminal_tools.clone())
        .collect::<Vec<_>>();
    for view in terminal_tools {
        view.update(cx, |panel, cx| panel.refresh_locale(window, cx));
    }
}

/// Updates the native window composition surface based on the current theme materials (
/// opaque/transparent/systematic blurring). The platform-level updates are only performed when
/// there are actual changes to the target appearance. This prevents unnecessary interruptions to
/// the DWM/SWCA/AppKit process during operations such as adjusting transparency sliders or
/// modifying irrelevant settings.
///
/// @author kongweiguang
pub(super) fn apply_window_background_appearance(
    window: &mut Window,
    materials: crate::theme::BackgroundMaterials,
) {
    if window.background_appearance() != materials.window_background {
        window.set_background_appearance(materials.window_background);
    }
}

/// When used for multi-window real-time previewing, align the global material projections across
/// inactive windows. In a single-window environment, this approach requires zero overhead. The
/// global material is only updated when it crosses the `Opaque / Blurred / Transparent` boundary,
/// and the current window has not yet synchronized with the next frame’s updates to the platform
/// surface.
///
/// @author kongweiguang
pub(super) fn sync_window_background_appearance_deferred(
    window: &mut Window,
    materials: crate::theme::BackgroundMaterials,
    cx: &mut Context<RootView>,
) {
    let target = materials.window_background;
    if window.background_appearance() != target {
        window.defer(cx, move |window, _| {
            if window.background_appearance() != target {
                window.set_background_appearance(target);
            }
        });
    }
}

/// Let Root read the same density metrics during the layout process; set a clear default value for compactness when it has not been loaded yet.
pub(crate) fn interface_density_metrics(root: &RootView) -> InterfaceDensityMetrics {
    interface_density_metrics_from_snapshot(root.settings_snapshot.as_ref())
}

/// Lazy loading and tag restoration use the currently confirmed settings. When there is no snapshot, it will be consistent with the default density of the product, and the display values of old entities will not be reused.
///
/// @author kongweiguang
pub(super) fn current_interface_density(root: &RootView) -> InterfaceDensity {
    root.settings_snapshot
        .as_ref()
        .map(|snapshot| snapshot.interface_density)
        .unwrap_or(InterfaceDensity::Compact)
}

/// Map the persistence density only to the actual spacing/height values. This eliminates the need for pages or panels to maintain separate sets of thresholds.
fn interface_density_metrics_from_snapshot(
    snapshot: Option<&SettingsSnapshot>,
) -> InterfaceDensityMetrics {
    InterfaceDensityMetrics::from_density(
        snapshot
            .map(|settings| settings.interface_density)
            .unwrap_or_default(),
    )
}

/// Generate background drawing settings from the snapshot saved at the Root level; do not guess the user configuration during the first read operation.
pub(super) fn background_settings(root: &RootView) -> Option<TerminalBackgroundSettings> {
    background_settings_from_snapshot(root.settings_snapshot.as_ref())
}

/// Generate key and mouse strategies based on the snapshot saved from the Root; before loading, let the default behavior of the workbench take care of it.
pub(super) fn interaction_policy(root: &RootView) -> Option<TerminalInteractionPolicy> {
    interaction_policy_from_snapshot(root.settings_snapshot.as_ref())
}

/// The keywords are refreshed for each pane only from the already loaded snapshots; failure notifications and old rules are still managed by the tool's backend.
///
/// @author kongweiguang
pub(super) fn refresh_keyword_rules(
    root: &mut RootView,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let Some(rules) = root
        .settings_snapshot
        .as_ref()
        .map(|snapshot| snapshot.terminal.keyword_highlights.clone())
    else {
        return;
    };
    let theme_mode = root.theme_mode;
    let appearance = window.appearance();
    let tools = root
        .workspace_tools
        .values()
        .cloned()
        .chain(root.agent_terminal_tools.clone())
        .collect::<Vec<_>>();
    for tools in tools {
        tools.update(cx, |tools, cx| {
            // The view presents a deduplicated safe error and retains its last valid matcher.
            let _ = tools.update_keyword_rules(rules.clone(), theme_mode, appearance, cx);
        });
    }
    root.sync_all_terminal_pane_views(cx);
}

/// The projection settings are set up specifically to ensure that the state before testing is consistent with the image parameters.
fn background_settings_from_snapshot(
    snapshot: Option<&SettingsSnapshot>,
) -> Option<TerminalBackgroundSettings> {
    snapshot.map(TerminalBackgroundSettings::from_snapshot)
}

/// The projection setting ensures that both the Root and terminal processes use the same interaction strategy for input processing.
fn interaction_policy_from_snapshot(
    snapshot: Option<&SettingsSnapshot>,
) -> Option<TerminalInteractionPolicy> {
    snapshot.map(TerminalInteractionPolicy::from_snapshot)
}

#[cfg(test)]
#[path = "../../tests/unit/root_preferences.rs"]
mod tests;

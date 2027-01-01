//! The Root setting for the snapshot projection involves pure logistic regression testing.
//!
//! @author kongweiguang

use kerminal_application::preferences::{
    AppColorScheme, BackgroundFit, InterfaceDensity, InterfaceLanguage, SettingsSnapshot,
    TerminalColorScheme, TerminalCursorStyle, TerminalFontWeight, TerminalRightClickBehavior,
    ThemeMode,
};

use crate::{
    root::preferences::{
        InterfaceDensityMetrics, RuntimePreferences, appearance_only_update,
        apply_notification_settings, background_settings_from_snapshot,
        interaction_policy_from_snapshot, interface_density_metrics_from_snapshot,
        terminal_interaction_only_update, workbench_layout_only_update,
    },
    terminal_background::TerminalBackgroundSettings,
    terminal_interaction::TerminalInteractionPolicy,
    theme::BackgroundMaterialSettings,
};

/// The notification port only records successful transmissions. This allows the setting to prevent native system notifications from being triggered during projection tests.
struct TestNotificationPort;

#[async_trait::async_trait]
impl kerminal_application::platform::NotificationPort for TestNotificationPort {
    /// There is no need for system notifications during the verification process. You can simply receive a confirmation of the acceptance result, thereby determining the actual filtering path.
    ///
    /// @author kongweiguang
    async fn send(
        &self,
        _payload: kerminal_application::platform::NotificationPayload,
    ) -> kerminal_application::AppResult<()> {
        Ok(())
    }
}

/// The thresholds and alerting settings in the snapshot will take effect immediately. To enter the read-only recovery mode, it is necessary to clear the old policies and disable notifications.
///
/// @author kongweiguang
#[tokio::test]
async fn terminal_notification_settings_apply_and_fail_closed_in_recovery() {
    use kerminal_application::{
        platform::{
            DesktopNotificationEvent, DesktopNotificationService, NotificationDisposition,
            WindowVisibility,
        },
        preferences::settings::TerminalBellMode,
    };
    use kerminal_domain::{identity::SessionId, preferences::ConfigurationMode};
    use std::sync::Arc;

    let mut snapshot = SettingsSnapshot::default();
    snapshot.desktop_notifications.enabled = true;
    snapshot.desktop_notifications.throttle_ms = 0;
    snapshot.terminal.bell_mode = TerminalBellMode::Notification;
    snapshot.terminal.background_command_notify_seconds = 5;
    let service = DesktopNotificationService::new(
        Arc::new(TestNotificationPort),
        snapshot.desktop_notifications,
    );
    apply_notification_settings(&service, &snapshot, ConfigurationMode::ReadWrite)
        .expect("apply settings");
    let command = |duration_ms| DesktopNotificationEvent::TerminalCommandCompleted {
        session_id: SessionId::new(),
        exit_code: Some(0),
        duration_ms,
    };
    let bell = || DesktopNotificationEvent::TerminalBell {
        session_id: SessionId::new(),
    };
    assert_eq!(
        service
            .notify(command(4_999), WindowVisibility::Hidden)
            .await
            .expect("short"),
        NotificationDisposition::Disabled
    );
    assert_eq!(
        service
            .notify(command(5_000), WindowVisibility::Hidden)
            .await
            .expect("threshold"),
        NotificationDisposition::Submitted
    );
    assert_eq!(
        service
            .notify(bell(), WindowVisibility::Hidden)
            .await
            .expect("bell"),
        NotificationDisposition::Submitted
    );
    snapshot.terminal.bell_mode = TerminalBellMode::Visual;
    snapshot.terminal.background_command_notify_seconds = 0;
    apply_notification_settings(&service, &snapshot, ConfigurationMode::ReadWrite)
        .expect("updated settings");
    assert_eq!(
        service
            .notify(bell(), WindowVisibility::Hidden)
            .await
            .expect("visual"),
        NotificationDisposition::Disabled
    );
    assert_eq!(
        service
            .notify(command(100_000), WindowVisibility::Hidden)
            .await
            .expect("disabled"),
        NotificationDisposition::Disabled
    );
    snapshot.terminal.bell_mode = TerminalBellMode::Notification;
    apply_notification_settings(&service, &snapshot, ConfigurationMode::ReadOnlyRecovery)
        .expect("recovery");
    assert_eq!(
        service
            .notify(bell(), WindowVisibility::Hidden)
            .await
            .expect("recovery bell"),
        NotificationDisposition::Disabled
    );
    apply_notification_settings(&service, &snapshot, ConfigurationMode::ReadWrite)
        .expect("restored");
    assert_eq!(
        service
            .notify(bell(), WindowVisibility::Hidden)
            .await
            .expect("restored bell"),
        NotificationDisposition::Submitted
    );
}

/// Folding and dragging share the same layout for saving snapshots. Snapshot uploads cannot reconfigure the terminal or make the right rail a new target.
///
/// @author kongweiguang
#[test]
fn workbench_layout_changes_and_save_echoes_do_not_reapply_runtime_settings() {
    use kerminal_application::preferences::ToolRailToolId;

    let baseline = SettingsSnapshot::default();
    assert!(!workbench_layout_only_update(None, &baseline));
    assert!(workbench_layout_only_update(Some(&baseline), &baseline));
    let mut next = baseline.clone();
    next.workbench_layout.host_sidebar_collapsed = true;
    next.workbench_layout.host_sidebar_width = 260;
    next.workbench_layout.bottom_panel_height = 300;
    next.workbench_layout
        .dock_panel_widths
        .insert(ToolRailToolId::Sftp, 400);
    assert!(workbench_layout_only_update(Some(&baseline), &next));

    next.terminal.font_size += 1;
    assert!(!workbench_layout_only_update(Some(&baseline), &next));
    next.terminal = baseline.terminal.clone();
    next.tool_rail
        .hidden
        .push(kerminal_application::preferences::ToolbarItemId::Tool(
            ToolRailToolId::Sftp,
        ));
    assert!(!workbench_layout_only_update(Some(&baseline), &next));
}

/// The real-time settings allow for skipping any side effects that may occur during the rendering process. Independent changes to colors, transparency, and background materials will not cause any rearrangements or failures in the rendering process.
///
/// @author kongweiguang
#[test]
fn application_palette_changes_and_save_echoes_use_presentation_only_path() {
    let baseline = SettingsSnapshot::default();
    assert!(!appearance_only_update(None, &baseline));
    assert!(appearance_only_update(Some(&baseline), &baseline));
    for scheme in AppColorScheme::ALL {
        let mut next = baseline.clone();
        next.app_color_scheme = scheme;
        assert!(appearance_only_update(Some(&baseline), &next));
        assert_eq!(next.terminal, baseline.terminal);
    }
    let mut translucent = baseline.clone();
    translucent.window_opacity = 68;
    translucent.window_backdrop = kerminal_application::preferences::WindowBackdrop::Transparent;
    assert!(appearance_only_update(Some(&baseline), &translucent));
}

/// The appearance must change simultaneously with any real-time settings. It’s essential to maintain a complete projection without missing any fonts, color schemes, lighting effects, or other business-specific preferences.
///
/// @author kongweiguang
#[test]
fn palette_change_does_not_hide_other_runtime_changes() {
    let baseline = SettingsSnapshot::default();
    let mut next = baseline.clone();
    next.app_color_scheme = AppColorScheme::Claude;
    for changed in [
        SettingsSnapshot {
            theme_mode: ThemeMode::Light,
            ..next.clone()
        },
        SettingsSnapshot {
            interface_density: InterfaceDensity::Spacious,
            ..next.clone()
        },
        SettingsSnapshot {
            interface_language: InterfaceLanguage::EnUs,
            ..next.clone()
        },
    ] {
        assert!(!appearance_only_update(Some(&baseline), &changed));
    }
    next.terminal.font_size += 1;
    assert!(!appearance_only_update(Some(&baseline), &next));
    next.terminal = baseline.terminal.clone();
    next.terminal.dark_color_scheme = TerminalColorScheme::TokyoNight;
    assert!(!appearance_only_update(Some(&baseline), &next));
    next.terminal = baseline.terminal.clone();
    next.keybindings.clear();
    assert!(!appearance_only_update(Some(&baseline), &next));
}

/// When only switching between pure interactive or tag-based behavior modes, the lightweight path should be used. Do not re-scan the font, and do not trigger any resizing of the terminal interface. In case of other changes, the full projection mode should be used instead.
///
/// @author kongweiguang
#[test]
fn terminal_interaction_flags_use_lightweight_projection_without_hiding_other_changes() {
    let baseline = SettingsSnapshot::default();
    assert!(!terminal_interaction_only_update(None, &baseline));
    assert!(terminal_interaction_only_update(Some(&baseline), &baseline));

    let mut next = baseline.clone();
    next.terminal.confirm_close_tab = !baseline.terminal.confirm_close_tab;
    next.terminal.show_tab_numbers = !baseline.terminal.show_tab_numbers;
    next.terminal.selection_copy = !baseline.terminal.selection_copy;
    next.terminal.confirm_multiline_paste = !baseline.terminal.confirm_multiline_paste;
    assert!(terminal_interaction_only_update(Some(&baseline), &next));

    next.terminal.font_size += 1;
    assert!(!terminal_interaction_only_update(Some(&baseline), &next));

    let mut with_bell = baseline.clone();
    with_bell.terminal.confirm_close_tab = false;
    with_bell.terminal.cursor_blink = !baseline.terminal.cursor_blink;
    assert!(!terminal_interaction_only_update(
        Some(&baseline),
        &with_bell
    ));
}

/// The appearance only changes between light and dark versions of the same theme. The existing independent theme settings cannot override the current theme configuration.
/// @author kongweiguang
#[test]
fn terminal_palette_selection_keeps_theme_identity_across_appearances() {
    let mut snapshot = SettingsSnapshot::default();
    snapshot.terminal.color_scheme = TerminalColorScheme::Solarized;
    snapshot.terminal.light_color_scheme = TerminalColorScheme::Github;
    snapshot.terminal.dark_color_scheme = TerminalColorScheme::TokyoNight;
    for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
        snapshot.theme_mode = mode;
        assert_eq!(
            RuntimePreferences::from_snapshot(&snapshot, &[]).terminal_color_scheme,
            TerminalColorScheme::Solarized
        );
    }
}

/// Use a clear list of available GPUI fonts to ensure that the snapshot skips those preferred fonts that are not installed, and then project all other running fields together.
///
/// @author kongweiguang
#[test]
fn runtime_preferences_project_theme_locale_and_terminal_values() {
    let mut snapshot = SettingsSnapshot {
        theme_mode: ThemeMode::Light,
        interface_language: InterfaceLanguage::EnUs,
        ..SettingsSnapshot::default()
    };
    snapshot.terminal.color_scheme = TerminalColorScheme::Solarized;
    snapshot.terminal.font_family = "JetBrains Mono, Consolas".to_owned();
    snapshot.terminal.font_size = 18;
    snapshot.terminal.font_weight = TerminalFontWeight::Medium;
    snapshot.terminal.line_height = 1.4;
    snapshot.terminal.cursor_style = TerminalCursorStyle::Bar;
    snapshot.terminal.cursor_blink = false;
    snapshot.terminal.scrollback = 12_345;

    let installed_font_families = ["Consolas"].map(str::to_owned);
    let runtime = RuntimePreferences::from_snapshot(&snapshot, &installed_font_families);

    assert_eq!(runtime.theme_mode, ThemeMode::Light);
    assert_eq!(runtime.interface_language, InterfaceLanguage::EnUs);
    assert_eq!(
        runtime.terminal_color_scheme,
        TerminalColorScheme::Solarized
    );
    assert_eq!(runtime.terminal_scrollback, 12_345);
    assert!(!runtime.cursor_blink_enabled);
    assert_eq!(runtime.terminal_metrics.font_family.to_string(), "Consolas");
    assert!(
        installed_font_families
            .iter()
            .any(|family| family.as_str() == runtime.terminal_metrics.font_family.as_ref())
    );
    assert_eq!(runtime.terminal_metrics.font_size, 18.0);
    assert!((runtime.terminal_metrics.line_height - 25.2).abs() < 0.001);
    assert_eq!(
        runtime.terminal_metrics.font_weight,
        TerminalFontWeight::Medium
    );
    assert_eq!(
        runtime.terminal_metrics.cursor_style,
        TerminalCursorStyle::Bar
    );
}

/// During the initial configuration, do not manipulate background settings or mouse keyboard controls. This ensures that any temporary missing values are not overwritten by default settings in the dashboard.
#[test]
fn derived_settings_are_absent_until_a_snapshot_is_loaded() {
    assert!(background_settings_from_snapshot(None).is_none());
    assert!(interaction_policy_from_snapshot(None).is_none());
}

/// The background rendering and event policies reuse the same snapshot settings. Right-clicking on tags and their serial numbers is performed through actual Canvas and Tab interfaces. No dead getter images are retained.
///
/// @author kongweiguang
#[test]
fn background_and_interaction_getters_share_snapshot_projection() {
    let mut snapshot = SettingsSnapshot {
        background_enabled: true,
        background_fit: BackgroundFit::Tile,
        background_image_path: "assets/terminal.png".to_owned(),
        background_opacity: 73,
        ..SettingsSnapshot::default()
    };
    snapshot.terminal.mac_option_is_meta = true;
    snapshot.terminal.right_click_behavior = TerminalRightClickBehavior::Paste;
    snapshot.terminal.selection_copy = true;
    snapshot.terminal.show_command_block_rail = false;
    snapshot.terminal.show_tab_numbers = true;

    let background = background_settings_from_snapshot(Some(&snapshot));
    let policy = interaction_policy_from_snapshot(Some(&snapshot));

    assert_eq!(
        background,
        Some(TerminalBackgroundSettings::from_snapshot(&snapshot))
    );
    assert_eq!(
        policy,
        Some(TerminalInteractionPolicy::from_snapshot(&snapshot))
    );
    let policy = policy.expect("snapshot must produce an interaction policy");
    assert!(policy.mac_option_is_meta());
    assert!(policy.copy_on_selection());
    assert!(!policy.command_block_rail_visible(true));
}

/// The change in density requires adjustments to the workspace spacing and bar height. The default values remain for a compact layout.
///
/// @author kongweiguang
#[test]
fn interface_density_projects_real_spacing_and_height_metrics() {
    let compact = interface_density_metrics_from_snapshot(None);
    let comfortable_settings = SettingsSnapshot {
        interface_density: InterfaceDensity::Comfortable,
        ..SettingsSnapshot::default()
    };
    let comfortable = interface_density_metrics_from_snapshot(Some(&comfortable_settings));
    let spacious_settings = SettingsSnapshot {
        interface_density: InterfaceDensity::Spacious,
        ..SettingsSnapshot::default()
    };
    let spacious = interface_density_metrics_from_snapshot(Some(&spacious_settings));

    assert_eq!(
        compact,
        InterfaceDensityMetrics::from_density(InterfaceDensity::Compact)
    );
    assert!(compact.sidebar_padding < comfortable.sidebar_padding);
    assert!(comfortable.sidebar_padding < spacious.sidebar_padding);
    assert!(compact.item_gap < comfortable.item_gap);
    assert!(comfortable.item_gap < spacious.item_gap);
    assert!(compact.item_padding_x < comfortable.item_padding_x);
    assert!(comfortable.item_padding_x < spacious.item_padding_x);
    assert!(compact.item_padding_y < comfortable.item_padding_y);
    assert!(comfortable.item_padding_y < spacious.item_padding_y);
    assert!(compact.tab_bar_height < comfortable.tab_bar_height);
    assert!(comfortable.tab_bar_height < spacious.tab_bar_height);
    assert!(compact.status_bar_height < comfortable.status_bar_height);
    assert!(comfortable.status_bar_height < spacious.status_bar_height);
    assert!(compact.tool_rail_padding_y < comfortable.tool_rail_padding_y);
    assert!(comfortable.tool_rail_padding_y < spacious.tool_rail_padding_y);
}

/// After the original background coefficients are normalized, complex projections can be performed more smoothly. This helps to avoid retaining the second state of the alpha algorithm used for maintaining colors in old windows.
/// @author kongweiguang
#[test]
fn background_material_settings_normalize_and_remain_idempotent() {
    let mut snapshot = SettingsSnapshot {
        window_opacity: 60,
        background_enabled: true,
        background_opacity: 45,
        background_image_path: "C:/wallpaper.png".to_owned(),
        ..SettingsSnapshot::default()
    };

    let projected = BackgroundMaterialSettings::from_snapshot(&snapshot);
    assert_ne!(projected, BackgroundMaterialSettings::default());
    assert_eq!(
        projected,
        BackgroundMaterialSettings::from_snapshot(&snapshot)
    );

    snapshot.window_opacity = 101;
    let over_limit = BackgroundMaterialSettings::from_snapshot(&snapshot);
    snapshot.window_opacity = 100;
    assert_eq!(
        over_limit,
        BackgroundMaterialSettings::from_snapshot(&snapshot)
    );

    snapshot.window_opacity = 1;
    let under_limit = BackgroundMaterialSettings::from_snapshot(&snapshot);
    snapshot.window_opacity = 35;
    assert_eq!(
        under_limit,
        BackgroundMaterialSettings::from_snapshot(&snapshot)
    );
}

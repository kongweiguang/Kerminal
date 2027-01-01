//! The custom terminal color palette must support both color rendering capabilities and OSC color name querying functions.
//!
//! @author kongweiguang

use gpui_kit::WindowAppearance;
use kerminal_application::preferences::{
    SettingsSnapshot, ThemeMode, settings::CustomTerminalColorScheme,
};
use kerminal_terminal::snapshot::{TerminalColor, TerminalRgb};

use crate::theme::{terminal_palette_for_mode, terminal_palette_for_settings};

/// The custom color palette uses the same set of semantic colors as well as ANSI colors, whether in light or dark tones, or when following the system’s settings.
///
/// @author kongweiguang
#[test]
fn custom_palette_drives_rendering_and_osc_named_colors() {
    let mut settings = SettingsSnapshot::default();
    settings.terminal.custom_color_scheme_id = Some("custom".into());
    settings
        .terminal
        .custom_color_schemes
        .push(CustomTerminalColorScheme {
            id: "custom".into(),
            name: "Custom".into(),
            foreground: "#112233".into(),
            background: "#445566".into(),
            cursor: "#778899".into(),
            ansi: std::array::from_fn(|_| "#abcdef".into()),
        });
    for (mode, appearance) in [
        (ThemeMode::Light, WindowAppearance::Dark),
        (ThemeMode::Dark, WindowAppearance::Light),
        (ThemeMode::System, WindowAppearance::Light),
        (ThemeMode::System, WindowAppearance::Dark),
    ] {
        let palette = terminal_palette_for_settings(appearance, mode, &settings.terminal);
        assert_eq!(
            palette.resolve(TerminalColor::DefaultForeground),
            TerminalRgb::new(0x11, 0x22, 0x33)
        );
        assert_eq!(
            palette.named_index(256),
            Some(TerminalRgb::new(0x11, 0x22, 0x33))
        );
        assert_eq!(
            palette.named_index(257),
            Some(TerminalRgb::new(0x44, 0x55, 0x66))
        );
        assert_eq!(
            palette.named_index(258),
            Some(TerminalRgb::new(0x77, 0x88, 0x99))
        );
        assert_eq!(
            palette.resolve(TerminalColor::Ansi(4)),
            TerminalRgb::new(0xab, 0xcd, 0xef)
        );
    }
}

/// When the custom reference is invalid, the default color palette is used instead, to avoid mixing different themes during render and query processes.
///
/// @author kongweiguang
#[test]
fn missing_custom_palette_falls_back_to_preset() {
    let mut settings = SettingsSnapshot::default();
    settings.terminal.custom_color_scheme_id = Some("missing".into());
    let actual = terminal_palette_for_settings(
        WindowAppearance::Light,
        ThemeMode::System,
        &settings.terminal,
    );
    let preset = terminal_palette_for_mode(
        WindowAppearance::Light,
        ThemeMode::System,
        settings.terminal.color_scheme,
    );
    assert_eq!(actual, preset);
}

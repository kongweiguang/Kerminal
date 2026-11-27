//! 自定义终端色盘必须同时服务绘制和 OSC 命名色查询。
//!
//! @author kongweiguang

use gpui_kit::WindowAppearance;
use kerminal_application::preferences::{
    SettingsSnapshot, ThemeMode, settings::CustomTerminalColorScheme,
};
use kerminal_terminal::snapshot::{TerminalColor, TerminalRgb};

use crate::theme::{terminal_palette_for_mode, terminal_palette_for_settings};

/// 自定义色盘在浅色、深色和跟随系统时使用同一份语义色与 ANSI 色。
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

/// 自定义引用无效时整体回退预置色盘，避免渲染和查询混用不同主题。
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

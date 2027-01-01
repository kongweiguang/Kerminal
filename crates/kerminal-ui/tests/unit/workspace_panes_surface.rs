//! Split pane card surface style regression: In the active state, it is only distinguished by stroke drawing. No color masks should be applied over the pane shell.
//!
//! @author kongweiguang

use gpui_kit::WindowAppearance;
use kerminal_application::preferences::{AppColorScheme, ThemeMode};

use super::PaneSurfaceStyle;
use crate::theme::ThemeTokens;

/// For both light and dark colors, the activated state only involves a 1px thick dashed line. The background color is still determined by the header and the main text respectively.
#[test]
fn active_pane_adds_subtle_border_without_overlay_surface() {
    for appearance in [WindowAppearance::Light, WindowAppearance::Dark] {
        let theme =
            ThemeTokens::for_scheme(appearance, ThemeMode::System, AppColorScheme::Kerminal);
        let active = PaneSurfaceStyle::resolve(theme, true);
        let inactive = PaneSurfaceStyle::resolve(theme, false);

        assert_eq!(active.border, theme.accent.opacity(0.55));
        assert_eq!(inactive.border, theme.border);
        assert_ne!(active.border, inactive.border);
        // The 1px outer border is determined by the border_1() function in render_pane. The style parameters no longer include any background colors or variable line widths.
    }
}

/// Below the transparent window or wallpaper, the animated border remains visible and can be distinguished from the non-animated borders.
#[test]
fn translucent_workspace_keeps_distinct_active_pane_border() {
    let mut theme = ThemeTokens::for_scheme(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        AppColorScheme::Kerminal,
    );
    theme.materials.workspace = theme.materials.workspace.opacity(0.42);
    theme.materials.panel = theme.materials.panel.opacity(0.9);

    let active = PaneSurfaceStyle::resolve(theme, true);
    let inactive = PaneSurfaceStyle::resolve(theme, false);

    assert_eq!(active.border, theme.accent.opacity(0.55));
    assert_eq!(inactive.border, theme.border);
    assert_ne!(active.border, inactive.border);
}

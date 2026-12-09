//! 分屏卡片表面样式回归：激活态只通过描边区分，不得在 pane 外壳叠底色蒙版。
//!
//! @author kongweiguang

use gpui_kit::WindowAppearance;
use kerminal_application::preferences::{AppColorScheme, ThemeMode};

use super::PaneSurfaceStyle;
use crate::theme::ThemeTokens;

/// 浅色和深色下激活态只切换为 1px 淡强调描边，底色由页头与终端正文各自绘制。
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
        // 1px 外框由 render_pane 的 border_1() 固定，样式解析不再携带底色或可漂移的线宽。
    }
}

/// 透明窗口或壁纸下，激活态描边仍保持清晰且与非激活边框可区分。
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

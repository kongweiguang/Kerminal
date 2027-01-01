//! Regression tests for the app palette, Kit projection, and terminal independence.
//!
//! @author kongweiguang

use gpui_kit::{Hsla, Rgba, WindowAppearance};
use kerminal_application::preferences::{AppColorScheme, TerminalColorScheme, ThemeMode};
use kerminal_terminal::snapshot::{TerminalPalette, TerminalRgb};

use super::terminal::{contrast_ratio, relative_luminance, terminal_selection_style};
use super::{ThemeTokens, terminal_palette_for_mode};

/// Measures true contrast in linear RGB; transparent colors are composited onto the given surface first.
///
/// @author kongweiguang
fn contrast(foreground: Hsla, background: Hsla, surface: Hsla) -> f32 {
    let surface = Rgba::from(surface);
    let background = surface.blend(Rgba::from(background));
    let foreground = background.blend(Rgba::from(foreground));
    let luminance = |color: Rgba| {
        let linear = |value: f32| {
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    };
    let a = luminance(foreground);
    let b = luminance(background);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Every light and dark appearance meets the minimum contrast for normal text, accent text, buttons, and input borders.
///
/// @author kongweiguang
#[test]
fn palettes_keep_text_and_control_contrast() {
    for scheme in AppColorScheme::ALL {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let theme = ThemeTokens::for_scheme(WindowAppearance::Dark, mode, scheme);
            for background in [
                theme.background,
                theme.sidebar,
                theme.panel,
                theme.secondary,
                theme.hover,
            ] {
                for foreground in [theme.foreground, theme.muted, theme.accent] {
                    let ratio = contrast(foreground, background, theme.panel);
                    assert!(ratio >= 4.5, "{scheme:?} {mode:?}: text contrast {ratio}");
                }
            }
            for background in [theme.primary, theme.primary_hover, theme.selected] {
                let foreground = if background == theme.selected {
                    theme.selected_foreground
                } else {
                    theme.primary_foreground
                };
                let ratio = contrast(foreground, background, theme.panel);
                assert!(
                    ratio >= 4.5,
                    "{scheme:?} {mode:?}: selection contrast {ratio}"
                );
            }
            let ratio = contrast(theme.strong_border(), theme.panel, theme.panel);
            assert!(
                ratio >= 3.0,
                "{scheme:?} {mode:?}: input border contrast {ratio}"
            );
            for background in [theme.accent, theme.surface_selected(), theme.panel] {
                let ratio = contrast(theme.foreground_on(background), background, theme.panel);
                assert!(
                    ratio >= 4.5,
                    "{scheme:?} {mode:?}: highlight contrast {ratio}"
                );
            }
        }
    }
}

/// Explicit modes ignore system brightness; the system mode only switches between light and dark variants of the same palette.
///
/// @author kongweiguang
#[test]
fn system_appearance_preserves_the_selected_palette() {
    for scheme in AppColorScheme::ALL {
        let dark = ThemeTokens::for_scheme(WindowAppearance::Light, ThemeMode::Dark, scheme);
        let light = ThemeTokens::for_scheme(WindowAppearance::Dark, ThemeMode::Light, scheme);
        assert_ne!(dark.background, light.background);
        assert_eq!(
            dark.background,
            ThemeTokens::for_scheme(WindowAppearance::Dark, ThemeMode::System, scheme).background
        );
        assert_eq!(
            dark.background,
            ThemeTokens::for_scheme(WindowAppearance::VibrantDark, ThemeMode::System, scheme)
                .background
        );
        assert_eq!(
            light.background,
            ThemeTokens::for_scheme(WindowAppearance::Light, ThemeMode::System, scheme).background
        );
        assert_eq!(
            light.background,
            ThemeTokens::for_scheme(WindowAppearance::VibrantLight, ThemeMode::System, scheme)
                .background
        );
        let workbench = dark.for_workbench();
        let tool = dark.for_tool_panel();
        let settings = dark.for_settings();
        assert_eq!(workbench.background, tool.background);
        assert_eq!(tool.accent, settings.accent);
        assert_eq!(tool.foreground, settings.foreground);
    }
}

/// All named schemes must render distinct app palettes, so the settings option never changes only the label.
///
/// @author kongweiguang
#[test]
fn palette_families_have_distinct_visible_colors() {
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        for (index, scheme) in AppColorScheme::ALL.iter().enumerate() {
            let left = ThemeTokens::for_scheme(WindowAppearance::Dark, mode, *scheme);
            for other in AppColorScheme::ALL.iter().skip(index + 1) {
                let right = ThemeTokens::for_scheme(WindowAppearance::Dark, mode, *other);
                assert!(
                    left.background != right.background || left.accent != right.accent,
                    "{scheme:?} and {other:?} have identical visible colors"
                );
            }
        }
    }
}

/// A global theme update preserves the palette after system brightness changes and syncs Kit, custom-painted areas, and independent terminal palettes.
/// The line-number gutter and body must share one source, preventing editor highlight surfaces from keeping the old theme after switching.
///
/// @author kongweiguang
#[gpui_kit::test]
fn runtime_theme_switch_keeps_kit_and_views_in_sync(app: &mut gpui_kit::TestAppContext) {
    use gpui_kit::component::Theme as KitTheme;
    use gpui_kit::{Context, IntoElement, Render, Window, div};

    struct ThemeHarness;
    impl Render for ThemeHarness {
        /// The empty view only provides a real window and Context; theme behavior still goes through the production update entry.
        ///
        /// @author kongweiguang
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    app.update(crate::init);
    let (view, visual) = app.add_window_view(|_, _| ThemeHarness);
    visual.update(|window, app| {
        view.update(app, |_, cx| {
            let terminal = terminal_palette_for_mode(
                WindowAppearance::Dark,
                ThemeMode::System,
                TerminalColorScheme::TokyoNight,
            );
            for scheme in AppColorScheme::ALL {
                super::apply_app_theme(ThemeMode::System, scheme, WindowAppearance::Dark, cx);
                let expected =
                    ThemeTokens::for_scheme(WindowAppearance::Dark, ThemeMode::System, scheme);
                let current = ThemeTokens::current(window, cx);
                assert_eq!(current.panel, expected.panel);
                assert_eq!(KitTheme::global(cx).colors.primary, expected.primary);
                assert_eq!(KitTheme::global(cx).colors.popover, expected.panel);
                assert_eq!(KitTheme::global(cx).colors.slider_bar, expected.primary);
                assert_eq!(KitTheme::global(cx).colors.switch, expected.border);
                assert!(
                    contrast(
                        KitTheme::global(cx).colors.slider_thumb,
                        KitTheme::global(cx).colors.slider_bar,
                        expected.panel,
                    ) >= 4.5,
                    "{scheme:?} dark: slider thumb must stay distinct on slider bar"
                );
                assert!(
                    contrast(
                        KitTheme::global(cx).colors.switch_thumb,
                        KitTheme::global(cx).colors.switch,
                        expected.panel,
                    ) >= 1.4,
                    "{scheme:?} dark: unchecked switch track must stay distinct from thumb"
                );
                assert!(
                    contrast(
                        KitTheme::global(cx).colors.switch,
                        expected.panel,
                        expected.panel,
                    ) >= 1.25,
                    "{scheme:?} dark: unchecked switch track must stay distinct from panel"
                );
                for surface in [expected.background, expected.panel] {
                    let selection_contrast =
                        contrast(KitTheme::global(cx).colors.selection, surface, surface);
                    assert!(
                        (1.35..=2.0).contains(&selection_contrast),
                        "{scheme:?} dark: text selection contrast {selection_contrast}"
                    );
                    assert!(
                        contrast(
                            expected.foreground,
                            KitTheme::global(cx).colors.selection,
                            surface,
                        ) >= 4.5,
                        "{scheme:?} dark: selected text must stay readable"
                    );
                }
                assert!(
                    KitTheme::global(cx).colors.scrollbar_thumb_hover.a
                        > KitTheme::global(cx).colors.scrollbar_thumb.a,
                    "{scheme:?} dark: scrollbar thumb hover must be stronger than resting thumb"
                );
                assert_eq!(KitTheme::global(cx).colors.caret, expected.accent);
                assert_eq!(KitTheme::global(cx).colors.button_danger, expected.error);
                let editor = &KitTheme::global(cx).highlight_theme.style;
                assert_eq!(editor.editor_background, Some(expected.code_surface()));
                assert_eq!(editor.editor_gutter_background, editor.editor_background);
                assert_eq!(editor.editor_active_line, Some(expected.surface_hover()));
                assert_eq!(editor.editor_line_number, Some(expected.muted));
                assert_eq!(editor.editor_active_line_number, Some(expected.foreground));
                assert_eq!(
                    terminal,
                    terminal_palette_for_mode(
                        WindowAppearance::Dark,
                        ThemeMode::System,
                        TerminalColorScheme::TokyoNight
                    )
                );

                super::apply_theme_mode(ThemeMode::System, WindowAppearance::Light, cx);
                let expected =
                    ThemeTokens::for_scheme(WindowAppearance::Light, ThemeMode::System, scheme);
                assert_eq!(ThemeTokens::current(window, cx).panel, expected.panel);
                assert_eq!(KitTheme::global(cx).colors.primary, expected.primary);
                let colors = KitTheme::global(cx).colors;
                assert_eq!(colors.switch, expected.border);
                assert!(
                    contrast(colors.slider_thumb, colors.slider_bar, expected.panel) >= 4.5,
                    "{scheme:?} light: slider thumb must stay distinct on slider bar"
                );
                assert!(
                    contrast(colors.switch_thumb, colors.switch, expected.panel) >= 1.4,
                    "{scheme:?} light: unchecked switch track must stay distinct from thumb"
                );
                assert!(
                    contrast(colors.switch, expected.panel, expected.panel) >= 1.4,
                    "{scheme:?} light: unchecked switch track must stay visible on white panel"
                );
                for surface in [expected.background, expected.panel] {
                    let selection_contrast = contrast(colors.selection, surface, surface);
                    assert!(
                        (1.35..=2.0).contains(&selection_contrast),
                        "{scheme:?} light: text selection contrast {selection_contrast}"
                    );
                    assert!(
                        contrast(expected.foreground, colors.selection, surface) >= 4.5,
                        "{scheme:?} light: selected text must stay readable"
                    );
                }
                assert!(
                    colors.scrollbar_thumb_hover.a > colors.scrollbar_thumb.a,
                    "{scheme:?} light: scrollbar thumb hover must be stronger than resting thumb"
                );
                let editor = &KitTheme::global(cx).highlight_theme.style;
                assert_eq!(editor.editor_background, Some(expected.code_surface()));
                assert_eq!(editor.editor_gutter_background, editor.editor_background);
                assert_eq!(editor.editor_active_line, Some(expected.surface_hover()));
                assert_eq!(editor.editor_line_number, Some(expected.muted));
                for (foreground, backgrounds) in [
                    (
                        colors.danger_foreground,
                        [colors.danger, colors.danger_hover, colors.danger_active],
                    ),
                    (
                        colors.success_foreground,
                        [colors.success, colors.success_hover, colors.success_active],
                    ),
                    (
                        colors.warning_foreground,
                        [colors.warning, colors.warning_hover, colors.warning_active],
                    ),
                ] {
                    for background in backgrounds {
                        assert!(contrast(foreground, background, expected.panel) >= 4.5);
                    }
                }
            }
        });
    });
}

/// Brand green runs through accents, buttons, and selection states; the dark accent is desaturated so long sliders do not outrank terminal content visually.
///
/// @author kongweiguang
#[test]
fn kerminal_brand_uses_logo_green_in_both_appearances() {
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        let theme = ThemeTokens::for_scheme(WindowAppearance::Dark, mode, AppColorScheme::Kerminal);
        for color in [
            theme.accent,
            theme.primary,
            theme.primary_hover,
            theme.selected,
        ] {
            let rgb = Rgba::from(color);
            assert!(
                rgb.g > rgb.r && rgb.g > rgb.b,
                "Kerminal brand roles must remain green"
            );
        }
        if mode == ThemeMode::Dark {
            assert!(theme.accent.s < 0.5, "Dark emphasis should remain subdued");
        }
    }
}

/// Keeps at least 8 sRGB steps of difference after compositing the default material, preventing sidebar and center from becoming near-identical again.
/// This is the product floor for auxiliary-area hierarchy; WCAG contrast of text and key controls is covered by separate tests.
///
/// @author kongweiguang
#[test]
fn auxiliary_surfaces_remain_distinct_after_material_compositing() {
    for scheme in AppColorScheme::ALL {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let theme = ThemeTokens::for_scheme(WindowAppearance::Dark, mode, scheme);
            let center = Rgba::from(theme.background);
            assert_eq!(theme.tool_panel_surface, theme.sidebar);
            for surface in [theme.materials.chrome, theme.tool_panel_surface] {
                let actual = center.blend(Rgba::from(surface));
                let difference = (actual.r - center.r)
                    .abs()
                    .max((actual.g - center.g).abs())
                    .max((actual.b - center.b).abs());
                assert!(
                    difference >= 8.0 / 255.0,
                    "{scheme:?} {mode:?}: auxiliary surface merges into workspace ({difference})"
                );
            }
        }
    }
}

/// The selection background follows the brightness of the terminal palette itself, decoupled from the UI ThemeMode and cursor color, while guarding text readability.
///
/// @author kongweiguang
#[test]
fn terminal_selection_style_adapts_to_terminal_palette_without_cursor_or_ui_mode() {
    for scheme in [
        TerminalColorScheme::Kerminal,
        TerminalColorScheme::TokyoNight,
        TerminalColorScheme::Solarized,
        TerminalColorScheme::Github,
    ] {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let palette = terminal_palette_for_mode(WindowAppearance::Dark, mode, scheme);
            let style = terminal_selection_style(&palette);

            let selection_contrast = contrast_ratio(style.background, palette.background);
            assert!(
                (1.35..=2.0).contains(&selection_contrast),
                "{scheme:?} {mode:?}: selection contrast {selection_contrast}"
            );

            let background_luminance = relative_luminance(palette.background);
            let selection_luminance = relative_luminance(style.background);
            if mode == ThemeMode::Dark {
                assert!(
                    selection_luminance > background_luminance,
                    "{scheme:?}: dark selection should be lighter than terminal background"
                );
            } else {
                assert!(
                    selection_luminance < background_luminance,
                    "{scheme:?}: light selection should be darker than terminal background"
                );
            }

            // Keeps the ANSI color when the original foreground is clear enough; when a fallback is needed it must reach 4.5:1 body-text contrast.
            let resolved = style.foreground_for(palette.foreground);
            if resolved == palette.foreground {
                assert!(
                    contrast_ratio(resolved, style.background) >= 3.0,
                    "{scheme:?} {mode:?}: kept foreground lost contrast"
                );
            } else {
                assert!(
                    contrast_ratio(resolved, style.background) >= 4.5,
                    "{scheme:?} {mode:?}: fallback foreground lost contrast"
                );
            }

            // High-contrast ANSI/default foregrounds must be preserved as-is, preventing `foreground_for` from degenerating into "always fall back".
            let mut kept_high_contrast = 0;
            for color in std::iter::once(palette.foreground).chain(palette.ansi) {
                if contrast_ratio(color, style.background) >= 3.0 {
                    assert_eq!(style.foreground_for(color), color);
                    kept_high_contrast += 1;
                }
            }
            assert!(
                kept_high_contrast > 0,
                "{scheme:?} {mode:?}: no high-contrast color remained unchanged"
            );

            // An ANSI foreground nearly identical to the selection background must switch to the fallback color instead of staying invisible.
            let near_background = TerminalRgb::new(
                style.background.red.saturating_add(2),
                style.background.green.saturating_add(2),
                style.background.blue.saturating_add(2),
            );
            assert!(contrast_ratio(near_background, style.background) < 3.0);
            let fallback = style.foreground_for(near_background);
            assert_eq!(fallback, style.foreground_fallback);
            assert!(
                contrast_ratio(fallback, style.background) >= 4.5,
                "{scheme:?} {mode:?}: fallback is still unreadable"
            );

            // The cursor color never participates in the selection background, and degenerate foregrounds only fall back toward the black/white endpoints.
            let mut cursor_changed = palette;
            cursor_changed.cursor = if background_luminance < 0.5 {
                TerminalRgb::new(0xff, 0xff, 0xff)
            } else {
                TerminalRgb::new(0x00, 0x00, 0x00)
            };
            assert_eq!(
                terminal_selection_style(&cursor_changed).background,
                style.background,
                "{scheme:?} {mode:?}: selection background must not depend on cursor"
            );
        }
    }
}

/// Builds a palette overriding only default foreground/background/cursor, simulating the actual palette after OSC 10/11/12 overrides.
///
/// @author kongweiguang
fn palette_with(
    foreground: TerminalRgb,
    background: TerminalRgb,
    cursor: TerminalRgb,
) -> TerminalPalette {
    TerminalPalette::from_ansi(
        foreground,
        background,
        cursor,
        TerminalPalette::default().ansi,
    )
}

/// Generates neutral gray samples to precisely reproduce mid-gray backgrounds and near-identical foregrounds.
///
/// @author kongweiguang
fn gray(value: u8) -> TerminalRgb {
    TerminalRgb::new(value, value, value)
}

/// After OSC 11 overrides the background to mid-gray, the selection must remain visible and low-contrast default foregrounds must still get body-level fallback.
///
/// @author kongweiguang
#[test]
fn selection_style_handles_osc_overridden_mid_gray_background() {
    let palette = palette_with(gray(0xe4), gray(0x80), gray(0x80));
    let style = terminal_selection_style(&palette);

    let selection_contrast = contrast_ratio(style.background, palette.background);
    assert!(
        (1.35..=2.0).contains(&selection_contrast),
        "mid-gray selection contrast {selection_contrast}"
    );

    let resolved = style.foreground_for(palette.foreground);
    assert_eq!(resolved, style.foreground_fallback);
    assert!(
        contrast_ratio(resolved, style.background) >= 4.5,
        "mid-gray fallback contrast {}",
        contrast_ratio(resolved, style.background)
    );
    assert!(
        contrast_ratio(resolved, style.background)
            >= contrast_ratio(palette.foreground, palette.background),
        "fallback must not be less readable than the unselected default foreground"
    );
}

/// When foreground and background are nearly identical, the selection reference must not depend on cursor; both cursors must yield the same background.
///
/// @author kongweiguang
#[test]
fn selection_style_decouples_from_cursor_for_degenerate_palette() {
    let background = gray(0x66);
    let foreground = gray(0x6e);
    let white = terminal_selection_style(&palette_with(foreground, background, gray(0xff)));
    let black = terminal_selection_style(&palette_with(foreground, background, gray(0x00)));

    assert_eq!(white.background, black.background);
    let selection_contrast = contrast_ratio(white.background, background);
    assert!(
        (1.35..=2.0).contains(&selection_contrast),
        "degenerate selection contrast {selection_contrast}"
    );
    assert!(contrast_ratio(white.foreground_fallback, white.background) >= 4.5);
}

/// With foreground/background contrast around 1.32 (below the 1.35 floor), fall back to the black/white endpoints while remaining cursor-independent.
///
/// @author kongweiguang
#[test]
fn selection_style_uses_endpoint_when_foreground_candidate_below_minimum() {
    let background = gray(0x80);
    let foreground = gray(0x95);
    let foreground_contrast = contrast_ratio(foreground, background);
    assert!(
        (1.30..1.35).contains(&foreground_contrast),
        "fixture should sit below the 1.35 foreground candidate minimum: {foreground_contrast}"
    );

    let white_cursor = terminal_selection_style(&palette_with(foreground, background, gray(0xff)));
    let black_cursor = terminal_selection_style(&palette_with(foreground, background, gray(0x00)));
    assert_eq!(white_cursor.background, black_cursor.background);

    let selection_contrast = contrast_ratio(white_cursor.background, background);
    assert!(
        (1.35..=2.0).contains(&selection_contrast),
        "near-reference selection contrast {selection_contrast}"
    );
    let resolved = white_cursor.foreground_for(foreground);
    assert_eq!(resolved, white_cursor.foreground_fallback);
    assert!(contrast_ratio(resolved, white_cursor.background) >= 4.5);
}

/// The full grayscale background range must yield a recognizable selection, and a white/black cursor must not change the result.
///
/// @author kongweiguang
#[test]
fn selection_style_holds_contrast_across_all_gray_backgrounds() {
    for value in 0..=255_u16 {
        let background = gray(value as u8);
        let palette = palette_with(gray(0xe4), background, gray(0x80));
        let style = terminal_selection_style(&palette);

        let selection_contrast = contrast_ratio(style.background, background);
        assert!(
            (1.35..=2.0).contains(&selection_contrast),
            "gray {value}: selection contrast {selection_contrast}"
        );
        assert!(
            contrast_ratio(style.foreground_fallback, style.background) >= 4.5,
            "gray {value}: fallback contrast {}",
            contrast_ratio(style.foreground_fallback, style.background)
        );

        let white_cursor =
            terminal_selection_style(&palette_with(gray(0xe4), background, gray(0xff)));
        let black_cursor =
            terminal_selection_style(&palette_with(gray(0xe4), background, gray(0x00)));
        assert_eq!(style.background, white_cursor.background, "gray {value}");
        assert_eq!(style.background, black_cursor.background, "gray {value}");
    }
}

/// With foreground/background around 1.40 the candidate can still reach 1.35, so the darker foreground tone must be kept instead of switching to the white endpoint.
///
/// @author kongweiguang
#[test]
fn selection_style_keeps_reachable_foreground_hue_below_endpoint_target() {
    let background = gray(0x80);
    let foreground = gray(0x68);
    let foreground_contrast = contrast_ratio(foreground, background);
    assert!(
        (1.38..=1.42).contains(&foreground_contrast),
        "fixture should be close to 1.40: {foreground_contrast}"
    );

    let style = terminal_selection_style(&palette_with(foreground, background, gray(0x80)));
    let selection_contrast = contrast_ratio(style.background, background);
    assert!(
        (1.35..=2.0).contains(&selection_contrast),
        "near-1.40 selection contrast {selection_contrast}"
    );
    // Below 0.5 background brightness the endpoint is white; keeping the darker foreground direction proves the candidate path was taken.
    assert!(
        relative_luminance(style.background) < relative_luminance(background),
        "candidate path should keep the darker foreground direction"
    );
}

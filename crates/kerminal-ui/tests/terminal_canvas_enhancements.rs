//! Independent testing of the terminal font, color scheme, contrast, and enhanced coverage layer under the contract.
//!
//! @author kongweiguang

mod features {
    pub mod terminal_tools {
        pub mod selection {
            #[derive(Clone, Copy, Debug, Eq, PartialEq)]
            pub struct ViewportCell {
                pub row: u16,
                pub column: u16,
            }
        }
    }
}

/// The color panel module only requires visual brightness considerations. The testing process does not involve initializing any windows, and it also does not rely on the system’s theme settings.
///
/// @author kongweiguang
fn is_dark_appearance(appearance: gpui_kit::WindowAppearance) -> bool {
    matches!(
        appearance,
        gpui_kit::WindowAppearance::Dark | gpui_kit::WindowAppearance::VibrantDark
    )
}

#[path = "../src/theme/terminal.rs"]
#[allow(dead_code, reason = "本目标仅覆盖终端色盘和对比度")]
mod terminal;
#[path = "../src/terminal_metrics.rs"]
#[allow(dead_code, reason = "本目标验证不依赖窗口的字体度量")]
mod terminal_metrics;
mod theme {
    pub(crate) use crate::terminal::{TerminalSelectionStyle, enforce_minimum_contrast};
}
#[path = "../src/terminal_canvas/enhancements.rs"]
mod enhancements;
#[path = "../src/terminal_canvas/overlay.rs"]
#[allow(dead_code, reason = "本目标只需要真实覆盖层类型")]
mod overlay;
#[path = "../src/shell_arguments.rs"]
mod shell_arguments;
#[path = "../src/terminal_canvas/style.rs"]
#[allow(dead_code, reason = "本目标只覆盖文字对比度的应用")]
mod style;
#[path = "../src/terminal_clipboard.rs"]
#[allow(dead_code, reason = "路径编码测试不使用窗口状态提示")]
mod terminal_clipboard;

use std::sync::Arc;

use gpui_kit::{FontFeatures, Rgba, TextStyle, WindowAppearance};
use kerminal_application::preferences::{
    TerminalSettings, ThemeMode, settings::CustomTerminalColorScheme,
};
use kerminal_terminal::snapshot::{
    TerminalAttributes, TerminalColor, TerminalPoint, TerminalRgb, TerminalRow, TerminalStyle,
};
use terminal_metrics::TerminalMetrics;

/// Use the fixed font list to ensure that filtering based on case sensitivity, duplicates, and unavailable fonts is not affected by machine-generated fonts.
///
/// @author kongweiguang
#[test]
fn fallback_ligatures_and_zoom_share_the_text_style() {
    let settings = TerminalSettings {
        font_family: "Consolas".into(),
        font_fallbacks: vec![
            "consolas".into(),
            " Missing ".into(),
            " noto sans ".into(),
            "NOTO SANS".into(),
            "中文字体".into(),
        ],
        font_ligatures: false,
        minimum_contrast: 4.5,
        font_size: 20,
        line_height: 1.5,
        ..TerminalSettings::default()
    };
    let installed = ["Consolas", "Noto Sans", "中文字体"].map(str::to_owned);
    let metrics = TerminalMetrics::from_settings(&settings, &installed);
    let style = metrics.apply_text_style(TextStyle::default());
    assert_eq!(
        style.font_fallbacks.as_ref().map(|f| f.fallback_list()),
        Some(["Noto Sans".to_owned(), "中文字体".to_owned()].as_slice())
    );
    assert_eq!(style.font_features, FontFeatures::disable_ligatures());
    assert_eq!(metrics.minimum_contrast, 4.5);
    let zoomed = metrics.with_zoom_delta(5);
    assert_eq!(zoomed.font_size, 25.0);
    assert_eq!(zoomed.line_height, 37.5);
    assert_eq!(metrics.font_size, 20.0);
    assert_eq!(metrics.line_height, 30.0);
    assert_eq!(metrics.with_zoom_delta(100).font_size, 48.0);
    assert_eq!(metrics.with_zoom_delta(-100).font_size, 8.0);
    let enabled = TerminalMetrics::from_settings(
        &TerminalSettings {
            font_ligatures: true,
            ..settings
        },
        &installed,
    );
    let inherited = TextStyle {
        font_features: FontFeatures::disable_ligatures(),
        ..TextStyle::default()
    };
    assert_eq!(
        enabled
            .apply_text_style(inherited)
            .font_features
            .is_calt_enabled(),
        None
    );
}

/// When a character eats two ASCII bytes, the next character must still be placed in the third column. The combined character remains at its original offset.
///
/// @author kongweiguang
#[test]
fn ligature_clusters_do_not_shift_later_terminal_columns() {
    let glyph = |index, x| gpui_kit::ShapedGlyph {
        id: gpui_kit::GlyphId(1),
        position: gpui_kit::point(gpui_kit::px(x), gpui_kit::px(0.0)),
        index,
        is_emoji: false,
    };
    let runs = vec![gpui_kit::ShapedRun {
        font_id: gpui_kit::FontId(0),
        glyphs: [glyph(0, 0.0), glyph(2, 8.0), glyph(3, 16.0), glyph(3, 17.0)]
            .into_iter()
            .collect(),
    }];
    let mut line = gpui_kit::ShapedLine::default();
    *line = Arc::new(gpui_kit::LineLayout {
        font_size: gpui_kit::px(14.0),
        width: gpui_kit::px(32.0),
        ascent: gpui_kit::px(10.0),
        descent: gpui_kit::px(4.0),
        runs,
        len: 4,
    });
    let cached = line.clone();
    assert!(enhancements::ascii_ligatures_need_alignment(
        &line.runs,
        gpui_kit::px(8.0)
    ));
    enhancements::align_ascii_ligatures(&mut line, gpui_kit::px(8.0));
    let positions: Vec<f32> = line.runs[0]
        .glyphs
        .iter()
        .map(|glyph| glyph.position.x.as_f32())
        .collect();
    assert_eq!(positions, vec![0.0, 16.0, 24.0, 25.0]);
    assert_eq!(cached.runs[0].glyphs[1].position.x, gpui_kit::px(8.0));
    assert!(!enhancements::ascii_ligatures_need_alignment(
        &line.runs,
        gpui_kit::px(8.0)
    ));
    let mut unordered = line.runs.clone();
    unordered[0].glyphs = unordered[0].glyphs.iter().rev().cloned().collect();
    assert!(!enhancements::ascii_ligatures_need_alignment(
        &unordered,
        gpui_kit::px(8.0)
    ));
}

/// At the same time, check the default values, unreachable thresholds, and whether the deep/light backgrounds still meet the requirements after quantization.
///
/// @author kongweiguang
#[test]
fn minimum_contrast_handles_dark_light_and_unreachable_targets() {
    let dark = TerminalRgb::new(12, 18, 24);
    let light = TerminalRgb::new(245, 245, 245);
    let low = TerminalRgb::new(90, 75, 65);
    assert_eq!(terminal::enforce_minimum_contrast(low, dark, 1.0), low);
    let bright = terminal::enforce_minimum_contrast(low, dark, 4.5);
    assert!(terminal::contrast_ratio(bright, dark) >= 4.5);
    let darker = terminal::enforce_minimum_contrast(TerminalRgb::new(200, 170, 150), light, 4.5);
    assert!(terminal::contrast_ratio(darker, light) >= 4.5);
    assert!(darker.red > darker.green && darker.green > darker.blue);
    let middle = TerminalRgb::new(128, 128, 128);
    let maximum = terminal::enforce_minimum_contrast(middle, middle, 21.0);
    assert_eq!(maximum, TerminalRgb::new(0, 0, 0));
}

/// The color palette should be completely replaced, while maintaining the index order. Any missing references or invalid values must be completely removed as a fallback solution.
///
/// @author kongweiguang
#[test]
fn custom_palette_is_atomic_and_respects_appearance_fallback() {
    let custom = CustomTerminalColorScheme {
        id: "mine".into(),
        name: "Mine".into(),
        foreground: "#112233".into(),
        background: "#445566".into(),
        cursor: "#aAbBcC".into(),
        ansi: std::array::from_fn(|index| format!("#{index:02x}1020")),
    };
    let mut settings = TerminalSettings {
        custom_color_scheme_id: Some("mine".into()),
        custom_color_schemes: vec![custom],
        ..TerminalSettings::default()
    };
    for appearance in [WindowAppearance::Dark, WindowAppearance::Light] {
        let palette =
            terminal::terminal_palette_for_settings(appearance, ThemeMode::System, &settings);
        assert_eq!(palette.foreground, TerminalRgb::new(0x11, 0x22, 0x33));
        assert_eq!(palette.background, TerminalRgb::new(0x44, 0x55, 0x66));
        assert_eq!(palette.cursor, TerminalRgb::new(0xaa, 0xbb, 0xcc));
        for (index, color) in palette.ansi.iter().enumerate() {
            assert_eq!(*color, TerminalRgb::new(index as u8, 0x10, 0x20));
        }
    }
    settings.custom_color_schemes[0].ansi[4] = "#坏值".into();
    let fallback = terminal::terminal_palette_for_mode(
        WindowAppearance::Dark,
        ThemeMode::System,
        settings.color_scheme,
    );
    assert_eq!(
        terminal::terminal_palette_for_settings(
            WindowAppearance::Dark,
            ThemeMode::System,
            &settings
        ),
        fallback
    );
    settings.custom_color_scheme_id = Some("missing".into());
    assert_eq!(
        terminal::terminal_palette_for_settings(
            WindowAppearance::Dark,
            ThemeMode::System,
            &settings
        ),
        fallback
    );
}

/// The overlay background and the inverted background are both used to enhance the contrast of actual text, rather than using the default background throughout.
///
/// @author kongweiguang
#[test]
fn text_contrast_uses_the_effective_overlay_background() {
    let palette = terminal::terminal_palette_for_mode(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        Default::default(),
    );
    let selection = terminal::terminal_selection_style(&palette);
    let cell_style = TerminalStyle {
        foreground: TerminalColor::Rgb {
            red: 120,
            green: 120,
            blue: 120,
        },
        background: TerminalColor::DefaultBackground,
        underline_color: None,
        attributes: TerminalAttributes::default(),
    };
    let paint = overlay::CellOverlayPaint {
        kind: overlay::TerminalOverlayKind::Keyword,
        style: Some(overlay::TerminalOverlayStyle {
            foreground: None,
            background: Some(TerminalRgb::new(128, 128, 128)),
        }),
    };
    let mut run = TextStyle::default().to_run(1);
    style::apply_terminal_style(&mut run, cell_style, &palette);
    style::apply_overlay_paint(
        &mut run,
        paint,
        &palette,
        style::effective_terminal_foreground(cell_style, &palette),
        selection,
    );
    style::apply_minimum_contrast(&mut run, cell_style, Some(paint), &palette, selection, 4.5);
    let rgba: Rgba = run.color.into();
    let fg = TerminalRgb::new(
        (rgba.r * 255.0).round() as u8,
        (rgba.g * 255.0).round() as u8,
        (rgba.b * 255.0).round() as u8,
    );
    assert!(terminal::contrast_ratio(fg, TerminalRgb::new(128, 128, 128)) >= 4.5);
}

/// When the logo uses the theme’s accent color, both the light and dark backgrounds require a readable foreground.
///
/// @author kongweiguang
#[test]
fn hint_foreground_contrasts_with_light_and_dark_accents() {
    for color in [0x8fc4a5, 0x116b3c] {
        let background: gpui_kit::Hsla = gpui_kit::rgb(color).into();
        let foreground =
            style::readable_foreground(gpui_kit::rgb(0xffffff).into(), background, 4.5);
        let rgba: Rgba = foreground.into();
        let foreground = TerminalRgb::new(
            (rgba.r * 255.0).round() as u8,
            (rgba.g * 255.0).round() as u8,
            (rgba.b * 255.0).round() as u8,
        );
        let background = TerminalRgb::new((color >> 16) as u8, (color >> 8) as u8, color as u8);
        assert!(terminal::contrast_ratio(foreground, background) >= 4.5);
    }
}

/// Snapshot rows may not be continuous or scroll to negative values; neither the prompt nor the copy cursor should be mapped to non-existent rows or columns.
///
/// @author kongweiguang
#[test]
fn hints_and_copy_cursor_use_visible_absolute_rows() {
    let rows = [
        TerminalRow {
            viewport_row: 0,
            absolute_line: -3,
            wrapped: false,
            runs: Arc::from([]),
        },
        TerminalRow {
            viewport_row: 2,
            absolute_line: -1,
            wrapped: false,
            runs: Arc::from([]),
        },
    ];
    let metrics = TerminalMetrics::from_settings(&TerminalSettings::default(), &[]);
    let origin = gpui_kit::point(gpui_kit::px(10.0), gpui_kit::px(20.0));
    let point = enhancements::visible_cell_origin(
        &rows,
        TerminalPoint {
            line: -1,
            column: 4,
        },
        3,
        8,
        origin,
        gpui_kit::px(8.0),
        &metrics,
    );
    assert_eq!(
        point,
        Some((
            gpui_kit::point(
                gpui_kit::px(10.0 + metrics.inset + 32.0),
                gpui_kit::px(20.0 + metrics.inset + 2.0 * metrics.line_height),
            ),
            4
        ))
    );
    assert_eq!(
        enhancements::visible_cell(
            &rows,
            TerminalPoint {
                line: -1,
                column: 4
            },
            3,
            8
        ),
        Some((2, 4))
    );
    assert_eq!(
        enhancements::visible_cell(
            &rows,
            TerminalPoint {
                line: -2,
                column: 4
            },
            3,
            8
        ),
        None
    );
    assert_eq!(
        enhancements::visible_cell(
            &rows,
            TerminalPoint {
                line: -1,
                column: 8
            },
            3,
            8
        ),
        None
    );
    assert_eq!(
        enhancements::visible_cell(
            &rows,
            TerminalPoint {
                line: -1,
                column: 4
            },
            2,
            8
        ),
        None
    );
}

/// The two ends of the track represent the oldest historical data and the last line of the active screen. Window scrolling does not affect the absolute position of the prompt message box within this track.
///
/// @author kongweiguang
#[test]
fn prompt_ticks_map_the_entire_history_and_reject_stale_rows() {
    assert_eq!(
        enhancements::prompt_marker_offset(-100, 100, 21, 122.0, 2.0),
        Some(0.0)
    );
    assert_eq!(
        enhancements::prompt_marker_offset(-40, 100, 21, 122.0, 2.0),
        Some(60.0)
    );
    assert_eq!(
        enhancements::prompt_marker_offset(20, 100, 21, 122.0, 2.0),
        Some(120.0)
    );
    assert_eq!(
        enhancements::prompt_marker_offset(-101, 100, 21, 122.0, 2.0),
        None
    );
    assert_eq!(
        enhancements::prompt_marker_offset(21, 100, 21, 122.0, 2.0),
        None
    );
    assert_eq!(
        enhancements::prompt_marker_offset(0, 0, 0, 122.0, 2.0),
        None
    );
}

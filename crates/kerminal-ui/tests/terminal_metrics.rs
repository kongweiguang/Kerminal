//! A geometric contract for the sharing of measurements related to terminal drawing, mouse positioning, and input method positions.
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

#[path = "../src/terminal_metrics.rs"]
#[allow(
    dead_code,
    reason = "this path-imported geometry test covers window-free APIs; production canvas and IME consume glyph measurement"
)]
mod terminal_metrics;

use gpui_kit::{FontWeight, point, px};
use kerminal_application::preferences::{
    TerminalCursorStyle, TerminalFontWeight, TerminalSettings,
};
use kerminal_terminal::snapshot::{TerminalCursor, TerminalCursorShape};
use terminal_metrics::{
    TerminalMetrics, cursor_visible_in_phase, effective_cursor_shape, font_weight,
};

/// Metrics are calculated using a simulated list of GPUI fonts. This allows external tests to verify the chosen fonts, without relying on the machine’s installed font settings.
///
/// @author kongweiguang
fn test_metrics(settings: &TerminalSettings) -> TerminalMetrics {
    let installed_font_families = [
        "Cascadia Code",
        "Consolas",
        "Courier New",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Menlo",
        "SF Mono",
        "Ubuntu Mono",
    ]
    .map(str::to_owned);
    TerminalMetrics::from_settings(settings, &installed_font_families)
}

/// It is verified that the drawing points on the canvas correspond to the same inset size, column width, and row height as those indicated by the mouse position.
///
/// @author kongweiguang
#[test]
fn cell_origin_and_point_mapping_share_geometry() {
    let metrics = test_metrics(&TerminalSettings::default());
    let element_origin = point(px(20.0), px(40.0));
    let cell_width = px(8.0);
    let cell = metrics.cell_origin(element_origin, 3, 4, cell_width);

    assert_eq!(cell.x, px(20.0 + metrics.inset + 4.0 * 8.0));
    assert_eq!(cell.y, px(40.0 + metrics.inset + 3.0 * metrics.line_height));
    assert_eq!(
        metrics.point_to_cell(element_origin, cell, cell_width),
        Some(features::terminal_tools::selection::ViewportCell { row: 3, column: 4 })
    );
}

/// Reject pointers that fall outside the border of the terminal, to prevent edge clicks from being incorrectly counted as the first row and first column.
///
/// @author kongweiguang
#[test]
fn point_mapping_rejects_inset_and_invalid_cell_width() {
    let metrics = test_metrics(&TerminalSettings::default());
    let origin = point(px(0.0), px(0.0));

    assert_eq!(
        metrics.point_to_cell(origin, point(px(1.0), px(20.0)), px(8.0)),
        None
    );
    assert_eq!(
        metrics.point_to_cell(origin, point(px(20.0), px(20.0)), px(0.0)),
        None
    );
    assert_eq!(
        metrics.point_to_clamped_cell(
            point(px(250.3), px(36.3)),
            point(px(0.0), px(0.0)),
            px(6.6),
            100,
            24,
        ),
        Some(features::terminal_tools::selection::ViewportCell { row: 0, column: 0 })
    );
}

/// It has been confirmed that during runtime, the metrics include dynamic styling information. The Canvas will not only store font size but also consider factors such as font weight and cursor behavior.
///
/// @author kongweiguang
#[test]
fn appearance_metrics_follow_terminal_settings() {
    let settings = TerminalSettings {
        font_weight: TerminalFontWeight::Bold,
        cursor_style: TerminalCursorStyle::Underline,
        cursor_blink: false,
        ..TerminalSettings::default()
    };

    let metrics = test_metrics(&settings);

    assert_eq!(metrics.font_weight, TerminalFontWeight::Bold);
    assert_eq!(font_weight(metrics.font_weight), FontWeight::from(600.0));
    assert_eq!(metrics.cursor_style, TerminalCursorStyle::Underline);
    assert!(!metrics.cursor_blink);
}

/// According to the CSS preference order, missing fonts are ignored, while the actual names and case of installed fonts remain intact.
///
/// @author kongweiguang
#[test]
fn font_family_uses_first_installed_css_candidate() {
    let settings = TerminalSettings {
        font_family: "Missing Mono, 'sf mono', Consolas, monospace".to_owned(),
        ..TerminalSettings::default()
    };
    let installed_font_families = ["Consolas", "SF Mono"].map(str::to_owned);

    let metrics = TerminalMetrics::from_settings(&settings, &installed_font_families);

    assert_eq!(metrics.font_family.as_ref(), "SF Mono");
}

/// The system font list may contain commas. The full family name must be parsed before the old CSS fallback chain.
///
/// @author kongweiguang
#[test]
fn font_family_prefers_exact_installed_name_with_comma() {
    let settings = TerminalSettings {
        font_family: "Family, Mono".to_owned(),
        ..TerminalSettings::default()
    };
    let installed_font_families = ["Family, Mono"].map(str::to_owned);
    let metrics = TerminalMetrics::from_settings(&settings, &installed_font_families);
    assert_eq!(metrics.font_family.as_ref(), "Family, Mono");
}

/// When all the necessary configurations are missing, simply select those platforms listed by GPUI as viable options.
///
/// @author kongweiguang
#[test]
fn font_family_uses_installed_platform_monospace_fallback() {
    #[cfg(target_os = "windows")]
    let expected = "Cascadia Code";
    #[cfg(target_os = "macos")]
    let expected = "Menlo";
    #[cfg(all(unix, not(target_os = "macos")))]
    let expected = "Ubuntu Mono";
    #[cfg(not(any(target_os = "windows", unix)))]
    let expected = "Cascadia Code";

    let settings = TerminalSettings {
        font_family: "Unavailable Config Font".to_owned(),
        ..TerminalSettings::default()
    };
    let installed_font_families = [expected].map(str::to_owned);

    let metrics = TerminalMetrics::from_settings(&settings, &installed_font_families);

    assert_eq!(metrics.font_family.as_ref(), expected);
}

/// When the installed list does not contain any supported monospace fonts, the system automatically reserves space for generic monospace fonts, rather than selecting specific proportional fonts.
///
/// @author kongweiguang
#[test]
fn font_family_does_not_substitute_an_unrelated_installed_font() {
    let settings = TerminalSettings {
        font_family: "Unavailable Config Font, monospace".to_owned(),
        ..TerminalSettings::default()
    };
    let installed_font_families = ["Arial"].map(str::to_owned);

    let metrics = TerminalMetrics::from_settings(&settings, &installed_font_families);

    assert_eq!(metrics.font_family.as_ref(), "monospace");
}

/// By default, the cursor only covers those shapes that have not been explicitly defined by the terminal. The current value of DECSCUSR always takes precedence over other settings.
///
/// @author kongweiguang
#[test]
fn configured_cursor_style_yields_to_terminal_style() {
    assert_eq!(
        effective_cursor_shape(
            TerminalCursorStyle::Bar,
            TerminalCursorShape::Underline,
            false,
        ),
        TerminalCursorShape::Beam
    );
    assert_eq!(
        effective_cursor_shape(
            TerminalCursorStyle::Bar,
            TerminalCursorShape::Underline,
            true,
        ),
        TerminalCursorShape::Underline
    );
}

/// It overrides the user’s default preferences, as well as any explicit settings for whether the indicator should remain illuminated/flickering, or be turned off. This ensures that the timer function is not suppressed by the default protocol values after it is activated.
///
/// @author kongweiguang
#[test]
fn cursor_blink_respects_user_default_and_explicit_terminal_state() {
    let mut cursor = TerminalCursor {
        row: 0,
        column: 0,
        shape: TerminalCursorShape::Block,
        style_from_terminal: false,
        blink_from_terminal: false,
        blinking: false,
        visible: true,
    };
    assert!(!cursor_visible_in_phase(&cursor, true, false));
    assert!(cursor_visible_in_phase(&cursor, true, true));
    assert!(cursor_visible_in_phase(&cursor, false, false));

    cursor.blink_from_terminal = true;
    assert!(cursor_visible_in_phase(&cursor, true, false));
    cursor.blinking = true;
    assert!(!cursor_visible_in_phase(&cursor, true, false));
    assert!(cursor_visible_in_phase(&cursor, true, true));
    assert!(cursor_visible_in_phase(&cursor, false, false));
}

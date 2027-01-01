//! GPUI projection with terminal text attributes, dark foreground color, and overlay layer background.
//!
//! @author kongweiguang

use gpui_kit::{
    FontStyle, FontWeight, Hsla, StrikethroughStyle, TextRun, UnderlineStyle as GpuiUnderlineStyle,
    px,
};
use kerminal_terminal::snapshot::{
    TerminalColor, TerminalPalette, TerminalRgb, TerminalStyle,
    UnderlineStyle as TerminalUnderlineStyle,
};

use super::overlay::{CellOverlayPaint, TerminalOverlayKind};
use crate::theme::{TerminalSelectionStyle, enforce_minimum_contrast};

/// The terminal style is mapped to text attributes. The grid background is rendered using individual cell quad elements, thereby filling the empty columns.
///
/// @author kongweiguang
pub(super) fn apply_terminal_style(
    run: &mut TextRun,
    style: TerminalStyle,
    palette: &TerminalPalette,
) {
    run.color = terminal_rgb(effective_terminal_foreground(style, palette));
    run.background_color = None;
    if style.attributes.bold {
        run.font.weight = FontWeight::BOLD;
    }
    if style.attributes.italic {
        run.font.style = FontStyle::Italic;
    }
    run.underline = match style.attributes.underline {
        TerminalUnderlineStyle::None => None,
        TerminalUnderlineStyle::Curly => Some(GpuiUnderlineStyle {
            thickness: px(1.0),
            color: style
                .underline_color
                .map(|color| terminal_rgb(palette.resolve(color))),
            wavy: true,
        }),
        TerminalUnderlineStyle::Double => Some(GpuiUnderlineStyle {
            thickness: px(2.0),
            color: style
                .underline_color
                .map(|color| terminal_rgb(palette.resolve(color))),
            wavy: false,
        }),
        TerminalUnderlineStyle::Single
        | TerminalUnderlineStyle::Dotted
        | TerminalUnderlineStyle::Dashed => Some(GpuiUnderlineStyle {
            thickness: px(1.0),
            color: style
                .underline_color
                .map(|color| terminal_rgb(palette.resolve(color))),
            wavy: false,
        }),
    };
    run.strikethrough = style
        .attributes
        .strikethrough
        .then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(run.color),
        });
    if style.attributes.hidden {
        hide_text(run);
    }
}

/// Extract the actual foreground of the cell after inversion and dimensioning, so that it can be used for both regular text and selection areas in the same judgment.
///
/// The selection area needs to know the true foreground color of the user’s view, rather than the
/// original semantic meaning of “style.foreground”. In this way, inverse-colored cells will still
/// maintain their inverted color scheme within the selection area, and dimmed text will not be
/// misinterpreted as having a high contrast level.
///
/// @author kongweiguang
pub(super) fn effective_terminal_foreground(
    style: TerminalStyle,
    palette: &TerminalPalette,
) -> TerminalRgb {
    let foreground = if style.attributes.inverse {
        style.background
    } else {
        style.foreground
    };
    resolve_foreground(foreground, style.attributes.dim, palette)
}

/// The dimness is determined based on the color semantics of the cells. ANSI colors that have already been made dimmer will not be darkened again.
///
/// @author kongweiguang
fn resolve_foreground(color: TerminalColor, dim: bool, palette: &TerminalPalette) -> TerminalRgb {
    if !dim {
        return palette.resolve(color);
    }
    match color {
        TerminalColor::DefaultForeground | TerminalColor::BrightForeground => {
            palette.resolve(TerminalColor::DimForeground)
        }
        TerminalColor::Ansi(index @ 0..=7) => palette.resolve(TerminalColor::DimAnsi(index)),
        TerminalColor::DimAnsi(_) | TerminalColor::DimForeground => palette.resolve(color),
        TerminalColor::DefaultBackground
        | TerminalColor::Cursor
        | TerminalColor::Ansi(_)
        | TerminalColor::Indexed(_)
        | TerminalColor::Rgb { .. } => dim_rgb(palette.resolve(color)),
    }
}

/// After the covering layer is completed, perform background compensation for the foreground elements. When the function is turned off, no color conversion or brightness calculations are carried out.
///
/// @author kongweiguang
pub(super) fn apply_minimum_contrast(
    run: &mut TextRun,
    style: TerminalStyle,
    paint: Option<CellOverlayPaint>,
    palette: &TerminalPalette,
    selection: TerminalSelectionStyle,
    minimum_contrast: f32,
) {
    if minimum_contrast <= 1.0 || !minimum_contrast.is_finite() {
        return;
    }
    let background = paint
        .and_then(|overlay| {
            overlay
                .style
                .and_then(|style| style.background)
                .or_else(|| {
                    (overlay.style.is_none() && overlay.kind == TerminalOverlayKind::Selection)
                        .then_some(selection.background)
                        .or_else(|| {
                            overlay
                                .style
                                .is_none()
                                .then(|| highlight_colors(overlay.kind, palette))
                                .flatten()
                                .map(|(_, bg)| bg)
                        })
                })
        })
        .unwrap_or_else(|| {
            palette.resolve(if style.attributes.inverse {
                style.foreground
            } else {
                style.background
            })
        });
    run.color = readable_foreground(run.color, terminal_rgb(background), minimum_contrast);
    if let Some(strikethrough) = &mut run.strikethrough {
        strikethrough.color = Some(run.color);
    }
}

/// It is important to choose readable foreground colors that complement the main theme color. Additionally, the WCAG compliance guidelines applied to the main text content are also utilized in this approach.
///
/// @author kongweiguang
pub(super) fn readable_foreground(foreground: Hsla, background: Hsla, minimum: f32) -> Hsla {
    let to_terminal_rgb = |color: Hsla| {
        let color: gpui_kit::Rgba = color.into();
        let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        TerminalRgb::new(channel(color.r), channel(color.g), channel(color.b))
    };
    terminal_rgb(enforce_minimum_contrast(
        to_terminal_rgb(foreground),
        to_terminal_rgb(background),
        minimum,
    ))
}

/// The “hidden” property ensures that only the glyphs and decorations are hidden, while the background of the cell or any other overlays remain intact.
///
/// @author kongweiguang
pub(super) fn hide_text(run: &mut TextRun) {
    run.color.a = 0.0;
    run.underline = None;
    run.strikethrough = None;
}

/// Search by application, keyword, or style selection. If a explicit theme color is specified, it will be used; otherwise, the default color for the corresponding coverage type will be used.
///
/// The background of the selection area has been uniformly rendered using continuous contours. It’s
/// sufficient to determine the text color here, and the “background” property can be set once, to
/// avoid having to draw a separate rectangle for each glyph that might overlap with the contour
/// lines.
///
/// @author kongweiguang
pub(super) fn apply_overlay_paint(
    run: &mut TextRun,
    paint: CellOverlayPaint,
    palette: &TerminalPalette,
    effective_foreground: TerminalRgb,
    selection: TerminalSelectionStyle,
) {
    if let Some(style) = paint.style {
        if let Some(foreground) = style.foreground {
            run.color = terminal_rgb(foreground);
        }
        if let Some(background) = style.background {
            run.background_color = Some(terminal_rgb(background));
        }
        return;
    }

    if paint.kind == TerminalOverlayKind::Selection {
        run.color = terminal_rgb(selection.foreground_for(effective_foreground));
        run.background_color = None;
        return;
    }

    if let Some((foreground, background)) = highlight_colors(paint.kind, palette) {
        run.color = terminal_rgb(foreground);
        run.background_color = Some(terminal_rgb(background));
    }
}

/// The search function and keywords still use the same terminal palette. The selection area is drawn separately using continuous geometry, so no universal overlay colors are provided.
///
/// @author kongweiguang
pub(super) fn highlight_colors(
    kind: TerminalOverlayKind,
    palette: &TerminalPalette,
) -> Option<(TerminalRgb, TerminalRgb)> {
    match kind {
        TerminalOverlayKind::Keyword | TerminalOverlayKind::Search => Some((
            palette.resolve(TerminalColor::DefaultForeground),
            palette.resolve(TerminalColor::Ansi(3)),
        )),
        TerminalOverlayKind::ActiveSearch => Some((
            palette.resolve(TerminalColor::DefaultBackground),
            palette.resolve(TerminalColor::Ansi(3)),
        )),
        TerminalOverlayKind::Selection => None,
    }
}

/// Lower the RGB values linearly, without considering the palette semantics of theIndexed/RGB foreground. This approach ensures predictable results when using the “dim” mode.
///
/// @author kongweiguang
fn dim_rgb(color: TerminalRgb) -> TerminalRgb {
    TerminalRgb::new(
        ((u16::from(color.red) * 2) / 3) as u8,
        ((u16::from(color.green) * 2) / 3) as u8,
        ((u16::from(color.blue) * 2) / 3) as u8,
    )
}

/// The terminal’s RGB values have been converted into GPUI color formats. The processing of the palette data has been completed at the terminal level.
///
/// @author kongweiguang
pub(super) fn terminal_rgb(color: TerminalRgb) -> Hsla {
    gpui_kit::rgb(u32::from(color.red) << 16 | u32::from(color.green) << 8 | u32::from(color.blue))
        .into()
}

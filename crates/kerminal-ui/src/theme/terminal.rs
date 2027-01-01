//! The color scheme of the terminal is independent of the application’s color palette, maintaining the original semantics of ANSI colors, cursor, and default colors.
//!
//! @author kongweiguang

use gpui_kit::{Hsla, WindowAppearance};
use kerminal_application::preferences::{TerminalColorScheme, TerminalSettings, ThemeMode};
use kerminal_terminal::snapshot::{TerminalColor, TerminalPalette, TerminalRgb};

use super::is_dark_appearance;

/// Retain the color values used by terminals, to avoid changes in the color scheme of running terminals due to changes in the application’s appearance.
#[derive(Clone, Copy)]
struct TerminalThemePalette {
    foreground: u32,
    background: u32,
    cursor: u32,
    ansi: [u32; 16],
}

/// Convert the color palettes specified in the compatibility settings to an engine-compatible format, so that they can be used for drawing purposes as well as in OSC queries.
///
/// @author kongweiguang
pub(crate) fn terminal_palette_for_mode(
    appearance: WindowAppearance,
    mode: ThemeMode,
    scheme: TerminalColorScheme,
) -> TerminalPalette {
    let dark = match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => is_dark_appearance(appearance),
    };
    let palette = match (scheme, dark) {
        (TerminalColorScheme::Kerminal, false) => TerminalThemePalette {
            foreground: 0x1d1d1f,
            background: 0xf7f7fa,
            cursor: 0x1d1d1f,
            ansi: [
                0x1d1d1f, 0xd70015, 0x248a3d, 0xb25000, 0x0a84ff, 0xaf52de, 0x007aff, 0xf2f2f7,
                0x8e8e93, 0xff453a, 0x34c759, 0xff9f0a, 0x409cff, 0xbf5af2, 0x32ade6, 0xffffff,
            ],
        },
        (TerminalColorScheme::Kerminal, true) => TerminalThemePalette {
            foreground: 0xe4e4e7,
            background: 0x1f1f21,
            cursor: 0xf8fafc,
            ansi: [
                0x18181b, 0xf87171, 0x4ade80, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe4e4e7,
                0x71717a, 0xfca5a5, 0x86efac, 0xfde68a, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xfafafa,
            ],
        },
        (TerminalColorScheme::TokyoNight, false) => TerminalThemePalette {
            foreground: 0x343b58,
            background: 0xe1e2e7,
            cursor: 0x343b58,
            ansi: [
                0x343b58, 0x8c4351, 0x485e30, 0x8f5e15, 0x34548a, 0x5a4a78, 0x166775, 0xd5d6db,
                0x9699a3, 0x8c4351, 0x485e30, 0x8f5e15, 0x166775, 0x5a4a78, 0x0f4b6e, 0xffffff,
            ],
        },
        (TerminalColorScheme::TokyoNight, true) => TerminalThemePalette {
            foreground: 0xc0caf5,
            background: 0x1a1b26,
            cursor: 0xc0caf5,
            ansi: [
                0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x2ac3de, 0xa9b1d6,
                0x565f89, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7dcfff, 0xbb9af7, 0x7dcfff, 0xc0caf5,
            ],
        },
        (TerminalColorScheme::Solarized, false) => TerminalThemePalette {
            foreground: 0x657b83,
            background: 0xfdf6e3,
            cursor: 0x586e75,
            ansi: [
                0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
                0x839496, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
            ],
        },
        (TerminalColorScheme::Solarized, true) => TerminalThemePalette {
            foreground: 0x839496,
            background: 0x002b36,
            cursor: 0x93a1a1,
            ansi: [
                0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
                0x586e75, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
            ],
        },
        (TerminalColorScheme::Github, false) => TerminalThemePalette {
            foreground: 0x24292f,
            background: 0xffffff,
            cursor: 0x24292f,
            ansi: [
                0x24292f, 0xcf222e, 0x1a7f37, 0x9a6700, 0x0969da, 0x8250df, 0x1b7c83, 0xf6f8fa,
                0x6e7781, 0xcf222e, 0x1a7f37, 0x9a6700, 0x218bff, 0xa475f9, 0x1b7c83, 0xffffff,
            ],
        },
        (TerminalColorScheme::Github, true) => TerminalThemePalette {
            foreground: 0xc9d1d9,
            background: 0x0d1117,
            cursor: 0xf0f6fc,
            ansi: [
                0x484f58, 0xff7b72, 0x3fb950, 0xd29922, 0x58a6ff, 0xbc8cff, 0x39c5cf, 0xb1bac4,
                0x6e7681, 0xffa198, 0x7ee787, 0xd29922, 0x79c0ff, 0xd2a8ff, 0x56d4dd, 0xf0f6fc,
            ],
        },
        (TerminalColorScheme::Catppuccin, false) => TerminalThemePalette {
            foreground: 0x4c4f69,
            background: 0xeff1f5,
            cursor: 0x4c4f69,
            ansi: [
                0x5c5f77, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xacb0be,
                0x6c6f85, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xbcc0cc,
            ],
        },
        (TerminalColorScheme::Catppuccin, true) => TerminalThemePalette {
            foreground: 0xcdd6f4,
            background: 0x1e1e2e,
            cursor: 0xf5e0dc,
            ansi: [
                0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de,
                0x585b70, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
            ],
        },
        (TerminalColorScheme::Dracula, false) => TerminalThemePalette {
            foreground: 0x282a36,
            background: 0xf8f8f2,
            cursor: 0x6272a4,
            ansi: [
                0x282a36, 0xd53e4f, 0x2b8a5e, 0x9a6700, 0x4b62a8, 0x8a4fb5, 0x087f8c, 0xe8e8e2,
                0x6272a4, 0xb83245, 0x218052, 0x865900, 0x40549b, 0x7942a4, 0x06717d, 0xffffff,
            ],
        },
        (TerminalColorScheme::Dracula, true) => TerminalThemePalette {
            foreground: 0xf8f8f2,
            background: 0x282a36,
            cursor: 0xf8f8f2,
            ansi: [
                0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
                0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
            ],
        },
        (TerminalColorScheme::Nord, false) => TerminalThemePalette {
            foreground: 0x2e3440,
            background: 0xeceff4,
            cursor: 0x4c566a,
            ansi: [
                0x3b4252, 0xbf616a, 0x6b8055, 0x9b7639, 0x4c7193, 0x9a648a, 0x528b91, 0xe5e9f0,
                0x4c566a, 0xbf616a, 0x6b8055, 0x9b7639, 0x4c7193, 0x9a648a, 0x528b91, 0xeceff4,
            ],
        },
        (TerminalColorScheme::Nord, true) => TerminalThemePalette {
            foreground: 0xd8dee9,
            background: 0x2e3440,
            cursor: 0xd8dee9,
            ansi: [
                0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
                0x4c566a, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
            ],
        },
        (TerminalColorScheme::Gruvbox, false) => TerminalThemePalette {
            foreground: 0x3c3836,
            background: 0xfbf1c7,
            cursor: 0x3c3836,
            ansi: [
                0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
                0x928374, 0x9d0006, 0x79740e, 0xb57614, 0x076678, 0x8f3f71, 0x427b58, 0x7c6f64,
            ],
        },
        (TerminalColorScheme::Gruvbox, true) => TerminalThemePalette {
            foreground: 0xebdbb2,
            background: 0x282828,
            cursor: 0xebdbb2,
            ansi: [
                0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
                0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
            ],
        },
        (TerminalColorScheme::OneDark, false) => TerminalThemePalette {
            foreground: 0x383a42,
            background: 0xfafafa,
            cursor: 0x526fff,
            ansi: [
                0x383a42, 0xe45649, 0x50a14f, 0xc18401, 0x4078f2, 0xa626a4, 0x0184bc, 0xa0a1a7,
                0x696c77, 0xe45649, 0x50a14f, 0xc18401, 0x4078f2, 0xa626a4, 0x0184bc, 0xffffff,
            ],
        },
        (TerminalColorScheme::OneDark, true) => TerminalThemePalette {
            foreground: 0xabb2bf,
            background: 0x282c34,
            cursor: 0x528bff,
            ansi: [
                0x282c34, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf,
                0x5c6370, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xffffff,
            ],
        },
    };
    TerminalPalette::from_ansi(
        rgb_from_hex(palette.foreground),
        rgb_from_hex(palette.background),
        rgb_from_hex(palette.cursor),
        palette.ansi.map(rgb_from_hex),
    )
}

/// Prioritize the parsing of the complete custom color palette; in case of missing references or corrupted colors, revert to the fallback setting to avoid mixing two sets of ANSI colors.
///
/// @author kongweiguang
#[allow(dead_code, reason = "供后续工作区和 OSC 色盘入口接入")]
pub(crate) fn terminal_palette_for_settings(
    appearance: WindowAppearance,
    mode: ThemeMode,
    settings: &TerminalSettings,
) -> TerminalPalette {
    let custom = settings.custom_color_scheme_id.as_ref().and_then(|id| {
        settings
            .custom_color_schemes
            .iter()
            .find(|scheme| &scheme.id == id)
    });
    if let Some(scheme) = custom {
        let parsed = (|| {
            let foreground = parse_custom_rgb(&scheme.foreground)?;
            let background = parse_custom_rgb(&scheme.background)?;
            let cursor = parse_custom_rgb(&scheme.cursor)?;
            let mut ansi = [BLACK; 16];
            for (slot, value) in ansi.iter_mut().zip(&scheme.ansi) {
                *slot = parse_custom_rgb(value)?;
            }
            Some(TerminalPalette::from_ansi(
                foreground, background, cursor, ansi,
            ))
        })();
        if let Some(palette) = parsed {
            return palette;
        }
    }
    terminal_palette_for_mode(appearance, mode, settings.color_scheme)
}

/// Only ASCII #RRGGBB format in the contract is accepted to prevent panics caused by UTF-8 slicing due to damaged snapshots.
///
/// @author kongweiguang
fn parse_custom_rgb(value: &str) -> Option<TerminalRgb> {
    let bytes = value.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u32::from_str_radix(value.get(1..)?, 16)
        .ok()
        .map(rgb_from_hex)
}

/// Approach to the achromatic endpoints with higher contrast compared to the background, according to WCAG guidelines. If the target is unreachable, return to that endpoint instead.
///
/// When the function is called, it directly returns the original value. After eight binary operations, the side that has reached the target value will always be retained, thereby eliminating any rounding errors in the RGB values.
///
/// @author kongweiguang
pub(crate) fn enforce_minimum_contrast(
    fg: TerminalRgb,
    bg: TerminalRgb,
    min_contrast: f32,
) -> TerminalRgb {
    if min_contrast <= 1.0 || !min_contrast.is_finite() || contrast_ratio(fg, bg) >= min_contrast {
        return fg;
    }
    let endpoint = if contrast_ratio(WHITE, bg) >= contrast_ratio(BLACK, bg) {
        WHITE
    } else {
        BLACK
    };
    if contrast_ratio(endpoint, bg) < min_contrast {
        return endpoint;
    }
    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..8 {
        let middle = (low + high) * 0.5;
        if contrast_ratio(mix_srgb(fg, endpoint, middle), bg) >= min_contrast {
            high = middle;
        } else {
            low = middle;
        }
    }
    mix_srgb(fg, endpoint, high)
}

/// Let the background color of the terminal panel come directly from the same engine palette. This avoids issues where the outer edges of the panel have a different background color from the text.
///
/// @author kongweiguang
pub(crate) fn terminal_background_color(palette: TerminalPalette) -> Hsla {
    let color = palette.resolve(TerminalColor::DefaultBackground);
    gpui_kit::rgb(u32::from(color.red) << 16 | u32::from(color.green) << 8 | u32::from(color.blue))
        .into()
}

/// The background color of the selection area and the fallback settings are only derived within the UI. There is no need to understand these settings for the terminal engine, persistence, or MCP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TerminalSelectionStyle {
    /// The selection area uses opaque solid colors. Transparent gradients, when used together with any ANSI background color, can result in unpredictable contrast levels.
    pub(crate) background: TerminalRgb,
    /// The original ANSI foreground color is used when the ratio of the foreground to the background in the selection area is less than 3:1. This approach ensures that the text remains readable in such cases.
    pub(crate) foreground_fallback: TerminalRgb,
}

/// The selection area must be clearly visible, but not so prominent that it distracts from the text. The boundaries of the area are determined through measurements, taking into account both the areas that are too light and those that are too bright.
const SELECTION_MIN_CONTRAST: f32 = 1.35;
const SELECTION_MAX_CONTRAST: f32 = 2.0;
/// For the two-color targeting, select the inner side of the window. Also, round the values to the nearest integer, and leave some margin above and below the sRGB range to account for any differences between the original color values and the target colors.
const SELECTION_TARGET_CONTRAST: f32 = 1.45;
/// Text takes precedence: ANSI colors will be retained if the original foreground-to-background ratio reaches 3:1.
const SELECTION_FOREGROUND_MIN_CONTRAST: f32 = 3.0;
/// The fallback scenario should achieve a ratio of 4.5:1, ensuring that text with low contrast colors within the selection area does not disappear.
const SELECTION_FOREGROUND_FALLBACK_CONTRAST: f32 = 4.5;
const WHITE: TerminalRgb = TerminalRgb::new(0xff, 0xff, 0xff);
const BLACK: TerminalRgb = TerminalRgb::new(0x00, 0x00, 0x00);

impl TerminalSelectionStyle {
    /// Only when the contrast between the foreground and the background of the selection is less than 3:1, will the fallback color be used. This prevents normal colored text from being uniformly converted to white or black.
    ///
    /// @author kongweiguang
    pub(crate) fn foreground_for(&self, effective: TerminalRgb) -> TerminalRgb {
        if contrast_ratio(effective, self.background) >= SELECTION_FOREGROUND_MIN_CONTRAST {
            effective
        } else {
            self.foreground_fallback
        }
    }
}

/// Derive the selection appearance from the terminal palette: The background color depends on the brightness of the terminal itself, and does not follow the UI ThemeMode or cursor settings.
///
/// Users can choose to keep the interface in dark colors, but still opt for a light-colored
/// terminal scheme. Using only the UI theme to determine brightness would result in the selection
/// being drawn in the opposite direction of light and dark. The background color of the selection
/// should be an opaque solid color, with continuous contours filled in at once, to avoid any issues
/// where transparency is applied to the image background or ANSI background colors, which could
/// impair the readability of the text. First, calculate the foreground color, preserving the
/// available range of foreground colors. Only when the candidate result is still below 1.35, then
/// use the white/black endpoints determined by the brightness of the background color. This
/// prevents any confusion with the color of the cursor.
///
/// @author kongweiguang
pub(crate) fn terminal_selection_style(palette: &TerminalPalette) -> TerminalSelectionStyle {
    let background = palette.background;
    let dark = relative_luminance(background) < 0.5;
    // For dark backgrounds, use more reference colors to ensure visibility. For light backgrounds, use fewer reference colors, so as not to create overly bright, solid-colored areas that could be distracting.
    let initial = if dark { 0.16 } else { 0.12 };
    let mut selection_background = mix_srgb(
        background,
        palette.foreground,
        bounded_selection_ratio(background, palette.foreground, initial),
    );

    // When the foreground value reaches 1.35–1.45, its hue remains unchanged; only when the candidate value falls below the lower limit does it change to the corresponding endpoint value.
    if contrast_ratio(selection_background, background) < SELECTION_MIN_CONTRAST {
        let reference = selection_endpoint(background);
        selection_background = mix_srgb(
            background,
            reference,
            bounded_selection_ratio(background, reference, initial),
        );
    }

    let foreground_fallback = selection_foreground_fallback(palette, selection_background);
    TerminalSelectionStyle {
        background: selection_background,
        foreground_fallback,
    }
}

/// Select the remote black-and-white endpoints based on the background color brightness. This option is only used when the foreground candidates are unreachable, and no cursor data is read during this process.
///
/// @author kongweiguang
fn selection_endpoint(background: TerminalRgb) -> TerminalRgb {
    if relative_luminance(background) < 0.5 {
        WHITE
    } else {
        BLACK
    }
}

/// The initial mixing ratio should be adjusted to a recognizable but not overly striking contrast level. The maximum number of repetitions is set to 8.
///
/// The contrast level increases monotonically as the mixing ratio increases. Therefore, a target
/// value of 1.45 is chosen for the binary threshold. When the target is reached, the value must
/// exceed 1.35, and there is still a significant margin above 2.0. If 1.45 is not reached, the
/// maximum possible mixing level is used instead. The caller will only switch to using
/// black-and-white endpoints when the result remains below 1.35. This prevents infinite loops or
/// creating colors that don’t actually exist.
///
/// @author kongweiguang
fn bounded_selection_ratio(background: TerminalRgb, reference: TerminalRgb, initial: f32) -> f32 {
    let contrast_at = |ratio| contrast_ratio(mix_srgb(background, reference, ratio), background);
    if (SELECTION_MIN_CONTRAST..=SELECTION_MAX_CONTRAST).contains(&contrast_at(initial)) {
        return initial;
    }
    let mut low = 0.0_f32;
    let mut high = 1.0_f32;
    for _ in 0..8 {
        let middle = (low + high) * 0.5;
        if contrast_at(middle) >= SELECTION_TARGET_CONTRAST {
            high = middle;
        } else {
            low = middle;
        }
    }
    high
}

/// Mix with the foreground of the palette towards the side with a higher contrast between black and white. This process can be repeated up to 8 times. If the result still does not meet the requirements, return directly to that endpoint.
///
/// First, compare the actual contrast between white, black, and the background of the selection
/// area, then choose the target. This avoids pushing the mid-gray selection area towards the side
/// with a lower contrast when only using a brightness of 0.5 for judgment. Eight mixes may not be
/// enough to achieve a ratio of 4.5:1; in such cases, returning to the endpoints themselves is
/// necessary. Any combination of a uniform background and either black or white will result in a
/// ratio of at least 4.58:1, so the final fallback option is still feasible. The built-in
/// light-dark scheme usually meets the requirements during the mixing process, but it cannot be
/// claimed that all intermediate mixing steps meet the threshold requirements.
///
/// @author kongweiguang
fn selection_foreground_fallback(
    palette: &TerminalPalette,
    selection_background: TerminalRgb,
) -> TerminalRgb {
    let mut foreground = palette.foreground;
    if contrast_ratio(foreground, selection_background) >= SELECTION_FOREGROUND_FALLBACK_CONTRAST {
        return foreground;
    }
    let target = if contrast_ratio(WHITE, selection_background)
        >= contrast_ratio(BLACK, selection_background)
    {
        WHITE
    } else {
        BLACK
    };
    for _ in 0..8 {
        foreground = mix_srgb(foreground, target, 0.2);
        if contrast_ratio(foreground, selection_background)
            >= SELECTION_FOREGROUND_FALLBACK_CONTRAST
        {
            return foreground;
        }
    }
    target
}

/// According to WCAG relative brightness, the judgment of the brightness of the selection area is based on the actual perceived brightness, rather than simply comparing the mean value of the channels.
///
/// @author kongweiguang
pub(crate) fn relative_luminance(color: TerminalRgb) -> f32 {
    let linear = |channel: u8| {
        let value = f32::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.red) + 0.7152 * linear(color.green) + 0.0722 * linear(color.blue)
}

/// The relationship between the selection area and the background color, as well as between the text and the selection area, is measured using WCAG contrast criteria. The testing and production processes use the same formula for calculation.
///
/// @author kongweiguang
pub(crate) fn contrast_ratio(left: TerminalRgb, right: TerminalRgb) -> f32 {
    let left = relative_luminance(left);
    let right = relative_luminance(right);
    (left.max(right) + 0.05) / (left.min(right) + 0.05)
}

/// Perform linear blending on the sRGB channel, and round the result to 8-bit colors, ensuring that the discrete color values remain consistent with those in the terminal palette.
///
/// @author kongweiguang
fn mix_srgb(from: TerminalRgb, to: TerminalRgb, ratio: f32) -> TerminalRgb {
    let ratio = ratio.clamp(0.0, 1.0);
    let channel = |from: u8, to: u8| {
        (f32::from(from) * (1.0 - ratio) + f32::from(to) * ratio)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    TerminalRgb::new(
        channel(from.red, to.red),
        channel(from.green, to.green),
        channel(from.blue, to.blue),
    )
}

/// Convert the verified RGB values into pure terminal model colors, without using any UI-specific color representations.
///
/// @author kongweiguang
fn rgb_from_hex(hex: u32) -> TerminalRgb {
    TerminalRgb::new(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

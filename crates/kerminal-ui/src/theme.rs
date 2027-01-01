//! A semantic color token shared between the native workspace and the terminal canvas.
//!
//! @author kongweiguang

use std::{borrow::BorrowMut, time::Duration};

use gpui_kit::component::{Theme as KitTheme, ThemeMode as KitThemeMode};
use gpui_kit::{App, Context, Global, Hsla, Pixels, Window, WindowAppearance, px};
use kerminal_application::preferences::{AppColorScheme, ThemeMode};

mod kit;
mod materials;
mod metrics;
mod palette;
mod terminal;

pub use materials::window_background_for_settings;
pub(crate) use materials::{BackgroundMaterialSettings, BackgroundMaterials};
pub(crate) use metrics::{ActiveInterfaceDensity, UiMetrics};
pub(crate) use terminal::{
    TerminalSelectionStyle, enforce_minimum_contrast, terminal_background_color,
    terminal_palette_for_mode, terminal_selection_style,
};

#[allow(unused_imports, reason = "供后续工作区和 OSC 色盘入口接入")]
pub(crate) use terminal::terminal_palette_for_settings;

/// The shared short transition only handles surface-level relationships, without participating in any terminal measurements or blocking of transactions.
pub(crate) const UI_TRANSITION_DURATION: Duration = Duration::from_millis(140);

/// Only the currently selected color palette is cached; lighting and materials remain as they were before.
#[derive(Clone, Copy, Default)]
struct ActiveAppColorScheme(AppColorScheme);

impl Global for ActiveAppColorScheme {}

/// Record the last time the window's appearance was updated at the platform level, to avoid circular synchronization caused by macOS `setAppearance` callbacks.
#[derive(Clone, Copy, Default)]
struct LastNativeWindowAppearance(Option<Option<WindowAppearance>>);

impl Global for LastNativeWindowAppearance {}

/// Synchronize the product-themed layout with the native window appearance (deep/smooth shading in
/// Windows DWM, materials in macOS NSVisualEffectView). `ThemeMode::System` removes any overrides
/// and ensures that the layout follows the operating system’s guidelines.
///
/// @author kongweiguang
pub(crate) fn sync_native_window_appearance<T: 'static>(mode: ThemeMode, cx: &mut Context<T>) {
    let desired = match mode {
        ThemeMode::Dark => Some(WindowAppearance::Dark),
        ThemeMode::Light => Some(WindowAppearance::Light),
        ThemeMode::System => None,
    };
    let previous = cx
        .try_global::<LastNativeWindowAppearance>()
        .and_then(|entry| entry.0);
    // In Windows, the DWM property does not trigger appearance callbacks. After the system theme
    // changes, re-locking is required. In macOS, the setAppearance method immediately updates
    // effectiveAppearance, using idempotent caching to prevent reentrancy of callbacks.
    if !cfg!(target_os = "windows") && previous == Some(desired) {
        return;
    }
    cx.set_global(LastNativeWindowAppearance(Some(desired)));
    cx.set_window_appearance(desired);
}

/// The interfaces for light colors, dark colors, and those that follow the system’s rules all use the same set of semantic tokens to determine color schemes.
#[derive(Clone, Copy)]
pub(crate) struct ThemeTokens {
    pub background: Hsla,
    pub sidebar: Hsla,
    pub panel: Hsla,
    pub tool_panel_surface: Hsla,
    pub tool_panel_floating_surface: Hsla,
    pub tool_panel_border: Hsla,
    pub secondary: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    /// Form field labels use the secondary text style of the current color palette.
    pub field_label: Hsla,
    pub subtle: Hsla,
    pub accent: Hsla,
    pub primary: Hsla,
    pub primary_hover: Hsla,
    pub primary_foreground: Hsla,
    /// It’s better to continue using the same color schemes used for success, warnings, and errors in the current palette.
    pub monitor_live: Hsla,
    pub monitor_paused: Hsla,
    pub monitor_error: Hsla,
    pub selected: Hsla,
    pub selected_foreground: Hsla,
    pub hover: Hsla,
    pub border: Hsla,
    pub terminal_background: Hsla,
    pub error: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub scrim: Hsla,
    /// Align with the main ModalShell. Avoid using the drawer mask together with decision-making pop-ups.
    pub dialog_scrim: Hsla,
    /// For the main ModalShell and floating-surface components, color and filter parameters are managed in a centralized manner.
    pub floating_surface: Hsla,
    pub modal_blur_radius: Pixels,
    pub floating_blur_radius: Pixels,
    pub floating_saturation: f32,
    pub tool_drawer_scrim: Hsla,
    pub tool_drawer_blur_radius: Pixels,
    pub radius_sm: Pixels,
    pub radius: Pixels,
    pub control_radius: Pixels,
    pub radius_panel: Pixels,
    pub radius_dialog: Pixels,
    pub text_xs: Pixels,
    pub text_sm: Pixels,
    pub text_body: Pixels,
    pub text_heading: Pixels,
    pub text_title: Pixels,
    pub(crate) metrics: UiMetrics,
    pub(crate) materials: BackgroundMaterials,
    dark_foreground: Hsla,
    dark: bool,
}

impl ThemeTokens {
    /// The workbench uses a unified color scheme. The entrance area is retained to ensure compatibility with existing designs, and it helps prevent local copies from overwriting the user-defined colors.
    ///
    /// @author kongweiguang
    pub(crate) fn for_workbench(self) -> Self {
        self
    }

    /// The emphasized color of the current connection changes depending on the application’s color palette, ensuring that it does not interfere with the colors displayed on the terminal.
    ///
    /// @author kongweiguang
    pub(crate) fn active_connection_indicator(self) -> Hsla {
        self.accent
    }

    /// The connected state is now displayed in a color that is easily recognizable across different color palettes.
    ///
    /// @author kongweiguang
    pub(crate) fn ready_connection_indicator(self) -> Hsla {
        self.success
    }

    /// The system monitoring progress bar uses semantic colors corresponding to the general
    /// resource water levels. This prevents the need for hardcoded threshold values in each
    /// dashboard. At normal levels, emphasis is placed on conservative colors; when the level
    /// reaches 75%, a warning is displayed; when it reaches 90%, a red alert is issued.
    ///
    /// @author kongweiguang
    pub(crate) fn monitor_usage_color(self, percent: f64) -> Hsla {
        if !percent.is_finite() || percent < 75.0 {
            self.accent
        } else if percent < 90.0 {
            self.warning
        } else {
            self.error
        }
    }

    /// The tool host exclusively occupies a large area of the material; the content layer no longer
    /// overlays any background color, preventing transparency from decreasing as the number of
    /// internal containers increases. Only the container roles are removed, while fields, data
    /// cards, and floating layers remain with their original colors to ensure readability.
    ///
    /// @author kongweiguang
    pub(crate) fn for_tool_panel(mut self) -> Self {
        self.tool_panel_surface = self.sidebar.opacity(0.);
        self.materials.shell = self.materials.shell.opacity(0.);
        self.materials.chrome = self.materials.chrome.opacity(0.);
        self
    }

    /// The semantic roles can be shared with other regions. When switching between color palettes, the values already applied in the Kit will not be overwritten.
    ///
    /// @author kongweiguang
    pub(crate) fn for_settings(self) -> Self {
        self
    }

    /// The “main” option prevents the use of overly heavy font weights. In Windows, the Segoe/YaHei
    /// font family uses weights between 400 and 600/700, but since 500 is missing in this range,
    /// CSS will default to 400. DirectWrite’s weight matching mechanism tends to favor bold fonts,
    /// so only platform-specific mappings are applied to form elements; terminal font weights
    /// remain at their actual values.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_medium_font_weight(self) -> gpui_kit::FontWeight {
        if cfg!(target_os = "windows") {
            gpui_kit::FontWeight::NORMAL
        } else {
            gpui_kit::FontWeight::MEDIUM
        }
    }

    /// The save prompt uses semantic-based text colors, ensuring that light and dark shades are clearly distinguished from regular text.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_saved_foreground(self) -> Hsla {
        self.success
    }

    /// The text on the cards can be displayed as either main text or secondary text, depending on the selected state. There is no requirement to use a fixed brand color for the text.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_choice_foreground(self, selected: bool) -> Hsla {
        if selected {
            self.foreground
        } else {
            self.muted
        }
    }

    /// The system color panel uses opaque colors, thereby avoiding any influence on color perception due to the transparency of the wallpaper.
    ///
    /// @author kongweiguang
    pub(crate) fn settings_native_color_picker_surface(self) -> Hsla {
        self.panel
    }

    /// Use the text characters with low transparency to create a background layer, while maintaining the underlying material and the colors of each theme.
    ///
    /// @author kongweiguang
    pub(crate) fn muted_surface(self) -> Hsla {
        self.foreground
            .opacity(if self.dark { 0.06 } else { 0.035 })
    }

    /// Under transparent windows or wallpapers, only a light background is provided for the data
    /// area, to avoid the nested cards covering the host material. For ordinary opaque windows, the
    /// original panel hierarchy is maintained; the caller should draw only once on the outer layer
    /// of the area.
    ///
    /// @author kongweiguang
    pub(crate) fn content_surface(self) -> Hsla {
        if self.materials.image_visible || !self.materials.compositing_is_opaque {
            self.panel.opacity(if self.dark { 0.16 } else { 0.24 })
        } else {
            self.panel
        }
    }

    /// The code text and line number labels share a unified layout, ensuring that both horizontal
    /// scrolling and completion markings do not obscure the underlying text. Only the code area
    /// uses solid colors, preventing the line number labels and highlighted lines from creating
    /// color gradients that differ from the text’s color scheme.
    ///
    /// @author kongweiguang
    pub(crate) fn code_surface(self) -> Hsla {
        self.panel
    }

    /// The fields use stable, solid colors, avoiding complex text shapes and borders that change depending on the underlying device or wallpaper.
    ///
    /// @author kongweiguang
    pub(crate) fn field_surface(self) -> Hsla {
        self.background
    }

    /// The field hover uses a neutral secondary surface to avoid confusion with fields that are permanently selected.
    ///
    /// @author kongweiguang
    pub(crate) fn field_hover_surface(self) -> Hsla {
        self.secondary
    }

    /// The border text uses a secondary font style, with transparency that remains distinct from that of the panel separator line.
    ///
    /// @author kongweiguang
    pub(crate) fn strong_border(self) -> Hsla {
        self.muted.opacity(0.70)
    }

    /// Use color palettes to highlight important areas on overlapping surfaces, ensuring that the selected elements can be seamlessly combined with the background image.
    ///
    /// @author kongweiguang
    pub(crate) fn surface_selected(self) -> Hsla {
        self.accent.opacity(if self.dark { 0.16 } else { 0.12 })
    }

    /// The hovering function utilizes transparent layers, ensuring that various panels and wallpapers can still be distinguished from one another.
    ///
    /// @author kongweiguang
    pub(crate) fn surface_hover(self) -> Hsla {
        self.foreground
            .opacity(if self.dark { 0.08 } else { 0.045 })
    }

    /// The menu uses neutral color schemes, ensuring that hovering over items does not mistakenly indicate a permanent selection.
    ///
    /// @author kongweiguang
    pub(crate) fn context_menu_hover_surface(self) -> Hsla {
        self.foreground
            .opacity(if self.dark { 0.09 } else { 0.055 })
    }

    /// Right-clicking should occur on the same surface as the drop-down menu, to avoid differences in transparency and text contrast between adjacent layers.
    ///
    /// @author kongweiguang
    pub(crate) fn context_menu_surface(self) -> Hsla {
        self.floating_surface
    }

    /// The upload action follows the accent color of the current theme, ensuring that the menu does not retain any blue tones in non-default themes.
    ///
    /// @author kongweiguang
    pub(crate) fn file_upload_menu_icon(self) -> Hsla {
        self.accent
    }

    /// The Inspector uses the same semantic color palette. It’s important to keep the projection interface consistent, so that the caller doesn’t need to rely on specific colors for rendering purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn for_inspector(self) -> Self {
        self
    }

    /// The weak background of “main” can adjust the transparency of the foreground based on the theme. The decision regarding lightness and darkness is left to the token layer, thereby avoiding the need for the view to access the internal state of the theme.
    ///
    /// @author kongweiguang
    pub(crate) fn subtle_background(self) -> Hsla {
        self.foreground
            .opacity(if self.dark { 0.045 } else { 0.025 })
    }

    /// Choose a text color with higher contrast for highlighting backgrounds; for translucent backgrounds, use the current panel’s solid-color blending mode.
    ///
    /// @author kongweiguang
    pub(crate) fn foreground_on(self, background: Hsla) -> Hsla {
        palette::contrasting_foreground(
            self.panel,
            background,
            self.dark_foreground,
            self.primary_foreground,
        )
    }

    /// Projections are performed on the current palette, density, and window rem size. This ensures that the self-drawn areas remain consistent with the Kit’s scaling, and no additional entities need to be reconstructed.
    ///
    /// @author kongweiguang
    pub(crate) fn current(window: &Window, cx: &App) -> Self {
        let dark = cx.global::<KitTheme>().mode == KitThemeMode::Dark;
        let settings = cx
            .try_global::<BackgroundMaterialSettings>()
            .copied()
            .unwrap_or_default();

        let scheme = cx
            .try_global::<ActiveAppColorScheme>()
            .copied()
            .unwrap_or_default()
            .0;
        let mut theme = Self::for_palette_with_materials(dark, scheme, settings);
        let scale = window.rem_size().as_f32() / 16.;
        theme.text_xs = px(12. * scale);
        theme.text_sm = px(14. * scale);
        theme.text_body = px(14. * scale);
        theme.text_heading = px(16. * scale);
        theme.text_title = px(20. * scale);
        theme.metrics = UiMetrics::current(window.rem_size(), cx);
        theme
    }

    /// The preview and runtime modes use the same color palette for parsing purposes. In the system mode, only brightness and darkness are determined, and the user-selected schemes are not replaced.
    ///
    /// @author kongweiguang
    pub(crate) fn for_scheme(
        appearance: WindowAppearance,
        mode: ThemeMode,
        scheme: AppColorScheme,
    ) -> Self {
        let dark = match mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => is_dark_appearance(appearance),
        };
        Self::for_palette_with_materials(dark, scheme, BackgroundMaterialSettings::default())
    }

    /// When the Rail color palette is selected, and the corresponding character is hovered over, the keyboard focus and interaction behaviors of the Kit will still be preserved.
    ///
    /// @author kongweiguang
    pub(crate) fn rail_button_variant(
        self,
        selected: bool,
        cx: &gpui_kit::App,
    ) -> gpui_kit::component::button::ButtonCustomVariant {
        let surface = self.surface_selected();
        let foreground = self.settings_choice_foreground(true);
        gpui_kit::component::button::ButtonCustomVariant::new(cx)
            .color(if selected {
                surface
            } else {
                self.panel.alpha(0.)
            })
            .foreground(if selected { foreground } else { self.muted })
            .hover(if selected { surface } else { self.hover })
            .active(surface)
    }

    /// The auxiliary areas on both sides share the same sidebar layout, while the overlay uses a
    /// panel-style layout. The central and terminal text areas retain their respective backgrounds.
    /// Transparent materials are applied once, to avoid overlapping and redundant rendering
    /// effects. Currently, only Windows supports background filtering; other platforms use solid
    /// colors. It’s not possible to display text without any blurriness within the menus.
    ///
    /// @author kongweiguang
    fn for_palette_with_materials(
        dark: bool,
        scheme: AppColorScheme,
        settings: BackgroundMaterialSettings,
    ) -> Self {
        let colors = palette::palette(scheme, dark);
        let floating_surface = colors.panel.opacity(if cfg!(target_os = "windows") {
            0.96
        } else {
            1.0
        });
        let mut theme = Self {
            background: colors.background,
            sidebar: colors.sidebar,
            panel: colors.panel,
            tool_panel_surface: colors.sidebar,
            tool_panel_floating_surface: floating_surface,
            tool_panel_border: colors.border,
            secondary: colors.secondary,
            foreground: colors.foreground,
            muted: colors.muted,
            field_label: colors.muted,
            subtle: colors.muted,
            accent: colors.accent,
            primary: colors.primary,
            primary_hover: colors.primary_hover,
            primary_foreground: colors.primary_foreground,
            monitor_live: colors.success,
            monitor_paused: colors.warning,
            monitor_error: colors.error,
            selected: colors.selected,
            selected_foreground: colors.foreground,
            hover: colors.hover,
            border: colors.border,
            terminal_background: colors.panel,
            error: colors.error,
            success: colors.success,
            warning: colors.warning,
            scrim: colors.scrim.opacity(if dark { 0.40 } else { 0.18 }),
            dialog_scrim: colors.scrim.opacity(if dark { 0.48 } else { 0.30 }),
            floating_surface,
            modal_blur_radius: px(12.),
            floating_blur_radius: px(12.),
            floating_saturation: 1.0,
            tool_drawer_scrim: colors.scrim.opacity(if dark { 0.40 } else { 0.18 }),
            tool_drawer_blur_radius: px(2.),
            radius_sm: px(4.),
            radius: px(8.),
            control_radius: px(6.),
            radius_panel: px(8.),
            radius_dialog: px(8.),
            text_xs: px(12.),
            text_sm: px(14.),
            text_body: px(14.),
            text_heading: px(16.),
            text_title: px(20.),
            metrics: UiMetrics::resolve(
                kerminal_application::preferences::InterfaceDensity::Compact,
                px(16.),
            ),
            materials: BackgroundMaterials {
                root_base: colors.background,
                shell: colors.background,
                chrome: colors.sidebar,
                workspace: colors.background,
                panel: colors.panel,
                terminal_body_opacity: 1.0,
                terminal_header: colors.panel,
                image_visible: false,
                image_opacity: 0.0,
                image_veil: 0.0,
                compositing_is_opaque: true,
                window_background: gpui_kit::WindowBackgroundAppearance::Opaque,
            },
            dark_foreground: colors.dark_foreground,
            dark,
        };
        theme.materials = BackgroundMaterials::project(&theme, settings);
        theme
    }
}

/// When making changes to application settings, first update the color palette, then synchronize the settings with the custom-colored areas. This ensures that the window remains consistent in color, avoiding any discrepancies when the window is refreshed.
///
/// @author kongweiguang
pub(crate) fn apply_app_theme<T: 'static>(
    mode: ThemeMode,
    scheme: AppColorScheme,
    appearance: WindowAppearance,
    cx: &mut Context<T>,
) {
    cx.set_global(ActiveAppColorScheme(scheme));
    apply_theme_mode(mode, appearance, cx);
}

/// The changes to the system appearance only affect the light and dark versions of the same color scheme. The font sizes in the current interface will remain unchanged, ensuring that text scaling is not disrupted when the theme is reset.
///
/// @author kongweiguang
pub(crate) fn apply_theme_mode<T: 'static>(
    mode: ThemeMode,
    appearance: WindowAppearance,
    cx: &mut Context<T>,
) {
    let font_size = cx
        .try_global::<KitTheme>()
        .map(|theme| theme.font_size)
        .unwrap_or(px(16.));
    let kit_mode = match mode {
        ThemeMode::Light => KitThemeMode::Light,
        ThemeMode::Dark => KitThemeMode::Dark,
        ThemeMode::System => {
            if is_dark_appearance(appearance) {
                KitThemeMode::Dark
            } else {
                KitThemeMode::Light
            }
        }
    };
    KitTheme::change(kit_mode, None, cx.borrow_mut());
    let scheme = cx
        .try_global::<ActiveAppColorScheme>()
        .copied()
        .unwrap_or_default()
        .0;
    let tokens = ThemeTokens::for_scheme(appearance, mode, scheme);
    KitTheme::update(cx.borrow_mut(), |theme| {
        kit::apply_kit_palette(theme, tokens);
        theme.font_size = font_size;
    });
    sync_native_window_appearance(mode, cx);
}

/// In macOS, GPUI’s "Vibrant Appearance" also uses light to dark shades, which should be mapped consistently with the standard appearance settings.
fn is_dark_appearance(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

#[cfg(test)]
#[path = "../tests/unit/background_materials.rs"]
mod background_materials_tests;

#[cfg(test)]
#[path = "../tests/unit/theme_palette.rs"]
mod palette_tests;

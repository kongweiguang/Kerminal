//! Apply the idempotent properties of the color palette and background settings.
//!
//! @author kongweiguang

use gpui_kit::{Global, Hsla, WindowBackgroundAppearance};
use kerminal_application::preferences::{SettingsSnapshot, WindowBackdrop};

use super::ThemeTokens;

/// Only those original appearance coefficients that can be recalculated are saved. This prevents the accumulation of projected colors during transitions between windows or themes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackgroundMaterialSettings {
    pub(super) background_enabled: bool,
    pub(super) image_path_configured: bool,
    pub(super) background_opacity: u8,
    pub(super) window_opacity: u8,
    pub(super) window_backdrop: WindowBackdrop,
}

impl Global for BackgroundMaterialSettings {}

impl BackgroundMaterialSettings {
    /// Extract the boolean values, percentages, and window materials required for projection from the complete snapshot configuration. Do not include the local path in the global state.
    ///
    /// @author kongweiguang
    pub(crate) fn from_snapshot(snapshot: &SettingsSnapshot) -> Self {
        Self {
            background_enabled: snapshot.background_enabled,
            image_path_configured: !snapshot.background_image_path.trim().is_empty(),
            background_opacity: snapshot.background_opacity.min(100),
            window_opacity: snapshot.window_opacity.clamp(35, 100),
            window_backdrop: snapshot.window_backdrop,
        }
    }
}

impl Default for BackgroundMaterialSettings {
    /// Use the full opaque default setting before reading the configuration for the first time. This setting ensures stability without any issues related to wallpapers.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            background_enabled: false,
            image_path_configured: false,
            background_opacity: 100,
            window_opacity: 100,
            window_backdrop: WindowBackdrop::default(),
        }
    }
}

/// Surface materials are calculated instantly based on the opaque theme color schemes and default settings. Text and interactive colors do not participate in the transparent blending process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BackgroundMaterials {
    pub(crate) root_base: Hsla,
    pub(crate) shell: Hsla,
    pub(crate) chrome: Hsla,
    pub(crate) workspace: Hsla,
    pub(crate) panel: Hsla,
    pub(crate) terminal_body_opacity: f32,
    pub(crate) terminal_header: Hsla,
    pub(crate) image_visible: bool,
    pub(crate) image_opacity: f32,
    pub(crate) image_veil: f32,
    /// Only returns true when the entire window is opaque (`window_opacity == 100`). It does not depend on the wallpaper loading status.
    pub(crate) compositing_is_opaque: bool,
    /// The synthesized appearance is submitted to the GPUI platform for processing. Transparent windows are set to `Opaque`, while translucent windows can have their projections made blurred or completely transparent according to user settings.
    pub(crate) window_background: WindowBackgroundAppearance,
}

/// The window appearance is combined with the background effect based on the window’s opacity. `>= 100%` always uses the native `Opaque` method.
///
/// @author kongweiguang
pub(crate) fn project_window_background(
    window_opacity: u8,
    window_backdrop: WindowBackdrop,
) -> WindowBackgroundAppearance {
    if window_opacity.clamp(35, 100) >= 100 {
        WindowBackgroundAppearance::Opaque
    } else {
        match window_backdrop {
            WindowBackdrop::Blurred => WindowBackgroundAppearance::Blurred,
            WindowBackdrop::Transparent => WindowBackgroundAppearance::Transparent,
        }
    }
}

/// The host should use the same rules to derive the initial platform synthesis surface before creating main/side windows, thereby avoiding flickering in the first frame caused by creating and then flipping the interface using `Transparent`.
///
/// @author kongweiguang
pub fn window_background_for_settings(
    settings: Option<&SettingsSnapshot>,
) -> WindowBackgroundAppearance {
    let Some(settings) = settings else {
        return WindowBackgroundAppearance::Opaque;
    };
    project_window_background(settings.window_opacity, settings.window_backdrop)
}

impl BackgroundMaterials {
    /// Derive the root, workspace, navigation, and terminal surfaces from the opaque base color in one go. Repeat the process to maintain idempotence.
    ///
    /// When there is no wallpaper available, follow the principle of using a single surface for decoration:
    /// - The 100% opaque window preserves the original color schemes of each area (alpha = 1.0), without diluting the dominant colors.
    /// - The transparent window makes `root_base` and the embedded `shell` completely transparent.
    ///   The top-level shell area and the terminal each carry a layer of `window_opacity`. This
    ///   prevents multiple layers of the same color from overlapping, thereby avoiding distortions in
    ///   transparency or discoloration of darker terminals due to light-colored backgrounds.
    ///
    /// @author kongweiguang
    pub(super) fn project(theme: &ThemeTokens, settings: BackgroundMaterialSettings) -> Self {
        let clamped_window_opacity = settings.window_opacity.clamp(35, 100);
        let window_opacity = f32::from(clamped_window_opacity) / 100.0;
        let compositing_is_opaque = clamped_window_opacity >= 100;
        let window_background =
            project_window_background(clamped_window_opacity, settings.window_backdrop);
        let image_strength = if settings.background_enabled && settings.image_path_configured {
            f32::from(settings.background_opacity.min(100)) / 100.0
        } else {
            0.0
        };
        let image_visible = image_strength > 0.0;

        if !image_visible {
            if compositing_is_opaque {
                return Self {
                    root_base: theme.background,
                    shell: theme.background,
                    chrome: theme.sidebar,
                    workspace: theme.background,
                    panel: theme.panel,
                    terminal_body_opacity: 1.0,
                    terminal_header: theme.terminal_background,
                    image_visible: false,
                    image_opacity: 0.0,
                    image_veil: 0.0,
                    compositing_is_opaque: true,
                    window_background,
                };
            }

            let header_opacity = (window_opacity + 0.04).min(1.0);
            return Self {
                // Under the transparent window, there are a title bar, sidebars, a central
                // workspace, and terminals, each having a unique layer of surfaces. These layers do
                // not overlap with the underlying root_base or embedded shell, ensuring that the
                // slider percentages correspond accurately to the actual perspective.
                root_base: theme.background.opacity(0.0),
                shell: theme.background.opacity(0.0),
                chrome: theme.sidebar.opacity(window_opacity),
                workspace: theme.background.opacity(window_opacity),
                panel: theme.panel.opacity(window_opacity),
                terminal_body_opacity: window_opacity,
                terminal_header: theme.terminal_background.opacity(header_opacity),
                image_visible: false,
                image_opacity: 0.0,
                image_veil: 0.0,
                compositing_is_opaque: false,
                window_background,
            };
        }

        let transparency_depth = 1.0 - window_opacity;
        let (min_chrome, base_veil) = if theme.dark {
            (0.36, 0.30)
        } else {
            (0.40, 0.42)
        };
        let chrome_opacity = clamp_alpha(
            (if theme.dark { 0.62 } else { 0.66 })
                - transparency_depth * 0.06
                - image_strength * 0.26,
            min_chrome,
            0.82,
        );
        let workspace_opacity = clamp_alpha(0.12 - image_strength * 0.10, 0.035, 0.12);
        let terminal_surface_opacity = clamp_alpha(0.14 - image_strength * 0.12, 0.04, 0.84);
        let terminal_header_opacity = clamp_alpha(0.28 - image_strength * 0.08, 0.20, 0.28);
        let image_veil =
            clamp_alpha(1.0 - image_strength * (1.0 - base_veil), base_veil, 1.0) * window_opacity;
        let root_base = theme.background.opacity(window_opacity);
        let workspace = theme.background.opacity(window_opacity * workspace_opacity);

        Self {
            root_base,
            // In wallpaper mode, the embedded container reuses the surface of the outer workspace, avoiding multiple layers of overlapping wallpapers.
            shell: theme.background.opacity(0.0),
            chrome: theme.sidebar.opacity(window_opacity * chrome_opacity),
            workspace,
            panel: theme.panel.opacity(window_opacity * chrome_opacity),
            terminal_body_opacity: window_opacity * terminal_surface_opacity,
            terminal_header: theme
                .terminal_background
                .opacity(window_opacity * terminal_header_opacity),
            image_visible: true,
            // The transparency of the image will be scaled accordingly to the transparency of the window. This ensures that even when the window transparency is reduced after the wallpaper is enabled, the image still can be seen on the desktop.
            image_opacity: window_opacity,
            image_veil,
            compositing_is_opaque,
            window_background,
        }
    }
}

/// Limit the output of the surface transparency formula, ensuring that the protection percentage boundaries are respected. Also, handle the input related to theme switching accordingly.
///
/// @author kongweiguang
fn clamp_alpha(value: f32, min: f32, max: f32) -> f32 {
    value.clamp(min, max)
}

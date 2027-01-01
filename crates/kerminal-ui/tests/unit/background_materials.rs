//! Background material projection boundary testing.
//!
//! @author kongweiguang

use crate::theme::{BackgroundMaterialSettings, BackgroundMaterials, ThemeTokens};
use gpui_kit::{WindowAppearance, WindowBackgroundAppearance};
use kerminal_application::preferences::{AppColorScheme, ThemeMode, WindowBackdrop};

impl ThemeTokens {
    /// For testing existing components, the default color scheme is used. For production environments, the full color configuration is always applied.
    ///
    /// @author kongweiguang
    pub(crate) fn for_appearance(appearance: WindowAppearance) -> Self {
        Self::for_scheme(appearance, ThemeMode::System, AppColorScheme::Kerminal)
    }

    /// Maintain the default color scheme used for testing existing materials. Avoid adding any unnecessary interfaces for testing purposes in the production module.
    ///
    /// @author kongweiguang
    pub(crate) fn for_mode(appearance: WindowAppearance, mode: ThemeMode) -> Self {
        Self::for_scheme(appearance, mode, AppColorScheme::Kerminal)
    }

    /// For base color projection materials, it is necessary to ensure that surfaces with reduced transparency cannot be reused.
    ///
    /// @author kongweiguang
    fn for_dark_with_materials(dark: bool, settings: BackgroundMaterialSettings) -> Self {
        Self::for_palette_with_materials(dark, AppColorScheme::Kerminal, settings)
    }
}

/// When the screen is opaque and lacks wallpapers, all surfaces remain accurately colored (alpha = 1.0). In this case, the window uses native Opaque mode.
///
/// @author kongweiguang
#[test]
fn opaque_window_without_wallpaper_preserves_exact_solid_palette() {
    let theme = ThemeTokens::for_dark_with_materials(
        true,
        BackgroundMaterialSettings {
            background_enabled: false,
            image_path_configured: false,
            background_opacity: 100,
            window_opacity: 100,
            window_backdrop: WindowBackdrop::Blurred,
        },
    );
    let materials = theme.materials;

    assert!(materials.compositing_is_opaque);
    assert_eq!(
        materials.window_background,
        WindowBackgroundAppearance::Opaque
    );
    assert_eq!(materials.root_base.a, 1.0);
    assert_eq!(materials.shell.a, 1.0);
    assert_eq!(materials.chrome.a, 1.0);
    assert_eq!(materials.workspace.a, 1.0);
    assert_eq!(materials.panel.a, 1.0);
    assert_eq!(materials.terminal_body_opacity, 1.0);
    assert_eq!(materials.terminal_header.a, 1.0);
    assert!(!materials.image_visible);
}

/// When there is a wallpaper and the window is 100% opaque, only the background color of the full viewport should remain opaque. The materials in the workspace must be transparent enough to show through the image.
#[test]
fn wallpaper_materials_keep_only_the_root_base_opaque() {
    let theme = ThemeTokens::for_dark_with_materials(
        true,
        BackgroundMaterialSettings {
            background_enabled: true,
            image_path_configured: true,
            background_opacity: 100,
            window_opacity: 100,
            window_backdrop: WindowBackdrop::Blurred,
        },
    );
    let materials = theme.materials;

    assert!(materials.compositing_is_opaque);
    assert_eq!(
        materials.window_background,
        WindowBackgroundAppearance::Opaque
    );
    assert_eq!(materials.root_base.a, 1.0);
    assert_eq!(materials.shell.a, 0.0);
    assert!(materials.chrome.a < 1.0);
    assert!(materials.workspace.a < 1.0);
    assert!(materials.terminal_body_opacity < 1.0);
    assert!(materials.image_visible);
    assert_eq!(materials.image_opacity, 1.0);
}

/// When the window transparency is less than 100%, projection should be performed based on a single surface. No overlay of root_base/shell is required, and the platform background material should be mapped correctly.
///
/// @author kongweiguang
#[test]
fn reduced_window_opacity_marks_compositing_as_translucent() {
    for (backdrop, expected_appearance) in [
        (WindowBackdrop::Blurred, WindowBackgroundAppearance::Blurred),
        (
            WindowBackdrop::Transparent,
            WindowBackgroundAppearance::Transparent,
        ),
    ] {
        let theme = ThemeTokens::for_dark_with_materials(
            false,
            BackgroundMaterialSettings {
                background_enabled: false,
                image_path_configured: false,
                background_opacity: 100,
                window_opacity: 74,
                window_backdrop: backdrop,
            },
        );
        let materials = theme.materials;

        assert!(!materials.compositing_is_opaque);
        assert_eq!(materials.window_background, expected_appearance);
        assert_eq!(materials.root_base.a, 0.0);
        assert_eq!(materials.shell.a, 0.0);
        assert!((materials.chrome.a - 0.74).abs() < 1e-4);
        assert!((materials.workspace.a - 0.74).abs() < 1e-4);
        assert!((materials.panel.a - 0.74).abs() < 1e-4);
        assert!((materials.terminal_body_opacity - 0.74).abs() < 1e-4);
        assert_eq!(materials.image_opacity, 0.0);
    }
}

/// When both the wallpaper and transparent windows are enabled, the transparency of the images will scale automatically with the transparency of the windows. This ensures that the images still remain visible on the desktop.
///
/// @author kongweiguang
#[test]
fn wallpaper_with_reduced_window_opacity_scales_image_and_veil() {
    let theme = ThemeTokens::for_dark_with_materials(
        true,
        BackgroundMaterialSettings {
            background_enabled: true,
            image_path_configured: true,
            background_opacity: 80,
            window_opacity: 60,
            window_backdrop: WindowBackdrop::Transparent,
        },
    );
    let materials = theme.materials;

    assert!(!materials.compositing_is_opaque);
    assert_eq!(
        materials.window_background,
        WindowBackgroundAppearance::Transparent
    );
    assert!(materials.image_visible);
    assert!((materials.image_opacity - 0.60).abs() < 1e-4);
    assert!((materials.root_base.a - 0.60).abs() < 1e-4);
    assert!(materials.image_veil > 0.0 && materials.image_veil < 0.60);
}

/// Applying the same settings multiple times to the transparency palette prevents sudden changes in brightness and avoids issues related to alpha multiplication after saving changes.
#[test]
fn material_projection_is_idempotent_from_base_palette() {
    let settings = BackgroundMaterialSettings {
        background_enabled: true,
        image_path_configured: true,
        background_opacity: 65,
        window_opacity: 88,
        window_backdrop: WindowBackdrop::Blurred,
    };
    let theme = ThemeTokens::for_mode(WindowAppearance::Dark, ThemeMode::Dark);
    let first = BackgroundMaterials::project(&theme, settings);
    let second = BackgroundMaterials::project(&theme, settings);

    assert_eq!(first, second);
    assert_eq!(first.shell.a, 0.0);
    assert!(first.image_veil > 0.0);
}

/// The nested content container cannot accumulate the transparent material of the host; the color of the overlay, fields, and text still needs to be readable.
///
/// @author kongweiguang
#[test]
fn tool_content_leaves_surface_compositing_to_its_host() {
    for scheme in AppColorScheme::ALL {
        for dark in [false, true] {
            for (image, opacity) in [(false, 100), (false, 35), (true, 100), (true, 74)] {
                let base = ThemeTokens::for_palette_with_materials(
                    dark,
                    scheme,
                    BackgroundMaterialSettings {
                        background_enabled: image,
                        image_path_configured: image,
                        background_opacity: 100,
                        window_opacity: opacity,
                        window_backdrop: WindowBackdrop::Blurred,
                    },
                );
                let content = base.for_tool_panel();
                let repeated = content.for_tool_panel();
                assert!(base.materials.chrome.a > 0.);
                if image || opacity < 100 {
                    assert!(base.materials.chrome.a < 1.);
                } else {
                    assert_eq!(base.materials.chrome.a, 1.);
                }
                assert_eq!(content.tool_panel_surface.a, 0.);
                assert_eq!(content.materials.shell.a, 0.);
                assert_eq!(content.materials.chrome.a, 0.);
                assert_eq!(content.materials, repeated.materials);
                assert_eq!(content.panel, base.panel);
                assert_eq!(content.code_surface(), base.panel);
                assert_eq!(content.content_surface(), repeated.content_surface());
                if image || opacity < 100 {
                    assert!(content.content_surface().a < 0.3);
                } else {
                    assert_eq!(content.content_surface(), base.panel);
                }
                assert_eq!(content.foreground, base.foreground);
                assert_eq!(content.field_surface(), base.field_surface());
                assert_eq!(content.floating_surface, base.floating_surface);
            }
        }
    }
}

/// The color scheme used for the workbench should not be repeated. The transparency of the material should also not be reduced. Additionally, the colors chosen should not interfere with the original theme of the system.
///
/// @author kongweiguang
#[test]
fn workbench_palette_preserves_material_alpha_in_all_theme_modes() {
    for appearance in [WindowAppearance::Light, WindowAppearance::Dark] {
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            let base = ThemeTokens::for_mode(appearance, mode);
            let first = base.for_workbench();
            let repeated = first.for_workbench();
            assert_eq!(first.materials, repeated.materials);
            assert_eq!(first.sidebar, repeated.sidebar);
            assert_eq!(first.materials.chrome.a, base.materials.chrome.a);
            assert_eq!(first.materials.workspace.a, base.materials.workspace.a);
            assert_eq!(first.materials.panel.a, base.materials.panel.a);
            assert_eq!(first.dark, base.dark);
            assert_ne!(first.foreground, first.sidebar);
        }
    }
}

/// Platforms with no background filters must conceal the underlying text. The same sharing token can be used to control menus, pop-ups, and free tools simultaneously.
///
/// @author kongweiguang
#[test]
fn floating_surfaces_keep_content_readable_without_a_backdrop_filter() {
    for appearance in [WindowAppearance::Light, WindowAppearance::Dark] {
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            let theme = ThemeTokens::for_mode(appearance, mode);
            assert_eq!(theme.floating_surface, theme.tool_panel_floating_surface);
            assert_eq!(theme.floating_surface, theme.context_menu_surface());
            #[cfg(target_os = "windows")]
            assert!((0.9..1.0).contains(&theme.floating_surface.a));
            #[cfg(not(target_os = "windows"))]
            assert_eq!(theme.floating_surface.a, 1.0);
        }
    }
}

/// The public API used for initializing desktop windows must have a single origin associated with `BackgroundMaterials::project`.
///
/// @author kongweiguang
#[test]
fn window_background_for_settings_matches_material_projection() {
    use crate::window_background_for_settings;
    use kerminal_application::preferences::SettingsSnapshot;

    assert_eq!(
        window_background_for_settings(None),
        WindowBackgroundAppearance::Opaque
    );
    let mut snapshot = SettingsSnapshot::default();
    assert_eq!(
        window_background_for_settings(Some(&snapshot)),
        WindowBackgroundAppearance::Opaque
    );
    snapshot.window_opacity = 82;
    snapshot.window_backdrop = WindowBackdrop::Blurred;
    assert_eq!(
        window_background_for_settings(Some(&snapshot)),
        WindowBackgroundAppearance::Blurred
    );
    snapshot.window_backdrop = WindowBackdrop::Transparent;
    assert_eq!(
        window_background_for_settings(Some(&snapshot)),
        WindowBackgroundAppearance::Transparent
    );
}

/// The registered root surface plugin for `kerminal_ui::init` ensures that, without modifying the
/// vendored `gpui-component` plugin, non-transparent windows (such as transparent/system-filtered
/// ones) will have a transparent root surface during the first frame, and remain transparent during
/// transitions between different states. Transparent windows, however, continue to display the
/// original color scheme of the theme.
///
/// @author kongweiguang
#[gpui_kit::test]
fn root_background_plugin_clears_surface_for_translucent_windows(
    app: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::{
        AppContext as _, Context, InteractiveElement as _, IntoElement, Render, Styled as _,
        Window, base::RootPlugin as _, component::ActiveTheme as _, div, transparent_black,
    };

    struct EmptyView;
    impl Render for EmptyView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full()
        }
    }

    app.update(crate::init);
    let (root_entity, visual) = app.add_window_view(|window, cx| {
        let view = cx.new(|_| EmptyView);
        gpui_kit::base::Root::new(view, window, cx)
    });
    visual.update(|window, cx| {
        let plugin = root_entity
            .read(cx)
            .plugin::<crate::WindowBackgroundRootPlugin>()
            .expect("kerminal_ui::init must register WindowBackgroundRootPlugin");
        assert!(
            !plugin.read(cx).has_open_layers(cx),
            "background plugin must not claim open layers during Inspector picking"
        );

        let theme_bg: gpui_kit::Fill = cx.theme().tokens.background.into();

        // Opaque keeps gpui-component's solid theme background untouched.
        let mut opaque_surface = div().id("root-opaque").bg(theme_bg.clone());
        window.set_background_appearance(WindowBackgroundAppearance::Opaque);
        plugin.update(cx, |plugin, cx| {
            plugin.style(&mut opaque_surface, window, cx)
        });
        assert_eq!(opaque_surface.style().background, Some(theme_bg.clone()));

        // Transparent & Blurred replace the solid theme background with transparent_black().
        for appearance in [
            WindowBackgroundAppearance::Transparent,
            WindowBackgroundAppearance::Blurred,
        ] {
            let mut translucent_surface = div().id("root-translucent").bg(theme_bg.clone());
            window.set_background_appearance(appearance);
            plugin.update(cx, |plugin, cx| {
                plugin.style(&mut translucent_surface, window, cx)
            });
            assert_eq!(
                translucent_surface.style().background,
                Some(transparent_black().into())
            );
        }

        // Switching back to Opaque restores the solid theme background cleanly.
        let mut restored_surface = div().id("root-restored").bg(theme_bg.clone());
        window.set_background_appearance(WindowBackgroundAppearance::Opaque);
        plugin.update(cx, |plugin, cx| {
            plugin.style(&mut restored_surface, window, cx)
        });
        assert_eq!(restored_surface.style().background, Some(theme_bg));
    });
}

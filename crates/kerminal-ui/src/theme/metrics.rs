//! The density only affects the visual representation of elements. Meanwhile, the window rem scales both the area for rendering and the area occupied by the Kit controls.
//!
//! @author kongweiguang

use gpui_kit::{App, Global, Pixels, px};
use kerminal_application::preferences::InterfaceDensity;

/// The currently confirmed density indicates a preference level, and does not reflect any actual transaction or business state settings.
#[derive(Clone, Copy)]
pub(crate) struct ActiveInterfaceDensity(pub(crate) InterfaceDensity);

impl Global for ActiveInterfaceDensity {}

/// If the same area shares dimensions, the controls will still maintain the focus, hit events, and other state-related behaviors of the Kit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UiMetrics {
    pub(crate) panel_padding: Pixels,
    pub(crate) control_height: Pixels,
    pub(crate) toolbar_height: Pixels,
    pub(crate) row_height: Pixels,
    pub(crate) icon_size: Pixels,
    pub(crate) gap: Pixels,
    pub(crate) section_gap: Pixels,
    pub(crate) dialog_padding: Pixels,
}

impl UiMetrics {
    /// The default design baseline is 16px rem. When text is enlarged, sufficient whitespace and
    /// effective rendering areas are maintained to avoid issues caused by oversizing the text
    /// elements without proper adaptation. Dialog boxes are given appropriate amounts of
    /// whitespace. The density adjustment is primarily aimed at ensuring smooth rendering of
    /// frequently used toolbar and list items. The fixed width of form elements remains unchanged
    /// during scaling.
    pub(crate) fn resolve(density: InterfaceDensity, rem_size: Pixels) -> Self {
        let scale = rem_size.as_f32() / 16.;
        let (padding, control, toolbar, row, gap, section) = match density {
            InterfaceDensity::Compact => (12., 32., 40., 32., 8., 16.),
            InterfaceDensity::Comfortable => (16., 36., 44., 36., 12., 20.),
            InterfaceDensity::Spacious => (20., 40., 48., 40., 16., 24.),
        };
        Self {
            panel_padding: px(padding * scale),
            control_height: px(control * scale),
            toolbar_height: px(toolbar * scale),
            row_height: px(row * scale),
            icon_size: px(16. * scale),
            gap: px(gap * scale),
            section_gap: px(section * scale),
            dialog_padding: px(24. * scale),
        }
    }

    /// When it is the first time setting this parameter, the default value of “compact” should be used. After that, only the density of Root nodes will be considered for consumption.
    pub(super) fn current(rem_size: Pixels, cx: &App) -> Self {
        let density = cx
            .try_global::<ActiveInterfaceDensity>()
            .map(|density| density.0)
            .unwrap_or(InterfaceDensity::Compact);
        Self::resolve(density, rem_size)
    }
}

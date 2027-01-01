//! Native GPUI interface layer of Kerminal.
//!
//! @author kongweiguang

extern crate gpui_kit as gpui;

#[cfg(feature = "acceptance-metrics")]
#[path = "../tests/acceptance/acceptance_metrics.rs"]
pub mod acceptance_metrics;
pub mod features;
mod keybindings;
pub mod locale;
pub mod plugins;
#[allow(
    dead_code,
    reason = "Wave 1 共享原语 API，待 ui-features 与 RootView 迁移接入"
)]
pub(crate) mod primitives;
pub mod recovery;
mod root;
mod shell_arguments;
mod terminal_background;
mod terminal_canvas;
mod terminal_input_handler;
mod terminal_interaction;
mod terminal_metrics;
mod theme;
mod ui_backdrop;
mod ui_button;
mod ui_motion;
mod ui_popup;
mod ui_surface;
pub mod window_state;

#[cfg(test)]
#[path = "../tests/unit/focus_trap.rs"]
mod focus_trap_tests;

// The command service fixture for workbench host tests is shared by several test module trees; declared only once
// at the crate root so the same file is not compiled into multiple modules (clippy::duplicate_mod).
#[cfg(test)]
#[path = "../tests/support/root_commands_service.rs"]
pub(crate) mod root_commands_service;

#[cfg(feature = "right-rail-acceptance")]
pub use features::files::{RightRailSftpTransferItem, RightRailSftpTransferTarget};
pub use features::{editor::FileEditorWorkspace, preferences::PreferencesPanel};
pub use keybindings::KeybindingPlatform;
pub use recovery::{
    StartupRecoveryBusyState, StartupRecoveryDataState, StartupRecoveryEvent,
    StartupRecoveryFeedback, StartupRecoveryPresentation, StartupRecoveryView,
};
#[cfg(feature = "right-rail-acceptance")]
pub use root::RightRailAcceptanceShellSnapshot;
#[cfg(feature = "right-rail-acceptance")]
pub use root::SettingsAcceptanceState;
#[cfg(feature = "right-rail-acceptance")]
pub use root::{AcceptanceImeEvent, SuggestionsAcceptanceState};
#[cfg(feature = "right-rail-acceptance")]
pub use root::{AgentAcceptanceSetup, ComposeAcceptanceOpenRequest};
pub use root::{
    AppServices, DetachedPaneRuntime, DetachedTabTransfer, McpStdioLaunchInfo, QuitIntent,
    RootHostLifecycle, RootView, RootViewEvent, WindowCoordinator, WindowRole,
};
pub use root::{PluginUiBridge, PluginUiRegistration};
pub use theme::window_background_for_settings;

/// Keeps the root surface of non-opaque windows transparent, letting the system compositor (transparent/frosted/Mica) show through
/// only outside areas the application explicitly paints, avoiding direct modification of vendored `gpui-component`'s `RootPlugin::style`.
///
/// Registered after `gpui_kit::init(cx)`, ensuring this plugin's `style` hook runs right after `gpui-component`'s default background
/// and before `Root`'s first-frame layout and paint, with zero first-frame flicker and zero double painting.
///
/// @author kongweiguang
pub(crate) struct WindowBackgroundRootPlugin;

impl gpui_kit::Render for WindowBackgroundRootPlugin {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::div()
    }
}

impl gpui_kit::base::RootPlugin for WindowBackgroundRootPlugin {
    fn style(
        &self,
        surface: &mut gpui_kit::Stateful<gpui_kit::Div>,
        window: &mut gpui_kit::Window,
        _cx: &mut gpui_kit::App,
    ) {
        use gpui_kit::Styled as _;
        if window.background_appearance() != gpui_kit::WindowBackgroundAppearance::Opaque {
            surface.style().background = Some(gpui_kit::transparent_black().into());
        }
    }

    fn has_open_layers(&self, _cx: &gpui_kit::App) -> bool {
        false
    }
}

/// Registers Kit base keybindings first, then mounts the transparent root-surface plugin with overrides scoped to selectors and focused terminals, preserving normal focus navigation of other controls.
///
/// @author kongweiguang
pub fn init(cx: &mut gpui_kit::App) {
    gpui_kit::init(cx);
    gpui_kit::base::Root::register_plugin::<WindowBackgroundRootPlugin>(cx, |_, _| {
        WindowBackgroundRootPlugin
    });
    features::input_composition::init(cx);
    terminal_input_handler::init(cx);
}

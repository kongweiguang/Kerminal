//! Kerminal 的原生 GPUI 界面层。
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

// 工作台宿主测试的命令服务 fixture 由多棵测试模块树共用；在 crate 根只声明
// 一次，避免同一文件被重复载入成多个模块（clippy::duplicate_mod）。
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

/// 保持非不透明窗口的根表面透明，让系统合成器（透明/磨砂/Mica）仅在应用显式绘制区域之外透出，
/// 避免直接修改 vendored `gpui-component` 的 `RootPlugin::style`。
///
/// 在 `gpui_kit::init(cx)` 之后注册，确保本插件的 `style` 钩子紧随 `gpui-component` 的默认背景之后执行、
/// 且早于 `Root` 首帧布局与绘制，零首帧闪烁、零重复绘制。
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

/// 先注册 Kit 基础按键，再挂载透明根表面插件并限定选择器和聚焦终端的覆盖，保留其它控件的正常焦点导航。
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

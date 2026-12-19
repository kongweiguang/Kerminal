//! Kerminal 的原生 GPUI 界面层。
//!
//! @author kongweiguang

extern crate gpui_kit as gpui;

#[cfg(feature = "acceptance-metrics")]
pub mod acceptance_metrics;
pub mod features;
mod keybindings;
pub mod locale;
pub mod plugins;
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
pub use kerminal_application::data_migration::StartupRecoverySummary;
pub use keybindings::KeybindingPlatform;
pub use recovery::{
    StartupRecoveryBackupTarget, StartupRecoveryBusyState, StartupRecoveryDataState,
    StartupRecoveryDirectoryHandler, StartupRecoveryEvent, StartupRecoveryFeedback,
    StartupRecoveryPresentation, StartupRecoveryView,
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

/// 先注册 Kit 基础按键，再限定选择器和聚焦终端的覆盖，保留其它控件的正常焦点导航。
pub fn init(cx: &mut gpui_kit::App) {
    gpui_kit::init(cx);
    features::input_composition::init(cx);
    terminal_input_handler::init(cx);
}

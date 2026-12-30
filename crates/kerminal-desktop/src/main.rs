//! GPUI desktop composition root.
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

// Action derive 固定展开 gpui:: 路径；macOS 菜单与原生探针共用同一 Kit facade。
#[cfg(any(target_os = "macos", feature = "acceptance-metrics"))]
extern crate gpui_kit as gpui;

#[cfg(feature = "acceptance-metrics")]
mod acceptance_metrics;
mod bootstrap;
mod composition;
mod config_root;
mod configuration_validation;
mod external_activation;
#[cfg(feature = "right-rail-acceptance")]
mod external_plugin_acceptance;
#[cfg(target_os = "linux")]
mod fonts;
mod host_coordinator;
#[cfg(feature = "right-rail-acceptance")]
mod host_editor_acceptance;
mod logging;
#[cfg(feature = "acceptance-metrics")]
mod native_list_probe;
mod platform_lifecycle;
#[cfg(feature = "right-rail-acceptance")]
mod plugin_acceptance;
mod plugin_catalogs;
#[cfg(all(feature = "acceptance", feature = "right-rail-acceptance"))]
mod plugin_extensions_acceptance;
#[cfg(all(windows, feature = "right-rail-acceptance"))]
mod plugin_host_form_acceptance;
#[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
mod plugin_list_performance_acceptance;
#[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
mod plugin_performance_acceptance;
#[cfg(all(windows, feature = "right-rail-acceptance"))]
mod plugin_restart_acceptance;
mod plugins;
mod profile_import;
mod recovery_directory;
mod recovery_support;
mod recovery_text;
#[cfg(feature = "right-rail-acceptance")]
mod right_rail_acceptance;
mod runtime;
mod session_log_runtime;
#[cfg(feature = "right-rail-acceptance")]
mod settings_acceptance;
mod startup_coordinator;
mod update_configuration;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    future::Future,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    pin::Pin,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(target_os = "linux")]
use gpui::WindowDecorations;
use gpui::{
    App, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size,
};
use gpui_kit::AppContext as _;
use gpui_kit::component::TitleBar;
use kerminal_application::{
    AppError, AppResult,
    data_migration::{DataMigrationInspection, DataMigrationReport, RecoveryAction},
    platform::ExternalActivation,
    platform::window_state::{
        WindowStateLoad, WindowStateRepository, WindowStateUnavailableReason,
    },
};
use kerminal_infrastructure::platform::window_state::WindowStateStore;
use kerminal_ui::{
    AppServices, DetachedTabTransfer, QuitIntent, RootView, RootViewEvent,
    StartupRecoveryBusyState, StartupRecoveryEvent, StartupRecoveryFeedback,
    StartupRecoveryPresentation, WindowCoordinator, WindowRole,
    window_state::{WindowStateBinding, restored_window_bounds},
};
use sha2::{Digest, Sha256};
use single_application::{PrimaryInstance, SecondaryInstance, SingleApplication};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant as TokioInstant,
};

use crate::composition::DesktopComposition;
use crate::config_root::ConfigRoot;
use crate::external_activation::{
    ActivationQueueSender, ActivationRequest, activation_from_os, activation_queue, encode_message,
};
#[cfg(target_os = "windows")]
use crate::host_coordinator::PrimaryListenerRecovery;
use crate::host_coordinator::{
    HostCommand, HostCoordinator, HostCoordinatorSender, HostResponse, PrimaryListener,
    UpdateHostAction,
};
use crate::runtime::ApplicationRuntime;
use crate::startup_coordinator::{
    DesktopStartupCoordinator, DesktopStartupPhase, RecoveryOpenError, RecoveryWindow,
    StartupContext, busy_state_for, localized_app_error, open_directory_in_background,
    open_recovery_window, presentation_for_context, presentation_for_failure,
    presentation_with_error,
};
#[cfg(target_os = "macos")]
use gpui_kit::{
    KeyBinding, KeyBindingContextPredicate, Menu, MenuItem, NoAction, OsAction, SystemMenuType,
};

const APPLICATION_ID: &str = "io.github.kongweiguang.kerminal";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(12);
const WINDOW_STATE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const SINGLE_INSTANCE_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const PENDING_ACTIVATION_CAPACITY: usize = 16;

type StartupError = Arc<Mutex<Option<String>>>;
type SharedLogGuard = Arc<Mutex<Option<logging::DesktopLogGuard>>>;
type SharedLaunchState = Rc<RefCell<DesktopLaunchState>>;
type CleanupTask = tokio::task::JoinHandle<AppResult<()>>;
type McpStartupFuture = Pin<
    Box<
        dyn Future<Output = AppResult<kerminal_application::mcp_runtime::McpRuntimeSnapshot>>
            + 'static,
    >,
>;

/// 单实例、激活队列和宿主 owner 在恢复与工作台之间共享；PrimaryInstance 只在真正进入工作台时移交。
struct DesktopLaunchState {
    instance_id: String,
    primary: Option<PrimaryInstance<String>>,
    activation_sender: ActivationQueueSender,
    activation_receiver: Option<mpsc::Receiver<ActivationRequest>>,
    activation_target: Option<(gpui_kit::Entity<RootView>, gpui_kit::AnyWindowHandle)>,
    activation_listener_started: bool,
    pending_activations: Vec<ActivationRequest>,
    initial_activation: Option<ExternalActivation>,
    host: Option<HostCoordinator>,
    cleanup_tasks: CleanupTaskQueue,
    cleanup_deadline: Option<TokioInstant>,
}

/// 后台已经完成迁移、插件冻结和服务装配的结果；AppServices 仍在 GPUI 线程投影，避免跨线程传递视图适配器。
struct PreparedComposition {
    context: StartupContext,
    instance_id: String,
    report: DataMigrationReport,
    composition: DesktopComposition,
    startup_plugins: Arc<plugins::startup::StartupPlugins>,
    window_state_repository: Arc<dyn WindowStateRepository>,
    window_state_load: WindowStateLoad,
    builtin_plugins_only: bool,
    presentation: StartupRecoveryPresentation,
    reacquired_primary: Option<PrimaryInstance<String>>,
}

/// GPUI 线程所需的一次工作台启动输入；宿主协调器另由 DesktopLaunchState 保存到最终收尾。
struct WorkbenchLaunch {
    context: StartupContext,
    instance_id: String,
    switch_instance: bool,
    report: DataMigrationReport,
    services: AppServices,
    mcp_startup: McpStartupFuture,
    host_sender: HostCoordinatorSender,
    runtime_handle: tokio::runtime::Handle,
    window_state_repository: Arc<dyn WindowStateRepository>,
    window_state_load: WindowStateLoad,
    startup_plugins: Arc<plugins::startup::StartupPlugins>,
    builtin_plugins_only: bool,
    presentation: StartupRecoveryPresentation,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_telemetry: Option<Arc<Mutex<serde_json::Value>>>,
}

/// 窗口已创建但尚未提交的工作台；日志初始化尝试结束后关闭恢复窗口并切换实例身份，失败不阻断。
struct PendingWorkbenchOpen {
    _window: gpui_kit::AnyWindowHandle,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    instance_id: String,
    switch_instance: bool,
    logging_task: tokio::task::JoinHandle<()>,
}

/// 初次启动只有两种可见结果：已装配的工作台，或不装配任何运行态服务的恢复会话。
struct RecoveryStartup {
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
}

enum CoordinatedStartup {
    Ready(Box<PreparedComposition>),
    Recovery(Box<RecoveryStartup>),
}

/// 装配失败也保留当时的根和预检，失败后可以原地重试，不应退回 Win32 MessageBox。
struct StartupPreparationError {
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    error: AppError,
}

/// 后台恢复动作的统一失败回执；JoinError 和取消也会转换成可见的类型化错误。
struct RecoveryFailure {
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    error: AppError,
    pending_primary_cleanup: Option<PrimaryInstance<String>>,
}

/// GPUI 线程共享的宿主能力；后台闭包只克隆其中 Send 的 runtime、日志和单实例字段。
#[derive(Clone)]
struct UiShared {
    runtime_handle: tokio::runtime::Handle,
    launch_state: SharedLaunchState,
    logging: SharedLogGuard,
    startup_error: StartupError,
    coordinator: Rc<RefCell<DesktopStartupCoordinator>>,
    #[cfg(target_os = "macos")]
    reopen_window_handle: Arc<Mutex<Option<gpui_kit::AnyWindowHandle>>>,
    #[cfg(target_os = "macos")]
    macos_quit_root: Rc<RefCell<Option<gpui_kit::WeakEntity<RootView>>>>,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
}

/// 当前恢复窗口的上下文和操作代次；迟到的后台回执不能覆盖更新后的根或新操作。
struct RecoverySession {
    shared: UiShared,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    window: Option<RecoveryWindow>,
    generation: u64,
}

/// macOS 菜单退出动作只桥接到 Root 关闭门禁，不直接结束 GPUI 应用。
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.requestQuit", no_json, no_register)]
struct MacApplicationQuit;

/// macOS 应用菜单“设置”动作，激活当前或主窗口并打开单例设置标签。
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.openSettings", no_json, no_register)]
struct MacOpenSettings;

/// macOS 标准应用与窗口菜单动作，补齐系统级隐藏、最小化、缩放与全屏交互。
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.hide", no_json, no_register)]
struct MacHide;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.hideOthers", no_json, no_register)]
struct MacHideOthers;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.showAll", no_json, no_register)]
struct MacShowAll;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.minimizeWindow", no_json, no_register)]
struct MacMinimizeWindow;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.zoomWindow", no_json, no_register)]
struct MacZoomWindow;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.toggleFullScreen", no_json, no_register)]
struct MacToggleFullScreen;

/// macOS 从 Finder/Dock 启动 GUI 进程时默认软文件描述符上限仅 256；
/// 启动早期按系统硬上限夹紧提升到 8192，避免多标签 PTY/SSH/MCP/监听触发 EMFILE。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
fn configure_macos_file_descriptor_limit() {
    #[repr(C)]
    struct RLimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const RLIMIT_NOFILE: i32 = 8;
    const TARGET_NOFILE: u64 = 8192;

    unsafe extern "C" {
        fn getrlimit(resource: i32, rlp: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, rlp: *const RLimit) -> i32;
    }

    let mut limit = RLimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit`/`setrlimit` 为 POSIX 系统调用，`limit` 在调用期间有效对齐且仅在启动早期单线程执行。
    unsafe {
        if getrlimit(RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < TARGET_NOFILE {
            let desired = TARGET_NOFILE.min(limit.rlim_max);
            if desired > limit.rlim_cur {
                limit.rlim_cur = desired;
                let _ = setrlimit(RLIMIT_NOFILE, &limit);
            }
        }
    }
}

/// 统一主副窗口标题栏配置；macOS 针对 Kerminal 36px 标题栏将 12pt 交通灯居中对齐至 `(12, 12)`。
///
/// @author kongweiguang
fn kerminal_title_bar_options(title: impl Into<gpui::SharedString>) -> TitlebarOptions {
    TitlebarOptions {
        title: Some(title.into()),
        #[cfg(target_os = "macos")]
        traffic_light_position: Some(gpui::point(px(12.0), px(12.0))),
        ..TitleBar::title_bar_options()
    }
}

/// Windows 抑制系统级缺 DLL 与崩溃模态弹窗，避免第三方插件缺运行库时阻塞子进程退出与宿主握手。
///
/// @author kongweiguang
#[cfg(windows)]
fn configure_windows_process_error_mode() {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    };
    // SAFETY: `SetErrorMode` 为进程级纯标志位设置，启动早期调用无线程竞争，并保留既有标志位。
    unsafe {
        let current = SetErrorMode(0);
        SetErrorMode(current | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
}

/// 验收参数缺少编译能力时明确拒绝，不能意外落入用户桌面启动；普通启动仍受迁移门禁保护。
///
/// @author kongweiguang
fn main() {
    #[cfg(windows)]
    configure_windows_process_error_mode();
    #[cfg(target_os = "macos")]
    configure_macos_file_descriptor_limit();
    kerminal_infrastructure::ensure_rustls_ring_provider();
    #[cfg(not(feature = "acceptance-metrics"))]
    if std::env::args_os().nth(1).is_some_and(|argument| {
        argument == "--native-list-probe" || argument == "--native-list-probe-worker"
    }) {
        eprintln!("原生列表探针未编译；请使用 --features acceptance-metrics 构建。");
        std::process::exit(2);
    }
    // 原生性能探针只编译进验收构建，始终使用显式隔离根，不进入普通迁移或服务装配。
    #[cfg(feature = "acceptance-metrics")]
    if let Some(argument) = std::env::args_os().nth(1) {
        let result = if argument == "--native-list-probe" {
            Some(native_list_probe::run())
        } else if argument == "--native-list-probe-worker" {
            Some(native_list_probe::run_worker())
        } else {
            None
        };
        if let Some(result) = result {
            if let Err(error) = result {
                eprintln!("原生列表探针失败：{error}");
                std::process::exit(1);
            }
            return;
        }
    }
    // 离线校验必须早于配置迁移和桌面初始化；脚本只能读取显式指定的根目录。
    if let Some(exit_code) = configuration_validation::run_from_args(std::env::args_os().skip(1)) {
        std::process::exit(exit_code);
    }
    // 导入只接收显式来源、目标与执行模式，不能让普通启动触及旧版真实数据。
    if let Some(exit_code) = profile_import::run_from_args(std::env::args_os().skip(1)) {
        std::process::exit(exit_code);
    }
    // 扩展页验收只使用显式测试目录与隔离根，不改变普通发行版的固定市场来源。
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--plugin-extensions-acceptance")
    {
        #[cfg(all(feature = "acceptance", feature = "right-rail-acceptance"))]
        {
            if let Err(error) = plugin_extensions_acceptance::run() {
                eprintln!("插件扩展页验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(all(feature = "acceptance", feature = "right-rail-acceptance")))]
        {
            eprintln!("插件扩展页验收需要 acceptance 与 right-rail-acceptance features");
            std::process::exit(1);
        }
    }
    // 列表性能验收使用正式外部工厂及分页运行服务，默认发行构建不开放独立探针入口。
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--plugin-list-performance-acceptance")
    {
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        {
            if let Err(error) = plugin_list_performance_acceptance::run() {
                eprintln!("插件列表性能验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
        {
            eprintln!("插件列表性能验收需要 acceptance-metrics 与 right-rail-acceptance features");
            std::process::exit(1);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--external-plugin-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = external_plugin_acceptance::run() {
                eprintln!("外部插件验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("外部插件验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            std::process::exit(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--plugin-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = plugin_acceptance::run() {
                eprintln!("插件验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("插件验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            std::process::exit(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--host-editor-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = host_editor_acceptance::run() {
                eprintln!("主机编辑器验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("主机编辑器验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            std::process::exit(2);
        }
    }
    // 主机类型表单验收由隔离启动器的环境变量触发，普通启动不注册该入口。
    if std::env::var_os("KERMINAL_PLUGIN_HOST_FORM_OUTPUT").is_some() {
        #[cfg(all(windows, feature = "right-rail-acceptance"))]
        {
            if let Err(error) = plugin_host_form_acceptance::run() {
                eprintln!("主机类型表单验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(all(windows, feature = "right-rail-acceptance")))]
        {
            eprintln!(
                "主机类型表单验收入口未编译；需要 Windows 与 right-rail-acceptance features。"
            );
            std::process::exit(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--right-rail-drag-acceptance")
    {
        #[cfg(all(windows, feature = "right-rail-acceptance"))]
        {
            if let Err(error) = right_rail_acceptance::run_drag_acceptance() {
                eprintln!("右栏拖拽验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(all(windows, feature = "right-rail-acceptance")))]
        {
            eprintln!("右栏拖拽验收仅在启用 right-rail-acceptance 的 Windows 构建中可用。");
            std::process::exit(2);
        }
    }
    #[cfg(feature = "right-rail-acceptance")]
    let settings_acceptance_requested = settings_acceptance::requested();
    #[cfg(not(feature = "right-rail-acceptance"))]
    let settings_acceptance_requested = std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--settings-acceptance");
    if settings_acceptance_requested {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = settings_acceptance::run() {
                eprintln!("设置验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("设置验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            std::process::exit(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--right-rail-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = right_rail_acceptance::run() {
                // 脚本验收不可弹原生 MessageBox，否则隐藏窗口失败会阻塞并打断用户的前台工作。
                eprintln!("右栏验收运行失败：{error}");
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("右栏验收入口未编译；请使用 --features right-rail-acceptance 构建。",);
            std::process::exit(2);
        }
    }
    let config_root = match config_root::ConfigRoot::resolve() {
        Ok(config_root) => config_root,
        Err(error) => {
            report_fatal_startup_error(&format!("Kerminal 无法解析数据目录：{error}"));
            std::process::exit(1);
        }
    };
    run_desktop(config_root);
}

/// 共享 runtime 仅用于取得单实例身份；迁移和插件状态写入都留给确认后的主实例。
/// 这避免第二次启动在现有窗口运行时应用待重启变更，业务服务仍受迁移门禁保护。
///
/// @author kongweiguang
fn run_desktop(config_root: config_root::ConfigRoot) {
    kerminal_infrastructure::platform::updater::cleanup_stale_helper_binaries();
    let runtime = match ApplicationRuntime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            report_fatal_startup_error(&format!("Kerminal 无法创建应用 runtime：{error}"));
            std::process::exit(1);
        }
    };
    let mut log_guard = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        run_application(&runtime, config_root, &mut log_guard)
    }));
    tracing::info!(event = "DESKTOP_APPLICATION_RETURNED");
    tracing::info!(event = "DESKTOP_RUNTIME_STOP_BEGIN");
    runtime.shutdown();
    tracing::info!(event = "DESKTOP_RUNTIME_STOP_COMPLETE");

    let failure_message = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(format!("Kerminal 启动或退出失败：{error}")),
        Err(_) => Some("Kerminal 桌面事件循环意外终止".to_owned()),
    };
    if failure_message.is_some() && log_guard.is_some() {
        tracing::error!(event = "DESKTOP_APPLICATION_STOPPED_AFTER_ERROR");
    }
    if let Some(log_guard) = log_guard.take() {
        log_guard.flush();
    }
    if let Some(message) = failure_message {
        report_fatal_startup_error(&message);
        std::process::exit(1);
    }
}

/// GUI 初始化前优先展示原生错误提示；Windows 用系统 API，其他平台尽力调用成熟 dialog 后端。
fn report_fatal_startup_error(message: &str) {
    eprintln!("{message}");

    #[cfg(windows)]
    {
        use std::{iter::once, os::windows::ffi::OsStrExt};
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

        let body = std::ffi::OsStr::new(message)
            .encode_wide()
            .chain(once(0))
            .collect::<Vec<_>>();
        let title = std::ffi::OsStr::new("Kerminal 启动失败")
            .encode_wide()
            .chain(once(0))
            .collect::<Vec<_>>();
        // Windows 接口只读取这两个在调用期间存活的 NUL 结尾缓冲区。
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    #[cfg(not(windows))]
    {
        let _ = rfd::MessageDialog::new()
            .set_title("Kerminal 启动失败")
            .set_description(message)
            .set_level(rfd::MessageLevel::Error)
            .show();
    }
}

/// 只提取标准 IO 错误的系统数字码，避免把任意错误文本写入长期诊断日志。
fn source_raw_os_error(error: &(dyn Error + 'static)) -> Option<i32> {
    let mut source = Some(error);
    while let Some(current) = source {
        if let Some(io_error) = current.downcast_ref::<io::Error>() {
            return io_error.raw_os_error();
        }
        source = current.source();
    }
    None
}

/// 主实例独占启动事务，先准备冻结目录和迁移，再装配业务服务；次实例只发送激活请求。
/// 正式构建即使指定隔离根也执行同一门禁，使安装验收能覆盖真实的迁移决策。
/// @author kongweiguang
fn run_application(
    runtime: &ApplicationRuntime,
    config_root: config_root::ConfigRoot,
    log_guard: &mut Option<logging::DesktopLogGuard>,
) -> Result<(), Box<dyn Error>> {
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    let host_list_acceptance =
        plugin_performance_acceptance::enabled_in_isolated_root(config_root.as_path())?;
    // 缺少任一验收特性时显式拒绝性能报告环境，避免普通构建静默跑成不含共同列表的样本。
    #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
    if std::env::var_os("KERMINAL_PLUGIN_PERFORMANCE_REPORT").is_some() {
        return Err(io::Error::other(
            "插件性能验收需要同时启用 acceptance-metrics 与 right-rail-acceptance",
        )
        .into());
    }
    // 单实例身份只做只读路径解析；缺失根必须留给迁移屏障，不能在这里提前创建。
    let instance_id = single_instance_id(config_root.as_path())?;
    let activation = current_process_external_activation()?;
    match acquire_single_instance(runtime, &instance_id)? {
        SingleApplication::SecondaryInstance(secondary) => {
            activate_existing_instance(runtime, secondary, activation)?;
            Ok(())
        }
        SingleApplication::PrimaryInstance(primary) => {
            // 根与 marker 门禁先于外部插件枚举；内置模式不能绕过迁移或变成系统致命弹窗。
            let legacy_window_state = bootstrap::legacy_window_state_path(false);
            let prepared_migration = bootstrap::prepare_migration_service(
                config_root.as_path(),
                legacy_window_state.as_deref(),
            )?;
            let initial_inspection = prepared_migration.inspection.clone();
            let initial_inspection_error = prepared_migration.inspection_error.clone();
            let mut context = StartupContext::new(
                config_root,
                prepared_migration.service,
                legacy_window_state,
                prepared_migration.host_types,
            );
            if let Some(inspection) = initial_inspection.as_ref() {
                context.recovery_state.observe_inspection(inspection);
            }
            if initial_inspection_error.is_some() {
                context.recovery_state.read_only_failure = true;
            }
            let migration_result = match initial_inspection_error {
                Some(error) => Err(Box::new(bootstrap::StartupMigrationError {
                    inspection: initial_inspection,
                    error,
                })),
                None => bootstrap::run_startup_migration(&context.migration),
            };
            let (activation_sender, activation_receiver) = activation_queue();
            let launch_state = Rc::new(RefCell::new(DesktopLaunchState {
                instance_id: instance_id.clone(),
                primary: Some(primary),
                activation_sender,
                activation_receiver: Some(activation_receiver),
                activation_target: None,
                activation_listener_started: false,
                pending_activations: Vec::new(),
                initial_activation: activation,
                host: None,
                cleanup_tasks: CleanupTaskQueue::default(),
                cleanup_deadline: None,
            }));
            let shared_logging = Arc::new(Mutex::new(None));
            let startup = match migration_result {
                Ok(report) => {
                    match runtime.block_on(prepare_composition(
                        runtime.handle(),
                        context.clone(),
                        report,
                        instance_id.clone(),
                        #[cfg(all(
                            feature = "acceptance-metrics",
                            feature = "right-rail-acceptance"
                        ))]
                        host_list_acceptance,
                    )) {
                        Ok(prepared) => CoordinatedStartup::Ready(Box::new(prepared)),
                        Err(failure) => CoordinatedStartup::Recovery(Box::new(RecoveryStartup {
                            context: failure.context,
                            presentation: failure.presentation,
                        })),
                    }
                }
                Err(failure) => {
                    let presentation = presentation_for_failure(&mut context, &failure);
                    CoordinatedStartup::Recovery(Box::new(RecoveryStartup {
                        context,
                        presentation,
                    }))
                }
            };
            let result = run_native_ui(
                runtime,
                startup,
                launch_state,
                shared_logging.clone(),
                #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
                host_list_acceptance,
            );
            // 日志 guard 必须晚于宿主与 runtime 清理再由 run_desktop flush。
            *log_guard = shared_logging
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            result
        }
    }
}

/// 插件开关只影响启动快照，不能经单实例转发误变成文件打开请求。
/// 其余原生 argv 与 cwd 仍复用既有 activation codec，保留原有外部启动语义。
fn current_process_external_activation() -> AppResult<Option<ExternalActivation>> {
    let (_, arguments) = plugins::arguments::PluginStartupOptions::current()?;
    let working_directory = if arguments.len() > 1 {
        Some(
            std::env::current_dir()
                .map_err(|_| AppError::invalid("无法读取外部启动工作目录"))?
                .into_os_string(),
        )
    } else {
        None
    };
    activation_from_os(arguments, working_directory)
}

/// 在 Tokio context 中注册既有产品身份；依赖 crate 的 panic 型错误在桌面边界收敛。
fn acquire_single_instance(
    runtime: &ApplicationRuntime,
    instance_id: &str,
) -> Result<SingleApplication<String>, io::Error> {
    acquire_single_instance_on_handle(&runtime.handle(), instance_id)
}

/// 供恢复 worker 在没有 ApplicationRuntime 引用时复用同一单实例边界。
///
/// @author kongweiguang
fn acquire_single_instance_on_handle(
    runtime: &tokio::runtime::Handle,
    instance_id: &str,
) -> Result<SingleApplication<String>, io::Error> {
    catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(async { SingleApplication::<String>::new(instance_id) })
    }))
    .map_err(|_| io::Error::other("无法取得 Kerminal 单实例监听器"))
}

/// 所有平台都只解析现存前缀并规范化缺失后缀；单实例身份绝不能为了首次启动创建数据根。
/// Windows 与 Unix 共用同一策略，交给迁移屏障处理文件、链接、未来格式和不可写根。
/// debug/release 都按数据根区分实例，避免 GPUI 测试版复用旧版正式身份而无法同时运行。
///
/// @author kongweiguang
fn single_instance_id(config_root: &Path) -> Result<String, io::Error> {
    let absolute_root = if config_root.is_absolute() {
        config_root.to_path_buf()
    } else {
        std::env::current_dir()?.join(config_root)
    };
    let current_dir = std::env::current_dir().ok();
    let absolute_root =
        config_root::resolved_instance_identity(&absolute_root, current_dir.as_deref())
            .unwrap_or(absolute_root);
    let normalized_root = config_root::normalize_instance_identity(absolute_root);
    let digest = Sha256::digest(normalized_root.to_string_lossy().as_bytes());
    let suffix = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("{APPLICATION_ID}.dev-{suffix}"))
}

/// 二次实例在启动边界有界发送；写入成功不代表已处理，超时可能已受理且不可自动重试。
fn activate_existing_instance(
    runtime: &ApplicationRuntime,
    secondary: SecondaryInstance<String>,
    activation: Option<ExternalActivation>,
) -> Result<(), Box<dyn Error>> {
    let request = activation
        .map(ActivationRequest::External)
        .unwrap_or(ActivationRequest::FocusWindow);
    let message = encode_message(&request)?;
    match runtime.block_on(async {
        tokio::time::timeout(
            SINGLE_INSTANCE_SEND_TIMEOUT,
            secondary.try_send_message(message),
        )
        .await
    }) {
        Ok(result) => result?,
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "向 Kerminal 主实例发送请求超时；请求可能已受理，请先确认主实例状态，不要自动重试",
            )
            .into());
        }
    }
    Ok(())
}

/// 在调用线程同步执行装配；正式入口在 GPUI 前调用，恢复入口只在 spawn_blocking 中调用。
/// 任何失败都回带当前 context 和最新只读预检，恢复窗口可以原地重试。
///
/// @author kongweiguang
async fn prepare_composition(
    runtime: tokio::runtime::Handle,
    context: StartupContext,
    report: DataMigrationReport,
    instance_id: String,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
) -> Result<PreparedComposition, Box<StartupPreparationError>> {
    let mut context = context;
    context.observe_report(&report);
    let failure_context = context.clone();
    prepare_composition_inner(
        runtime,
        context,
        report,
        instance_id,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_acceptance,
    )
    .await
    .map_err(|error| {
        let inspection = failure_context.migration.inspect().ok();
        let presentation =
            presentation_for_context(&failure_context, inspection.clone(), error.clone());
        Box::new(StartupPreparationError {
            context: failure_context,
            presentation,
            error,
        })
    })
}

/// 装配的实际步骤只在迁移成功后执行；内置模式不调用 begin_startup，也不会推进 FirstFrame。
///
/// @author kongweiguang
async fn prepare_composition_inner(
    runtime: tokio::runtime::Handle,
    context: StartupContext,
    report: DataMigrationReport,
    instance_id: String,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
) -> AppResult<PreparedComposition> {
    let (options, _) = plugins::arguments::PluginStartupOptions::current()?;
    let mut builtin_plugins_only = startup_requires_builtin_plugins(&context, options.safe_mode)?;
    let storage = kerminal_infrastructure::storage::StorageCoordinator::new(context.root.as_path());
    let mut startup_plugins = if builtin_plugins_only {
        Arc::new(
            plugins::startup::StartupPlugins::start_builtin_only_with_storage(
                storage.clone(),
                options.clone(),
            )?,
        )
    } else {
        match plugins::startup::StartupPlugins::load_with_storage(storage.clone(), options.clone())
        {
            Ok(startup) => Arc::new(startup),
            Err(error) => {
                tracing::warn!(
                    event = "PLUGIN_STARTUP_BUILTIN_FALLBACK",
                    code = error.public_code().as_str(),
                );
                builtin_plugins_only = true;
                Arc::new(
                    plugins::startup::StartupPlugins::start_builtin_only_with_storage(
                        storage.clone(),
                        options.clone(),
                    )?,
                )
            }
        }
    };
    let catalogs_for = |startup: &Arc<plugins::startup::StartupPlugins>, _builtin: bool| {
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        if !_builtin && host_list_acceptance {
            return plugin_performance_acceptance::acceptance_catalogs(startup, "zh-CN");
        }
        startup.catalogs("zh-CN")
    };
    let mut catalogs = match catalogs_for(&startup_plugins, builtin_plugins_only) {
        Ok(catalogs) => catalogs,
        Err(error) if !builtin_plugins_only => {
            tracing::warn!(
                event = "PLUGIN_STARTUP_BUILTIN_FALLBACK",
                code = error.public_code().as_str(),
            );
            builtin_plugins_only = true;
            startup_plugins = Arc::new(
                plugins::startup::StartupPlugins::start_builtin_only_with_storage(
                    storage.clone(),
                    options.clone(),
                )?,
            );
            catalogs_for(&startup_plugins, true)?
        }
        Err(error) => return Err(error),
    };
    if !builtin_plugins_only
        && let Err(error) = crate::plugin_catalogs::validate_host_catalog(&catalogs.0, &catalogs.1)
    {
        tracing::warn!(
            event = "PLUGIN_STARTUP_BUILTIN_FALLBACK",
            code = error.public_code().as_str(),
        );
        builtin_plugins_only = true;
        startup_plugins = Arc::new(
            plugins::startup::StartupPlugins::start_builtin_only_with_storage(
                storage.clone(),
                options.clone(),
            )?,
        );
        catalogs = catalogs_for(&startup_plugins, true)?;
    }
    let mut composition = DesktopComposition::build_with_plugin_catalogs_and_storage(
        runtime.clone(),
        None,
        catalogs.0,
        catalogs.1,
        storage,
    )
    .await?;
    if !builtin_plugins_only
        && let Err(error) = composition
            .install_external_plugins(startup_plugins.clone())
            .await
    {
        // 外部插件是可选能力；候选构造已在组合根内回收，核心工作台不能因此外部失败而关闭。
        tracing::warn!(
            event = "PLUGIN_STARTUP_BUILTIN_FALLBACK",
            code = error.public_code().as_str(),
        );
    }
    // 内置模式不创建空外部 Runtime；外部装配失败或设置读取失败也不得提交首帧健康标记。
    let builtin_plugins_only = builtin_plugins_only || !composition.has_external_plugins();
    let window_state_repository: Arc<dyn WindowStateRepository> =
        Arc::new(WindowStateStore::new(composition.storage_coordinator()));
    let window_state_load = match window_state_repository.load().await {
        Ok(load) => load,
        Err(error) => {
            if let Some(raw_os_error) = source_raw_os_error(&error) {
                tracing::warn!(
                    event = "WINDOW_STATE_LOAD_FAILED",
                    code = error.public_code().as_str(),
                    raw_os_error,
                );
            } else {
                tracing::warn!(
                    event = "WINDOW_STATE_LOAD_FAILED",
                    code = error.public_code().as_str(),
                );
            }
            WindowStateLoad::Unavailable {
                reason: WindowStateUnavailableReason::StorageUnavailable,
            }
        }
    };
    let inspection = context.migration.inspect().ok();
    let presentation =
        presentation_for_context(&context, inspection, AppError::conflict("数据目录需要确认"));
    Ok(PreparedComposition {
        context,
        instance_id,
        report,
        composition,
        startup_plugins,
        window_state_repository,
        window_state_load,
        builtin_plugins_only,
        presentation,
        reacquired_primary: None,
    })
}

/// 以插件目录的实际只读检查结果选择内置模式；显式 safe-mode 优先，恢复摘要不参与该决策。
/// 自动安全模式仍由 `StartupPlugins` 的启动事务判定，避免把崩溃恢复状态固化成用户参数。
/// 调用前根迁移门禁已经完成，因此插件检查本身失败只保守退回内置能力，不把局部目录问题升级成恢复窗口。
///
/// @author kongweiguang
fn startup_requires_builtin_plugins(context: &StartupContext, safe_mode: bool) -> AppResult<bool> {
    if safe_mode {
        return Ok(true);
    }
    let inspection =
        match kerminal_infrastructure::plugins::inspection::inspect(context.root.as_path()) {
            Ok(inspection) => inspection,
            Err(error) => {
                tracing::warn!(
                    event = "PLUGIN_STARTUP_BUILTIN_FALLBACK",
                    code = error.public_code().as_str(),
                    "插件启动模式检查失败，本次仅启动内置能力"
                );
                return Ok(true);
            }
        };
    if inspection.requires_builtin_only() {
        return Ok(true);
    }
    match plugin_catalogs::offline_catalogs(context.root.as_path()) {
        Ok(_) => Ok(false),
        Err(error) => {
            tracing::warn!(
                event = "PLUGIN_STARTUP_BUILTIN_FALLBACK",
                code = error.public_code().as_str(),
                "外部插件只读目录不可用，本次仅启动内置能力"
            );
            Ok(true)
        }
    }
}

/// 进程只初始化一次文件日志；失败时回退到 stderr，绝不把可恢复的日志问题升级成启动阻断。
/// 返回是否已有可用的 tracing subscriber，供迁移摘要选择结构化日志或直接 stderr 输出。
///
/// @author kongweiguang
fn initialize_logging_once(root: &Path, logging: &SharedLogGuard) -> bool {
    let mut slot = match logging.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    if slot.is_some() {
        return true;
    }
    match logging::initialize(root) {
        Ok(guard) => {
            *slot = Some(guard);
            true
        }
        Err(_) => {
            // 错误正文可能含完整用户路径，因此只记录固定事件码，不回显底层 error。
            eprintln!("Kerminal 文件日志初始化失败，回退到 stderr。");
            tracing::warn!(
                event = "DESKTOP_FILE_LOGGING_UNAVAILABLE",
                code = "infrastructure"
            );
            match logging::initialize_stderr() {
                Ok(()) => true,
                Err(_) => {
                    eprintln!("Kerminal stderr 日志初始化失败，使用直接 stderr 诊断。");
                    false
                }
            }
        }
    }
}

/// 在宿主接管前回收装配服务；任何提前返回都不能只 drop 存储和运行时句柄。
///
/// @author kongweiguang
struct CompositionCleanupGuard {
    composition: Option<DesktopComposition>,
    shared: UiShared,
}

impl CompositionCleanupGuard {
    fn new(composition: DesktopComposition, shared: &UiShared) -> Self {
        Self {
            composition: Some(composition),
            shared: shared.clone(),
        }
    }

    fn take(&mut self) -> DesktopComposition {
        self.composition
            .take()
            .expect("composition cleanup guard must contain composition")
    }
}

impl Drop for CompositionCleanupGuard {
    fn drop(&mut self) {
        let Some(composition) = self.composition.take() else {
            return;
        };
        let task = spawn_composition_cleanup(
            composition,
            self.shared.runtime_handle.clone(),
            TokioInstant::now() + SHUTDOWN_TIMEOUT,
        );
        self.shared
            .launch_state
            .borrow_mut()
            .cleanup_tasks
            .push(task);
    }
}

/// 把后台准备好的 composition 投影为 GPUI 输入，并在这之后才移交 PrimaryInstance 和启动宿主。
///
/// @author kongweiguang
fn launch_workbench(
    mut prepared: PreparedComposition,
    shared: &UiShared,
) -> Result<WorkbenchLaunch, Box<StartupPreparationError>> {
    let failure_context = prepared.context.clone();
    let failure_presentation = prepared.presentation.clone();
    let mut reacquired_primary = prepared.reacquired_primary.take();
    match launch_workbench_inner(prepared, shared, &mut reacquired_primary) {
        Ok(launch) => Ok(launch),
        Err(error) => {
            if let Some(primary) = reacquired_primary.take() {
                track_primary_cleanup(shared, primary, "恢复主实例监听器收尾失败");
            }
            let presentation = presentation_with_error(&failure_presentation, &error);
            Err(Box::new(StartupPreparationError {
                context: failure_context,
                presentation,
                error,
            }))
        }
    }
}

/// 实际投影不执行磁盘迁移或 runtime.block_on；验收清理同样派发到后台，避免 UI 线程等待 IO。
///
/// @author kongweiguang
fn launch_workbench_inner(
    prepared: PreparedComposition,
    shared: &UiShared,
    reacquired_primary: &mut Option<PrimaryInstance<String>>,
) -> AppResult<WorkbenchLaunch> {
    let PreparedComposition {
        context,
        report,
        composition,
        startup_plugins,
        window_state_repository,
        window_state_load,
        builtin_plugins_only,
        presentation,
        instance_id,
        reacquired_primary: _,
    } = prepared;
    let mut composition_guard = CompositionCleanupGuard::new(composition, shared);
    let composition = composition_guard
        .composition
        .as_mut()
        .expect("composition cleanup guard must contain composition");
    // 新的工作台尝试开始新的清理代；不能让上次失败尝试的截止时间影响本次正常运行后的退出。
    shared.launch_state.borrow_mut().cleanup_deadline = None;
    let mcp_startup: McpStartupFuture = Box::pin(composition.restore_mcp_runtime());
    let mcp_snapshot = composition.mcp_runtime_snapshot();
    let mcp_state_event = match mcp_snapshot.state {
        kerminal_application::mcp_runtime::McpRuntimeState::Unavailable => {
            "MCP_RUNTIME_INITIAL_UNAVAILABLE"
        }
        kerminal_application::mcp_runtime::McpRuntimeState::Stopped => {
            "MCP_RUNTIME_INITIAL_STOPPED"
        }
        kerminal_application::mcp_runtime::McpRuntimeState::Starting => {
            "MCP_RUNTIME_INITIAL_STARTING"
        }
        kerminal_application::mcp_runtime::McpRuntimeState::Synchronizing => {
            "MCP_RUNTIME_INITIAL_SYNCHRONIZING"
        }
        kerminal_application::mcp_runtime::McpRuntimeState::Running => {
            "MCP_RUNTIME_INITIAL_RUNNING"
        }
        kerminal_application::mcp_runtime::McpRuntimeState::Stopping => {
            "MCP_RUNTIME_INITIAL_STOPPING"
        }
        kerminal_application::mcp_runtime::McpRuntimeState::Failed => "MCP_RUNTIME_INITIAL_FAILED",
    };
    tracing::info!(event = mcp_state_event);
    let services = composition.app_services();
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    let (services, host_list_telemetry) = match plugin_performance_acceptance::prepare_services(
        services,
        shared.host_list_acceptance,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            return Err(error);
        }
    };
    let update_service = composition.update_service().cloned();
    let (activation_sender, state_instance_id) = {
        let mut state = shared.launch_state.borrow_mut();
        let activation_sender = state.activation_sender.clone();
        if let Some(activation) = state.initial_activation.clone() {
            activation_sender.try_submit(ActivationRequest::External(activation))?;
            state.initial_activation = None;
        }
        (activation_sender, state.instance_id.clone())
    };
    let switch_instance = state_instance_id != instance_id;
    let primary = {
        let mut state = shared.launch_state.borrow_mut();
        if let Some(primary) = reacquired_primary.take() {
            primary
        } else {
            state
                .primary
                .take()
                .ok_or_else(|| AppError::conflict("单实例监听器尚未就绪，请重新检查启动状态"))?
        }
    };
    let composition = composition_guard.take();
    let composition = Arc::new(tokio::sync::Mutex::new(composition));
    let listener = PrimaryListener::new(
        instance_id.clone(),
        activation_sender,
        shared.runtime_handle.clone(),
        primary,
    );
    let host = HostCoordinator::start(
        shared.runtime_handle.clone(),
        composition,
        update_service,
        listener,
        startup_plugins.restart_options(),
        Some(context.root.as_path().to_path_buf()),
    );
    let host_sender = host.sender();
    shared.launch_state.borrow_mut().host = Some(host);
    Ok(WorkbenchLaunch {
        context,
        instance_id,
        switch_instance,
        report,
        services,
        mcp_startup,
        host_sender,
        runtime_handle: shared.runtime_handle.clone(),
        window_state_repository,
        window_state_load,
        startup_plugins,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_telemetry,
        builtin_plugins_only,
        presentation,
    })
}

/// 装配失败后的清理不占用 GPUI 线程，且仍使用统一的绝对关闭预算。
///
/// @author kongweiguang
#[allow(dead_code)] // 默认构建没有验收服务准备分支，保留给对应 feature 的统一清理路径。
fn spawn_composition_cleanup(
    mut composition: DesktopComposition,
    runtime: tokio::runtime::Handle,
    deadline: TokioInstant,
) -> tokio::task::JoinHandle<AppResult<()>> {
    let block_on_runtime = runtime.clone();
    runtime.spawn_blocking(move || {
        let result = block_on_runtime.block_on(composition.shutdown_until(deadline));
        if let Err(error) = &result {
            tracing::error!(
                event = "DESKTOP_COMPOSITION_CLEANUP_FAILED",
                code = error.public_code().as_str()
            );
        }
        result
    })
}

/// 失效代次的成功装配不能进入工作台，但在后台完整回收，避免取消/连点恢复动作泄漏服务。
///
/// @author kongweiguang
fn spawn_prepared_cleanup(
    prepared: PreparedComposition,
    shared: &UiShared,
) -> tokio::task::JoinHandle<AppResult<()>> {
    let runtime = shared.runtime_handle.clone();
    let worker_runtime = runtime.clone();
    let deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
    runtime.spawn_blocking(move || {
        let PreparedComposition {
            composition,
            reacquired_primary,
            ..
        } = prepared;
        let mut composition = composition;
        let mut first_error: Option<AppError> = None;
        if let Some(primary) = reacquired_primary
            && let Err(error) =
                worker_runtime.block_on(primary.shutdown_handle().shutdown_until(deadline))
        {
            tracing::warn!(event = "STALE_RECOVERY_PRIMARY_CLEANUP_FAILED", error = %error);
            first_error = Some(AppError::infrastructure_with_source(
                "失效恢复主实例收尾失败",
                error,
            ));
        }
        if let Err(error) = worker_runtime.block_on(composition.shutdown_until(deadline)) {
            tracing::warn!(
                event = "STALE_RECOVERY_COMPOSITION_CLEANUP_FAILED",
                code = error.public_code().as_str()
            );
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

/// 无可恢复的已保存位置时，按主显示器可用区域居中创建有边距的合理首窗。
///
/// @author kongweiguang
fn first_run_window_bounds(cx: &App) -> Option<WindowBounds> {
    const INITIAL_WIDTH: f32 = 1280.0;
    const INITIAL_HEIGHT: f32 = 800.0;
    const MAX_MARGIN: f32 = 24.0;

    let visible = cx.primary_display()?.visible_bounds();
    let visible_width = visible.size.width.as_f32();
    let visible_height = visible.size.height.as_f32();
    if !visible_width.is_finite()
        || !visible_height.is_finite()
        || visible_width <= 0.0
        || visible_height <= 0.0
    {
        return None;
    }

    let horizontal_margin = MAX_MARGIN.min(visible_width * 0.05);
    let vertical_margin = MAX_MARGIN.min(visible_height * 0.05);
    let width = INITIAL_WIDTH.min((visible_width - horizontal_margin * 2.0).max(1.0));
    let height = INITIAL_HEIGHT.min((visible_height - vertical_margin * 2.0).max(1.0));
    Some(WindowBounds::Windowed(Bounds::centered_at(
        visible.center(),
        size(px(width), px(height)),
    )))
}

/// GPUI 线程持有窗口实体与本轮退出意图；共享服务的真实关闭仍由原宿主协调器负责。
struct DesktopWindows {
    coordinator: Rc<RefCell<WindowCoordinator>>,
    primary: Option<(gpui_kit::WeakEntity<RootView>, gpui_kit::AnyWindowHandle)>,
    secondary: BTreeMap<u64, (gpui_kit::WeakEntity<RootView>, gpui_kit::AnyWindowHandle)>,
    pending_quit: Option<DesktopWindowQuit>,
}

/// 宿主只保存轮次与退出意图，窗口顺序由协调器的存活集合决定。
struct DesktopWindowQuit {
    round_id: u64,
    intent: QuitIntent,
}

#[derive(Debug, PartialEq, Eq)]
enum WindowCloseStep {
    Confirm { round_id: u64, window_id: u64 },
    Finish { round_id: u64 },
}

impl DesktopWindows {
    /// 每次应答后重查权威集合，确保等待期间独立关闭的窗口不会再被索取句柄。
    ///
    /// @author kongweiguang
    fn next_close_step(&self) -> Option<WindowCloseStep> {
        let round_id = self.pending_quit.as_ref()?.round_id;
        let coordinator = self.coordinator.borrow();
        if let Some(window_id) = coordinator.next_secondary_to_close(round_id) {
            Some(WindowCloseStep::Confirm {
                round_id,
                window_id,
            })
        } else {
            coordinator
                .global_close_ready(round_id)
                .then_some(WindowCloseStep::Finish { round_id })
        }
    }
}

/// 在原窗口上下文更新 Root，避免从另一个窗口重入焦点和弹层状态。
///
/// @author kongweiguang
fn update_window_root(
    root: &gpui_kit::Entity<RootView>,
    handle: gpui_kit::AnyWindowHandle,
    app: &mut App,
    update: impl FnOnce(&mut RootView, &mut gpui_kit::Window, &mut gpui_kit::Context<RootView>) -> bool,
) -> bool {
    handle
        .update(app, |_, window, app| {
            root.update(app, |root, cx| update(root, window, cx))
        })
        .unwrap_or(false)
}

/// 副窗口不安装 window_state 绑定，尺寸由平台决定且不会覆盖主窗口位置；
/// 初始窗口合成表面直接与主窗口当前设置对齐，避免首帧从 `Transparent` 翻转闪烁。
///
/// @author kongweiguang
fn secondary_window_options(
    app: &mut App,
    window_background: WindowBackgroundAppearance,
) -> WindowOptions {
    WindowOptions {
        window_background,
        window_bounds: first_run_window_bounds(app),
        titlebar: Some(kerminal_title_bar_options("Kerminal")),
        #[cfg(target_os = "linux")]
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    }
}

/// 窗口创建失败或目标拒绝时立即归还原载荷，保证真实会话始终有窗口 owner。
///
/// @author kongweiguang
fn open_secondary_window(
    windows: Rc<RefCell<DesktopWindows>>,
    services: AppServices,
    source: gpui_kit::Entity<RootView>,
    source_handle: gpui_kit::AnyWindowHandle,
    transfer: Option<DetachedTabTransfer>,
    app: &mut App,
) {
    let coordinator = windows.borrow().coordinator.clone();
    let reserved = coordinator.borrow_mut().reserve_secondary();
    let Some(window_id) = reserved else {
        if let Some(transfer) = &transfer {
            let restored = update_window_root(&source, source_handle, app, |root, window, cx| {
                root.rollback_window_transfer(transfer, window, cx)
            });
            if !restored {
                source.update(app, |root, cx| {
                    root.report_host_status("窗口转移未完成，请保留当前窗口并检查终端状态。", cx)
                });
            }
        } else {
            source.update(app, |root, cx| {
                root.report_host_status("当前正在退出，无法新建窗口。", cx)
            });
        }
        return;
    };
    let (initial_theme, initial_settings) = windows
        .borrow()
        .primary
        .as_ref()
        .and_then(|(root, _)| root.upgrade())
        .map(|root| {
            let root = root.read(app);
            (
                Some(root.window_theme_mode()),
                root.window_settings_snapshot(),
            )
        })
        .unwrap_or((None, None));
    let options = secondary_window_options(
        app,
        kerminal_ui::window_background_for_settings(initial_settings.as_ref()),
    );
    let factory_windows = windows.clone();
    let factory_services = services.clone();
    let open_task = gpui_kit::open_window(options, app, move |window, app| {
        let root = app.new(|cx| {
            RootView::new_for_window(
                factory_services.clone(),
                WindowRole::Secondary { window_id },
                initial_theme,
                initial_settings.clone(),
                window,
                cx,
            )
        });
        root.update(app, |root, _| {
            root.set_window_coordinator(factory_windows.borrow().coordinator.clone())
        });
        let handle = window.window_handle();
        let event_windows = factory_windows.clone();
        let event_services = factory_services.clone();
        app.subscribe(&root, move |root, event, app| {
            route_secondary_window_event(
                event_windows.clone(),
                event_services.clone(),
                root.clone(),
                handle,
                event.clone(),
                app,
            );
        })
        .detach();
        app.observe(&root, |root, app| {
            if root.read(app).host_lifecycle() == kerminal_ui::RootHostLifecycle::StopFailed {
                root.update(app, |root, cx| root.cancel_failed_secondary_close(cx));
            }
        })
        .detach();
        root
    });
    app.spawn(async move |cx| {
        let result = open_task.await;
        cx.update(|app| {
            let (handle, root) = match result {
                Ok(opened) => opened,
                Err(error) => {
                    coordinator.borrow_mut().remove_secondary(window_id);
                    tracing::warn!(%error, "could not open secondary window");
                    if let Some(transfer) = &transfer {
                        let restored =
                            update_window_root(&source, source_handle, app, |root, window, cx| {
                                root.rollback_window_transfer(transfer, window, cx)
                            });
                        if !restored {
                            source.update(app, |root, cx| {
                                root.report_host_status(
                                    "窗口创建失败，终端恢复尚未完成，请保留当前窗口。",
                                    cx,
                                )
                            });
                        }
                    } else {
                        source.update(app, |root, cx| {
                            root.report_host_status("新窗口创建失败，请重试。", cx)
                        });
                    }
                    return;
                }
            };
            // 异步建窗期间若全局退出已开始或预留已撤销，立即销毁新窗并回滚未落地的标签转移。
            let stale_or_closing = windows.borrow().pending_quit.is_some()
                || !coordinator.borrow().contains_secondary(window_id);
            if stale_or_closing {
                let _ = handle.update(app, |_, window, _| window.remove_window());
                coordinator.borrow_mut().remove_secondary(window_id);
                if let Some(transfer) = &transfer {
                    let restored =
                        update_window_root(&source, source_handle, app, |root, window, cx| {
                            root.rollback_window_transfer(transfer, window, cx)
                        });
                    if !restored {
                        source.update(app, |root, cx| {
                            root.report_host_status(
                                "应用正在退出，终端恢复尚未完成，请保留当前窗口。",
                                cx,
                            )
                        });
                    }
                }
                return;
            }
            windows
                .borrow_mut()
                .secondary
                .insert(window_id, (root.downgrade(), handle));
            if let Some(transfer) = transfer {
                let accepted = update_window_root(&root, handle, app, |root, window, cx| {
                    root.accept_window_transfer(&transfer, window, cx)
                });
                if accepted {
                    let finalized =
                        update_window_root(&source, source_handle, app, |root, window, cx| {
                            root.finish_window_transfer(&transfer, window, cx)
                        });
                    if !finalized {
                        source.update(app, |root, cx| {
                            root.report_host_status(
                                "终端已移至新窗口，源窗口的转移状态未能完成，请重试。",
                                cx,
                            )
                        });
                    }
                } else {
                    if !close_secondary_window(&windows, window_id, app) {
                        root.update(app, |root, cx| {
                            root.report_host_status("新窗口未能关闭，请手动关闭该窗口。", cx)
                        });
                    }
                    let restored =
                        update_window_root(&source, source_handle, app, |root, window, cx| {
                            root.rollback_window_transfer(&transfer, window, cx)
                        });
                    if !restored {
                        tracing::error!(event = "WINDOW_TRANSFER_ROLLBACK_FAILED");
                        source.update(app, |root, cx| {
                            root.report_host_status("终端恢复尚未完成，请保留当前窗口。", cx)
                        });
                    }
                }
            }
        });
    })
    .detach();
}

/// 将副窗口事件路由到明确主窗口，不能借用当前活动窗口或停止全局服务。
///
/// @author kongweiguang
fn route_secondary_window_event(
    windows: Rc<RefCell<DesktopWindows>>,
    services: AppServices,
    source: gpui_kit::Entity<RootView>,
    source_handle: gpui_kit::AnyWindowHandle,
    event: RootViewEvent,
    app: &mut App,
) {
    match event {
        RootViewEvent::OpenNewWindow => {
            open_secondary_window(windows, services, source, source_handle, None, app)
        }
        RootViewEvent::MergeTabToPrimaryWindow(transfer) => {
            let primary = windows.borrow().primary.clone();
            let accepted = primary.as_ref().is_some_and(|(root, handle)| {
                root.upgrade().is_some_and(|root| {
                    update_window_root(&root, *handle, app, |root, window, cx| {
                        let accepted = root.accept_window_transfer(&transfer, window, cx);
                        if accepted {
                            // 若主窗口已隐藏至系统托盘，移回标签时必须唤醒并前置，避免副窗口关闭后会话不可见。
                            show_and_activate_window(window, cx);
                        }
                        accepted
                    })
                })
            });
            if accepted {
                let finalized =
                    update_window_root(&source, source_handle, app, |root, window, cx| {
                        root.finish_window_transfer(&transfer, window, cx)
                    });
                if !finalized {
                    source.update(app, |root, cx| {
                        root.report_host_status(
                            "终端已移回主窗口，源窗口的转移状态未能完成，请重试。",
                            cx,
                        )
                    });
                }
            } else {
                let restored =
                    update_window_root(&source, source_handle, app, |root, window, cx| {
                        root.rollback_window_transfer(&transfer, window, cx)
                    });
                if !restored {
                    tracing::error!(event = "WINDOW_TRANSFER_ROLLBACK_FAILED");
                    source.update(app, |root, cx| {
                        root.report_host_status("终端恢复尚未完成，请保留当前窗口。", cx)
                    });
                }
            }
        }
        RootViewEvent::QuitReady { deadline, .. } => {
            source.update(app, |root, cx| {
                root.begin_secondary_session_shutdown(deadline, cx)
            });
        }
        RootViewEvent::SecondaryWindowCloseReady { window_id } => {
            let active = matches!(windows.borrow().next_close_step(), Some(WindowCloseStep::Confirm { window_id: active, .. }) if active == window_id);
            if close_secondary_window(&windows, window_id, app) {
                if active {
                    drive_global_window_close(windows, app);
                }
            } else {
                source.update(app, |root, cx| {
                    root.report_quit_failure(QuitIntent::Exit, "窗口未能关闭，请重试。", cx)
                });
            }
        }
        RootViewEvent::SecondaryWindowCloseReadyForRound {
            window_id,
            round_id,
        } => {
            let accepted = {
                let state = windows.borrow();
                let mut coordinator = state.coordinator.borrow_mut();
                coordinator.secondary_close_ready(round_id, window_id)
            };
            if accepted {
                if close_secondary_window(&windows, window_id, app) {
                    drive_global_window_close(windows, app);
                } else {
                    source.update(app, |root, cx| {
                        root.report_quit_failure(QuitIntent::Exit, "窗口未能关闭，请重试。", cx)
                    });
                    cancel_global_window_close(&windows, round_id, app);
                }
            }
        }
        RootViewEvent::SecondaryWindowCloseCancelledForRound {
            window_id,
            round_id,
        } => {
            if windows.borrow().next_close_step()
                == Some(WindowCloseStep::Confirm {
                    round_id,
                    window_id,
                })
            {
                cancel_global_window_close(&windows, round_id, app);
            }
        }
        RootViewEvent::CoordinateGlobalQuit { intent, update_id } => {
            let primary = windows.borrow().primary.clone();
            let accepted = primary
                .and_then(|(root, _)| root.upgrade())
                .is_some_and(|root| {
                    root.update(app, |root, cx| {
                        root.request_coordinated_quit(intent, update_id, cx)
                    })
                });
            source.update(app, |root, cx| {
                root.finish_forwarded_quit(update_id, accepted, cx)
            });
        }
        RootViewEvent::PreferencesCommitted => {
            broadcast_peer_window_sync(&windows, source_handle, true, app);
        }
        RootViewEvent::HostDirectoryCommitted => {
            broadcast_peer_window_sync(&windows, source_handle, false, app);
        }
        RootViewEvent::SecondaryWindowCloseCancelled { .. } => {}
        _ => tracing::warn!(event = "SECONDARY_UNEXPECTED_WINDOW_EVENT"),
    }
}

/// 将任一窗口已提交的设置或主机目录变更同步广播到其余全部存活窗口，防止多窗口外观撕裂与 CAS revision 冲突。
///
/// @author kongweiguang
fn broadcast_peer_window_sync(
    windows: &Rc<RefCell<DesktopWindows>>,
    origin: gpui_kit::AnyWindowHandle,
    preferences: bool,
    app: &mut App,
) {
    let targets = {
        let state = windows.borrow();
        let mut list = Vec::new();
        if let Some((root, handle)) = state.primary.as_ref()
            && *handle != origin
            && let Some(root) = root.upgrade()
        {
            list.push(root);
        }
        for (root, handle) in state.secondary.values() {
            if *handle != origin
                && let Some(root) = root.upgrade()
            {
                list.push(root);
            }
        }
        list
    };
    for root in targets {
        root.update(app, |root, cx| {
            if preferences {
                root.sync_external_preferences(cx);
            } else {
                root.sync_external_host_directory(cx);
            }
        });
    }
}

/// 仅在副窗口报告全部会话关闭后销毁原生窗口，并撤销协调器中的精确身份。
///
/// @author kongweiguang
fn close_secondary_window(
    windows: &Rc<RefCell<DesktopWindows>>,
    window_id: u64,
    app: &mut App,
) -> bool {
    let entry = windows.borrow().secondary.get(&window_id).cloned();
    let Some((_, handle)) = entry else {
        return false;
    };
    if handle
        .update(app, |_, window, _| window.remove_window())
        .is_err()
    {
        return false;
    }
    let coordinator = {
        let mut state = windows.borrow_mut();
        state.secondary.remove(&window_id);
        state.coordinator.clone()
    };
    coordinator.borrow_mut().remove_secondary(window_id);
    true
}

/// 取消只撤销匹配轮次，不让迟到确认影响后续退出。
///
/// @author kongweiguang
fn cancel_global_window_close(windows: &Rc<RefCell<DesktopWindows>>, round_id: u64, app: &mut App) {
    let (primary, intent) = {
        let mut state = windows.borrow_mut();
        if !state
            .pending_quit
            .as_ref()
            .is_some_and(|pending| pending.round_id == round_id)
        {
            return;
        }
        let Some(pending) = state.pending_quit.take() else {
            return;
        };
        state.coordinator.borrow_mut().cancel_global_close(round_id);
        (state.primary.clone(), pending.intent)
    };
    if let Some(root) = primary.and_then(|(root, _)| root.upgrade()) {
        root.update(app, |root, cx| root.cancel_coordinated_quit(&intent, cx));
    }
}

/// 逐个等待副窗口选择和关闭回执；全部完成后主窗口才进入原来的退出/更新流程。
///
/// @author kongweiguang
fn drive_global_window_close(windows: Rc<RefCell<DesktopWindows>>, app: &mut App) {
    let Some(step) = windows.borrow().next_close_step() else {
        return;
    };
    if let WindowCloseStep::Confirm {
        round_id,
        window_id,
    } = step
    {
        let target = windows.borrow().secondary.get(&window_id).cloned();
        let Some((root, handle)) =
            target.and_then(|(root, handle)| root.upgrade().map(|root| (root, handle)))
        else {
            cancel_global_window_close(&windows, round_id, app);
            return;
        };
        let accepted = update_window_root(&root, handle, app, |root, window, cx| {
            root.request_secondary_window_close(Some(round_id), window, cx);
            true
        });
        if !accepted {
            cancel_global_window_close(&windows, round_id, app);
        }
        return;
    }
    let WindowCloseStep::Finish { round_id } = step else {
        return;
    };
    let completion = {
        let mut state = windows.borrow_mut();
        let pending = state.pending_quit.take();
        state.coordinator.borrow_mut().cancel_global_close(round_id);
        pending.zip(state.primary.clone())
    };
    if let Some((pending, (root, _))) = completion
        && let Some(root) = root.upgrade()
    {
        root.update(app, |root, cx| {
            root.request_quit(pending.intent, cx);
        });
    }
}

/// 在主窗口开始任何不可逆收尾前冻结副窗口，用户取消会终止整轮退出。
///
/// @author kongweiguang
fn begin_global_window_close(
    windows: Rc<RefCell<DesktopWindows>>,
    intent: QuitIntent,
    app: &mut App,
) {
    let coordinator = windows.borrow().coordinator.clone();
    let Some((round_id, _)) = coordinator.borrow_mut().begin_global_close() else {
        return;
    };
    windows.borrow_mut().pending_quit = Some(DesktopWindowQuit { round_id, intent });
    drive_global_window_close(windows, app);
}

/// 整个桌面进程只调用一次 GPUI `application.run`；健康启动和恢复重试共用这个事件循环。
///
/// @author kongweiguang
fn run_native_ui(
    runtime: &ApplicationRuntime,
    startup: CoordinatedStartup,
    launch_state: SharedLaunchState,
    logging: SharedLogGuard,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
) -> Result<(), Box<dyn Error>> {
    #[cfg(all(target_os = "windows", feature = "acceptance-metrics"))]
    set_diagnostic_process_identity();
    #[cfg(feature = "acceptance-metrics")]
    host_coordinator::quit_diagnostics::register_main_thread();
    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    let startup_error = Arc::new(Mutex::new(None));
    #[cfg(target_os = "macos")]
    let reopen_window_handle = Arc::new(Mutex::new(None::<gpui_kit::AnyWindowHandle>));
    #[cfg(target_os = "macos")]
    let macos_quit_root: Rc<RefCell<Option<gpui_kit::WeakEntity<RootView>>>> =
        Rc::new(RefCell::new(None));
    let shared = UiShared {
        runtime_handle: runtime.handle(),
        launch_state: launch_state.clone(),
        logging,
        startup_error: startup_error.clone(),
        coordinator: Rc::new(RefCell::new(DesktopStartupCoordinator::new())),
        #[cfg(target_os = "macos")]
        reopen_window_handle,
        #[cfg(target_os = "macos")]
        macos_quit_root,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_acceptance,
    };
    #[cfg(target_os = "macos")]
    {
        let quit_root = shared.macos_quit_root.clone();
        application.on_quit_requested(move |cx| {
            let Some(root) = quit_root.borrow().as_ref().and_then(|weak| weak.upgrade()) else {
                return false;
            };
            tracing::info!(event = "MACOS_EXTERNAL_QUIT_REQUESTED");
            root.update(cx, |root, cx| {
                root.request_quit(QuitIntent::Exit, cx);
            });
            true
        });
        let reopen_window_handle = shared.reopen_window_handle.clone();
        application.on_reopen(move |cx| {
            let window_handle = *reopen_window_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(window_handle) = window_handle else {
                tracing::warn!(event = "MACOS_DOCK_REOPEN_WINDOW_NOT_READY");
                return;
            };
            match window_handle.update(cx, |_, window, app| show_and_activate_window(window, app)) {
                Ok(true) => tracing::info!(event = "MACOS_DOCK_REOPENED_EXISTING_WINDOW"),
                Ok(false) => tracing::warn!(event = "MACOS_DOCK_REOPEN_VISIBILITY_FAILED"),
                Err(_) => tracing::warn!(event = "MACOS_DOCK_REOPEN_WINDOW_INVALIDATED"),
            }
        });
        let activation_sender = launch_state.borrow().activation_sender.clone();
        install_open_url_listener(&application, activation_sender, runtime.handle());
    }
    let final_shared = shared.clone();
    application.run(move |cx| {
        #[cfg(target_os = "linux")]
        if let Err(error) = fonts::register_noto_sans_cjk_sc(cx.text_system()) {
            record_startup_error(
                &shared.startup_error,
                format!("无法注册 Linux 简体中文字体：{error}"),
            );
            cx.quit();
            return;
        }
        kerminal_ui::init(cx);
        set_startup_phase(&shared, DesktopStartupPhase::Maintaining);
        match startup {
            CoordinatedStartup::Ready(prepared) => {
                let prepared = *prepared;
                set_startup_phase(&shared, DesktopStartupPhase::Composing);
                match launch_workbench(prepared, &shared) {
                    Ok(launch) => {
                        let context = launch.context.clone();
                        let presentation = launch.presentation.clone();
                        set_startup_phase(&shared, DesktopStartupPhase::Composing);
                        let open_task = open_workbench(launch, &shared, cx);
                        let shared = shared.clone();
                        cx.spawn(async move |cx| {
                            let result = open_task.await;
                            cx.update(|cx| match result {
                                Ok(pending) => complete_workbench_open(pending, &shared, None, cx),
                                Err(open_error) => {
                                    set_startup_phase(&shared, DesktopStartupPhase::Recovering);
                                    track_host_cleanup(&shared);
                                    let message =
                                        open_error.localized_with(presentation.preferred_language);
                                    let error = AppError::infrastructure("工作台窗口打开失败");
                                    let presentation =
                                        presentation_with_error(&presentation, &error);
                                    show_recovery_session(
                                        &shared,
                                        context,
                                        presentation,
                                        Some(StartupRecoveryFeedback::error(message)),
                                        cx,
                                    );
                                }
                            });
                        })
                        .detach();
                    }
                    Err(failure) => {
                        set_startup_phase(&shared, DesktopStartupPhase::Recovering);
                        let message = recovery_error_message(&failure.error, &failure.presentation);
                        show_recovery_session(
                            &shared,
                            failure.context,
                            failure.presentation,
                            Some(StartupRecoveryFeedback::error(message)),
                            cx,
                        );
                    }
                }
            }
            CoordinatedStartup::Recovery(recovery) => {
                let RecoveryStartup {
                    context,
                    presentation,
                } = *recovery;
                set_startup_phase(&shared, DesktopStartupPhase::Recovering);
                let feedback = presentation
                    .headline_error
                    .clone()
                    .map(StartupRecoveryFeedback::error);
                show_recovery_session(&shared, context, presentation, feedback, cx);
            }
        }
    });
    tracing::info!(event = "DESKTOP_NATIVE_UI_RETURNED");
    set_startup_phase(&final_shared, DesktopStartupPhase::Closing);
    tracing::info!(
        event = "DESKTOP_STARTUP_FINAL_PHASE",
        phase = ?final_shared.coordinator.borrow().phase()
    );
    finalize_desktop_launch(&final_shared, runtime)?;
    if let Some(error) = take_startup_error(&startup_error) {
        return Err(io::Error::other(error).into());
    }
    Ok(())
}

/// 只修改协调器阶段，不在持有 RefCell borrow 时打开窗口或派发事件，避免重入借用 panic。
///
/// @author kongweiguang
fn set_startup_phase(shared: &UiShared, phase: DesktopStartupPhase) {
    shared.coordinator.borrow_mut().transition(phase);
}

/// 创建恢复会话并异步打开恢复窗口；订阅句柄由 RecoveryWindow 持有，成功切换后 drops 订阅并打破会话引用环。
///
/// @author kongweiguang
fn show_recovery_session(
    shared: &UiShared,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    initial_feedback: Option<StartupRecoveryFeedback>,
    cx: &mut App,
) {
    let session = Rc::new(RefCell::new(RecoverySession {
        shared: shared.clone(),
        context,
        presentation: presentation.clone(),
        window: None,
        generation: 0,
    }));
    let event_session = session.clone();
    let open_task = open_recovery_window(cx, presentation, move |event, cx| {
        handle_recovery_event(&event_session, event, cx);
    });
    let shared = shared.clone();
    cx.spawn(async move |cx| {
        let result = open_task.await;
        cx.update(|cx| match result {
            Ok(window) => {
                session.borrow_mut().window = Some(window);
                if let Some(feedback) = initial_feedback {
                    set_recovery_feedback(&session, feedback, cx);
                }
            }
            Err(error) => {
                record_startup_error(&shared.startup_error, error);
                cx.quit();
            }
        });
    })
    .detach();
}

/// 恢复视图只发出意图；所有可能访问磁盘或启动服务的分支都在这里转入后台任务。
///
/// @author kongweiguang
fn handle_recovery_event(
    session: &Rc<RefCell<RecoverySession>>,
    event: StartupRecoveryEvent,
    cx: &mut App,
) {
    match event {
        StartupRecoveryEvent::OpenDirectoryRequested => {
            handle_recovery_open_directory(session, cx);
        }
        StartupRecoveryEvent::ActionRequested(RecoveryAction::Exit) => {
            let shared = session.borrow().shared.clone();
            set_startup_phase(&shared, DesktopStartupPhase::Closing);
            cx.quit();
        }
        StartupRecoveryEvent::ActionRequested(RecoveryAction::OpenDataDirectory) => {
            handle_recovery_open_directory(session, cx);
        }
        StartupRecoveryEvent::ActionRequested(RecoveryAction::CopyDiagnostics) => {}
        StartupRecoveryEvent::ActionRequested(action) => {
            let (shared, context, window, generation, reacquire_primary, instance_id) = {
                let mut session = session.borrow_mut();
                let Some(window) = session.window.clone() else {
                    return;
                };
                if window.busy_state(cx) != Some(StartupRecoveryBusyState::Idle) {
                    return;
                }
                session.generation = session.generation.wrapping_add(1);
                let generation = session.generation;
                let shared = session.shared.clone();
                let reacquire_primary = shared.launch_state.borrow().primary.is_none();
                let instance_id = shared.launch_state.borrow().instance_id.clone();
                (
                    shared,
                    session.context.clone(),
                    window,
                    generation,
                    reacquire_primary,
                    instance_id,
                )
            };
            window.set_busy(busy_state_for(action), cx);
            set_startup_phase(&shared, DesktopStartupPhase::Maintaining);
            let runtime = shared.runtime_handle.clone();
            let logging = shared.logging.clone();
            let task_session = session.clone();
            #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
            let host_list_acceptance = shared.host_list_acceptance;
            let cleanup_queue = shared.launch_state.borrow().cleanup_tasks.clone();
            // 恢复等待使用独立预算，不能提前消耗之后活动工作台的关闭截止时间。
            let cleanup_deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
            let (cleanup_receiver, cleanup_gate_id) = spawn_cleanup_gate(
                &shared.runtime_handle,
                cleanup_queue.clone(),
                cleanup_deadline,
            );
            cx.spawn(async move |cx| {
                let cleanup_failure = match cleanup_receiver.await {
                    Ok(failure) => failure,
                    Err(_) => Some(AppError::infrastructure("桌面清理任务未返回结果")),
                };
                if let Some(error) = cleanup_failure.as_ref() {
                    cleanup_queue.record_failure(error.clone());
                }
                cleanup_queue.reap(cleanup_gate_id);
                if let Some(error) = cleanup_failure {
                    cx.update(|cx| {
                        if task_session.borrow().generation == generation {
                            let (context, presentation) = {
                                let session = task_session.borrow();
                                (session.context.clone(), session.presentation.clone())
                            };
                            let message = recovery_error_message(&error, &presentation);
                            apply_recovery_failure(
                                &task_session,
                                context,
                                presentation_with_error(&presentation, &error),
                                message,
                                cx,
                            );
                        }
                    });
                    return;
                }
                let task_runtime = runtime.clone();
                let task = runtime.spawn_blocking(move || {
                    perform_recovery_action(
                        task_runtime.clone(),
                        context,
                        action,
                        logging,
                        reacquire_primary,
                        instance_id,
                        #[cfg(all(
                            feature = "acceptance-metrics",
                            feature = "right-rail-acceptance"
                        ))]
                        host_list_acceptance,
                    )
                });
                let result = task.await;
                cx.update(|cx| {
                    handle_recovery_result(&task_session, generation, result, cx);
                });
            })
            .detach();
        }
    }
}

/// 打开目录也放到后台验证真实目录类型；完成回执只更新固定反馈槽。
///
/// @author kongweiguang
fn handle_recovery_open_directory(session: &Rc<RefCell<RecoverySession>>, cx: &mut App) {
    let (runtime, root, generation) = {
        let session = session.borrow();
        (
            session.shared.runtime_handle.clone(),
            session.context.root.as_path().to_path_buf(),
            session.generation,
        )
    };
    let task_session = session.clone();
    let task = open_directory_in_background(&runtime, root);
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            if task_session.borrow().generation != generation {
                return;
            }
            let feedback = match result {
                Ok(Ok(())) => StartupRecoveryFeedback::info(
                    kerminal_ui::locale::text(
                        "已请求系统文件管理器打开数据目录。",
                        "The system file manager was asked to open the data folder.",
                    )
                    .to_string(),
                ),
                Ok(Err(error)) => StartupRecoveryFeedback::error(error.localized()),
                Err(_) => StartupRecoveryFeedback::error(
                    kerminal_ui::locale::text(
                        "目录打开任务意外终止，请重试。",
                        "The folder-open task stopped unexpectedly. Please retry.",
                    )
                    .to_string(),
                ),
            };
            set_recovery_feedback(&task_session, feedback, cx);
        });
    })
    .detach();
}

/// 后台执行一个恢复动作并完成服务装配；此函数绝不在 GPUI 线程调用。
/// 日志守卫检查与动作判断合并为短路条件，保持原有执行顺序。
///
/// @author kongweiguang
fn perform_recovery_action(
    runtime: tokio::runtime::Handle,
    context: StartupContext,
    action: RecoveryAction,
    logging: SharedLogGuard,
    reacquire_primary: bool,
    instance_id: String,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
) -> Result<PreparedComposition, Box<RecoveryFailure>> {
    let original_context = context.clone();
    let mut context = context;
    let mut reacquired_primary = None;
    let mut action_instance_id = instance_id.clone();
    let mut switch_instance = false;

    // 所有可能改写原根的动作都先取得监听器；二次实例必须在仓储检查或迁移前拒绝。
    let mutates_original_root = matches!(
        action,
        RecoveryAction::Retry
            | RecoveryAction::ResumeTransaction
            | RecoveryAction::BackupAndInitialize
    );
    if mutates_original_root {
        if action == RecoveryAction::BackupAndInitialize
            && let Err(error) = ensure_no_open_log_guard(&logging)
        {
            return Err(recovery_action_failure(
                &runtime,
                &mut reacquired_primary,
                &original_context,
                None,
                error,
            ));
        }
        if reacquire_primary {
            match acquire_recovery_primary(&runtime, &instance_id) {
                Ok(primary) => reacquired_primary = Some(primary),
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        None,
                        error,
                    ));
                }
            }
        }
    }

    let (context, report) = match action {
        RecoveryAction::Retry | RecoveryAction::ResumeTransaction => {
            let inspection = match context.migration.inspect() {
                Ok(inspection) => inspection,
                Err(error) => {
                    context.recovery_state.read_only_failure = true;
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &context,
                        None,
                        error,
                    ));
                }
            };
            context.recovery_state.read_only_failure = false;
            context.recovery_state.observe_inspection(&inspection);
            if inspection.is_blocked() && !inspection.recovery_pending {
                return Err(recovery_action_failure(
                    &runtime,
                    &mut reacquired_primary,
                    &context,
                    Some(inspection),
                    AppError::conflict("用户数据迁移预检存在阻断项"),
                ));
            }
            context.recovery_state.mutation_attempted = true;
            let report = match bootstrap::run_startup_migration(&context.migration) {
                Ok(report) => report,
                Err(failure) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &context,
                        failure.inspection,
                        failure.error,
                    ));
                }
            };
            (context.clone(), report)
        }
        RecoveryAction::OpenIsolatedWorkspace => {
            let isolated = match context.migration.create_isolated_workspace() {
                Ok(report) => report,
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        original_context.migration.inspect().ok(),
                        error,
                    ));
                }
            };
            let new_instance_id = match single_instance_id(&isolated.isolated_root) {
                Ok(instance_id) => instance_id,
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        None,
                        AppError::infrastructure_with_source("无法计算隔离工作区单实例身份", error),
                    ));
                }
            };
            // 新根监听器必须在装配和开窗前取得；二次实例说明新根已有主实例，不能切换。
            match acquire_recovery_primary(&runtime, &new_instance_id) {
                Ok(primary) => reacquired_primary = Some(primary),
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &original_context,
                        None,
                        error,
                    ));
                }
            }
            action_instance_id = new_instance_id;
            switch_instance = true;
            let prepared_migration =
                match bootstrap::prepare_migration_service(&isolated.isolated_root, None) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        return Err(recovery_action_failure(
                            &runtime,
                            &mut reacquired_primary,
                            &original_context,
                            None,
                            error,
                        ));
                    }
                };
            let next_context = StartupContext::new(
                ConfigRoot::from_path(isolated.isolated_root.clone()),
                prepared_migration.service,
                None,
                prepared_migration.host_types,
            );
            (next_context, isolated.migration_report)
        }
        RecoveryAction::BackupAndInitialize => {
            context.recovery_state.backup_attempted = true;
            let backup = match context.migration.backup_and_initialize() {
                Ok(report) => report,
                Err(error) => {
                    return Err(recovery_action_failure(
                        &runtime,
                        &mut reacquired_primary,
                        &context,
                        context.migration.inspect().ok(),
                        error,
                    ));
                }
            };
            // 整根改名后重新绑定同一路径的仓储，保留旧窗口来源与主机 codec 的显式策略。
            let migration = bootstrap::migration_service(
                context.root.as_path(),
                context.legacy_window_state.as_deref(),
                context.host_types.clone(),
            );
            let mut next_context = StartupContext::new(
                context.root.clone(),
                migration,
                context.legacy_window_state.clone(),
                context.host_types.clone(),
            );
            next_context.recovery_state = context.recovery_state.clone();
            next_context.recovery_state.previous_root_backup_name =
                Some(backup.backup_directory_name.clone());
            next_context.recovery_state.mutation_attempted = true;
            next_context.recovery_state.backup_attempted = false;
            (next_context, backup.migration_report)
        }
        RecoveryAction::OpenDataDirectory
        | RecoveryAction::CopyDiagnostics
        | RecoveryAction::Exit => {
            return Err(recovery_action_failure(
                &runtime,
                &mut reacquired_primary,
                &context,
                None,
                AppError::invalid("该恢复动作不需要后台迁移"),
            ));
        }
    };

    let mut prepared = match runtime.block_on(prepare_composition(
        runtime.clone(),
        context.clone(),
        report,
        action_instance_id,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_acceptance,
    )) {
        Ok(prepared) => prepared,
        Err(failure) => {
            if switch_instance {
                return Err(recovery_action_failure(
                    &runtime,
                    &mut reacquired_primary,
                    &original_context,
                    original_context.migration.inspect().ok(),
                    failure.error,
                ));
            }
            return Err(Box::new(RecoveryFailure {
                context: failure.context,
                presentation: failure.presentation,
                error: failure.error,
                pending_primary_cleanup: reacquired_primary.take(),
            }));
        }
    };
    prepared.reacquired_primary = reacquired_primary;
    Ok(prepared)
}

/// 备份前拒绝仍持有旧根日志的 worker；正常恢复态尚未初始化文件日志。
///
/// @author kongweiguang
fn ensure_no_open_log_guard(logging: &SharedLogGuard) -> AppResult<()> {
    let guard = logging
        .lock()
        .map_err(|_| AppError::infrastructure("桌面日志状态不可用"))?;
    if guard.is_some() {
        return Err(AppError::conflict(
            "旧工作台日志仍持有数据根，请先完成清理后重试",
        ));
    }
    Ok(())
}

/// 在恢复 worker 中取得监听器；二次实例是明确冲突，不能静默接管其他根。
///
/// @author kongweiguang
fn acquire_recovery_primary(
    runtime: &tokio::runtime::Handle,
    instance_id: &str,
) -> AppResult<PrimaryInstance<String>> {
    match acquire_single_instance_on_handle(runtime, instance_id) {
        Ok(SingleApplication::PrimaryInstance(primary)) => Ok(primary),
        Ok(SingleApplication::SecondaryInstance(_)) => Err(AppError::conflict(
            "另一个 Kerminal 实例已占用当前数据根，请先切换到该实例",
        )),
        Err(error) => Err(AppError::infrastructure_with_source(
            "无法恢复单实例监听器",
            error,
        )),
    }
}

/// 清理尚未移交的新监听器，并保留调用方选择的原恢复上下文。
///
/// @author kongweiguang
fn recovery_action_failure(
    _runtime: &tokio::runtime::Handle,
    primary: &mut Option<PrimaryInstance<String>>,
    context: &StartupContext,
    inspection: Option<DataMigrationInspection>,
    error: AppError,
) -> Box<RecoveryFailure> {
    let mut context = context.clone();
    context
        .recovery_state
        .observe_error(inspection.as_ref(), &error);
    let presentation = presentation_for_context(&context, inspection, error.clone());
    Box::new(RecoveryFailure {
        context,
        presentation,
        error,
        pending_primary_cleanup: primary.take(),
    })
}

/// 将失败回执中的未移交监听器交给 GPUI owner异步回收，worker 不再 block_on。
///
/// @author kongweiguang
fn track_recovery_failure_primary(shared: &UiShared, failure: &mut RecoveryFailure) {
    if let Some(primary) = failure.pending_primary_cleanup.take() {
        track_primary_cleanup(shared, primary, "恢复主实例监听器收尾失败");
    }
}

/// 在共享 runtime 上异步关闭监听器，GPUI 不 block_on，失败由跟踪任务向后传播。
///
/// @author kongweiguang
fn spawn_primary_cleanup(
    runtime: &tokio::runtime::Handle,
    primary: PrimaryInstance<String>,
    context: &'static str,
) -> CleanupTask {
    let deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
    let worker_runtime = runtime.clone();
    runtime.spawn_blocking(move || {
        let result = worker_runtime
            .block_on(primary.shutdown_handle().shutdown_until(deadline))
            .map_err(|error| AppError::infrastructure_with_source(context, error));
        if let Err(error) = &result {
            tracing::warn!(event = "PRIMARY_INSTANCE_CLEANUP_FAILED", error = %error);
        }
        result
    })
}

/// 登记监听器清理任务，保留错误供下一次恢复门禁或最终收尾检查。
///
/// @author kongweiguang
fn track_primary_cleanup(
    shared: &UiShared,
    primary: PrimaryInstance<String>,
    context: &'static str,
) {
    let task = spawn_primary_cleanup(&shared.runtime_handle, primary, context);
    shared.launch_state.borrow_mut().cleanup_tasks.push(task);
}

/// 工作台窗口创建且日志初始化尝试结束后切换身份；日志失败不阻断，旧监听器使用独立预算异步回收。
///
/// @author kongweiguang
fn commit_workbench_instance(shared: &UiShared, instance_id: &str, switch_instance: bool) {
    if !switch_instance {
        return;
    }
    let previous = {
        let mut state = shared.launch_state.borrow_mut();
        state.instance_id = instance_id.to_owned();
        state.primary.take()
    };
    let Some(primary) = previous else {
        return;
    };
    track_primary_cleanup(shared, primary, "旧单实例监听器收尾失败");
}

/// 将后台回执应用到当前代次；成功时才关闭恢复窗口，失败时保留窗口和最新上下文。
///
/// @author kongweiguang
fn handle_recovery_result(
    session: &Rc<RefCell<RecoverySession>>,
    generation: u64,
    result: Result<Result<PreparedComposition, Box<RecoveryFailure>>, tokio::task::JoinError>,
    cx: &mut App,
) {
    if session.borrow().generation != generation {
        // 旧动作即使已经成功装配也不能静默 drop：其运行时、插件和重取得的监听器仍需按截止时间回收。
        let shared = session.borrow().shared.clone();
        match result {
            Ok(Ok(prepared)) => {
                let task = spawn_prepared_cleanup(prepared, &shared);
                shared.launch_state.borrow_mut().cleanup_tasks.push(task);
            }
            Ok(Err(mut failure)) => track_recovery_failure_primary(&shared, &mut failure),
            Err(_) => {}
        }
        return;
    }
    match result {
        Err(_) => {
            let (context, presentation) = {
                let session = session.borrow();
                (session.context.clone(), session.presentation.clone())
            };
            let error = AppError::infrastructure("恢复后台任务意外终止");
            let message = recovery_error_message(&error, &presentation);
            apply_recovery_failure(
                session,
                context,
                presentation_with_error(&presentation, &error),
                message,
                cx,
            );
        }
        Ok(Err(failure)) => {
            let mut failure = *failure;
            let shared = session.borrow().shared.clone();
            track_recovery_failure_primary(&shared, &mut failure);
            let message = recovery_error_message(&failure.error, &failure.presentation);
            apply_recovery_failure(session, failure.context, failure.presentation, message, cx);
        }
        Ok(Ok(prepared)) => {
            let shared = session.borrow().shared.clone();
            let (previous_context, previous_presentation, switching_instance) = {
                let session = session.borrow();
                let switching_instance =
                    prepared.instance_id != session.shared.launch_state.borrow().instance_id;
                (
                    session.context.clone(),
                    session.presentation.clone(),
                    switching_instance,
                )
            };
            session.borrow_mut().context = prepared.context.clone();
            set_startup_phase(&shared, DesktopStartupPhase::Composing);
            match launch_workbench(prepared, &shared) {
                Err(failure) => {
                    if switching_instance {
                        let message =
                            recovery_error_message(&failure.error, &previous_presentation);
                        apply_recovery_failure(
                            session,
                            previous_context,
                            presentation_with_error(&previous_presentation, &failure.error),
                            message,
                            cx,
                        );
                    } else {
                        let message = recovery_error_message(&failure.error, &failure.presentation);
                        apply_recovery_failure(
                            session,
                            failure.context,
                            failure.presentation,
                            message,
                            cx,
                        );
                    }
                }
                Ok(launch) => {
                    let switch_instance = launch.switch_instance;
                    let context = launch.context.clone();
                    let presentation = launch.presentation.clone();
                    set_startup_phase(&shared, DesktopStartupPhase::Composing);
                    let open_task = open_workbench(launch, &shared, cx);
                    let shared = shared.clone();
                    let session = session.clone();
                    cx.spawn(async move |cx| {
                        let result = open_task.await;
                        cx.update(|cx| match result {
                            Ok(pending) => {
                                complete_workbench_open(
                                    pending,
                                    &shared,
                                    Some(session.clone()),
                                    cx,
                                );
                            }
                            Err(open_error) => {
                                set_startup_phase(&shared, DesktopStartupPhase::Recovering);
                                track_host_cleanup(&shared);
                                let error = AppError::infrastructure("工作台窗口打开失败");
                                if switch_instance {
                                    let message = open_error
                                        .localized_with(previous_presentation.preferred_language);
                                    apply_recovery_failure(
                                        &session,
                                        previous_context,
                                        presentation_with_error(&previous_presentation, &error),
                                        message,
                                        cx,
                                    );
                                } else {
                                    let message =
                                        open_error.localized_with(presentation.preferred_language);
                                    apply_recovery_failure(
                                        &session,
                                        context,
                                        presentation_with_error(&presentation, &error),
                                        message,
                                        cx,
                                    );
                                }
                            }
                        });
                    })
                    .detach();
                }
            }
        }
    }
}

/// 恢复内联错误跟随当前展示的语言偏好，避免中文 AppError 泄漏到英文界面。
///
/// @author kongweiguang
fn recovery_error_message(error: &AppError, presentation: &StartupRecoveryPresentation) -> String {
    localized_app_error(error, presentation.preferred_language)
}

/// 失败回执原地更新恢复窗口，绝不留下零窗口或静默崩溃。
///
/// @author kongweiguang
fn apply_recovery_failure(
    session: &Rc<RefCell<RecoverySession>>,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    message: String,
    cx: &mut App,
) {
    let (shared, window) = {
        let mut session = session.borrow_mut();
        session.context = context;
        session.presentation = presentation.clone();
        (session.shared.clone(), session.window.clone())
    };
    set_startup_phase(&shared, DesktopStartupPhase::Recovering);
    if let Some(window) = window {
        window.set_busy(StartupRecoveryBusyState::Idle, cx);
        window.update_presentation(presentation, cx);
        window.set_feedback(Some(StartupRecoveryFeedback::error(message)), cx);
    }
}

/// 更新当前恢复窗口的内联反馈；窗口已经关闭时只保留会话状态，不假装用户已看到消息。
///
/// @author kongweiguang
fn set_recovery_feedback(
    session: &Rc<RefCell<RecoverySession>>,
    feedback: StartupRecoveryFeedback,
    cx: &mut App,
) {
    let window = session.borrow().window.clone();
    if let Some(window) = window {
        window.set_feedback(Some(feedback), cx);
    }
}

/// 整个启动实例只计算一次清理截止时间，失败重试与最终退出不会分别延长同一资源的等待预算。
///
/// @author kongweiguang
fn shared_cleanup_deadline(shared: &UiShared) -> TokioInstant {
    let mut state = shared.launch_state.borrow_mut();
    *state
        .cleanup_deadline
        .get_or_insert_with(|| TokioInstant::now() + SHUTDOWN_TIMEOUT)
}

/// 清理句柄可在 GPUI 与 Tokio 之间共享；join gate 自身也留在队列中，取消回执不会丢失未完成工作。
///
/// @author kongweiguang
#[derive(Clone, Default)]
struct CleanupTaskQueue {
    tasks: Arc<Mutex<Vec<CleanupTask>>>,
    failures: Arc<Mutex<Vec<AppError>>>,
}

impl CleanupTaskQueue {
    /// 登记一个清理或 join gate 句柄；锁只保护队列，绝不跨 await 持有。
    ///
    /// @author kongweiguang
    fn push(&self, task: CleanupTask) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(task);
    }

    /// 取出待等待句柄，并可排除当前 gate，避免 gate 等待自己形成死锁。
    ///
    /// @author kongweiguang
    fn take(&self, exclude: Option<tokio::task::Id>) -> Vec<CleanupTask> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(exclude) = exclude else {
            return std::mem::take(&mut *tasks);
        };
        let mut taken = Vec::new();
        let mut index = 0;
        while index < tasks.len() {
            if tasks[index].id() == exclude {
                index += 1;
            } else {
                taken.push(tasks.remove(index));
            }
        }
        taken
    }

    /// 把超时或尚未轮询的句柄交还队列，保留后续重试和最终收尾的所有权。
    ///
    /// @author kongweiguang
    fn requeue(&self, tasks: Vec<CleanupTask>) {
        if tasks.is_empty() {
            return;
        }
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend(tasks);
    }

    /// 保留已展示的清理失败，最终收尾仍能返回，不会因 gate 句柄回收而丢失。
    ///
    /// @author kongweiguang
    fn record_failure(&self, error: AppError) {
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if failures.is_empty() {
            failures.push(error);
        }
    }

    /// 取出待最终收尾传播的首个清理失败。
    ///
    /// @author kongweiguang
    fn take_failures(&self) -> Vec<AppError> {
        std::mem::take(
            &mut *self
                .failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// 正常收到 gate 回执后移除已完成 gate；取消时不执行此操作，句柄仍由队列保留。
    ///
    /// @author kongweiguang
    fn reap(&self, gate_id: tokio::task::Id) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|task| task.id() != gate_id);
    }
}

struct CleanupJoinOutcome {
    tasks: Vec<CleanupTask>,
    failure: Option<AppError>,
}

/// 真正的等待逻辑只在 Tokio runtime 内调用；超时句柄留在 inputs 中由调用方重新入队。
///
/// @author kongweiguang
async fn join_cleanup_tasks_inner(
    tasks: &mut Vec<CleanupTask>,
    deadline: TokioInstant,
) -> Option<AppError> {
    let mut failure = None;
    let mut index = 0;
    while index < tasks.len() {
        match tokio::time::timeout_at(deadline, &mut tasks[index]).await {
            Ok(Ok(Ok(()))) => {
                tasks.remove(index);
            }
            Ok(Ok(Err(error))) => {
                tasks.remove(index);
                if failure.is_none() {
                    failure = Some(error);
                }
            }
            Ok(Err(error)) => {
                tasks.remove(index);
                if failure.is_none() {
                    failure = Some(AppError::infrastructure_with_source(
                        "桌面后台清理任务失败",
                        error,
                    ));
                }
            }
            Err(_) => {
                if failure.is_none() {
                    failure = Some(AppError::timeout("桌面后台清理任务"));
                }
                index += 1;
            }
        }
    }
    failure
}

/// 在 runtime 内等待初始句柄及先前 gate 重新入队的工作；自己 gate 不会被再次取出。
///
/// @author kongweiguang
async fn join_cleanup_queue(
    queue: &CleanupTaskQueue,
    mut tasks: Vec<CleanupTask>,
    own_gate: Option<tokio::task::Id>,
    deadline: TokioInstant,
) -> CleanupJoinOutcome {
    let mut failure = None;
    loop {
        tasks.extend(queue.take(own_gate));
        if tasks.is_empty() {
            break;
        }
        let next_failure = join_cleanup_tasks_inner(&mut tasks, deadline).await;
        if failure.is_none() {
            failure = next_failure;
        }
        if !tasks.is_empty() {
            break;
        }
    }
    CleanupJoinOutcome { tasks, failure }
}

/// 从任意线程发起清理等待；timer 和 JoinHandle 轮询均发生在共享 Tokio runtime 中。
///
/// @author kongweiguang
fn join_cleanup_tasks(
    runtime: &tokio::runtime::Handle,
    queue: CleanupTaskQueue,
    tasks: Vec<CleanupTask>,
    own_gate: Option<tokio::task::Id>,
    deadline: TokioInstant,
) -> tokio::task::JoinHandle<CleanupJoinOutcome> {
    runtime.spawn(async move { join_cleanup_queue(&queue, tasks, own_gate, deadline).await })
}

/// 在共享 runtime 中运行清理 gate，GPUI 只等待 oneshot；gate 句柄仍由队列持有以抵抗取消。
///
/// @author kongweiguang
fn spawn_cleanup_gate(
    runtime: &tokio::runtime::Handle,
    queue: CleanupTaskQueue,
    deadline: TokioInstant,
) -> (oneshot::Receiver<Option<AppError>>, tokio::task::Id) {
    let tasks = queue.take(None);
    let (sender, receiver) = oneshot::channel();
    let gate_queue = queue.clone();
    let gate = runtime.spawn(async move {
        let own_gate = tokio::task::id();
        let outcome = join_cleanup_queue(&gate_queue, tasks, Some(own_gate), deadline).await;
        gate_queue.requeue(outcome.tasks);
        let failure = outcome.failure;
        let result = match failure.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        };
        let _ = sender.send(failure);
        result
    });
    let gate_id = gate.id();
    queue.push(gate);
    (receiver, gate_id)
}

/// 统一回收工作台宿主、恢复态主实例和后台清理任务，全部使用同一个绝对截止时间。
///
/// @author kongweiguang
fn finalize_desktop_launch(shared: &UiShared, runtime: &ApplicationRuntime) -> AppResult<()> {
    let deadline = shared_cleanup_deadline(shared);
    let queue = shared.launch_state.borrow().cleanup_tasks.clone();
    let (host, primary) = {
        let mut state = shared.launch_state.borrow_mut();
        state.activation_target = None;
        (state.host.take(), state.primary.take())
    };
    let tasks = queue.take(None);
    let cleanup_runtime = runtime.handle();
    let failure = runtime.block_on(async move {
        let mut failure = None;
        if let Some(mut host) = host {
            tracing::info!(event = "DESKTOP_HOST_FINALIZE_BEGIN");
            if let Err(error) = host.finalize(deadline).await {
                failure = Some(error);
            }
            tracing::info!(event = "DESKTOP_HOST_FINALIZE_COMPLETE");
        } else if let Some(primary) = primary
            && let Err(error) = primary.shutdown_handle().shutdown_until(deadline).await
        {
            failure = Some(AppError::infrastructure_with_source(
                "恢复窗口的单实例监听器收尾失败",
                error,
            ));
        }
        match join_cleanup_tasks(&cleanup_runtime, queue.clone(), tasks, None, deadline).await {
            Ok(outcome) => {
                queue.requeue(outcome.tasks);
                if failure.is_none() {
                    failure = outcome.failure;
                }
            }
            Err(error) => {
                if failure.is_none() {
                    failure = Some(AppError::infrastructure_with_source(
                        "桌面清理等待任务失败",
                        error,
                    ));
                }
            }
        }
        if failure.is_none() {
            failure = queue.take_failures().into_iter().next();
        }
        failure
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 工作台打开失败后异步回收宿主；恢复窗口仍可显示错误，后续重试会重新取得单实例。
///
/// @author kongweiguang
fn spawn_host_cleanup(shared: &UiShared) -> tokio::task::JoinHandle<AppResult<()>> {
    shared.launch_state.borrow_mut().activation_target = None;
    let host = shared.launch_state.borrow_mut().host.take();
    let runtime = shared.runtime_handle.clone();
    let Some(mut host) = host else {
        return runtime.spawn_blocking(|| Ok(()));
    };
    // 只有真实工作台宿主开始关闭时才分配共享截止时间。
    let deadline = shared_cleanup_deadline(shared);
    let block_on_runtime = runtime.clone();
    runtime.spawn_blocking(move || {
        let result = block_on_runtime.block_on(host.finalize(deadline));
        if let Err(error) = &result {
            tracing::error!(
                event = "DESKTOP_HOST_CLEANUP_FAILED",
                code = error.public_code().as_str()
            );
        }
        result
    })
}

/// 登记宿主清理任务，保留内部 AppError 供最终收尾和下一次恢复动作检查。
///
/// @author kongweiguang
fn track_host_cleanup(shared: &UiShared) {
    let task = spawn_host_cleanup(shared);
    shared.launch_state.borrow_mut().cleanup_tasks.push(task);
}

/// 在已经运行的 GPUI loop 中异步打开工作台；不创建 Application，也不执行迁移或阻塞性服务装配。
///
/// @author kongweiguang
fn open_workbench(
    launch: WorkbenchLaunch,
    shared: &UiShared,
    cx: &mut App,
) -> gpui_kit::Task<Result<PendingWorkbenchOpen, RecoveryOpenError>> {
    let WorkbenchLaunch {
        context,
        instance_id,
        switch_instance,
        report,
        services,
        mcp_startup,
        host_sender,
        runtime_handle,
        window_state_repository,
        window_state_load,
        startup_plugins,
        builtin_plugins_only,
        presentation,
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        host_list_telemetry,
    } = launch;
    let startup_error = shared.startup_error.clone();
    let _ = &startup_error;
    #[cfg(target_os = "macos")]
    let reopen_window_handle = shared.reopen_window_handle.clone();
    #[cfg(target_os = "macos")]
    let macos_quit_root = shared.macos_quit_root.clone();

    #[cfg(feature = "acceptance-metrics")]
    let window_title =
        acceptance_metrics::diagnostic_window_title().unwrap_or_else(|| "Kerminal".to_owned());
    #[cfg(not(feature = "acceptance-metrics"))]
    let window_title = "Kerminal";
    let desktop_windows = Rc::new(RefCell::new(DesktopWindows {
        coordinator: Rc::new(RefCell::new(WindowCoordinator::default())),
        primary: None,
        secondary: BTreeMap::new(),
        pending_quit: None,
    }));
    let window_options = WindowOptions {
        window_background: WindowBackgroundAppearance::Opaque,
        window_bounds: restored_window_bounds(&window_state_load, cx)
            .or_else(|| first_run_window_bounds(cx)),
        titlebar: Some(kerminal_title_bar_options(window_title)),
        #[cfg(target_os = "linux")]
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    };
    let pending_context = context.clone();
    let pending_presentation = presentation.clone();
    let shared_for_window = shared.clone();
    let opened = gpui_kit::open_window(window_options, cx, move |window, cx| {
        let root = cx.new(|cx| RootView::new(services.clone(), window, cx));
        root.update(cx, |root, _| {
            root.set_window_coordinator(desktop_windows.borrow().coordinator.clone())
        });
        desktop_windows.borrow_mut().primary = Some((root.downgrade(), window.window_handle()));
        // 性能驱动只在显式报告环境变量下运行，复用正式实例与共享执行器。
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        if let Err(error) = plugin_performance_acceptance::install(
            services.clone(),
            root.clone(),
            host_list_telemetry.clone(),
            window,
            cx,
        ) {
            record_startup_error(&startup_error, error.public_message().to_owned());
            cx.quit();
            return root;
        }
        // 重启验收复用普通主入口和 HostCoordinator，显式隔离环境变量之外不建立任务。
        #[cfg(all(windows, feature = "right-rail-acceptance"))]
        if let Err(error) = plugin_restart_acceptance::install(
            services.clone(),
            root.clone(),
            window,
            cx,
            startup_plugins.clone(),
        ) {
            record_startup_error(&startup_error, error.public_message().to_owned());
            cx.quit();
            return root;
        }
        // 首帧之后再恢复监听，工作区同步变慢时窗口仍可操作。
        let mcp_root = root.downgrade();
        window.on_next_frame(move |_, app| {
            app.spawn(async move |app| {
                if let Err(error) = mcp_startup.await {
                    tracing::warn!(
                        event = "MCP_RUNTIME_RESTORE_FAILED",
                        code = error.public_code().as_str(),
                    );
                }
                let _ = mcp_root.update(app, |root, cx| root.refresh_mcp_runtime(cx));
            })
            .detach();
        });
        // 只有正常插件模式的真实首帧才提交健康标记；恢复窗口和内置模式绝不写 .boot.toml。
        if !builtin_plugins_only {
            let boot = startup_plugins.clone();
            let executor = services.executor.clone();
            window.on_next_frame(move |_, app| {
                app.spawn(async move |_| {
                    let result = executor
                        .run(move |_| async move {
                            tokio::task::spawn_blocking(move || {
                                boot.store
                                    .mark_boot_phase(
                                        &boot.snapshot.boot_id,
                                        kerminal_domain::plugins::PluginBootPhase::FirstFrame,
                                    )
                                    .map_err(|source| {
                                        AppError::infrastructure_with_source(
                                            "插件首帧标记失败",
                                            source,
                                        )
                                    })
                            })
                            .await
                            .map_err(|source| {
                                AppError::infrastructure_with_source("插件首帧标记任务失败", source)
                            })??;
                            Ok(())
                        })
                        .await;
                    if let Err(error) = result {
                        tracing::error!(
                            event = "PLUGIN_FIRST_FRAME_COMMIT_FAILED",
                            code = error.public_code().as_str()
                        );
                    }
                })
                .detach();
            });
        }
        #[cfg(target_os = "macos")]
        {
            *reopen_window_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(window.window_handle());
            *macos_quit_root.borrow_mut() = Some(root.downgrade());

            install_macos_menus(desktop_windows.clone(), root.clone(), cx);
        }
        #[cfg(feature = "acceptance-metrics")]
        match acceptance_metrics::install(window, cx, services.executor.clone()) {
            Ok(acceptance_metrics::InstallDisposition::Disabled) => {}
            Ok(acceptance_metrics::InstallDisposition::Scheduled) => {
                tracing::info!(event = "ACCEPTANCE_METRICS_SCHEDULED");
            }
            Err(error) => {
                let reason = match error {
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidEnableValue => {
                            "invalid_enable_value"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::MissingDuration => {
                            "missing_duration"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidDuration => {
                            "invalid_duration"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::DurationOutOfRange => {
                            "duration_out_of_range"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidWarmupDuration => {
                            "invalid_warmup_duration"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::WarmupDurationOutOfRange => {
                            "warmup_duration_out_of_range"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::MissingOutput => {
                            "missing_output"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::OutputMustBeAbsoluteFile => {
                            "output_must_be_absolute_file"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidTextEnvironmentValue => {
                            "invalid_text_environment_value"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidLabel => {
                            "invalid_label"
                        }
                        acceptance_metrics::AcceptanceMetricsConfigError::InvalidExpectedSessionCount => {
                            "expected_session_count_must_be_1_10_or_50"
                        }
                    };
                tracing::warn!(
                    event = "ACCEPTANCE_METRICS_CONFIGURATION_REJECTED",
                    reason = reason,
                );
            }
        }
        let window_state_binding = root.update(cx, |root_view, root_cx| {
            WindowStateBinding::install(
                root_view,
                window,
                services.executor.clone(),
                window_state_repository.clone(),
                window_state_load.clone(),
                services.notifications.clone(),
                root_cx,
            )
        });
        let window_state_handle = window_state_binding.handle();
        cx.set_global(window_state_binding);
        register_workbench_activation_target(&shared_for_window, &root, window.window_handle(), cx);
        let completion_signal = host_sender.clone();
        let routing_windows = desktop_windows.clone();
        let routing_services = services.clone();
        let primary_handle = window.window_handle();
        let completion_subscription = cx.subscribe(&root, move |root_entity, event, app| {
            let event = event.clone();
            match &event {
                RootViewEvent::OpenNewWindow => {
                    open_secondary_window(
                        routing_windows.clone(),
                        routing_services.clone(),
                        root_entity.clone(),
                        primary_handle,
                        None,
                        app,
                    );
                    return;
                }
                RootViewEvent::DetachTabToNewWindow(transfer) => {
                    open_secondary_window(
                        routing_windows.clone(),
                        routing_services.clone(),
                        root_entity.clone(),
                        primary_handle,
                        Some(transfer.clone()),
                        app,
                    );
                    return;
                }
                RootViewEvent::PreferencesCommitted => {
                    broadcast_peer_window_sync(&routing_windows, primary_handle, true, app);
                    return;
                }
                RootViewEvent::HostDirectoryCommitted => {
                    broadcast_peer_window_sync(&routing_windows, primary_handle, false, app);
                    return;
                }
                RootViewEvent::CoordinateGlobalQuit { intent, .. } => {
                    begin_global_window_close(routing_windows.clone(), intent.clone(), app);
                    return;
                }
                RootViewEvent::QuitReady { .. }
                | RootViewEvent::InstallReady { .. }
                | RootViewEvent::RetryInstallReady { .. } => {}
                _ => {
                    tracing::warn!(event = "PRIMARY_UNEXPECTED_WINDOW_EVENT");
                    return;
                }
            }
            let Some((command, deadline)) = try_host_command_from_root_event(&event) else {
                return;
            };
            let should_flush_window_state =
                !matches!(&event, RootViewEvent::RetryInstallReady { .. });
            let root_entity = root_entity.clone();
            let request_sender = completion_signal.clone();
            // 每次事件各持有独立句柄，避免把订阅回调借用的 flush future 逃逸到 runtime。
            let flush_handle = window_state_handle.clone();
            if should_flush_window_state {
                root_entity.update(app, |root, cx| flush_handle.capture_navigation(root, cx));
            }
            let flush_receipt = should_flush_window_state.then(|| {
                spawn_window_state_flush(
                    runtime_handle.clone(),
                    async move { flush_handle.flush().await },
                    deadline,
                )
            });
            app.spawn(async move |app| {
                if let Some(flush_receipt) = flush_receipt {
                    let failure_message = match flush_receipt.await {
                        Ok(message) => message,
                        Err(_) => Some(
                            "关闭前窗口状态保存任务意外终止；将保留原状态并继续关闭。".to_owned(),
                        ),
                    };
                    if let Some(message) = failure_message {
                        app.update(|app| {
                            root_entity.update(app, |root, cx| {
                                root.report_host_status(message, cx);
                            });
                        });
                    }
                }
                let response = request_sender.submit(command).await;
                if response.is_ok() {
                    tracing::info!(event = "DESKTOP_HOST_RESPONSE_RECEIVED");
                }
                app.update(|app| {
                    apply_host_response(root_entity, event, response, app);
                });
            })
            .detach();
        });
        completion_subscription.detach();
        let tray_owner_installed =
            match platform_lifecycle::install(cx, root.clone(), window.window_handle()) {
                Ok(receipt) => {
                    let event = match receipt.availability {
                        kerminal_application::platform::PlatformAvailability::Available => {
                            "NATIVE_TRAY_SETUP_FINISHED"
                        }
                        kerminal_application::platform::PlatformAvailability::Conditional {
                            ..
                        } => "NATIVE_TRAY_CONDITIONAL",
                        kerminal_application::platform::PlatformAvailability::Unsupported {
                            ..
                        } => "NATIVE_TRAY_UNSUPPORTED",
                    };
                    tracing::info!(event = event);
                    receipt.owner_installed
                }
                Err(error) => {
                    if let Some(raw_os_error) = source_raw_os_error(&error) {
                        tracing::warn!(
                            event = "NATIVE_TRAY_INSTALL_FAILED",
                            code = error.public_code().as_str(),
                            raw_os_error,
                        );
                    } else {
                        tracing::warn!(
                            event = "NATIVE_TRAY_INSTALL_FAILED",
                            code = error.public_code().as_str(),
                        );
                    }
                    false
                }
            };
        root.update(cx, |root_view, root_cx| {
            root_view.set_tray_owner_installed(tray_owner_installed, root_cx);
        });
        root
    });
    let log_state = shared.logging.clone();
    let runtime_handle = shared.runtime_handle.clone();
    cx.spawn(async move |_| {
        let (window, _) = opened.await.map_err(|_| {
            RecoveryOpenError::from_zh("无法打开 Kerminal 主窗口，请重试。".to_owned())
        })?;
        let root = pending_context.root.clone();
        let logging_task = runtime_handle.spawn_blocking(move || {
            let tracing_ready = initialize_logging_once(root.as_path(), &log_state);
            logging::report_migration(&report, tracing_ready);
        });
        Ok(PendingWorkbenchOpen {
            _window: window,
            context: pending_context,
            presentation: pending_presentation,
            instance_id,
            switch_instance,
            logging_task,
        })
    })
}

/// 等待日志初始化回执；日志失败只降级诊断输出，工作台仍提交实例并关闭恢复窗口。
///
/// @author kongweiguang
fn complete_workbench_open(
    pending: PendingWorkbenchOpen,
    shared: &UiShared,
    recovery: Option<Rc<RefCell<RecoverySession>>>,
    cx: &mut App,
) {
    let shared = shared.clone();
    cx.spawn(async move |cx| {
        let PendingWorkbenchOpen {
            _window,
            context,
            presentation,
            instance_id,
            switch_instance,
            logging_task,
        } = pending;
        let logging_result = logging_task.await;
        cx.update(|cx| {
            if logging_result.is_err() {
                // JoinError 不包含可安全记录的用户数据；直接stderr即可，不能因此关闭工作台。
                eprintln!("Kerminal 启动日志任务意外终止，工作台继续运行。");
            }
            commit_workbench_instance(&shared, &instance_id, switch_instance);
            if let Some(session) = recovery {
                session.borrow_mut().context = context;
                session.borrow_mut().presentation = presentation;
                let window = session.borrow_mut().window.take();
                if let Some(window) = window {
                    window.close(cx);
                }
            }
            set_startup_phase(&shared, DesktopStartupPhase::Running);
        });
    })
    .detach();
}

/// 显式验收实例使用进程独立的 Windows 身份，避免继承启动宿主的 AppUserModelID，
/// 令窗口定位、输入干扰检测及任务栏分组能区分验收窗口与宿主窗口。
/// 只有有效的验收标题启用该路径；缓冲区在同步系统调用期间保持有效。
///
/// @author kongweiguang
#[cfg(all(target_os = "windows", feature = "acceptance-metrics"))]
fn set_diagnostic_process_identity() {
    if acceptance_metrics::diagnostic_window_title().is_none() {
        return;
    }
    let identity = format!("{APPLICATION_ID}.acceptance.{}", std::process::id())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // API 不保留指针；只设置当前进程身份，不注册应用或修改系统配置。
    let result = unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(identity.as_ptr())
    };
    if result < 0 {
        tracing::warn!(
            event = "ACCEPTANCE_WINDOW_IDENTITY_FAILED",
            hresult = result
        );
    }
}

/// 退出、安装与扩展重启均沿用 Root 关闭插件时的绝对截止时间，不再分配第二轮预算。
///
/// @author kongweiguang
fn try_host_command_from_root_event(event: &RootViewEvent) -> Option<(HostCommand, TokioInstant)> {
    let deadline = TokioInstant::from_std(match event {
        RootViewEvent::QuitReady { deadline, .. }
        | RootViewEvent::InstallReady { deadline, .. }
        | RootViewEvent::RetryInstallReady { deadline, .. } => *deadline,
        _ => return None,
    });
    let command = match event {
        RootViewEvent::QuitReady {
            intent: kerminal_ui::QuitIntent::RestartForExtensions,
            ..
        } => HostCommand::Restart { deadline },
        RootViewEvent::QuitReady { intent, .. } => HostCommand::Quit {
            intent: intent.clone(),
            deadline,
        },
        RootViewEvent::InstallReady {
            update_id, version, ..
        } => HostCommand::Install {
            update_id: *update_id,
            version: version.clone(),
            deadline,
            retry: false,
        },
        RootViewEvent::RetryInstallReady {
            update_id, version, ..
        } => HostCommand::Install {
            update_id: *update_id,
            version: version.clone(),
            deadline,
            retry: true,
        },
        _ => return None,
    };
    Some((command, deadline))
}

/// 将 Tokio timer 与窗口持久化等待放进共享 runtime，GPUI 只接收无 runtime 要求的 oneshot 回执。
fn spawn_window_state_flush<Flush>(
    runtime: tokio::runtime::Handle,
    flush: Flush,
    host_deadline: TokioInstant,
) -> oneshot::Receiver<Option<String>>
where
    Flush: Future<Output = kerminal_application::AppResult<()>> + Send + 'static,
{
    let (sender, receiver) = oneshot::channel();
    runtime.spawn(async move {
        let flush_deadline = host_deadline.min(TokioInstant::now() + WINDOW_STATE_FLUSH_TIMEOUT);
        let failure_message = match tokio::time::timeout_at(flush_deadline, flush).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.public_message().to_owned()),
            Err(_) => Some("关闭前保存窗口位置超时；将保留原状态并继续关闭。".to_owned()),
        };
        let _ = sender.send(failure_message);
    });
    receiver
}

/// 二次启动、Dock 重开和外部 URL 都可能唤醒已隐藏或后台窗口；先恢复可见性，再同时激活窗口与应用。
///
/// @author kongweiguang
fn show_and_activate_window(window: &gpui_kit::Window, app: &App) -> bool {
    if window.supports_visibility_control() && window.set_window_visibility(true).is_err() {
        return false;
    }
    window.activate_window();
    app.activate(true);
    true
}

/// 安装 macOS 原生菜单栏（应用 / 编辑 / 窗口）；其中 `Edit` 菜单注册 `OsAction` 选择器以保证
/// `NSOpenPanel`/`NSSavePanel` 等系统文件对话框支持标准 `Cmd+C/V/X/A`，同时不干扰终端快捷键。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
fn install_macos_menus(
    desktop_windows: Rc<RefCell<DesktopWindows>>,
    primary_root: gpui_kit::Entity<RootView>,
    cx: &mut App,
) {
    let quit_root = primary_root.clone();
    cx.on_action(move |_: &MacApplicationQuit, app| {
        quit_root.update(app, |root, cx| {
            root.request_quit(QuitIntent::Exit, cx);
        });
    });

    let settings_windows = desktop_windows.clone();
    cx.on_action(move |_: &MacOpenSettings, app| {
        let target = {
            let state = settings_windows.borrow();
            let active = app.active_window();
            active
                .and_then(|active_handle| {
                    if state
                        .primary
                        .as_ref()
                        .is_some_and(|(_, handle)| *handle == active_handle)
                    {
                        return state.primary.clone();
                    }
                    state
                        .secondary
                        .values()
                        .find(|(_, handle)| *handle == active_handle)
                        .cloned()
                })
                .or_else(|| state.primary.clone())
        };
        if let Some((root, handle)) = target
            && let Some(root) = root.upgrade()
        {
            // GPUI 在 `App::dispatch_action` 内先借出当前活动窗口再触发全局 action 监听；
            // 延后一个微任务再 `handle.update`，确保活动窗口已归还 `App`，避免静默更新失败。
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, app| {
                    let _ = show_and_activate_window(window, app);
                    root.update(app, |root, cx| {
                        root.open_preferences_tab(window, cx);
                    });
                });
            })
            .detach();
        }
    });

    cx.on_action(|_: &MacHide, app| app.hide());
    cx.on_action(|_: &MacHideOthers, app| app.hide_other_apps());
    cx.on_action(|_: &MacShowAll, app| app.unhide_other_apps());
    cx.on_action(|_: &MacMinimizeWindow, app| {
        if let Some(handle) = app.active_window() {
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.minimize_window());
            })
            .detach();
        }
    });
    cx.on_action(|_: &MacZoomWindow, app| {
        if let Some(handle) = app.active_window() {
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.zoom_window());
            })
            .detach();
        }
    });
    cx.on_action(|_: &MacToggleFullScreen, app| {
        if let Some(handle) = app.active_window() {
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.toggle_fullscreen());
            })
            .detach();
        }
    });

    cx.bind_keys([
        KeyBinding::new("cmd-h", MacHide, None),
        KeyBinding::new("cmd-alt-h", MacHideOthers, None),
        KeyBinding::new("cmd-m", MacMinimizeWindow, None),
        KeyBinding::new("ctrl-cmd-f", MacToggleFullScreen, None),
    ]);

    // 根据用户真实生效的 `settings.open` / `application.quit` 动态同步原生菜单栏快捷键与
    // `!KerminalApp` 无窗口回退绑定：窗口聚焦时交由 `RootKeybindingRuntime`，用户清空或改键后
    // AppKit 菜单不再通过 `performKeyEquivalent:` 拦截旧的 `Cmd+Q` / `Cmd+,`。
    let applied_menu_bindings: Rc<RefCell<(Option<String>, Option<String>)>> =
        Rc::new(RefCell::new((None, None)));
    let fallback_predicate = KeyBindingContextPredicate::parse("!KerminalApp")
        .ok()
        .map(Rc::new);
    let sync_menu_bindings = {
        let applied_menu_bindings = applied_menu_bindings.clone();
        move |desired: (Option<String>, Option<String>), app: &mut App| {
            let mut applied = applied_menu_bindings.borrow_mut();
            if *applied == desired {
                return;
            }
            let (old_settings, old_quit) = applied.clone();
            let (new_settings, new_quit) = desired.clone();
            let mut updates = Vec::new();
            if let Some(old_key) = old_settings
                && let Ok(binding) = KeyBinding::load(
                    &old_key,
                    Box::new(NoAction),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if let Some(old_key) = old_quit
                && let Ok(binding) = KeyBinding::load(
                    &old_key,
                    Box::new(NoAction),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if let Some(new_key) = new_settings
                && let Ok(binding) = KeyBinding::load(
                    &new_key,
                    Box::new(MacOpenSettings),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if let Some(new_key) = new_quit
                && let Ok(binding) = KeyBinding::load(
                    &new_key,
                    Box::new(MacApplicationQuit),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if !updates.is_empty() {
                app.bind_keys(updates);
            }
            *applied = desired;
            app.set_menus(build_macos_menus());
        }
    };

    cx.set_menus(build_macos_menus());
    let initial = primary_root.read(cx).macos_menu_keybindings();
    sync_menu_bindings(initial, cx);

    cx.observe(&primary_root, move |root, app| {
        let desired = root.read(app).macos_menu_keybindings();
        sync_menu_bindings(desired, app);
    })
    .detach();
}

/// 构造 macOS 原生菜单栏树；每次动态快捷键变更后复用同一声明重新同步给 AppKit。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
fn build_macos_menus() -> [Menu; 3] {
    [
        Menu::new("Kerminal").items([
            MenuItem::action("Settings…", MacOpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Kerminal", MacHide),
            MenuItem::action("Hide Others", MacHideOthers),
            MenuItem::action("Show All", MacShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Kerminal", MacApplicationQuit),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", gpui_kit::component::input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", gpui_kit::component::input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", gpui_kit::component::input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", gpui_kit::component::input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", gpui_kit::component::input::Paste, OsAction::Paste),
            MenuItem::os_action(
                "Select All",
                gpui_kit::component::input::SelectAll,
                OsAction::SelectAll,
            ),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", MacMinimizeWindow),
            MenuItem::action("Zoom", MacZoomWindow),
        ]),
    ]
}

/// 登记当前工作台目标并启动一次持久激活分派；失败窗口清空目标后，重试不会丢失 receiver。
///
/// @author kongweiguang
fn register_workbench_activation_target(
    shared: &UiShared,
    root: &gpui_kit::Entity<RootView>,
    window: gpui_kit::AnyWindowHandle,
    cx: &mut App,
) {
    let (pending, sender) = {
        let mut state = shared.launch_state.borrow_mut();
        state.activation_target = Some((root.clone(), window));
        (
            std::mem::take(&mut state.pending_activations),
            state.activation_sender.clone(),
        )
    };
    for request in pending {
        if let Err(error) = sender.try_submit(request) {
            tracing::warn!(
                event = "ACTIVATION_REPLAY_REJECTED",
                code = error.public_code().as_str()
            );
        }
    }
    install_activation_listener(shared.launch_state.clone(), cx);
}

/// 首次启动、二次启动和系统 URL 共用同一个 Root 分派任务；没有活动工作台时请求有界暂存。
///
/// @author kongweiguang
fn install_activation_listener(launch_state: SharedLaunchState, cx: &mut App) {
    let receiver = {
        let mut state = launch_state.borrow_mut();
        if state.activation_listener_started {
            return;
        }
        state.activation_listener_started = true;
        state.activation_receiver.take()
    };
    let Some(mut receiver) = receiver else {
        launch_state.borrow_mut().activation_listener_started = false;
        tracing::warn!(event = "ACTIVATION_LISTENER_RECEIVER_UNAVAILABLE");
        return;
    };
    cx.spawn(async move |cx| {
        while let Some(request) = receiver.recv().await {
            let target = launch_state.borrow().activation_target.clone();
            let Some((root, window)) = target else {
                let mut state = launch_state.borrow_mut();
                if state.pending_activations.len() < PENDING_ACTIVATION_CAPACITY {
                    state.pending_activations.push(request);
                } else {
                    tracing::warn!(event = "ACTIVATION_PENDING_QUEUE_FULL");
                }
                continue;
            };
            match request {
                ActivationRequest::FocusWindow => {
                    match window.update(cx, |_, window, app| show_and_activate_window(window, app))
                    {
                        Ok(true) => {}
                        Ok(false) | Err(_) => {
                            tracing::warn!(event = "SINGLE_INSTANCE_ACTIVATION_FAILED");
                        }
                    }
                }
                ActivationRequest::External(activation) => {
                    match window.update(cx, |_, window, cx| {
                        if !show_and_activate_window(window, cx) {
                            return (false, false);
                        }
                        let queued = root.update(cx, |root, cx| {
                            root.queue_external_activation(activation, window, cx)
                        });
                        (true, queued)
                    }) {
                        Ok((true, true)) => {}
                        Ok((true, false)) => {
                            tracing::warn!(event = "EXTERNAL_ACTIVATION_REJECTED_BY_ROOT")
                        }
                        Ok((false, _)) => {
                            tracing::warn!(event = "EXTERNAL_ACTIVATION_WINDOW_RESTORE_FAILED");
                        }
                        Err(_) => {
                            tracing::warn!(event = "EXTERNAL_ACTIVATION_ROOT_DISPATCH_FAILED");
                        }
                    }
                }
            }
        }
    })
    .detach();
}

/// 将宿主退出、安装和扩展重启回执投影到同一 Root 生命周期；重启失败仍保留已停止事实。
/// @author kongweiguang
fn apply_host_response(
    root_entity: gpui_kit::Entity<RootView>,
    event: RootViewEvent,
    response: kerminal_application::AppResult<HostResponse>,
    app: &mut App,
) {
    match response {
        Ok(HostResponse::Quit { intent, result }) => match result {
            Ok(()) => {
                tracing::info!(event = "DESKTOP_NATIVE_QUIT_BEGIN");
                app.quit();
                tracing::info!(event = "DESKTOP_NATIVE_QUIT_REQUEST_QUEUED");
            }
            Err(message) => {
                root_entity.update(app, |root, cx| {
                    root.report_quit_failure(intent, message, cx);
                });
            }
        },
        Ok(HostResponse::UpdateQuiesceFailed {
            update_id,
            version,
            message,
        }) => {
            root_entity.update(app, |root, cx| {
                root.report_update_quiesce_failure(update_id, &version, message, cx);
            });
        }
        Ok(HostResponse::UpdateCompleted {
            update_id,
            version,
            result,
            action,
        }) => {
            let should_quit = matches!(&action, UpdateHostAction::Quit);
            root_entity.update(app, |root, cx| {
                match action {
                    #[cfg(target_os = "windows")]
                    UpdateHostAction::ListenerRecovery(PrimaryListenerRecovery::Restored) => {
                        root.complete_update_install(update_id, result, cx);
                    }
                    #[cfg(target_os = "windows")]
                    UpdateHostAction::ListenerRecovery(PrimaryListenerRecovery::Occupied) => {
                        root.report_update_listener_recovery_failure(
                            update_id,
                            &version,
                            result,
                            "更新后，Kerminal 单实例身份已由另一个进程占用。请关闭当前窗口并手动重新启动。",
                            cx,
                        );
                    }
                    #[cfg(target_os = "windows")]
                    UpdateHostAction::ListenerRecovery(PrimaryListenerRecovery::Failed(error)) => {
                        let safe_message = format!(
                            "更新后无法恢复 Kerminal 单实例监听器：{}。请关闭当前窗口并手动重新启动。",
                            error.public_message()
                        );
                        root.report_update_listener_recovery_failure(
                            update_id,
                            &version,
                            result,
                            safe_message,
                            cx,
                        );
                    }
                    #[cfg(not(target_os = "windows"))]
                    UpdateHostAction::RestartFailed(message) => {
                        root.complete_update_install(update_id, result, cx);
                        root.report_update_restart_failure(update_id, &version, message, cx);
                    }
                    UpdateHostAction::KeepOpen | UpdateHostAction::Quit => {
                        root.complete_update_install(update_id, result, cx);
                    }
                }
            });
            if should_quit {
                app.quit();
            }
        }
        Ok(HostResponse::Finalized(_)) => {
            let _ = event;
        }
        Err(error) => {
            let message = error.public_message().to_owned();
            root_entity.update(app, |root, cx| match event {
                RootViewEvent::QuitReady { intent, .. } => {
                    root.report_quit_failure(intent, message, cx)
                }
                RootViewEvent::InstallReady {
                    update_id, version, ..
                }
                | RootViewEvent::RetryInstallReady {
                    update_id, version, ..
                } => root.report_update_quiesce_failure(update_id, &version, message, cx),
                _ => tracing::error!(event = "UNEXPECTED_HOST_RESPONSE_EVENT"),
            });
        }
    }
}

/// 注册 macOS URL 打开回调；只把原生 URL 封装为参数，业务解析仍由 Root 的同一 service 执行。
#[cfg(target_os = "macos")]
fn install_open_url_listener(
    application: &gpui::Application,
    sender: ActivationQueueSender,
    runtime: tokio::runtime::Handle,
) {
    let executable = match std::env::current_exe() {
        Ok(path) => path.into_os_string(),
        Err(_) => {
            tracing::warn!(event = "MACOS_URL_LAUNCH_TARGET_UNAVAILABLE");
            return;
        }
    };
    application.on_open_urls(move |urls| {
        for url in urls {
            let activation =
                activation_from_os([executable.clone(), std::ffi::OsString::from(url)], None);
            match activation {
                Ok(Some(activation)) => {
                    let sender = sender.clone();
                    runtime.spawn(async move {
                        if let Err(error) =
                            sender.submit(ActivationRequest::External(activation)).await
                        {
                            if let Some(raw_os_error) = source_raw_os_error(&error) {
                                tracing::warn!(
                                    event = "MACOS_URL_ACTIVATION_QUEUE_REJECTED",
                                    code = error.public_code().as_str(),
                                    raw_os_error,
                                );
                            } else {
                                tracing::warn!(
                                    event = "MACOS_URL_ACTIVATION_QUEUE_REJECTED",
                                    code = error.public_code().as_str(),
                                );
                            }
                        }
                    });
                }
                Ok(None) => {}
                Err(_) => tracing::warn!(event = "MACOS_URL_ACTIVATION_INVALID"),
            }
        }
    });
}

/// 保存主窗口创建失败原因，退出清理后由进程入口给出可读诊断。
fn record_startup_error(error: &StartupError, message: String) {
    if let Ok(mut error) = error.lock() {
        *error = Some(message);
    }
}

/// 取出 UI 初始化失败消息；毒化时返回固定错误而不让启动问题静默消失。
fn take_startup_error(error: &StartupError) -> Option<String> {
    match error.lock() {
        Ok(mut error) => error.take(),
        Err(_) => Some("桌面启动诊断状态不可用".to_owned()),
    }
}

#[cfg(test)]
#[path = "../tests/support/instance_identity_unit.rs"]
mod tests;

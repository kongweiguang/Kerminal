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
#[cfg(feature = "right-rail-acceptance")]
mod right_rail_acceptance;
mod runtime;
#[cfg(feature = "right-rail-acceptance")]
mod settings_acceptance;
mod update_configuration;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    future::Future,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui_kit::AppContext as _;
use gpui_kit::component::TitleBar;
#[cfg(target_os = "linux")]
use gpui_pre::WindowDecorations;
use gpui_pre::{
    App, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size,
};
use kerminal_application::{
    AppError, AppResult,
    platform::ExternalActivation,
    platform::window_state::{
        WindowStateLoad, WindowStateRepository, WindowStateUnavailableReason,
    },
};
use kerminal_infrastructure::platform::window_state::WindowStateStore;
use kerminal_ui::{
    AppServices, DetachedTabTransfer, QuitIntent, RootView, RootViewEvent, WindowCoordinator,
    WindowRole,
    window_state::{WindowStateBinding, restored_window_bounds},
};
use sha2::{Digest, Sha256};
use single_application::{PrimaryInstance, SecondaryInstance, SingleApplication};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant as TokioInstant,
};

use crate::composition::DesktopComposition;
use crate::config_root::normalize_path;
#[cfg(target_os = "macos")]
use crate::external_activation::ActivationQueueSender;
use crate::external_activation::{
    ActivationRequest, activation_from_os, activation_queue, encode_message,
};
#[cfg(target_os = "windows")]
use crate::host_coordinator::PrimaryListenerRecovery;
use crate::host_coordinator::{
    HostCommand, HostCoordinator, HostCoordinatorSender, HostResponse, PrimaryListener,
    UpdateHostAction,
};
use crate::runtime::ApplicationRuntime;
#[cfg(target_os = "macos")]
use gpui_kit::{
    KeyBinding, KeyBindingContextPredicate, Menu, MenuItem, NoAction, OsAction, SystemMenuType,
};

const APPLICATION_ID: &str = "io.github.kongweiguang.kerminal";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(12);
const WINDOW_STATE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const SINGLE_INSTANCE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

type StartupError = Arc<Mutex<Option<String>>>;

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
fn kerminal_title_bar_options(title: impl Into<gpui_pre::SharedString>) -> TitlebarOptions {
    TitlebarOptions {
        title: Some(title.into()),
        #[cfg(target_os = "macos")]
        traffic_light_position: Some(gpui_pre::point(px(12.0), px(12.0))),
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
    let instance_id = single_instance_id(config_root.as_path())?;
    let activation = current_process_external_activation()?;
    match acquire_single_instance(runtime, &instance_id)? {
        SingleApplication::SecondaryInstance(secondary) => {
            activate_existing_instance(runtime, secondary, activation)?;
            Ok(())
        }
        SingleApplication::PrimaryInstance(primary) => {
            // 迁移只读快照先冻结主机 codec；不能在迁移前 StartupPlugins::load 或写冻结标记。
            let migration_catalogs = plugin_catalogs::migration_catalogs(config_root.as_path())?;
            let legacy_window_state = bootstrap::legacy_window_state_path(false);
            let migration = bootstrap::migration_service(
                config_root.as_path(),
                legacy_window_state.as_deref(),
                migration_catalogs.1.clone(),
            );
            let allow_beta_contract = !config_root::ConfigRoot::uses_formal_default()
                && !config_root::ConfigRoot::points_to_formal_default(config_root.as_path());
            bootstrap::run_after_migration(&migration, allow_beta_contract, |_| {
                // 先建立已验证的数据格式，避免新建日志目录让干净根变成未知非空根。
                *log_guard = Some(logging::initialize(config_root.as_path()).map_err(|error| {
                    io::Error::other(format!("Kerminal 无法初始化诊断日志：{error}"))
                })?);
                let (options, _) = plugins::arguments::PluginStartupOptions::current()?;
                // 组合根先建立唯一存储协调器并传给插件启动与配置装配，避免同进程
                // 两个协调器各自抢根锁；跨协调器等待有上限，后台写入可能因此失败。
                let storage =
                    kerminal_infrastructure::storage::StorageCoordinator::new(config_root.as_path());
                let startup_plugins = Arc::new(plugins::startup::StartupPlugins::load_with_storage(
                    storage.clone(),
                    options,
                )?);
                #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
                let catalogs = if host_list_acceptance {
                    plugin_performance_acceptance::acceptance_catalogs(&startup_plugins, "zh-CN")?
                } else {
                    startup_plugins.catalogs("zh-CN")?
                };
                #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
                let catalogs = startup_plugins.catalogs("zh-CN")?;
                run_primary_instance(runtime, instance_id, primary, activation, catalogs, startup_plugins, storage,
                    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
                    host_list_acceptance)
            })
            // 当前格式也会进入完整性检查，不能从预检报错推断存在历史版本迁移。
            .map_err(|error| io::Error::other(format!(
                "Kerminal 无法确认用户数据可安全打开：{}。请运行安装包内 migration 脚本做只读预检并保留恢复材料。",
                error.public_message()
            )))?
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
    catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(async { SingleApplication::<String>::new(instance_id) })
    }))
    .map_err(|_| io::Error::other("无法取得 Kerminal 单实例监听器"))
}

/// Windows 隔离根先建立真实目录再规范化，避免大小写或 extended-path 别名争用不同实例。
/// 首次启动也必须得到可解析的目录；准备或解析失败直接拒绝启动，不能退回有歧义的字符串身份。
/// debug/release 都按数据根区分实例，避免 GPUI 测试版复用旧版正式身份而无法同时运行。
///
/// @author kongweiguang
fn single_instance_id(config_root: &Path) -> Result<String, io::Error> {
    let absolute_root = if config_root.is_absolute() {
        config_root.to_path_buf()
    } else {
        std::env::current_dir()?.join(config_root)
    };
    #[cfg(windows)]
    let absolute_root = {
        std::fs::create_dir_all(&absolute_root).map_err(|error| {
            io::Error::new(error.kind(), format!("无法为单实例准备配置目录：{error}"))
        })?;
        std::fs::canonicalize(&absolute_root).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("无法确认单实例配置目录的真实路径：{error}"),
            )
        })?
    };
    #[cfg(unix)]
    let absolute_root = {
        let current_dir = std::env::current_dir().ok();
        config_root::resolved_path_identity(&absolute_root, current_dir.as_deref())
            .unwrap_or(absolute_root)
    };
    let normalized_root = normalize_path(&absolute_root);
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

/// 主实例沿用迁移目录并只绑定当前窗口文件；运行中恢复故障保持可见。
///
/// @author kongweiguang
fn run_primary_instance(
    runtime: &ApplicationRuntime,
    instance_id: String,
    primary: PrimaryInstance<String>,
    initial_activation: Option<ExternalActivation>,
    catalogs: plugin_catalogs::PluginCatalogs,
    startup_plugins: Arc<plugins::startup::StartupPlugins>,
    storage: kerminal_infrastructure::storage::StorageCoordinator,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_acceptance: bool,
) -> Result<(), Box<dyn Error>> {
    let mut composition =
        runtime.block_on(DesktopComposition::build_with_plugin_catalogs_and_storage(
            runtime.handle(),
            None,
            catalogs.0,
            catalogs.1,
            storage,
        ))?;
    if let Err(error) =
        runtime.block_on(composition.install_external_plugins(startup_plugins.clone()))
    {
        let cleanup =
            runtime.block_on(composition.shutdown_until(TokioInstant::now() + SHUTDOWN_TIMEOUT));
        if let Err(cleanup) = cleanup {
            tracing::error!(
                event = "PLUGIN_STARTUP_CLEANUP_FAILED",
                code = cleanup.public_code().as_str()
            );
        }
        return Err(error.into());
    }
    let mcp_startup = composition.restore_mcp_runtime();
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
    let window_state_repository: Arc<dyn WindowStateRepository> =
        Arc::new(WindowStateStore::new(composition.storage_coordinator()));
    let window_state_load = match runtime.block_on(window_state_repository.load()) {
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
    let services = composition.app_services();
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    let (services, host_list_telemetry) =
        match plugin_performance_acceptance::prepare_services(services, host_list_acceptance) {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Err(cleanup) = runtime
                    .block_on(composition.shutdown_until(TokioInstant::now() + SHUTDOWN_TIMEOUT))
                {
                    tracing::error!(
                        event = "PLUGIN_ACCEPTANCE_CLEANUP_FAILED",
                        code = cleanup.public_code().as_str()
                    );
                }
                return Err(error.into());
            }
        };
    let update_service = composition.update_service().cloned();
    let composition = Arc::new(tokio::sync::Mutex::new(composition));
    let (activation_sender, activation_receiver) = activation_queue();
    if let Some(activation) = initial_activation {
        activation_sender.try_submit(ActivationRequest::External(activation))?;
    }
    let listener = PrimaryListener::new(
        instance_id,
        activation_sender.clone(),
        runtime.handle().clone(),
        primary,
    );
    let mut host = HostCoordinator::start(
        runtime.handle(),
        composition,
        update_service,
        listener,
        startup_plugins.restart_options(),
    );
    let startup_error = Arc::new(Mutex::new(None));
    let ui_result = catch_unwind(AssertUnwindSafe(|| {
        run_native_ui(
            services,
            mcp_startup,
            #[cfg(target_os = "macos")]
            activation_sender,
            activation_receiver,
            host.sender(),
            runtime.handle(),
            window_state_repository,
            window_state_load,
            startup_error.clone(),
            startup_plugins,
            #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
            host_list_telemetry,
        );
    }));
    tracing::info!(event = "DESKTOP_NATIVE_UI_RETURNED");
    let shutdown_deadline = TokioInstant::now() + SHUTDOWN_TIMEOUT;
    tracing::info!(event = "DESKTOP_HOST_FINALIZE_BEGIN");
    runtime.block_on(host.finalize(shutdown_deadline))?;
    tracing::info!(event = "DESKTOP_HOST_FINALIZE_COMPLETE");
    if ui_result.is_err() {
        return Err(io::Error::other("GPUI 桌面事件循环意外终止").into());
    }
    if let Some(error) = take_startup_error(&startup_error) {
        return Err(io::Error::other(error).into());
    }
    Ok(())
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

/// 副窗口不安装 window_state 绑定，尺寸由平台决定且不会覆盖主窗口位置。
///
/// @author kongweiguang
fn secondary_window_options(app: &mut App) -> WindowOptions {
    WindowOptions {
        window_background: WindowBackgroundAppearance::Transparent,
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
    let options = secondary_window_options(app);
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
    let factory_windows = windows.clone();
    let factory_services = services.clone();
    let result = gpui_kit::open_window(options, app, move |window, app| {
        window.set_background_appearance(WindowBackgroundAppearance::Transparent);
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
    windows
        .borrow_mut()
        .secondary
        .insert(window_id, (root.downgrade(), handle));
    if let Some(transfer) = transfer {
        let accepted = update_window_root(&root, handle, app, |root, window, cx| {
            root.accept_window_transfer(&transfer, window, cx)
        });
        if accepted {
            let finalized = update_window_root(&source, source_handle, app, |root, window, cx| {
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
            let restored = update_window_root(&source, source_handle, app, |root, window, cx| {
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

/// macOS Dock reopen 复用已创建的窗口；GPUI 初始窗口在启动回调中同步创建，重开回调只恢复已持有句柄。
/// Linux 在首窗前注册匹配平台 Han fallback 的简中字体，再注册 Kit 图标，避免首帧缺字或缺图。
/// 宿主回执消费先于 app.update 单独记录，区分前台 future 未恢复与原生退出尚未入队。
/// 验收构建在此登记真实窗口线程的 profiler 句柄，后台退出采样不会猜测 Tokio worker 身份。
/// 验收窗口可使用独立标题，避免并行工作区把同名窗口误认成自己的目标。
/// 验收配置错误仅输出固定原因码，预热时长错误也不能回显原始环境值。
/// macOS 额外持有 activation 发送端，平台条件参数导致计数超过默认上限；组合根仍保留显式注入。
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
fn run_native_ui(
    services: AppServices,
    mcp_startup: impl Future<Output = AppResult<kerminal_application::mcp_runtime::McpRuntimeSnapshot>>
    + 'static,
    #[cfg(target_os = "macos")] activation_sender: ActivationQueueSender,
    activation_receiver: mpsc::Receiver<ActivationRequest>,
    host_sender: HostCoordinatorSender,
    runtime_handle: tokio::runtime::Handle,
    window_state_repository: Arc<dyn WindowStateRepository>,
    window_state_load: WindowStateLoad,
    startup_error: StartupError,
    startup_plugins: Arc<plugins::startup::StartupPlugins>,
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    host_list_telemetry: Option<Arc<Mutex<serde_json::Value>>>,
) {
    #[cfg(all(target_os = "windows", feature = "acceptance-metrics"))]
    set_diagnostic_process_identity();
    #[cfg(feature = "acceptance-metrics")]
    host_coordinator::quit_diagnostics::register_main_thread();
    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    #[cfg(target_os = "macos")]
    let reopen_window_handle = Arc::new(Mutex::new(None::<gpui_kit::AnyWindowHandle>));
    #[cfg(target_os = "macos")]
    let macos_quit_root: Rc<RefCell<Option<gpui_kit::WeakEntity<RootView>>>> =
        Rc::new(RefCell::new(None));
    #[cfg(target_os = "macos")]
    {
        let quit_root = macos_quit_root.clone();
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

        let reopen_window_handle = reopen_window_handle.clone();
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
    }
    #[cfg(target_os = "macos")]
    install_open_url_listener(&application, activation_sender, runtime_handle.clone());
    application.run(move |cx| {
        #[cfg(target_os = "linux")]
        if let Err(error) = fonts::register_noto_sans_cjk_sc(cx.text_system()) {
            record_startup_error(
                &startup_error,
                format!("无法注册 Linux 简体中文字体：{error}"),
            );
            cx.quit();
            return;
        }
        kerminal_ui::init(cx);

        #[cfg(feature = "acceptance-metrics")]
        let window_title = acceptance_metrics::diagnostic_window_title()
            .unwrap_or_else(|| "Kerminal".to_owned());
        #[cfg(not(feature = "acceptance-metrics"))]
        let window_title = "Kerminal";
        let desktop_windows = Rc::new(RefCell::new(DesktopWindows {
            coordinator: Rc::new(RefCell::new(WindowCoordinator::default())),
            primary: None,
            secondary: BTreeMap::new(),
            pending_quit: None,
        }));
        let window_options = WindowOptions {
            window_background: WindowBackgroundAppearance::Transparent,
            window_bounds: restored_window_bounds(&window_state_load, cx)
                .or_else(|| first_run_window_bounds(cx)),
            titlebar: Some(kerminal_title_bar_options(window_title)),
            #[cfg(target_os = "linux")]
            window_decorations: Some(WindowDecorations::Client),
            ..TitleBar::window_options()
        };
        if let Err(error) = gpui_kit::open_window(window_options, cx, |window, cx| {
            window.set_background_appearance(WindowBackgroundAppearance::Transparent);
            let root = cx.new(|cx| RootView::new(services.clone(), window, cx));
            root.update(cx, |root, _| root.set_window_coordinator(desktop_windows.borrow().coordinator.clone()));
            desktop_windows.borrow_mut().primary = Some((root.downgrade(), window.window_handle()));
            // 性能驱动只在显式报告环境变量下运行，复用正式实例与共享执行器。
            #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
            if let Err(error) = plugin_performance_acceptance::install(
                services.clone(), root.clone(), host_list_telemetry.clone(), window, cx,
            ) {
                record_startup_error(&startup_error, error.public_message().to_owned());
                cx.quit();
                return root;
            }
            // 重启验收复用普通主入口和 HostCoordinator，显式隔离环境变量之外不建立任务。
            #[cfg(all(windows, feature = "right-rail-acceptance"))]
            if let Err(error) = plugin_restart_acceptance::install(
                services.clone(), root.clone(), window, cx, startup_plugins.clone(),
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
                }).detach();
            });
            // 只有真实窗口完成首轮绘制后才提交健康标记；磁盘提交交给共享后台执行器。
            let boot = startup_plugins.clone();
            let executor = services.executor.clone();
            window.on_next_frame(move |_, app| {
                app.spawn(async move |_| {
                    let result = executor.run(move |_| async move {
                        tokio::task::spawn_blocking(move || {
                            boot.store.mark_boot_phase(&boot.snapshot.boot_id, kerminal_domain::plugins::PluginBootPhase::FirstFrame)
                                .map_err(|source| AppError::infrastructure_with_source("插件首帧标记失败", source))
                        }).await.map_err(|source| AppError::infrastructure_with_source("插件首帧标记任务失败", source))??;
                        Ok(())
                    }).await;
                    if let Err(error) = result {
                        tracing::error!(event = "PLUGIN_FIRST_FRAME_COMMIT_FAILED", code = error.public_code().as_str());
                    }
                }).detach();
            });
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
            install_activation_listener(
                activation_receiver,
                root.clone(),
                window.window_handle(),
                cx,
            );
            let completion_signal = host_sender.clone();
            let routing_windows = desktop_windows.clone();
            let routing_services = services.clone();
            let primary_handle = window.window_handle();
            let completion_subscription = cx.subscribe(&root, move |root_entity, event, app| {
                let event = event.clone();
                match &event {
                    RootViewEvent::OpenNewWindow => {
                        open_secondary_window(routing_windows.clone(), routing_services.clone(), root_entity.clone(), primary_handle, None, app);
                        return;
                    }
                    RootViewEvent::DetachTabToNewWindow(transfer) => {
                        open_secondary_window(routing_windows.clone(), routing_services.clone(), root_entity.clone(), primary_handle, Some(transfer.clone()), app);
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
                    RootViewEvent::QuitReady { .. } | RootViewEvent::InstallReady { .. } | RootViewEvent::RetryInstallReady { .. } => {}
                    _ => {
                        tracing::warn!(event = "PRIMARY_UNEXPECTED_WINDOW_EVENT");
                        return;
                    }
                }
                let Some((command, deadline)) = try_host_command_from_root_event(&event) else { return; };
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
                                "关闭前窗口状态保存任务意外终止；将保留原状态并继续关闭。"
                                    .to_owned(),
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
        }) {
            record_startup_error(&startup_error, format!("无法打开 Kerminal 主窗口：{error}"));
            cx.quit();
        }
    });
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

/// 首次启动、二次启动和系统 URL 共用 Root 用例；显式检查拒收，避免把排队失败当成受理。
fn install_activation_listener(
    mut receiver: mpsc::Receiver<ActivationRequest>,
    root: gpui_kit::Entity<RootView>,
    window: gpui_kit::AnyWindowHandle,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        while let Some(request) = receiver.recv().await {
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
    application: &gpui_pre::Application,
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

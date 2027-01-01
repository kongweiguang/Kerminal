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
#[path = "../tests/acceptance/acceptance_metrics.rs"]
mod acceptance_metrics;
mod bootstrap;
mod composition;
mod config_root;
mod configuration_validation;
mod desktop_acceptance;
mod desktop_cleanup;
mod desktop_recovery;
mod desktop_windows;
mod desktop_workbench;
mod external_activation;
#[cfg(target_os = "macos")]
mod macos_menus;
use desktop_cleanup::*;
use desktop_recovery::*;
use desktop_windows::*;
use desktop_workbench::*;
#[cfg(target_os = "macos")]
use macos_menus::*;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/external_plugin_acceptance.rs"]
mod external_plugin_acceptance;
#[cfg(target_os = "linux")]
mod fonts;
mod host_coordinator;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/host_editor_acceptance.rs"]
mod host_editor_acceptance;
mod logging;
#[cfg(feature = "acceptance-metrics")]
#[path = "../tests/acceptance/native_list_probe.rs"]
mod native_list_probe;
mod platform_lifecycle;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/plugin_acceptance.rs"]
mod plugin_acceptance;
mod plugin_catalogs;
#[cfg(all(feature = "acceptance", feature = "right-rail-acceptance"))]
#[path = "../tests/acceptance/plugin_extensions_acceptance.rs"]
mod plugin_extensions_acceptance;
#[cfg(all(windows, feature = "right-rail-acceptance"))]
#[path = "../tests/acceptance/plugin_host_form_acceptance.rs"]
mod plugin_host_form_acceptance;
#[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
#[path = "../tests/acceptance/plugin_list_performance_acceptance.rs"]
mod plugin_list_performance_acceptance;
#[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
#[path = "../tests/acceptance/plugin_performance_acceptance.rs"]
mod plugin_performance_acceptance;
#[cfg(all(windows, feature = "right-rail-acceptance"))]
#[path = "../tests/acceptance/plugin_restart_acceptance.rs"]
mod plugin_restart_acceptance;
mod plugins;
mod profile_import;
mod recovery_directory;
mod recovery_support;
mod recovery_text;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/right_rail_acceptance.rs"]
mod right_rail_acceptance;
mod runtime;
mod session_log_runtime;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../tests/acceptance/settings_acceptance.rs"]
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
    if let Some(exit_code) = desktop_acceptance::try_run_acceptance_from_args() {
        std::process::exit(exit_code);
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
        // SAFETY: `MessageBoxW` 仅在调用期间读取这两个 NUL 结尾的 UTF-16 缓冲区，不保留指针。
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
    // 窗口状态读取与服务组合/插件安装互不依赖，提前并发执行以缩短首帧前关键路径。
    let window_state_repository: Arc<dyn WindowStateRepository> =
        Arc::new(WindowStateStore::new(storage.clone()));
    let composition_future = async {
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
        Ok::<_, AppError>(composition)
    };
    let (composition_result, window_state_result) =
        tokio::join!(composition_future, window_state_repository.load());
    let composition = composition_result?;
    // 内置模式不创建空外部 Runtime；外部装配失败或设置读取失败也不得提交首帧健康标记。
    let builtin_plugins_only = builtin_plugins_only || !composition.has_external_plugins();
    let window_state_load = match window_state_result {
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

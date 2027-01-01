//! GPUI desktop composition root.
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

// Action derive expands fixed gpui:: paths; macOS menus and native probes share the same Kit facade.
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

/// Single instance, activation queue, and host owner are shared between recovery and workbench; PrimaryInstance is handed over only when truly entering the workbench.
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

/// Background result of completed migration, plugin freezing, and service assembly; AppServices is still projected on the GPUI thread to avoid cross-thread view adapters.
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

/// One-time workbench launch input needed by the GPUI thread; the host coordinator is stored separately by DesktopLaunchState until final cleanup.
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

/// A workbench whose window is created but not yet committed; after the log init attempt ends, close the recovery window and switch instance identity; failure does not block.
struct PendingWorkbenchOpen {
    _window: gpui_kit::AnyWindowHandle,
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    instance_id: String,
    switch_instance: bool,
    logging_task: tokio::task::JoinHandle<()>,
}

/// Initial startup has only two visible outcomes: an assembled workbench, or a recovery session with no runtime services assembled.
struct RecoveryStartup {
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
}

enum CoordinatedStartup {
    Ready(Box<PreparedComposition>),
    Recovery(Box<RecoveryStartup>),
}

/// Assembly failure also keeps the root and precheck from that time for in-place retry, and must not fall back to a Win32 MessageBox.
struct StartupPreparationError {
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    error: AppError,
}

/// Unified failure receipt for background recovery actions; JoinError and cancellation also become visible typed errors.
struct RecoveryFailure {
    context: StartupContext,
    presentation: StartupRecoveryPresentation,
    error: AppError,
    pending_primary_cleanup: Option<PrimaryInstance<String>>,
}

/// Host capabilities shared on the GPUI thread; background closures clone only the Send runtime, log, and single-instance fields.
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

/// Context and action generation of the current recovery window; late background receipts cannot overwrite a newer root or action.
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

/// Windows suppresses system-level missing-DLL and crash modal dialogs so third-party plugins missing runtimes do not block subprocess exit and host handshake.
///
/// @author kongweiguang
#[cfg(windows)]
fn configure_windows_process_error_mode() {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    };
    // SAFETY: `SetErrorMode` is a process-level pure flag setting, called early in startup without thread contention, preserving existing flags.
    unsafe {
        let current = SetErrorMode(0);
        SetErrorMode(current | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
}

/// Explicitly reject acceptance arguments when the compile capability is missing instead of accidentally falling into a user desktop launch; regular startup stays behind the migration gate.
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

/// The shared runtime is only used to obtain single-instance identity; migration and plugin state writes are left to the confirmed primary instance.
/// This prevents a second launch from applying pending-restart changes while a window is running; business services remain behind the migration gate.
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

/// Show native error prompts before GUI initialization; Windows uses system APIs, other platforms best-effort use a mature dialog backend.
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
        // SAFETY: `MessageBoxW` only reads these two NUL-terminated UTF-16 buffers during the call and retains no pointers.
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

/// Extract only the system numeric code from standard IO errors, avoiding arbitrary error text in long-lived diagnostic logs.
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

/// The primary instance owns the startup transaction, first preparing the frozen catalog and migration, then assembling business services; secondary instances only send activation requests.
/// Formal builds run the same gate even with an isolated root so install acceptance covers real migration decisions.
/// @author kongweiguang
fn run_application(
    runtime: &ApplicationRuntime,
    config_root: config_root::ConfigRoot,
    log_guard: &mut Option<logging::DesktopLogGuard>,
) -> Result<(), Box<dyn Error>> {
    #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
    let host_list_acceptance =
        plugin_performance_acceptance::enabled_in_isolated_root(config_root.as_path())?;
    // Explicitly reject performance report env vars when any acceptance feature is missing, so regular builds do not silently run samples without the shared list.
    #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
    if std::env::var_os("KERMINAL_PLUGIN_PERFORMANCE_REPORT").is_some() {
        return Err(io::Error::other(
            "插件性能验收需要同时启用 acceptance-metrics 与 right-rail-acceptance",
        )
        .into());
    }
    // Single-instance identity only performs read-only path resolution; a missing root must be left to the migration barrier and never created here.
    let instance_id = single_instance_id(config_root.as_path())?;
    let activation = current_process_external_activation()?;
    match acquire_single_instance(runtime, &instance_id)? {
        SingleApplication::SecondaryInstance(secondary) => {
            activate_existing_instance(runtime, secondary, activation)?;
            Ok(())
        }
        SingleApplication::PrimaryInstance(primary) => {
            // The root and marker gate precede external plugin enumeration; built-in mode cannot bypass the gate or turn into a fatal system popup.
            let prepared_migration = bootstrap::prepare_migration_service(config_root.as_path())?;
            let initial_inspection = prepared_migration.inspection.clone();
            let initial_inspection_error = prepared_migration.inspection_error.clone();
            let mut context = StartupContext::new(
                config_root,
                prepared_migration.service,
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
            // The log guard must flush after host and runtime cleanup, via run_desktop.
            *log_guard = shared_logging
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            result
        }
    }
}

/// Plugin switches affect only the startup snapshot and must not be mistaken for file-open requests through single-instance forwarding.
/// Remaining native argv and cwd still reuse the existing activation codec, preserving original external launch semantics.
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

/// Register the existing product identity in a Tokio context; panicking errors from dependency crates are contained at the desktop boundary.
fn acquire_single_instance(
    runtime: &ApplicationRuntime,
    instance_id: &str,
) -> Result<SingleApplication<String>, io::Error> {
    acquire_single_instance_on_handle(&runtime.handle(), instance_id)
}

/// Allows the recovery worker to reuse the same single-instance boundary without an ApplicationRuntime reference.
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

/// All platforms only resolve existing prefixes and normalize missing suffixes; single-instance identity must never create the data root for first launch.
/// Windows and Unix share the same policy, leaving files, links, future formats, and non-writable roots to the migration barrier.
/// Both debug and release separate instances by data root so a GPUI test build does not reuse the legacy formal identity and fail to run alongside it.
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

/// Secondary instances send with a bound at the startup boundary; a successful write does not mean processed, and a timeout may have been accepted and cannot auto-retry.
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

/// Run assembly synchronously on the calling thread; the formal entry calls it before GPUI, and the recovery entry only inside spawn_blocking.
/// Any failure returns the current context and latest read-only precheck so the recovery window can retry in place.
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

/// Actual assembly steps run only after migration succeeds; built-in mode does not call begin_startup and does not advance FirstFrame.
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
    // Window state reads and service composition/plugin install are independent and run concurrently to shorten the pre-first-frame critical path.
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
            // External plugins are optional; candidate construction is already reclaimed in the composition root, so core workbench must not close on external failure.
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
    // Built-in mode creates no empty external Runtime; neither external assembly failure nor settings read failure may commit the first-frame health marker.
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

/// Choose built-in mode based on the actual read-only plugin directory check; explicit safe-mode wins, and the recovery summary does not affect this decision.
/// Automatic safe mode is still decided by the `StartupPlugins` startup transaction, avoiding baking crash recovery state into user arguments.
/// The root migration gate has completed before this call, so a plugin check failure itself only conservatively falls back to built-in capabilities without escalating a local directory issue to the recovery window.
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

/// File logging is initialized once per process; on failure fall back to stderr and never escalate a recoverable log issue into a startup block.
/// Return whether a usable tracing subscriber exists, for migration summaries to choose structured logging or direct stderr output.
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
            // Error text may contain full user paths, so log only fixed event codes and never echo the underlying error.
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

/// Reclaim assembled services before the host takes over; no early return may merely drop storage and runtime handles.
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

/// Project the background-prepared composition into GPUI input, and only afterwards hand over PrimaryInstance and start the host.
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

/// The actual projection performs no disk migration or runtime.block_on; acceptance cleanup is also dispatched to the background to avoid UI-thread IO waits.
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
    // A new workbench attempt starts a new cleanup generation; the previous failed attempt's deadline must not affect this normal run's exit.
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

/// The desktop process calls GPUI `application.run` only once; healthy startup and recovery retries share this event loop.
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

/// Register the current workbench target and start one persistent activation dispatch; after a failed window clears the target, retry does not lose the receiver.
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

/// First launch, second launch, and system URLs share one Root dispatch task; requests are bounded-buffered while no workbench is active.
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

/// Project host exit, install, and extension restart receipts into the same Root lifecycle; restart failure still preserves the stopped fact.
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

/// Save the main window creation failure cause so the process entry can show readable diagnostics after exit cleanup.
fn record_startup_error(error: &StartupError, message: String) {
    if let Ok(mut error) = error.lock() {
        *error = Some(message);
    }
}

/// Take the UI initialization failure message; on poison return a fixed error so startup problems do not vanish silently.
fn take_startup_error(error: &StartupError) -> Option<String> {
    match error.lock() {
        Ok(mut error) => error.take(),
        Err(_) => Some("桌面启动诊断状态不可用".to_owned()),
    }
}

#[cfg(test)]
#[path = "../tests/support/instance_identity_unit.rs"]
mod tests;

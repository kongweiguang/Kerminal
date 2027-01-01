//! Kerminal 无窗口本地 stdio MCP 可执行入口。
//!
//! stdout 严格仅承载 MCP JSON-RPC 帧；所有诊断与错误均经脱敏写往 stderr。
//!
//! @author kongweiguang

#[allow(dead_code)] // 无头 MCP 仅使用迁移门禁子集，桌面入口复用同一源码文件。
#[path = "../bootstrap.rs"]
mod bootstrap;
#[allow(dead_code)] // 无头 MCP 仅使用默认根与路径归一化，单实例与备份策略仅桌面使用。
#[path = "../config_root.rs"]
mod config_root;
#[allow(dead_code)] // 共享无头组合模块同时服务组合测试与 MCP 入口。
#[path = "../headless_composition.rs"]
mod headless_composition;
#[allow(dead_code)] // 无头 MCP 仅使用 stderr 脱敏日志，文件日志守卫仅桌面使用。
#[path = "../logging.rs"]
mod logging;
#[allow(dead_code)] // 无头 MCP 使用只读快照目录，离线目录仅桌面与迁移入口使用。
#[path = "../plugin_catalogs.rs"]
mod plugin_catalogs;
#[path = "../runtime.rs"]
mod runtime;
#[allow(dead_code)] // 无头 MCP 仅消费 recorder，repository 由桌面二进制消费。
#[path = "../session_log_runtime.rs"]
mod session_log_runtime;

use std::{
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult, external_contributions::PreparedPlugin, plugins::HOST_API_VERSION,
};
use kerminal_infrastructure::{
    platform::parent_exit::ParentExitWatcher,
    plugins::{boot::ProtocolBootValidator, store::PluginStore},
    storage::StorageCoordinator,
};
use kerminal_plugin_protocol::Platform;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    config_root::ConfigRoot, headless_composition::HeadlessCoreComposition,
    runtime::ApplicationRuntime,
};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Eq, PartialEq)]
enum CliAction {
    Serve { config_root: Option<PathBuf> },
    Help,
    Version,
}

/// 无窗口控制台主入口：只解析极简原生参数，运行 stdio MCP 并在退出前有界回收全部资源。
///
/// @author kongweiguang
fn main() -> ExitCode {
    kerminal_infrastructure::ensure_rustls_ring_provider();
    let action = match parse_arguments(std::env::args_os().skip(1)) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("kerminal-mcp 参数错误：{message}");
            eprintln!("运行 `kerminal-mcp --help` 查看用法。");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::Help => {
            let _ = writeln!(io::stdout().lock(), "{}", help_text());
            ExitCode::SUCCESS
        }
        CliAction::Version => {
            let _ = writeln!(
                io::stdout().lock(),
                "kerminal-mcp {}",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        CliAction::Serve { config_root } => match run_stdio_server(config_root) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("kerminal-mcp 退出失败：{}", error.public_message());
                ExitCode::FAILURE
            }
        },
    }
}

/// 保留原生 OsString 参数以兼容 Windows 中文、空格及非 UTF-8 配置路径，拒绝未知参数防止静默忽略。
///
/// @author kongweiguang
fn parse_arguments(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<CliAction, &'static str> {
    let mut arguments = arguments.into_iter();
    let mut config_root = None;
    while let Some(argument) = arguments.next() {
        if argument == "--help" || argument == "-h" {
            if config_root.is_some() || arguments.next().is_some() {
                return Err("--help 不能与其他参数同时使用");
            }
            return Ok(CliAction::Help);
        }
        if argument == "--version" || argument == "-V" {
            if config_root.is_some() || arguments.next().is_some() {
                return Err("--version 不能与其他参数同时使用");
            }
            return Ok(CliAction::Version);
        }
        if argument == "--config-root" {
            if config_root.is_some() {
                return Err("--config-root 只能指定一次");
            }
            let value = arguments.next().ok_or("--config-root 缺少路径参数")?;
            if value.is_empty()
                || value == "--help"
                || value == "-h"
                || value == "--version"
                || value == "-V"
                || value == "--config-root"
            {
                return Err("--config-root 缺少有效的路径参数");
            }
            config_root = Some(PathBuf::from(value));
            continue;
        }
        return Err("包含不支持的参数");
    }
    Ok(CliAction::Serve { config_root })
}

/// 启动只读迁移门禁、无头核心服务与 stdio 循环，并在退出时按同一截止时间回收全部资源。
///
/// @author kongweiguang
fn run_stdio_server(explicit_root: Option<PathBuf>) -> AppResult<()> {
    if let Err(error) = logging::initialize_stderr() {
        eprintln!("kerminal-mcp 无法初始化日志：{error}");
    }

    let explicit = explicit_root.is_some();
    let raw_root = match explicit_root {
        Some(path) => path,
        None => ConfigRoot::resolve()
            .map(|root| root.as_path().to_path_buf())
            .map_err(|error| AppError::invalid("无法解析 Kerminal 数据目录").with_source(error))?,
    };
    // 统一在入口将相对路径转为规范绝对路径，保证迁移门禁、插件只读快照与组合根共用同一根锁。
    let root = if raw_root.is_absolute() {
        config_root::normalize_path(&raw_root)
    } else {
        let current_dir = std::env::current_dir().map_err(|source| {
            AppError::infrastructure_with_source("无法读取当前工作目录以解析配置根", source)
        })?;
        config_root::normalize_path(&current_dir.join(raw_root))
    };

    // 迁移屏障必须先于任何普通读写服务和运行态资源装配执行。
    let legacy = bootstrap::legacy_window_state_path(explicit);
    let prepared = bootstrap::prepare_migration_service(&root, legacy.as_deref())?;
    let migration_service = prepared.service;
    bootstrap::ensure_headless_ready(&migration_service)?;

    let storage = StorageCoordinator::new(&root);
    let locale = sys_locale::get_locale().unwrap_or_else(|| "en".to_owned());
    let ((plugins, host_types), enabled_plugins) = load_headless_plugins(storage.clone(), &locale)?;

    let runtime = ApplicationRuntime::new().map_err(|source| {
        AppError::infrastructure_with_source("无法创建 Kerminal 应用 runtime", source)
    })?;
    let handle = runtime.handle();
    tracing::info!(event = "HEADLESS_MCP_START");

    let run_result = runtime.block_on(async move {
        let mut composition = HeadlessCoreComposition::build_with_plugins(
            handle,
            plugins,
            host_types,
            enabled_plugins,
            locale,
            storage,
        )
        .await?;
        let shutdown = CancellationToken::new();
        let signal_task = spawn_shutdown_signal_listener(shutdown.clone());
        let parent_watcher = ParentExitWatcher::spawn(shutdown.clone());

        let serve_result =
            kerminal_mcp::serve_stdio(composition.mcp_services(), shutdown.clone()).await;

        shutdown.cancel();
        drop(parent_watcher);
        signal_task.abort();

        tracing::info!(event = "HEADLESS_MCP_SHUTDOWN_BEGIN");
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        let cleanup_result = composition.shutdown_until(deadline).await;
        match (&serve_result, &cleanup_result) {
            (Ok(()), Ok(())) => {
                tracing::info!(event = "HEADLESS_MCP_SHUTDOWN_COMPLETE");
                Ok(())
            }
            (Err(_), Ok(())) => {
                tracing::warn!(event = "HEADLESS_MCP_SHUTDOWN_COMPLETE");
                serve_result
            }
            (Ok(()), Err(error)) => {
                tracing::error!(
                    event = "HEADLESS_MCP_SHUTDOWN_FAILED",
                    code = error.public_code().as_str(),
                );
                cleanup_result
            }
            (Err(_), Err(cleanup_error)) => {
                tracing::error!(
                    event = "HEADLESS_MCP_SHUTDOWN_FAILED",
                    code = cleanup_error.public_code().as_str(),
                );
                serve_result
            }
        }
    });

    runtime.shutdown();
    run_result
}

/// 只读加载当前存储根下的插件注册表、主机配置目录与已启用外部插件清单。
///
/// 外部插件布局、包或声明异常只回退到内置目录，不写启动事务、状态或恢复材料；
/// 根目录门禁已在调用前完成，因此这里不会把未来根或未知根误当成可降级插件问题。
///
/// @author kongweiguang
fn load_headless_plugins(
    storage: StorageCoordinator,
    locale: &str,
) -> AppResult<(
    crate::plugin_catalogs::PluginCatalogs,
    Vec<Arc<PreparedPlugin>>,
)> {
    let inspection = match kerminal_infrastructure::plugins::inspection::inspect(storage.root()) {
        Ok(inspection) => inspection,
        Err(error) => {
            // 根门禁已在调用前完成；插件目录读取失败只关闭外置能力，不能反向放行受保护根。
            tracing::warn!(
                event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
                code = error.public_code().as_str(),
            );
            return builtin_headless_plugins();
        }
    };
    if inspection.requires_builtin_only()
        || !inspection.readiness().is_settled()
        || !inspection.issues().is_empty()
    {
        tracing::warn!(
            event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
            code = "conflict",
        );
        return builtin_headless_plugins();
    }

    let store = match PluginStore::new(storage) {
        Ok(store) => store,
        Err(error) => {
            // 插件存储只是可选外部能力；核心 MCP 稍后仍使用全新内置目录装配。
            let error = AppError::infrastructure_with_source("读取插件存储失败", error);
            tracing::warn!(
                event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
                code = error.public_code().as_str(),
            );
            return builtin_headless_plugins();
        }
    };
    let Some(platform) = Platform::current() else {
        return builtin_headless_plugins();
    };
    let snapshot = match store.read_static_catalog(&ProtocolBootValidator {
        host_api: HOST_API_VERSION.into(),
        platform,
    }) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            tracing::warn!(
                event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
                code = "infrastructure",
            );
            return builtin_headless_plugins();
        }
    };
    if !snapshot.rejected.is_empty() {
        tracing::warn!(
            event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
            code = "configuration_corrupt",
        );
        return builtin_headless_plugins();
    }
    let all_plugins = snapshot
        .plugins
        .iter()
        .map(|plugin| Arc::new(plugin.manifest.clone()))
        .collect::<Vec<_>>();
    let enabled_plugins = snapshot
        .plugins
        .iter()
        .filter(|plugin| plugin.enabled)
        .map(|plugin| Arc::new(plugin.manifest.clone()))
        .collect::<Vec<_>>();
    let catalogs =
        match plugin_catalogs::catalogs_for_plugins(&all_plugins, &enabled_plugins, locale) {
            Ok(catalogs) => catalogs,
            Err(_) => {
                tracing::warn!(
                    event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
                    code = "configuration_corrupt",
                );
                return builtin_headless_plugins();
            }
        };
    Ok((catalogs, enabled_plugins))
}

/// 构造零外部插件的无头目录；该路径不创建插件目录、锁、boot marker 或恢复文件。
///
/// @author kongweiguang
fn builtin_headless_plugins() -> AppResult<(
    crate::plugin_catalogs::PluginCatalogs,
    Vec<Arc<PreparedPlugin>>,
)> {
    Ok((plugin_catalogs::builtin_catalogs()?, Vec::new()))
}

/// 监听中断、终止与控制台/会话关闭信号并转发为统一取消令牌，确保客户端终止进程时能有序释放 PTY 与 SSH 资源。
///
/// Windows 下同时覆盖 `CTRL_C`、`CTRL_BREAK`、`CTRL_CLOSE`、`CTRL_LOGOFF` 与 `CTRL_SHUTDOWN`；
/// Unix 下同时覆盖 `SIGINT`、`SIGTERM` 与 `SIGHUP`。单路信号注册失败时仅忽略该路，不影响其余信号监听。
///
/// @author kongweiguang
fn spawn_shutdown_signal_listener(shutdown: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{Signal, SignalKind, signal};

            async fn wait_optional_signal(stream: &mut Option<Signal>) {
                match stream {
                    Some(stream) => {
                        let _ = stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }

            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sighup = signal(SignalKind::hangup()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = wait_optional_signal(&mut sigterm) => {}
                _ = wait_optional_signal(&mut sighup) => {}
                _ = shutdown.cancelled() => return,
            }
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{
                ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown,
            };

            let mut sig_c = ctrl_c().ok();
            let mut sig_break = ctrl_break().ok();
            let mut sig_close = ctrl_close().ok();
            let mut sig_logoff = ctrl_logoff().ok();
            let mut sig_shutdown = ctrl_shutdown().ok();

            tokio::select! {
                _ = async {
                    match sig_c.as_mut() {
                        Some(stream) => { let _ = stream.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match sig_break.as_mut() {
                        Some(stream) => { let _ = stream.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match sig_close.as_mut() {
                        Some(stream) => { let _ = stream.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match sig_logoff.as_mut() {
                        Some(stream) => { let _ = stream.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match sig_shutdown.as_mut() {
                        Some(stream) => { let _ = stream.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = shutdown.cancelled() => return,
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = shutdown.cancelled() => return,
            }
        }
        shutdown.cancel();
    })
}

/// 输出简明用法说明，仅在显式请求 `--help` 时写入 stdout。
///
/// @author kongweiguang
fn help_text() -> &'static str {
    "kerminal-mcp — Kerminal 本地无窗口 stdio MCP 服务\n\
\n\
用法：\n\
  kerminal-mcp [--config-root <PATH>]\n\
  kerminal-mcp --help | -h\n\
  kerminal-mcp --version | -V\n\
\n\
说明：\n\
  默认通过 stdin/stdout 运行 MCP 协议，无需先启动 Kerminal 桌面窗口。\n\
  配置目录默认遵循 Kerminal 规则（正式版 ~/.kerminal，开发版 ~/.kerminal-gpui），\n\
  可通过 --config-root 或环境变量 KERMINAL_CONFIG_ROOT 覆盖。\n\
  诊断日志仅输出到 stderr（可通过 KERMINAL_MCP_LOG 调整级别）。"
}

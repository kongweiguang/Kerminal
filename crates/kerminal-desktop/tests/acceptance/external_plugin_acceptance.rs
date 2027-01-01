//! Two-process native acceptance for formal external plugins; platform input and screenshots reuse existing isolation tools without registering static test plugins.
//! @author kongweiguang

use crate::{
    bootstrap,
    composition::DesktopComposition,
    plugin_acceptance::{
        capture_frame, checked_isolation, click_selector, draw, edit_input, viewport_evidence,
        wait_selector,
    },
    plugins::{arguments::PluginStartupOptions, startup::StartupPlugins},
    runtime::ApplicationRuntime,
};
use gpui::{Bounds, WindowBounds, px, size};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, AsyncApp, Entity, Keystroke, TitlebarOptions,
    WindowBackgroundAppearance, WindowOptions, component::TitleBar,
};
use kerminal_application::{
    external_contributions::PreparedPlugin,
    preferences::ThemeMode,
    workspace::{WorkspaceSessionLoad, WorkspaceSessionTab},
};
use kerminal_domain::{identity::TabId, plugins::PluginId};
use kerminal_plugin_protocol::{Platform, PluginRuntime};
use kerminal_ui::{AppServices, QuitIntent, RootView, RootViewEvent};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    ffi::OsString,
    fs, io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const CONTENT: &str = "acme.notes/notes-editor";
const DRAFT: &str = "独立插件草稿-A";
const SAVED: &str = "独立插件保存-B";
const TITLE: &str = "Kerminal External Plugin Acceptance";
const TIMEOUT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_millis(120);

#[path = "external_plugin_acceptance/window.rs"]
mod window;
use window::run_window;

#[derive(Clone)]
struct Options {
    output: PathBuf,
    plugin: PathBuf,
    phase: String,
    theme: String,
    width: u32,
    height: u32,
}
struct UiResult {
    report: Value,
    deadline: Instant,
}

/// First acquire the real single-instance identity of an isolated root, then run startup snapshot, frozen catalog, and formal runtime service assembly.
/// The success report commits only after UI exit, runtime service shutdown, and disk read-back complete; directly check the plugin-declared `state_version` and passthrough state snapshot.
/// @author kongweiguang
pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let options = parse_options(std::env::args_os().skip(2))?;
    let prepare = options.phase == "prepare";
    if prepare {
        fs::create_dir(&options.output)?;
        fs::create_dir(options.output.join("config"))?;
    }
    let output = options.output.canonicalize()?;
    let config = output.join("config").canonicalize()?;
    if !config.starts_with(&output) {
        return Err(io::Error::other("验收配置根越界").into());
    }
    let candidate_hash = digest(&fs::read(std::env::current_exe()?)?);
    let runtime = ApplicationRuntime::new()?;
    let primary =
        match crate::acquire_single_instance(&runtime, &crate::single_instance_id(&config)?)? {
            single_application::SingleApplication::PrimaryInstance(primary) => primary,
            single_application::SingleApplication::SecondaryInstance(_) => {
                return Err(io::Error::other("隔离配置根已有运行进程").into());
            }
        };
    let startup = Arc::new(StartupPlugins::load(
        &config,
        PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(options.plugin.canonicalize()?),
        },
    )?);
    let prepared = startup
        .enabled
        .iter()
        .find(|plugin| plugin.id.as_str() == "acme.notes")
        .cloned()
        .ok_or_else(|| io::Error::other("开发目录未提供 acme.notes"))?;
    if startup.enabled.len() != 1 {
        return Err(io::Error::other("验收只允许一个明确开发插件").into());
    }
    let plugin_hash = frozen_digest(&prepared)?;
    if !prepare {
        let receipt: Value =
            serde_json::from_slice(&fs::read(output.join("prepare-report.json"))?)?;
        if receipt["candidateSha256"] != candidate_hash
            || receipt["pluginSha256"] != plugin_hash
            || receipt["processId"] == std::process::id()
            || receipt["shutdownComplete"] != true
            || receipt["theme"] != options.theme
        {
            return Err(io::Error::other("重启验收候选、插件或准备回执不一致").into());
        }
    }
    let catalogs = startup.catalogs("zh-CN")?;
    let migration = bootstrap::migration_service(&config, catalogs.1.clone());
    bootstrap::run_after_migration(&migration, false, |_| ())
        .inspect_err(report_migration_io_error)?;
    let mut composition = runtime.block_on(DesktopComposition::build_with_plugin_catalogs(
        runtime.handle(),
        &config,
        None,
        catalogs.0,
        catalogs.1,
    ))?;
    let install = runtime.block_on(composition.install_external_plugins(startup.clone()));
    if let Err(error) = install {
        let _ = runtime.block_on(composition.shutdown_until(tokio::time::Instant::now() + TIMEOUT));
        drop(primary);
        runtime.shutdown();
        return Err(error.into());
    }
    let services = composition.app_services();
    let ui = catch_unwind(AssertUnwindSafe(|| {
        run_window(services.clone(), startup, &options, &output)
    }))
    .unwrap_or_else(|_| Err(io::Error::other("外部插件验收事件循环异常").into()));
    let disk = runtime.block_on(read_disk(&services, &prepared));
    let shutdown_deadline = ui
        .as_ref()
        .map(|result| result.deadline)
        .unwrap_or_else(|_| Instant::now() + Duration::from_secs(12));
    let shutdown = runtime.block_on(composition.shutdown_until(shutdown_deadline.into()));
    drop(primary);
    runtime.shutdown();
    let mut ui = ui?;
    shutdown?;
    let disk = disk?;
    if disk["state"]["text"] != DRAFT
        || disk["settings"]["showPreview"] != false
        || !disk["tabs"].as_array().is_some_and(|tabs| {
            tabs.iter()
                .any(|tab| tab["stateVersion"] == 1 && tab["state"]["text"] == DRAFT)
        })
    {
        return Err(
            io::Error::other(format!("插件磁盘回读未确认保存、设置和重启状态：{disk}")).into(),
        );
    }
    ui.report["candidateSha256"] = json!(candidate_hash);
    ui.report["pluginSha256"] = json!(plugin_hash);
    ui.report["pluginVersion"] = json!(prepared.version.to_string());
    ui.report["configDirectory"] = json!(config);
    ui.report["disk"] = disk;
    ui.report["shutdownComplete"] = json!(true);
    fs::write(
        output.join(format!("{}-report.json", options.phase)),
        serde_json::to_vec_pretty(&ui.report)?,
    )?;
    Ok(())
}

/// Startup migration precedes log initialization; write only the system category and error code from the error chain to acceptance stderr.
/// Never expand paths or data; bound traversal so abnormal error chains do not stall acceptance; original error and recovery semantics stay unchanged.
fn report_migration_io_error(error: &kerminal_application::AppError) {
    let mut source: Option<&(dyn Error + 'static)> = Some(error);
    for depth in 0..16 {
        let Some(current) = source else { break };
        if let Some(error) = current.downcast_ref::<io::Error>() {
            eprintln!(
                "外部插件验收迁移系统错误：source_depth={depth} kind={:?} raw_os_error={:?}",
                error.kind(),
                error.raw_os_error()
            );
        }
        source = current.source();
    }
}

/// Accept only known, non-duplicate arguments; the output root must be explicitly provided by the caller and never falls back to the user directory.
fn parse_options(arguments: impl IntoIterator<Item = OsString>) -> Result<Options, io::Error> {
    let mut values = std::collections::BTreeMap::new();
    let mut arguments = arguments.into_iter();
    while let Some(key) = arguments.next() {
        let key = key
            .into_string()
            .map_err(|_| io::Error::other("验收选项必须是UTF-8"))?;
        if ![
            "--output-dir",
            "--dev-plugin",
            "--phase",
            "--theme",
            "--window-width",
            "--window-height",
        ]
        .contains(&key.as_str())
        {
            return Err(io::Error::other("未知外部插件验收选项"));
        }
        let value = arguments
            .next()
            .ok_or_else(|| io::Error::other("验收选项缺少值"))?;
        if values.insert(key, value).is_some() {
            return Err(io::Error::other("验收选项不能重复"));
        }
    }
    let output = values
        .remove("--output-dir")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("缺少输出根"))?;
    let plugin = values
        .remove("--dev-plugin")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("缺少开发插件目录"))?;
    let phase = values
        .remove("--phase")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default();
    let theme = values
        .remove("--theme")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| "system".into());
    if !output.is_absolute()
        || !plugin.is_absolute()
        || !["prepare", "verify"].contains(&phase.as_str())
        || !["light", "dark", "system"].contains(&theme.as_str())
    {
        return Err(io::Error::other("验收路径、阶段或主题无效"));
    }
    let width = dimension(values.remove("--window-width"), 1440, 800, 3840)?;
    let height = dimension(values.remove("--window-height"), 900, 600, 2160)?;
    Ok(Options {
        output,
        plugin,
        phase,
        theme,
        width,
        height,
    })
}

/// Sizes use the same logical pixel range as the private desktop launcher, rejecting invalid values instead of silently truncating.
fn dimension(value: Option<OsString>, default: u32, min: u32, max: u32) -> Result<u32, io::Error> {
    let value = match value {
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| io::Error::other("窗口尺寸无效"))?,
        None => default,
    };
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(io::Error::other("窗口尺寸超限"))
    }
}

/// The digest binds real bytes so proof that two processes use the same candidate does not rely on file names or version text.
fn digest(bytes: &[u8]) -> String {
    kerminal_infrastructure::encode_lower_hex(&Sha256::digest(bytes))
}

/// Frozen resources are bound together with the actual executable entry so source changes cannot let restart acceptance cross different plugin candidates.
///
/// @author kongweiguang
fn frozen_digest(prepared: &PreparedPlugin) -> Result<String, Box<dyn Error>> {
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&prepared.package.manifest)?);
    for (path, bytes) in &prepared.resources {
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path.as_bytes());
        digest.update(bytes.as_ref());
    }
    match &prepared.package.manifest.runtime {
        PluginRuntime::Sidecar { main, .. } | PluginRuntime::Oneshot { main, .. } => {
            let platform = Platform::current()
                .ok_or_else(|| io::Error::other("当前平台无法核对插件可执行入口"))?;
            let main = main
                .get(&platform)
                .ok_or_else(|| io::Error::other("验收插件未声明当前平台可执行入口"))?;
            digest.update(fs::read(prepared.directory.join(main))?);
        }
        // Processless plugins have no executable entry; the digest binds only frozen manifests and resources and cannot fake process bytes.
        PluginRuntime::None { .. } => {}
    }
    Ok(kerminal_infrastructure::encode_lower_hex(
        &digest.finalize(),
    ))
}

/// Read the real application port and share the validated schema with the production settings page; the schema is not part of the web resource table.
/// Do not construct persisted results from plugin UI or acceptance expectations; original save, settings, and draft assertions keep independent read-back.
async fn read_disk(
    services: &AppServices,
    prepared: &PreparedPlugin,
) -> Result<Value, Box<dyn Error>> {
    let service = services
        .external_plugin_settings
        .as_ref()
        .ok_or_else(|| io::Error::other("插件设置服务未装配"))?;
    let state = service
        .state_get(&prepared.id, CancellationToken::new())
        .await?;
    let contribution = prepared
        .package
        .manifest
        .contributes
        .settings
        .as_ref()
        .ok_or_else(|| io::Error::other("笔记设置贡献缺失"))?;
    let schema = prepared
        .package
        .configuration_schemas
        .get(&contribution.schema)
        .cloned()
        .ok_or_else(|| io::Error::other("已校验设置schema缺失"))?;
    let settings = service
        .load(&prepared.id, &schema, CancellationToken::new())
        .await?;
    let workspace = services
        .workspace_sessions
        .as_ref()
        .ok_or_else(|| io::Error::other("工作区服务未装配"))?
        .load(CancellationToken::new())
        .await?;
    let WorkspaceSessionLoad::Loaded { document, .. } = workspace else {
        return Err(io::Error::other("工作区未持久化").into());
    };
    let tabs = document
        .workspace_snapshot()
        .map_err(|reason| io::Error::other(format!("工作区快照无效：{reason:?}")))?
        .terminal_tabs
        .into_iter()
        .filter_map(|tab| match tab {
            WorkspaceSessionTab::Extension {
                id,
                content_id,
                state_version,
                state,
                ..
            } if content_id == CONTENT => {
                Some(json!({"id":id.as_str(),"stateVersion":state_version,"state":state}))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(json!({"state":state,"settings":settings.values,"tabs":tabs}))
}

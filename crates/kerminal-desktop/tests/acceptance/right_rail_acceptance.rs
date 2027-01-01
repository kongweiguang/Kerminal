//! Right-rail acceptance screenshot entry for hidden native windows.
//!
//! @author kongweiguang

#[path = "right_rail_acceptance/container_presentation.rs"]
mod container_presentation;
#[cfg(windows)]
#[path = "right_rail_acceptance/drag.rs"]
mod drag;
#[path = "right_rail_acceptance/functional.rs"]
mod functional;
#[path = "right_rail_acceptance/functional_agent.rs"]
mod functional_agent;
#[path = "right_rail_acceptance/functional_compose.rs"]
mod functional_compose;
#[path = "right_rail_acceptance/functional_containers.rs"]
mod functional_containers;
#[path = "right_rail_acceptance/functional_follow.rs"]
mod functional_follow;
#[path = "right_rail_acceptance/functional_forwarding.rs"]
mod functional_forwarding;
#[path = "right_rail_acceptance/functional_logs.rs"]
mod functional_logs;
#[path = "right_rail_acceptance/functional_sidebar.rs"]
mod functional_sidebar;
#[path = "right_rail_acceptance/functional_snippets.rs"]
mod functional_snippets;
#[path = "right_rail_acceptance/functional_tmux_attach.rs"]
mod functional_tmux_attach;
#[path = "right_rail_acceptance/functional_transfer_restart.rs"]
mod functional_transfer_restart;
#[path = "right_rail_acceptance/functional_transfer_workspace.rs"]
mod functional_transfer_workspace;
#[path = "right_rail_acceptance/functional_transfers.rs"]
mod functional_transfers;
#[path = "right_rail_acceptance/functional_zmodem.rs"]
mod functional_zmodem;
#[path = "right_rail_acceptance/isolation.rs"]
pub(crate) mod isolation;
#[path = "right_rail_acceptance/menus.rs"]
mod menus;
#[path = "right_rail_acceptance/shell.rs"]
mod shell;
#[path = "right_rail_acceptance/snippet_feedback.rs"]
mod snippet_feedback;
#[path = "right_rail_acceptance/snippet_import.rs"]
mod snippet_import;
#[path = "right_rail_acceptance/tmux_presentation.rs"]
mod tmux_presentation;

use std::{
    error::Error,
    ffi::OsStr,
    fs, io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use gpui::{App, Bounds, WindowBounds, point, px, size};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, AsyncApp, Context, Entity, Styled as _, TitlebarOptions,
    WindowBackgroundAppearance, WindowOptions, component::TitleBar,
};
use kerminal_application::{
    AppResult,
    preferences::{ThemeMode, settings::ToolRailToolId},
};
use kerminal_domain::{files::FileEndpoint, identity::HostId};
use kerminal_ui::RootView;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{composition::DesktopComposition, runtime::ApplicationRuntime};

const ACCEPTANCE_POLL: Duration = Duration::from_millis(150);
const FIXTURE_READY_TIMEOUT: Duration = Duration::from_secs(60);
const WINDOW_RESIZE_TIMEOUT: Duration = Duration::from_secs(10);
const PANEL_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const PANEL_FRAME_POLL: Duration = Duration::from_millis(100);
const PANEL_STABLE_FRAME_COUNT: usize = 2;
const PANEL_MAX_FRAME_PHASES: usize = 2;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(12);
const FIXTURE_MANIFEST: &str = ".local/right-rail-fixture/manifest.json";
const FIXTURE_HOST_ID: &str = "right-rail-fixture";
const LOCAL_AGENT_HOST_ID: &str = "agent-continuity-local";
const LOCAL_AGENT_CAPTURE_MODE: &str =
    "native_local_agent_continuity_same_tab_split_without_fixture";
const MIN_WINDOW_WIDTH: u32 = 800;
const MAX_WINDOW_WIDTH: u32 = 3840;
const MIN_WINDOW_HEIGHT: u32 = 600;
const MAX_WINDOW_HEIGHT: u32 = 2160;

const RIGHT_RAIL_THEMES: [(ThemeMode, &str); 3] = [
    (ThemeMode::Light, "light"),
    (ThemeMode::Dark, "dark"),
    (ThemeMode::System, "system"),
];

const RIGHT_RAIL_TOOLS: [(ToolRailToolId, &str); 8] = [
    (ToolRailToolId::AgentLauncher, "agent-launcher"),
    (ToolRailToolId::Sftp, "sftp"),
    (ToolRailToolId::Containers, "containers"),
    (ToolRailToolId::Snippets, "snippets"),
    (ToolRailToolId::Tmux, "tmux"),
    (ToolRailToolId::Ports, "ports"),
    (ToolRailToolId::System, "system"),
    (ToolRailToolId::Logs, "logs"),
];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AcceptanceReport {
    schema_version: u32,
    capture_mode: &'static str,
    capture_backend: &'static str,
    config_directory: String,
    fixture_config_source: String,
    fixture_host_id: String,
    fixture_host_key_policy: &'static str,
    window_size_unit: &'static str,
    window_size_source: &'static str,
    requested_window_width: Option<u32>,
    requested_window_height: Option<u32>,
    window_visible: bool,
    window_active: bool,
    native_isolation: isolation::DesktopIsolationEvidence,
    window_width: f32,
    window_height: f32,
    functional: Vec<functional::FunctionalRecord>,
    themes: Vec<ThemeCaptureRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tmux_presentations: Vec<StateCaptureRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    container_presentations: Vec<container_presentation::ContainerThemeCaptureRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ThemeCaptureRecord {
    mode: &'static str,
    window_appearance: String,
    baseline: CaptureRecord,
    panels: Vec<PanelCaptureRecord>,
    states: Vec<StateCaptureRecord>,
    dialogs: Vec<DialogCaptureRecord>,
    menus: Vec<menus::MenuCaptureRecord>,
    snippet_feedback: snippet_feedback::SnippetFeedbackRecord,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CaptureRecord {
    file: String,
    width: u32,
    height: u32,
    pixel_sha256: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PanelCaptureRecord {
    tool: &'static str,
    file: String,
    width: u32,
    height: u32,
    selected: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DialogCaptureRecord {
    surface: &'static str,
    capture: CaptureRecord,
    open: bool,
    dismissal: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StateCaptureRecord {
    surface: &'static str,
    capture: CaptureRecord,
    host_id: String,
    target_id: Option<String>,
    interaction: &'static str,
}

struct StateCaptureMetadata {
    theme_name: &'static str,
    surface: &'static str,
    host_id: String,
    target_id: Option<String>,
    interaction: &'static str,
}

#[derive(Default)]
struct AcceptanceOptions {
    output_directory: Option<PathBuf>,
    fixture_config_directory: Option<PathBuf>,
    fixture_manifest: Option<PathBuf>,
    window_width: Option<u32>,
    window_height: Option<u32>,
    functional_only: bool,
    capture_only: bool,
    sftp_functional_only: bool,
    agent_continuity_only: bool,
    long_fixture_host_names: bool,
    transfer_restart_prepare: bool,
    transfer_restart_verify: Option<PathBuf>,
}

/// Fixture binding, output location, and window size snapshots shared across theme screenshots.
struct RightRailCaptureContext {
    output_directory: PathBuf,
    config_directory: PathBuf,
    fixture_config_source: PathBuf,
    fixture_manifest_path: Option<PathBuf>,
    fixture_host_id: HostId,
    remote_sftp_directory: String,
    local_files_root: PathBuf,
    fixture_container_name: String,
    container_target_port: u16,
    requested_window_width: Option<u32>,
    requested_window_height: Option<u32>,
    /// In-window UI rem/font scale factor; optional only for Agent acceptance and not equivalent to simulating system DPI.
    requested_ui_scale: Option<f32>,
    requested_bounds_size: Option<(f32, f32)>,
    functional_only: bool,
    capture_only: bool,
    sftp_functional_only: bool,
    agent_continuity_only: bool,
    transfer_restart: Option<functional_transfer_restart::Phase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureManifest {
    state: String,
    gpui_config_root: PathBuf,
    remote_sftp_directory: String,
    local_files_root: PathBuf,
    container_name: String,
    container_target_port: u16,
}

/// Dedicated windows may start only on a verified private desktop, without changing behavior of regular apps or hidden acceptance windows.
///
/// @author kongweiguang
#[cfg(windows)]
pub(super) fn run_drag_acceptance() -> Result<(), Box<dyn Error>> {
    drag::run()
}

/// Read config only from the isolated fixture and copy it to a new output directory; user config never enters acceptance Composition.
/// Output only sanitized commit diagnostics with fixed targets to stderr; abort acceptance if the global subscriber cannot be installed.
///
/// @author kongweiguang
pub(super) fn run() -> Result<(), Box<dyn Error>> {
    use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};

    tracing_subscriber::registry()
        .with(tracing_subscriber::filter::filter_fn(|metadata| {
            metadata.target() == "kerminal_atomic_commit_diagnostic"
                && metadata.level() <= &tracing::Level::WARN
        }))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(io::stderr)
                .with_ansi(false),
        )
        .try_init()
        .map_err(|error| {
            io::Error::other(format!(
                "右栏验收诊断订阅器初始化失败（可能已有全局订阅器）：{error}"
            ))
        })?;
    let options = requested_options()?;
    if options.agent_continuity_only {
        return run_agent_continuity_only(options);
    }
    let requested_window_width = options.window_width;
    let requested_window_height = options.window_height;
    let functional_only = options.functional_only;
    let capture_only = options.capture_only;
    let sftp_functional_only = options.sftp_functional_only;
    let restart_requested =
        options.transfer_restart_prepare || options.transfer_restart_verify.is_some();
    if restart_requested && options.fixture_config_directory.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "重启验收只接受清单指定的 fixture 配置",
        )
        .into());
    }
    let fixture_manifest_path = options
        .fixture_manifest
        .as_ref()
        .map(fs::canonicalize)
        .transpose()?;
    let fixture_manifest = match options.fixture_manifest.as_deref() {
        Some(path) => read_fixture_manifest_from(Some(path))?,
        None => read_fixture_manifest()?,
    };
    let remote_sftp_directory = fixture_manifest.remote_sftp_directory.clone();
    let local_files_root = fixture_manifest.local_files_root.clone();
    let fixture_container_name = fixture_manifest.container_name.clone();
    let container_target_port = fixture_manifest.container_target_port;
    let fixture_config_source =
        resolve_fixture_config_directory(options.fixture_config_directory, &fixture_manifest)?;
    let output_base = options
        .output_directory
        .clone()
        .unwrap_or_else(|| Path::new("target").join("acceptance").join("right-rail"));
    reject_user_configuration_output_path(&output_base)?;
    reject_fixture_output_overlap(&fixture_config_source, &output_base)?;
    if restart_requested {
        functional_transfer_restart::validate_output_request(
            &options.output_directory,
            fixture_manifest_path.as_deref(),
        )?;
    }
    let output_directory = match options.output_directory {
        Some(path) => create_requested_output_directory(&path)?,
        None => create_unique_output_directory(output_base)?,
    };
    let (config_directory, transfer_restart) =
        if let Some(previous) = options.transfer_restart_verify {
            let (config, receipt) = functional_transfer_restart::resolve_previous_run(
                &previous,
                fixture_manifest_path
                    .as_deref()
                    .expect("validated manifest"),
            )?;
            (
                config,
                Some(functional_transfer_restart::Phase::Verify(Box::new(
                    receipt,
                ))),
            )
        } else {
            let config = output_directory.join("config");
            fs::create_dir(&config)?;
            copy_fixture_configuration(&fixture_config_source, &config)?;
            let phase = options
                .transfer_restart_prepare
                .then_some(functional_transfer_restart::Phase::Prepare);
            (config, phase)
        };
    let fixture_host_id = HostId::parse(FIXTURE_HOST_ID)?;

    let runtime = ApplicationRuntime::new()?;
    let mut composition = runtime.block_on(DesktopComposition::build(
        runtime.handle(),
        &config_directory,
    ))?;
    let fixture_result = if options.long_fixture_host_names {
        runtime.block_on(
            functional_transfer_workspace::prepare_long_fixture_host_names(
                &composition.app_services(),
            ),
        )
    } else {
        Ok(())
    };
    let ui_result = fixture_result.and_then(|()| {
        catch_unwind(AssertUnwindSafe(|| {
            run_hidden_window(
                composition.app_services(),
                RightRailCaptureContext {
                    output_directory: output_directory.clone(),
                    config_directory,
                    fixture_config_source,
                    fixture_manifest_path,
                    fixture_host_id,
                    remote_sftp_directory,
                    local_files_root,
                    fixture_container_name,
                    container_target_port,
                    requested_window_width,
                    requested_window_height,
                    requested_ui_scale: None,
                    requested_bounds_size: None,
                    functional_only,
                    capture_only,
                    sftp_functional_only,
                    agent_continuity_only: false,
                    transfer_restart,
                },
            )
        }))
        .unwrap_or_else(|_| Err(io::Error::other("GPUI 右栏验收事件循环意外终止").into()))
    });
    let shutdown_result = runtime
        .block_on(composition.shutdown_until(tokio::time::Instant::now() + SHUTDOWN_TIMEOUT));
    runtime.shutdown();

    acceptance_outcome(ui_result, shutdown_result)?;
    if options.transfer_restart_prepare {
        functional_transfer_restart::finish_prepare(&output_directory)?;
    }
    println!("右栏验收截图和报告：{}", output_directory.display());
    Ok(())
}

/// Agent-continuity entry only: create a fresh output and config file then start the same production composition root without reading fixture manifest,
/// known_hosts, vault, or key, and without starting any network target. The window stays hidden and results go to the same report directory.
///
/// @author kongweiguang
fn run_agent_continuity_only(options: AcceptanceOptions) -> Result<(), Box<dyn Error>> {
    let requested_output = options.output_directory.as_deref();
    let output_base = absolute_agent_continuity_output_base(requested_output)?;
    reject_user_configuration_output_path(&output_base)?;
    reject_agent_continuity_output_path(&output_base)?;
    let output_directory = if requested_output.is_some() {
        create_requested_output_directory(&output_base)?
    } else {
        create_unique_output_directory(output_base)?
    };
    let config_directory = output_directory.join("config");
    fs::create_dir(&config_directory)?;
    let profiles = config_directory.join("profiles");
    fs::create_dir(&profiles)?;
    // The user may be running the main app and occupying the default MCP port; Agent acceptance must write a unique loopback port before startup,
    // otherwise Agent creation fails during MCP startup. The reserved listener is held until just before composition root startup to narrow the race window.
    let mcp_port_reservation =
        super::settings_acceptance::seed_isolated_mcp_port(&config_directory)?;
    write_local_agent_profile(
        &profiles.join("agent-continuity-local.toml"),
        &output_directory,
    )?;
    // Both composition root and runtime resolve the config root from env vars; this must be set before creating the runtime/UI thread so another thread does not read
    // stale process values or the user's real directory. Clear other inherited KERMINAL_* switches first so Agent-only mode is not altered by external
    // parallel acceptance or the user's shell; then remove the fixture manifest so the local branch does not unexpectedly fall back to remote fixtures.
    //
    // SAFETY: This is still on the single-threaded startup path; no ApplicationRuntime or GPUI thread has been created yet.
    // Probe switches accept only explicit 1; boot is captured before clear and re-set only for Agent-only this round,
    // so other acceptance runs or regular startup do not inherit them, without adding broad exceptions to global clear. The matrix must distinguish real installs from
    // App Execution Alias, so the two absolute paths parsed by the script are captured with the switches, avoiding runtime
    // PATH searches or reading already-cleared KERMINAL_* variables.
    let acceptance_pty_probe = std::env::var("KERMINAL_ACCEPTANCE_PTY_PROBE")
        .ok()
        .as_deref()
        == Some("1");
    let acceptance_pwsh_real = std::env::var_os("KERMINAL_ACCEPTANCE_PWSH_REAL");
    let acceptance_pwsh_alias = std::env::var_os("KERMINAL_ACCEPTANCE_PWSH_ALIAS");
    // In-window UI rem/font scaling is only for acceptance evidence, not equivalent to system DPI; clamp to 1.0-3.0,
    // ignoring invalid values rather than passing wrong ratios to the window.
    let acceptance_ui_scale = std::env::var("KERMINAL_ACCEPTANCE_UI_SCALE")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| (1.0..=3.0).contains(value));
    clear_inherited_kerminal_environment();
    unsafe {
        std::env::set_var("KERMINAL_CONFIG_ROOT", &config_directory);
        std::env::remove_var("KERMINAL_RIGHT_RAIL_FIXTURE_MANIFEST");
        if let Some(scale) = acceptance_ui_scale {
            std::env::set_var("KERMINAL_ACCEPTANCE_UI_SCALE", scale.to_string());
        }
        if acceptance_pty_probe {
            std::env::set_var("KERMINAL_ACCEPTANCE_PTY_PROBE", "1");
            if let Some(path) = acceptance_pwsh_real {
                std::env::set_var("KERMINAL_ACCEPTANCE_PWSH_REAL", path);
            }
            if let Some(path) = acceptance_pwsh_alias {
                std::env::set_var("KERMINAL_ACCEPTANCE_PWSH_ALIAS", path);
            }
        }
    }
    drop(mcp_port_reservation);
    let fixture_host_id = HostId::parse(LOCAL_AGENT_HOST_ID)?;
    let runtime = ApplicationRuntime::new()?;
    let mut composition = runtime.block_on(DesktopComposition::build(
        runtime.handle(),
        &config_directory,
    ))?;
    let requested_bounds_size: Option<(f32, f32)> = None;
    let ui_result = catch_unwind(AssertUnwindSafe(|| {
        run_hidden_window(
            composition.app_services(),
            RightRailCaptureContext {
                output_directory: output_directory.clone(),
                config_directory: config_directory.clone(),
                fixture_config_source: config_directory.clone(),
                fixture_manifest_path: None,
                fixture_host_id,
                remote_sftp_directory: String::new(),
                local_files_root: output_directory.join("local-files"),
                fixture_container_name: String::new(),
                container_target_port: 0,
                requested_window_width: options.window_width,
                requested_window_height: options.window_height,
                requested_ui_scale: acceptance_ui_scale,
                requested_bounds_size,
                functional_only: true,
                capture_only: false,
                sftp_functional_only: false,
                agent_continuity_only: true,
                transfer_restart: None,
            },
        )
    }))
    .unwrap_or_else(|_| Err(io::Error::other("GPUI 本地 Agent 连续性验收事件循环意外终止").into()));
    let shutdown_result = runtime
        .block_on(composition.shutdown_until(tokio::time::Instant::now() + SHUTDOWN_TIMEOUT));
    runtime.shutdown();
    acceptance_outcome(ui_result, shutdown_result)?;
    println!("本地 Agent 连续性验收报告：{}", output_directory.display());
    Ok(())
}

/// Anchor Agent-only output as an absolute path before creation so child processes use the same config/stage identity;
/// use lexical absolute rather than canonicalize to keep the Windows `\\?\` prefix out of shell arguments and reports,
/// while still resolving explicit relative paths against the current working directory. Default and explicit paths go through the same entry.
///
/// @author kongweiguang
fn absolute_agent_continuity_output_base(requested: Option<&Path>) -> Result<PathBuf, io::Error> {
    let path = requested.map_or_else(
        || {
            Path::new("target")
                .join("acceptance")
                .join("right-rail-agent-continuity")
        },
        Path::to_path_buf,
    );
    std::path::absolute(path)
}

/// TOML basic strings need escaped backslashes, quotes, and control characters; the output directory derives from user arguments or the current directory,
/// so ASCII-safe characters cannot be assumed, or Windows paths would corrupt the profile.
///
/// @author kongweiguang
fn toml_basic_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04X}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

/// Write only the default local profile: pwsh 7, no login script, no plaintext env; a fixed timestamp avoids report drift each round.
/// Explicitly point cwd at this round's isolated output directory: Windows KnownFolder does not honor env var redirection, so if left at
/// the default working directory, the acceptance shell may still start from the real user directory; use the profile-supported cwd to tighten the starting point.
///
/// @author kongweiguang
fn write_local_agent_profile(path: &Path, working_directory: &Path) -> io::Result<()> {
    // Prefer the verified real absolute path of pwsh 7 when provided, avoiding child PATH searches hitting a Store alias
    // or other same-name shim; when omitted keep the existing pwsh.exe default, preserving regular local launch behavior.
    let configured_shell = std::env::var("KERMINAL_ACCEPTANCE_PWSH").ok();
    let shell = resolve_local_agent_shell(configured_shell.as_deref())?;
    write_local_agent_profile_with_shell(path, working_directory, &shell)
}

/// Resolve the shell for the acceptance profile: an explicit value must be an absolute path, avoiding PATH search differences; when omitted or blank
/// keep the pwsh.exe default. Pure function for testing, does not read env vars.
///
/// @author kongweiguang
fn resolve_local_agent_shell(value: Option<&str>) -> io::Result<String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            if !Path::new(value).is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "KERMINAL_ACCEPTANCE_PWSH must be an absolute pwsh path",
                ));
            }
            Ok(value.to_owned())
        }
        None => Ok("pwsh.exe".to_owned()),
    }
}

/// Write the local Agent acceptance profile with an explicit shell value; split into a pure function to test absolute path escaping,
/// reading no env vars and not changing the production launcher's shell resolution.
///
/// @author kongweiguang
fn write_local_agent_profile_with_shell(
    path: &Path,
    working_directory: &Path,
    shell: &str,
) -> io::Result<()> {
    let working_directory = working_directory.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Agent 连续性输出目录必须是可写入 TOML 的 UTF-8 路径",
        )
    })?;
    let document = format!(
        concat!(
            "schema_version = 1\n",
            "id = \"agent-continuity-local\"\n",
            "name = \"Agent Continuity Local\"\n",
            "shell = {}\n",
            "args = [\"-NoLogo\", \"-NoProfile\"]\n",
            "env = {{}}\n",
            "cwd = {}\n",
            "is_default = true\n",
            "sort_order = 0\n",
            "created_at = \"0\"\n",
            "updated_at = \"0\"\n",
        ),
        toml_basic_string(shell),
        toml_basic_string(working_directory),
    );
    fs::write(path, document)
}

/// Include both UI and composition root shutdown in the same result: when only one side fails, return that side's original error directly, preserving type and source chain;
/// construct a combined error only when both sides fail, avoiding an earlier `ui_result?` swallowing an already-occurred shutdown error.
///
/// @author kongweiguang
fn acceptance_outcome(
    ui_result: Result<(), Box<dyn Error>>,
    shutdown_result: AppResult<()>,
) -> Result<(), Box<dyn Error>> {
    match (ui_result, shutdown_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(ui), Ok(())) => Err(ui),
        (Ok(()), Err(shutdown)) => Err(shutdown.into()),
        (Err(ui), Err(shutdown)) => Err(io::Error::other(format!(
            "GPUI 右栏验收失败：{ui}；同时组合根关闭失败：{shutdown}"
        ))
        .into()),
    }
}

/// Parse acceptance arguments and reject duplicate or unknown options, preventing a mistyped path from silently entering the product startup flow.
///
/// @author kongweiguang
fn requested_options() -> Result<AcceptanceOptions, io::Error> {
    parse_options(std::env::args_os().skip(2))
}

/// Parse mutually exclusive submodes from the explicit argument stream so typos or duplicate options do not silently broaden acceptance scope.
///
/// @author kongweiguang
fn parse_options(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<AcceptanceOptions, io::Error> {
    let mut arguments = arguments.into_iter();
    let mut options = AcceptanceOptions::default();
    while let Some(flag) = arguments.next() {
        if flag == OsStr::new("--long-fixture-host-names") {
            if options.long_fixture_host_names {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "长主机名验收选项不能重复",
                ));
            }
            options.long_fixture_host_names = true;
            continue;
        }
        if flag == OsStr::new("--agent-continuity-only") {
            if options.agent_continuity_only
                || options.capture_only
                || options.functional_only
                || options.sftp_functional_only
                || options.transfer_restart_prepare
                || options.transfer_restart_verify.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "验收子模式不能重复或混用",
                ));
            }
            options.agent_continuity_only = true;
            continue;
        }
        if flag == OsStr::new("--transfer-restart-prepare") {
            if options.capture_only
                || options.functional_only
                || options.sftp_functional_only
                || options.agent_continuity_only
                || options.transfer_restart_prepare
                || options.transfer_restart_verify.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "验收子模式不能重复或混用",
                ));
            }
            options.transfer_restart_prepare = true;
            continue;
        }
        if flag == OsStr::new("--transfer-restart-verify") {
            if options.capture_only
                || options.functional_only
                || options.sftp_functional_only
                || options.agent_continuity_only
                || options.transfer_restart_prepare
                || options.transfer_restart_verify.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "验收子模式不能重复或混用",
                ));
            }
            let previous = arguments.next().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--transfer-restart-verify 缺少准备阶段目录",
                )
            })?;
            options.transfer_restart_verify = Some(PathBuf::from(previous));
            continue;
        }
        if flag == OsStr::new("--capture-only") {
            if options.capture_only
                || options.functional_only
                || options.sftp_functional_only
                || options.agent_continuity_only
                || options.transfer_restart_prepare
                || options.transfer_restart_verify.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "验收子模式不能重复或混用",
                ));
            }
            options.capture_only = true;
            continue;
        }
        if flag == OsStr::new("--functional-only") {
            if options.functional_only
                || options.capture_only
                || options.sftp_functional_only
                || options.agent_continuity_only
                || options.transfer_restart_prepare
                || options.transfer_restart_verify.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "验收子模式不能重复或混用",
                ));
            }
            options.functional_only = true;
            continue;
        }
        if flag == OsStr::new("--sftp-functional-only") {
            if options.sftp_functional_only
                || options.functional_only
                || options.capture_only
                || options.agent_continuity_only
                || options.transfer_restart_prepare
                || options.transfer_restart_verify.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "验收子模式不能重复或混用",
                ));
            }
            options.sftp_functional_only = true;
            continue;
        }
        if flag == OsStr::new("--width") {
            if options.window_width.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--width 不能重复",
                ));
            }
            let Some(value) = arguments.next() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--width 缺少逻辑像素值",
                ));
            };
            options.window_width = Some(parse_logical_dimension(
                value,
                "--width",
                MIN_WINDOW_WIDTH,
                MAX_WINDOW_WIDTH,
            )?);
            continue;
        }
        if flag == OsStr::new("--height") {
            if options.window_height.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--height 不能重复",
                ));
            }
            let Some(value) = arguments.next() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--height 缺少逻辑像素值",
                ));
            };
            options.window_height = Some(parse_logical_dimension(
                value,
                "--height",
                MIN_WINDOW_HEIGHT,
                MAX_WINDOW_HEIGHT,
            )?);
            continue;
        }
        let slot = if flag == OsStr::new("--output-dir") {
            &mut options.output_directory
        } else if flag == OsStr::new("--fixture-config-dir") {
            &mut options.fixture_config_directory
        } else if flag == OsStr::new("--fixture-manifest") {
            &mut options.fixture_manifest
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "仅支持 --right-rail-acceptance [--output-dir <新目录>] [--fixture-config-dir <隔离配置目录>] [--fixture-manifest <绝对路径>] [--width <逻辑像素>] [--height <逻辑像素>] [--long-fixture-host-names] [--functional-only | --capture-only | --sftp-functional-only | --agent-continuity-only | --transfer-restart-prepare | --transfer-restart-verify <准备阶段目录>]",
            ));
        };
        if slot.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "验收选项不能重复",
            ));
        }
        let Some(path) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} 缺少目录参数", flag.to_string_lossy()),
            ));
        };
        *slot = Some(PathBuf::from(path));
    }
    if options.agent_continuity_only
        && (options.fixture_config_directory.is_some()
            || options.fixture_manifest.is_some()
            || options.long_fixture_host_names)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "仅 Agent 连续性验收使用全新本地配置，不接受 fixture 或长主机名选项",
        ));
    }
    if options.long_fixture_host_names && !options.sftp_functional_only {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "长主机名仅用于 SFTP 专项验收",
        ));
    }
    Ok(options)
}

/// Parses an integer logical-pixel dimension and rejects values that produce unusable or oversized windows.
///
/// @author kongweiguang
fn parse_logical_dimension(
    value: std::ffi::OsString,
    option: &str,
    minimum: u32,
    maximum: u32,
) -> Result<u32, io::Error> {
    let value = value.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{option} 必须是 UTF-8 整数逻辑像素值"),
        )
    })?;
    let dimension = value.parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{option} 必须是整数逻辑像素值"),
        )
    })?;
    if !(minimum..=maximum).contains(&dimension) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{option} 范围为 {minimum}..={maximum} 逻辑像素"),
        ));
    }
    Ok(dimension)
}

/// Resolves the supplied or validated manifest fixture root and rejects either real per-user configuration tree.
///
/// @author kongweiguang
fn resolve_fixture_config_directory(
    requested: Option<PathBuf>,
    manifest: &FixtureManifest,
) -> Result<PathBuf, Box<dyn Error>> {
    let requested = requested.unwrap_or_else(|| manifest.gpui_config_root.clone());
    let source = fs::canonicalize(requested)?;
    if !source.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture 配置路径必须是已存在的目录",
        )
        .into());
    }
    reject_user_configuration_directory(&source)?;
    if !source
        .join("hosts")
        .join(format!("{FIXTURE_HOST_ID}.toml"))
        .is_file()
        || !source.join("known_hosts").is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture 配置目录缺少隔离主机定义或 known_hosts",
        )
        .into());
    }
    Ok(source)
}

/// Validate isolated SFTP paths, container names, and controlled ports before creating the output directory; missing fields must not fall back to other resources.
///
/// @author kongweiguang
fn read_fixture_manifest() -> Result<FixtureManifest, Box<dyn Error>> {
    read_fixture_manifest_from(None)
}

/// Custom manifests are only for isolated acceptance instances and keep the default manifest's directory identity checks.
///
/// @author kongweiguang
fn read_fixture_manifest_from(requested: Option<&Path>) -> Result<FixtureManifest, Box<dyn Error>> {
    let manifest_path = match requested {
        Some(path) if !path.is_absolute() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixture manifest 必须使用绝对路径",
            )
            .into());
        }
        Some(path) => fs::canonicalize(path)?,
        None => fs::canonicalize(FIXTURE_MANIFEST)?,
    };
    reject_user_configuration_directory(&manifest_path)?;
    let mut manifest: FixtureManifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    if manifest.state != "ready" {
        return Err(io::Error::other("隔离 SSH fixture 尚未就绪").into());
    }
    if manifest.container_target_port == 0 {
        return Err(io::Error::other("fixture HTTP 目标端口不能为零").into());
    }
    if !manifest.container_name.starts_with("kerminal-rr-")
        || !manifest
            .container_name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
    {
        return Err(io::Error::other("fixture 容器名称不属于右栏隔离资源").into());
    }
    let endpoint = FileEndpoint::remote(
        HostId::parse(FIXTURE_HOST_ID)?,
        &manifest.remote_sftp_directory,
    )
    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "fixture SFTP 目录路径格式无效"))?;
    let remote_path = endpoint
        .remote_path()
        .ok_or_else(|| io::Error::other("fixture SFTP 目标不是远端路径"))?;
    if !remote_path.as_str().starts_with('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture SFTP 目录必须是绝对 POSIX 路径",
        )
        .into());
    }
    manifest.remote_sftp_directory = remote_path.to_string();
    manifest.local_files_root =
        resolve_fixture_local_files_root(&manifest_path, &manifest.local_files_root)?;
    Ok(manifest)
}

/// After normalization accept only the dedicated local-files directory alongside the manifest, preventing fixture input from pointing at user files.
///
/// @author kongweiguang
fn resolve_fixture_local_files_root(
    manifest_path: &Path,
    requested: &Path,
) -> Result<PathBuf, io::Error> {
    if !requested.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture 本地文件目录必须是绝对路径",
        ));
    }
    let fixture_root = manifest_path
        .parent()
        .ok_or_else(|| io::Error::other("fixture manifest 缺少父目录"))?;
    let fixture_local_files = fixture_root.join("local-files");
    let metadata = fs::symlink_metadata(&fixture_local_files)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "fixture 本地文件目录不能是链接或重解析点",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "fixture 本地文件目录不能是重解析点",
            ));
        }
    }
    let expected = fs::canonicalize(fixture_local_files)?;
    let root = fs::canonicalize(requested)?;
    if !root.is_dir() || root != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "右栏验收本地文件只能使用隔离 fixture 的 local-files 目录",
        ));
    }
    reject_user_configuration_directory(&root)?;
    Ok(root)
}

/// Refuses reading or copying the active GPUI data root and the legacy formal data root.
///
/// @author kongweiguang
fn reject_user_configuration_directory(source: &Path) -> Result<(), io::Error> {
    for user_root in user_configuration_roots()? {
        if path_starts_with(source, &user_root) || path_starts_with(&user_root, source) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "右栏验收拒绝使用或包含用户真实配置目录",
            ));
        }
    }
    Ok(())
}

/// The Agent-only entry is stricter than general right-rail acceptance: output and trigger files cannot fall under the real home directory or KnownFolder-
/// related env roots. If the default repository lies inside the user directory it must fail directly rather than writing into user space without proof.
///
/// @author kongweiguang
fn reject_agent_continuity_output_path(path: &Path) -> Result<(), io::Error> {
    let output = resolve_path_identity(path)?;
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        roots.push(resolve_path_identity(&home)?);
    }
    for name in ["USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA"] {
        if let Some(value) = std::env::var_os(name)
            && !value.is_empty()
        {
            roots.push(resolve_path_identity(Path::new(&value))?);
        }
    }
    for root in roots {
        if path_starts_with(&output, &root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Agent 连续性输出目录不能位于真实用户目录或 KnownFolder 环境根内：{}",
                    root.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Keep only the `KERMINAL_CONFIG_ROOT` to be set this round, clearing other inherited `KERMINAL_*` switches.
/// These vars may come from the user's shell or parallel acceptance, and unenumerated switches change modes; the Agent-only entry clears them
/// before creating the runtime, avoiding isolation conclusions depending on the caller cleaning the environment completely.
///
/// @author kongweiguang
fn clear_inherited_kerminal_environment() {
    let inherited = std::env::vars_os()
        .filter_map(|(name, _)| {
            let name = name.to_string_lossy();
            (name.to_ascii_uppercase().starts_with("KERMINAL_")
                && !name.eq_ignore_ascii_case("KERMINAL_CONFIG_ROOT"))
            .then_some(std::ffi::OsString::from(name.into_owned()))
        })
        .collect::<Vec<_>>();
    for name in inherited {
        // SAFETY: This function is called only on the single-threaded startup path before creating ApplicationRuntime/GPUI threads.
        unsafe {
            std::env::remove_var(name);
        }
    }
}

/// Prevents output creation inside the active or default user data roots.
///
/// @author kongweiguang
fn reject_user_configuration_output_path(path: &Path) -> Result<(), io::Error> {
    let output = resolve_path_identity(path)?;
    for user_root in user_configuration_roots()? {
        if path_starts_with(&output, &user_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "右栏验收输出目录不能位于用户真实配置目录内",
            ));
        }
    }
    Ok(())
}

/// Rejects output paths that could create files inside or over the fixture source tree.
///
/// @author kongweiguang
fn reject_fixture_output_overlap(source: &Path, output: &Path) -> Result<(), io::Error> {
    let output = resolve_path_identity(output)?;
    if path_starts_with(&output, source) || path_starts_with(source, &output) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "验收输出目录与 fixture 配置目录不能相互包含",
        ));
    }
    Ok(())
}

/// Returns canonical identities for the active config override and both product data roots.
///
/// @author kongweiguang
fn user_configuration_roots() -> Result<Vec<PathBuf>, io::Error> {
    let home = dirs::home_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "无法确认用户配置根目录身份，拒绝启动隔离验收",
        )
    })?;
    let mut roots = vec![
        resolve_path_identity(&home.join(".kerminal-gpui"))?,
        resolve_path_identity(&home.join(".kerminal"))?,
    ];
    if let Some(override_root) = std::env::var_os("KERMINAL_CONFIG_ROOT")
        && !override_root.is_empty()
    {
        roots.push(resolve_path_identity(Path::new(&override_root))?);
    }
    Ok(roots)
}

/// Resolves an existing ancestor before appending a possibly new suffix, so junction aliases compare safely.
///
/// @author kongweiguang
fn resolve_path_identity(path: &Path) -> Result<PathBuf, io::Error> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "无法解析配置路径身份")
                })?;
                suffix.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "无法解析配置路径身份")
                })?;
            }
            Err(error) => return Err(error),
        }
    }
    let mut resolved = fs::canonicalize(ancestor)?;
    for component in suffix.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

/// Compares canonical path components with Windows' case-insensitive directory identity rules.
///
/// @author kongweiguang
fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut path_components = path.components();
        prefix.components().all(|prefix_component| {
            path_components.next().is_some_and(|path_component| {
                let path_component = path_component.as_os_str();
                let prefix_component = prefix_component.as_os_str();
                path_component == prefix_component
                    || path_component
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&prefix_component.to_string_lossy())
            })
        })
    }
    #[cfg(not(windows))]
    {
        path.starts_with(prefix)
    }
}

/// Copies an isolated config tree into the newly created output directory without following links.
///
/// @author kongweiguang
fn copy_fixture_configuration(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    let canonical_destination = fs::canonicalize(destination)?;
    if path_starts_with(source, &canonical_destination)
        || path_starts_with(&canonical_destination, source)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture 配置目录与验收输出目录不能相互包含",
        )
        .into());
    }
    copy_fixture_directory_contents(source, destination)?;
    Ok(())
}

/// Copies fixture files recursively but refuses symlinks and other special filesystem entries.
///
/// @author kongweiguang
fn copy_fixture_directory_contents(source: &Path, destination: &Path) -> Result<(), io::Error> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixture 配置目录不能包含符号链接",
            ));
        }
        if file_type.is_dir() {
            fs::create_dir(&destination_path)?;
            copy_fixture_directory_contents(&source_path, &destination_path)?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &destination_path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixture 配置目录包含不支持的文件类型",
            ));
        }
    }
    Ok(())
}

/// Explicit directories create only the last level and refuse to overwrite existing user acceptance evidence.
///
/// @author kongweiguang
fn create_requested_output_directory(path: &Path) -> Result<PathBuf, io::Error> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(path)?;
    Ok(path.to_path_buf())
}

/// Generate a unique output path from time, process ID, and atomic directory creation, without randomness or overwrite policies.
///
/// @author kongweiguang
fn create_unique_output_directory(base: PathBuf) -> Result<PathBuf, io::Error> {
    fs::create_dir_all(&base)?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    for attempt in 0..100_u32 {
        let candidate = base.join(format!("{timestamp}-{}-{attempt}", std::process::id()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "无法为本次右栏验收分配唯一输出目录",
    ))
}

/// Use production Composition and the real native GPUI renderer; the window is hidden and requests no OS focus, and errors return via shared receipts.
///
/// @author kongweiguang
fn run_hidden_window(
    services: kerminal_ui::AppServices,
    capture: RightRailCaptureContext,
) -> Result<(), Box<dyn Error>> {
    let RightRailCaptureContext {
        output_directory,
        config_directory,
        fixture_config_source,
        fixture_manifest_path,
        fixture_host_id,
        remote_sftp_directory,
        local_files_root,
        fixture_container_name,
        container_target_port,
        requested_window_width,
        requested_window_height,
        requested_ui_scale,
        functional_only,
        capture_only,
        sftp_functional_only,
        agent_continuity_only,
        transfer_restart,
        ..
    } = capture;
    let failure = Arc::new(Mutex::new(None::<String>));
    let failure_for_app = Arc::clone(&failure);
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            kerminal_ui::init(cx);
            let window_bounds =
                match acceptance_window_bounds(cx, requested_window_width, requested_window_height)
                {
                    Ok(bounds) => bounds,
                    Err(error) => {
                        set_failure(&failure_for_app, error.to_string());
                        cx.quit();
                        return;
                    }
                };
            let requested_bounds_size = match window_bounds {
                Some(WindowBounds::Windowed(bounds)) => Some(bounds.size),
                Some(WindowBounds::Maximized(_) | WindowBounds::Fullscreen(_)) | None => None,
            };
            let window_options = WindowOptions {
                window_background: WindowBackgroundAppearance::Transparent,
                window_bounds,
                titlebar: Some(TitlebarOptions {
                    title: Some("Kerminal Right Rail Acceptance".into()),
                    ..TitleBar::title_bar_options()
                }),
                show: false,
                focus: false,
                ..TitleBar::window_options()
            };
            let open_failure = Arc::clone(&failure_for_app);
            let open_task = gpui_kit::open_window(window_options, cx, move |window, cx| {
                window.set_background_appearance(WindowBackgroundAppearance::Transparent);
                // Scale only in-window rem/font without changing system DPI or display settings; screenshot reports mark this as
                // window_rem_not_system_dpi so logical pixel size is not mistaken for 200% system scaling.
                if let Some(scale) = requested_ui_scale {
                    window.set_rem_size(px(16. * scale));
                }
                if let Some(bounds_size) = requested_bounds_size {
                    // Win32 creates the hidden HWND with CW_USEDEFAULT; resize explicitly so its first client frame uses the requested logical size.
                    window.resize(bounds_size);
                }
                let root = cx.new(|cx| {
                    let mut root = RootView::new(services.clone(), window, cx);
                    root.enable_right_rail_acceptance_activity(cx);
                    root
                });
                let window_handle = window.window_handle();
                if let Err(error) = isolation::capture().and_then(|evidence| {
                    evidence.validate_window_state(window.is_visible(), window.is_window_active())
                }) {
                    set_failure(
                        &failure_for_app,
                        format!("隐藏原生窗口创建隔离检查失败：{error}"),
                    );
                    cx.quit();
                    return root;
                }
                let capture_root = root.clone();
                let capture_services = services.clone();
                let capture_failure = Arc::clone(&failure_for_app);
                let graceful_restart_exit = transfer_restart.is_some();
                cx.spawn(async move |cx| {
                    let result = capture_right_rail(
                        cx,
                        capture_root.clone(),
                        window_handle,
                        RightRailCaptureContext {
                            output_directory,
                            config_directory,
                            fixture_config_source,
                            fixture_manifest_path,
                            fixture_host_id,
                            remote_sftp_directory,
                            local_files_root,
                            fixture_container_name,
                            container_target_port,
                            requested_window_width,
                            requested_window_height,
                            requested_ui_scale,
                            functional_only,
                            capture_only,
                            sftp_functional_only,
                            agent_continuity_only,
                            transfer_restart,
                            requested_bounds_size: requested_bounds_size
                                .map(|size| (size.width.as_f32(), size.height.as_f32())),
                        },
                        capture_services,
                    )
                    .await;
                    let result = if result.is_ok() && graceful_restart_exit {
                        functional_transfer_restart::request_graceful_exit(
                            cx,
                            &capture_root,
                            window_handle,
                        )
                        .await
                    } else {
                        result
                    };
                    if let Err(error) = result {
                        set_failure(&capture_failure, error.to_string());
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
                root
            });
            cx.spawn(async move |cx| {
                if let Err(error) = open_task.await {
                    set_failure(&open_failure, format!("无法打开隐藏原生验收窗口：{error}"));
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    let message = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(message) = message {
        return Err(io::Error::other(message).into());
    }
    Ok(())
}

/// Second top-level window for native activity acceptance: only to make the main window really deactivate/activate, carrying no product view.
/// Same thread and private desktop as the main window; does not switch the user input desktop or read user windows.
struct AcceptanceActivityWindow;

impl gpui_kit::Render for AcceptanceActivityWindow {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        _cx: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::div().size_full()
    }
}

/// Open and focus the helper window on the main window's private desktop; callers must explicitly close it on all paths.
///
/// @author kongweiguang
pub(super) async fn open_acceptance_activity_window(
    cx: &mut AsyncApp,
) -> Result<AnyWindowHandle, Box<dyn Error>> {
    let open_task = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(320.), px(240.)),
                ))),
                show: true,
                focus: false,
                ..Default::default()
            },
            cx,
            |_window, cx| cx.new(|_| AcceptanceActivityWindow),
        )
    });
    let (handle, _view) = open_task
        .await
        .map_err(|error| io::Error::other(format!("辅助原生窗口创建失败：{error}")))?;
    Ok(handle)
}

/// Close the helper window; only operates the handle created this round, never enumerating or closing other windows.
///
/// @author kongweiguang
pub(super) fn close_acceptance_activity_window(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    handle.update(cx, |_, window, _| window.remove_window())?;
    Ok(())
}

/// Show/hide the acceptance main window; hidden windows are only for isolated screenshots, and the activity step needs real visibility to deactivate/activate.
///
/// @author kongweiguang
pub(super) fn set_acceptance_window_visibility(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
    visible: bool,
) -> Result<(), Box<dyn Error>> {
    let result = handle.update(cx, |_, window, _| {
        if window.supports_visibility_control() {
            window
                .set_window_visibility(visible)
                .map_err(|error| error.to_string())
        } else {
            Ok(())
        }
    })?;
    result.map_err(|detail| io::Error::other(format!("设置验收窗口可见性失败：{detail}")).into())
}

/// Activate the acceptance window: call SetActiveWindow/SetFocus only on a proven private non-input desktop, same process/UI thread, exact this-round HWND;
/// never call foreground window, input injection, desktop switching, or thread attach APIs,
/// avoiding affecting the user input desktop. Other platforms explicitly unsupported.
///
/// @author kongweiguang
pub(super) fn activate_acceptance_window(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        use std::ffi::c_void;

        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
            fn GetWindowThreadProcessId(hwnd: *mut c_void, process_id: *mut u32) -> u32;
            fn SetActiveWindow(hwnd: *mut c_void) -> *mut c_void;
            fn SetFocus(hwnd: *mut c_void) -> *mut c_void;
        }

        handle.update(cx, |_, window, _| {
            let evidence = isolation::capture()?;
            let current_thread = unsafe { GetCurrentThreadId() };
            let thread_desktop = evidence
                .ui_thread_desktop_name
                .as_deref()
                .unwrap_or_default();
            let input_desktop = evidence.input_desktop_name.as_deref().unwrap_or_default();
            if !evidence.platform_supported
                || !evidence.isolation_proven
                || evidence.process_id != Some(std::process::id())
                || evidence.ui_thread_id != Some(current_thread)
                || thread_desktop.is_empty()
                || input_desktop.is_empty()
                || thread_desktop.eq_ignore_ascii_case(input_desktop)
            {
                return Err(io::Error::other(format!(
                    "验收窗口激活前未证明私有非输入桌面/同进程同 UI 线程：{evidence:?}"
                )));
            }
            let raw = window
                .window_handle()
                .map_err(|error| io::Error::other(format!("读取验收窗口原生句柄失败：{error}")))?;
            let RawWindowHandle::Win32(win32) = raw.as_raw() else {
                return Err(io::Error::other("验收窗口不是 Win32 原生窗口"));
            };
            let hwnd = win32.hwnd.get() as *mut c_void;
            let mut owner_process = 0u32;
            let owner_thread = unsafe { GetWindowThreadProcessId(hwnd, &mut owner_process) };
            if owner_process != std::process::id() || owner_thread != current_thread {
                return Err(io::Error::other(
                    "验收窗口句柄不属于当前进程/UI 线程，拒绝激活",
                ));
            }
            // Switch only the active window/focus within this thread's private desktop; never touch the input desktop foreground path.
            unsafe {
                SetActiveWindow(hwnd);
                SetFocus(hwnd);
            }
            Ok::<_, io::Error>(())
        })??;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (cx, handle);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "验收窗口激活仅支持 Windows 私有桌面",
        )
        .into())
    }
}

/// Preserves first-run bounds when size flags are absent and centers explicit logical dimensions on the primary display.
///
/// @author kongweiguang
fn acceptance_window_bounds(
    cx: &App,
    requested_width: Option<u32>,
    requested_height: Option<u32>,
) -> Result<Option<WindowBounds>, io::Error> {
    if requested_width.is_none() && requested_height.is_none() {
        return Ok(super::first_run_window_bounds(cx));
    }
    let default_bounds = super::first_run_window_bounds(cx).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "显式设置验收窗口尺寸时需要可用的主显示器",
        )
    })?;
    let WindowBounds::Windowed(default_bounds) = default_bounds else {
        return Err(io::Error::other("无法从首窗策略读取验收逻辑尺寸"));
    };
    let display = cx.primary_display().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "显式设置验收窗口尺寸时需要可用的主显示器",
        )
    })?;
    let width = requested_width
        .map(|width| width as f32)
        .unwrap_or_else(|| default_bounds.size.width.as_f32());
    let height = requested_height
        .map(|height| height as f32)
        .unwrap_or_else(|| default_bounds.size.height.as_f32());
    let bounds = Bounds::centered_at(
        display.visible_bounds().center(),
        size(px(width), px(height)),
    );
    Ok(Some(WindowBounds::Windowed(bounds)))
}

/// Waits for Root's normal settings and verified fixture-host connection before drawing any evidence.
///
/// @author kongweiguang
async fn wait_for_fixture_connection(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    fixture_host_id: &HostId,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + FIXTURE_READY_TIMEOUT;
    loop {
        let settings_ready = window.update(cx, |_, _, app| {
            root.update(app, |root, _| root.right_rail_acceptance_settings_ready())
        })?;
        if settings_ready {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("等待隔离验收设置加载超时").into());
        }
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }

    loop {
        let request = window.update(cx, |_, _, app| {
            root.update(app, |root, root_cx| {
                root.request_right_rail_acceptance_fixture_connection(fixture_host_id, root_cx)
            })
        })?;
        match request {
            Ok(true) => break,
            Ok(false) => {}
            Err(message) => return Err(io::Error::other(message).into()),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("隔离 fixture 主机未能加载到连接面板").into());
        }
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }

    loop {
        let ready = window.update(cx, |_, _, app| {
            root.update(app, |root, _| {
                root.right_rail_acceptance_fixture_ready(fixture_host_id)
            })
        })?;
        match ready {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(message) => return Err(io::Error::other(message).into()),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "隔离 SSH fixture 未在时限内成为活动 pane，或尚无真实终端快照",
            )
            .into());
        }
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }
}

/// Waits for Win32's asynchronous resize to reach the requested GPUI logical client size without showing or activating the window.
///
/// @author kongweiguang
async fn wait_for_window_size(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    requested_size: Option<(f32, f32)>,
) -> Result<(), Box<dyn Error>> {
    let Some((requested_width, requested_height)) = requested_size else {
        return Ok(());
    };
    let deadline = Instant::now() + WINDOW_RESIZE_TIMEOUT;
    loop {
        let (visible, active, bounds) = window.update(cx, |_, window, _| {
            (
                window.is_visible(),
                window.is_window_active(),
                window.bounds(),
            )
        })?;
        if visible || active {
            window.update(cx, |_, _, _| {
                isolation::capture()
                    .and_then(|evidence| evidence.validate_window_state(visible, active))
            })??;
        }
        let actual_width = bounds.size.width.as_f32();
        let actual_height = bounds.size.height.as_f32();
        if (actual_width - requested_width).abs() <= 1.0
            && (actual_height - requested_height).abs() <= 1.0
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "GPUI 窗口尺寸未生效：请求 {:.0}x{:.0} 逻辑像素，实测 {:.0}x{:.0}",
                requested_width, requested_height, actual_width, actual_height
            ))
            .into());
        }
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }
}

/// Capture three themes and right-rail panels via production Root actions, keeping requested size and measured window size as separate measures.
/// Controlled file preparation reuses the composition root's shared services, avoiding a separate acceptance executor or bypassing production file ports.
/// After tool operations, also accept custom save and Tab isolation and restore settings, avoiding layout drafts polluting earlier theme comparisons.
/// Submodes explicitly mark visual, full functional, or SFTP functional scope; each selected flow keeps all original checks.
/// Log-specific env switches apply only in functional submodes and are separately marked in receipts, avoiding unrelated sampling and Agent port blocking layout regression.
/// Tunnel-specific switches likewise apply only to functional mode, preserving the default full acceptance flow.
/// Container specialty runs only in screenshot mode and registers its scope separately, not depending on other tools' sampling and interaction.
/// Snippet specialty applies only to screenshot mode and marks scope independently, not replacing full acceptance of other tools.
/// First wait for the hidden window's native draw target to match the actual viewport, then sample state and frames.
///
/// @author kongweiguang
async fn capture_right_rail(
    cx: &mut AsyncApp,
    root: Entity<RootView>,
    window: AnyWindowHandle,
    capture: RightRailCaptureContext,
    services: kerminal_ui::AppServices,
) -> Result<(), Box<dyn Error>> {
    let output_directory = &capture.output_directory;
    let fixture_config_source = &capture.fixture_config_source;
    let fixture_host_id = &capture.fixture_host_id;
    let requested_window_width = capture.requested_window_width;
    let requested_window_height = capture.requested_window_height;
    let requested_bounds_size = capture.requested_bounds_size;
    let restart_requested = capture.transfer_restart.is_some();
    wait_for_window_size(cx, window, requested_bounds_size).await?;
    let (surface_width, surface_height) = window.update(cx, |_, window, _| {
        let bounds = window.bounds();
        (bounds.size.width.as_f32(), bounds.size.height.as_f32())
    })?;
    if !surface_width.is_finite()
        || !surface_height.is_finite()
        || surface_width < 1.0
        || surface_height < 1.0
    {
        return Err(io::Error::other("右栏验收窗口逻辑尺寸无效").into());
    }
    crate::settings_acceptance::prepare_capture_surface_for_title(
        cx,
        window,
        surface_width.round() as u32,
        surface_height.round() as u32,
        "Kerminal Right Rail Acceptance",
    )
    .await?;
    wait_for_window_size(cx, window, requested_bounds_size).await?;
    if capture.agent_continuity_only {
        return capture_agent_continuity_only(cx, &root, window, &capture).await;
    }
    if !matches!(
        &capture.transfer_restart,
        Some(functional_transfer_restart::Phase::Verify(_))
    ) {
        wait_for_fixture_connection(cx, &root, window, fixture_host_id).await?;
    }
    let mut themes = Vec::with_capacity(RIGHT_RAIL_THEMES.len());
    let tmux_only =
        capture.capture_only && std::env::var_os("KERMINAL_RIGHT_RAIL_TMUX_ONLY").is_some();
    let snippets_only =
        capture.capture_only && std::env::var_os("KERMINAL_RIGHT_RAIL_SNIPPETS_ONLY").is_some();
    let containers_only =
        capture.capture_only && std::env::var_os("KERMINAL_RIGHT_RAIL_CONTAINERS_ONLY").is_some();
    if u8::from(tmux_only) + u8::from(snippets_only) + u8::from(containers_only) > 1 {
        return Err(io::Error::other("右栏专项验收只能指定一个工具").into());
    }
    let tmux_presentations = if tmux_only {
        tmux_presentation::capture_themes(cx, &root, window, &capture).await?
    } else {
        Vec::new()
    };
    let container_presentations = if containers_only {
        container_presentation::capture_themes(cx, &root, window, &capture).await?
    } else {
        Vec::new()
    };
    if !tmux_only
        && !containers_only
        && !capture.functional_only
        && !capture.sftp_functional_only
        && !restart_requested
    {
        for (mode, theme_name) in RIGHT_RAIL_THEMES {
            themes.push(capture_theme(cx, &root, window, &capture, mode, theme_name).await?);
        }
    }
    if !tmux_only
        && !containers_only
        && !capture.functional_only
        && !capture.sftp_functional_only
        && !restart_requested
        && themes[0].baseline.pixel_sha256 == themes[1].baseline.pixel_sha256
    {
        return Err(io::Error::other("浅色和深色主题的基线截图完全相同").into());
    }
    let mut functional = Vec::new();
    let logs_only =
        capture.functional_only && std::env::var_os("KERMINAL_RIGHT_RAIL_LOGS_ONLY").is_some();
    let ports_only =
        capture.functional_only && std::env::var_os("KERMINAL_RIGHT_RAIL_PORTS_ONLY").is_some();
    if let Some(phase) = &capture.transfer_restart {
        functional_transfer_restart::run(
            cx,
            &root,
            window,
            &capture,
            &mut functional,
            &services,
            phase,
        )
        .await?;
    } else if capture.sftp_functional_only {
        functional.extend(functional::run_sftp_only(cx, &root, window, &capture, &services).await?);
    } else if logs_only {
        functional_logs::run(cx, &root, window, &capture, &mut functional).await?;
    } else if ports_only {
        functional_forwarding::run(cx, &root, window, &capture, &mut functional, &services).await?;
    } else if !capture.capture_only {
        let shell_first = std::env::var_os("KERMINAL_RIGHT_RAIL_SHELL_FIRST").is_some();
        if shell_first {
            shell::run(cx, &root, window, &capture, &mut functional).await?;
        }
        functional.extend(functional::run(cx, &root, window, &capture, &services).await?);
        if !shell_first {
            shell::run(cx, &root, window, &capture, &mut functional).await?;
        }
    }
    if !restart_requested {
        window.update(cx, |_, window, app| {
            root.update(app, |root, root_cx| {
                root.close_right_rail_acceptance_panels(window, root_cx);
            });
        })?;
    }

    let (window_visible, window_active, window_width, window_height, native_isolation) =
        capture_window_evidence(cx, window, requested_bounds_size).await?;

    let report = AcceptanceReport {
        schema_version: 6,
        capture_mode: if matches!(
            &capture.transfer_restart,
            Some(functional_transfer_restart::Phase::Prepare)
        ) {
            "native_transfer_restart_prepare"
        } else if matches!(
            &capture.transfer_restart,
            Some(functional_transfer_restart::Phase::Verify(_))
        ) {
            "native_transfer_restart_verify"
        } else if containers_only {
            "native_containers_compose_yaml_and_menus_three_themes_read_only"
        } else if snippets_only {
            "native_snippet_refresh_preview_cancel_and_three_theme_layout"
        } else if tmux_only {
            "native_tmux_refresh_and_static_quickref_three_themes"
        } else if capture.sftp_functional_only {
            "native_sftp_functional_actions_without_theme_capture"
        } else if logs_only {
            "native_command_history_actions_and_three_theme_layout"
        } else if ports_only {
            "native_ssh_tunnel_actions_and_three_theme_layout"
        } else if capture.capture_only {
            "native_panels_menus_dialogs_and_target_bound_states_without_functional_writes"
        } else if capture.functional_only {
            "native_functional_actions_without_theme_capture"
        } else {
            "root_actions_native_keyboard_panels_dialogs_and_target_bound_states_without_os_input"
        },
        capture_backend: "native_window_render_to_image",
        config_directory: capture.config_directory.to_string_lossy().into_owned(),
        fixture_config_source: fixture_config_source.to_string_lossy().into_owned(),
        fixture_host_id: capture.fixture_host_id.as_str().to_owned(),
        fixture_host_key_policy: "existing_known_hosts_or_automatic_trust_with_best_effort_record",
        window_size_unit: "gpui_logical_pixels",
        window_size_source: if requested_window_width.is_some() || requested_window_height.is_some()
        {
            "explicit_logical_dimensions_centered_on_primary_display"
        } else {
            "first_run_window_bounds"
        },
        requested_window_width,
        requested_window_height,
        window_visible,
        window_active,
        native_isolation,
        window_width,
        window_height,
        functional,
        themes,
        tmux_presentations,
        container_presentations,
    };
    let bytes = serde_json::to_vec_pretty(&report)?;
    fs::write(output_directory.join("report.json"), bytes)?;
    Ok(())
}

/// Local Agent continuity acceptance only: samples no theme, accesses no fixture network target, runs only production Root continuity cases,
/// then persists in the same window/isolation evidence format as other modes, avoiding reports missing native window facts.
///
/// @author kongweiguang
async fn capture_agent_continuity_only(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
) -> Result<(), Box<dyn Error>> {
    let mut functional = Vec::new();
    functional_agent::run_local_agent_continuity_flow(cx, root, window, capture, &mut functional)
        .await?;
    window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.close_right_rail_acceptance_panels(window, root_cx);
        });
    })?;
    let (window_visible, window_active, window_width, window_height, native_isolation) =
        capture_window_evidence(cx, window, capture.requested_bounds_size).await?;
    let report = AcceptanceReport {
        schema_version: 6,
        capture_mode: LOCAL_AGENT_CAPTURE_MODE,
        capture_backend: "native_window_render_to_image",
        config_directory: capture.config_directory.to_string_lossy().into_owned(),
        fixture_config_source: capture.config_directory.to_string_lossy().into_owned(),
        fixture_host_id: capture.fixture_host_id.as_str().to_owned(),
        fixture_host_key_policy: "not_applicable_local_profile_without_remote_fixture",
        window_size_unit: "gpui_logical_pixels",
        window_size_source: if capture.requested_window_width.is_some()
            || capture.requested_window_height.is_some()
        {
            "explicit_logical_dimensions_centered_on_primary_display"
        } else {
            "first_run_window_bounds"
        },
        requested_window_width: capture.requested_window_width,
        requested_window_height: capture.requested_window_height,
        window_visible,
        window_active,
        native_isolation,
        window_width,
        window_height,
        functional,
        themes: Vec::new(),
        tmux_presentations: Vec::new(),
        container_presentations: Vec::new(),
    };
    let bytes = serde_json::to_vec_pretty(&report)?;
    fs::write(capture.output_directory.join("report.json"), bytes)?;
    Ok(())
}

/// Summarize window visibility, active state, logical size, and isolation evidence, sharing one size check across both capture modes.
///
/// @author kongweiguang
async fn capture_window_evidence(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    requested_bounds_size: Option<(f32, f32)>,
) -> Result<(bool, bool, f32, f32, isolation::DesktopIsolationEvidence), Box<dyn Error>> {
    let (window_visible, window_active, window_width, window_height, native_isolation) =
        window.update(cx, |_, window, _| {
            let bounds = window.bounds();
            Ok::<_, io::Error>((
                window.is_visible(),
                window.is_window_active(),
                bounds.size.width.as_f32(),
                bounds.size.height.as_f32(),
                isolation::capture()?,
            ))
        })??;
    if !window_width.is_finite()
        || !window_height.is_finite()
        || window_width <= 0.0
        || window_height <= 0.0
    {
        return Err(io::Error::other("验收窗口返回无效尺寸").into());
    }
    native_isolation.validate_window_state(window_visible, window_active)?;
    if let Some((requested_width, requested_height)) = requested_bounds_size
        && ((window_width - requested_width).abs() > 1.0
            || (window_height - requested_height).abs() > 1.0)
    {
        return Err(io::Error::other(format!(
            "右栏截图期间 GPUI 窗口尺寸偏离请求：请求 {:.0}x{:.0}，实测 {:.0}x{:.0}",
            requested_width, requested_height, window_width, window_height
        ))
        .into());
    }
    Ok((
        window_visible,
        window_active,
        window_width,
        window_height,
        native_isolation,
    ))
}

/// Opens the actual owning panel before its dialog so layout and target state match the visible production entry point.
/// Waiting for semantic readiness prevents loading states from being mistaken for a usable form.
/// Compact drawer ownership is checked after its first rendered layout rather than against the previous frame.
///
/// @author kongweiguang
async fn activate_dialog_tool(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tool: ToolRailToolId,
    fixture_host_id: &HostId,
    tool_name: &'static str,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.activate_right_rail_tool_for_acceptance(tool, window, root_cx);
        })
    })?;
    let _ = frame_signature(cx, window)?;
    let selected = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_active_tool() == Some(tool)
    })?;
    if !selected {
        return Err(io::Error::other(format!("弹框所属工具 {tool_name} 未能激活")).into());
    }
    wait_for_panel_readiness(cx, root, window, tool, fixture_host_id, tool_name).await
}

/// Each theme independently verifies real panels and popups; SFTP path and bookmark inline geometry are also checked per theme.
/// Snippet specialty produces real interaction evidence separately; full acceptance still keeps all assertions for other tools.
/// Wait separately for pixel stability and delayed focus; never fake production window readiness by forcing focus or old frames.
///
/// @author kongweiguang
async fn capture_theme(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    mode: ThemeMode,
    theme_name: &'static str,
) -> Result<ThemeCaptureRecord, Box<dyn Error>> {
    let output_directory = &capture.output_directory;
    let fixture_host_id = &capture.fixture_host_id;
    let remote_sftp_directory = capture.remote_sftp_directory.as_str();
    let window_appearance = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.close_right_rail_acceptance_panels(window, root_cx);
            root.set_right_rail_acceptance_theme(mode, root_cx);
        });
        format!("{:?}", window.appearance())
    })?;
    let baseline_file = format!("theme-{theme_name}-baseline.png");
    let baseline = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&baseline_file),
        None,
        "theme baseline",
    )
    .await?;
    if capture.capture_only && std::env::var_os("KERMINAL_RIGHT_RAIL_SNIPPETS_ONLY").is_some() {
        let snippet_feedback = snippet_feedback::run(cx, root, window, capture, theme_name).await?;
        return Ok(ThemeCaptureRecord {
            mode: theme_name,
            window_appearance,
            baseline,
            panels: Vec::new(),
            states: Vec::new(),
            dialogs: Vec::new(),
            menus: Vec::new(),
            snippet_feedback,
        });
    }
    let mut panels = Vec::with_capacity(RIGHT_RAIL_TOOLS.len());
    let mut menus = Vec::new();
    let mut tmux_collapsed_signatures = None;
    for (tool, tool_name) in RIGHT_RAIL_TOOLS {
        window.update(cx, |_, window, app| {
            root.update(app, |root, root_cx| {
                root.activate_right_rail_tool_for_acceptance(tool, window, root_cx);
            })
        })?;
        // Compact visibility belongs to the rendered projection, so assert it only after layout has mounted the drawer.
        let _ = frame_signature(cx, window)?;
        let selected = window.update(cx, |_, _, app| {
            root.read(app).right_rail_acceptance_active_tool() == Some(tool)
        })?;
        if !selected {
            return Err(io::Error::other(format!(
                "工具 {tool_name} 未通过 Root 激活动作成为当前面板"
            ))
            .into());
        }
        if tool == ToolRailToolId::Sftp {
            navigate_and_wait_for_sftp_directory(
                cx,
                root,
                window,
                fixture_host_id,
                remote_sftp_directory,
            )
            .await?;
            functional_transfers::assert_compact_path_controls(cx, window)?;
        } else {
            wait_for_panel_readiness(cx, root, window, tool, fixture_host_id, tool_name).await?;
        }
        if tool == ToolRailToolId::Containers {
            // The tool's Entity is mounted lazily during render; reset navigation only after readiness.
            window
                .update(cx, |_, _, app| {
                    root.update(app, |root, root_cx| {
                        root.return_right_rail_acceptance_container_list(fixture_host_id, root_cx)
                    })
                })?
                .map_err(io::Error::other)?;
        }
        let file = format!("panel-{theme_name}-{tool_name}.png");
        let (capture, pixel_phases) = wait_for_stable_frame_with_candidates(
            cx,
            window,
            output_directory.join(&file),
            None,
            tool_name,
        )
        .await?;
        if capture.pixel_sha256 == baseline.pixel_sha256 {
            return Err(io::Error::other(format!(
                "{theme_name} 主题下工具 {tool_name} 截图与基线完全相同"
            ))
            .into());
        }
        panels.push(PanelCaptureRecord {
            tool: tool_name,
            file,
            width: capture.width,
            height: capture.height,
            selected,
        });
        if tool == ToolRailToolId::Tmux {
            tmux_collapsed_signatures = Some(pixel_phases);
        }
        // Only open and dismiss existing production menus; no item is selected and no fixture data is changed.
        let menu_specs: &[(&str, &str)] = match tool {
            ToolRailToolId::AgentLauncher => &[("agent-picker", "rr-agent-picker")],
            ToolRailToolId::Sftp => &[
                ("files-bookmarks", "rr-files-bookmarks-1"),
                ("files-view", "rr-files-view-menu"),
                ("files-upload", "rr-files-upload-menu"),
            ],
            ToolRailToolId::System => &[("system-interval", "rr-system-interval")],
            ToolRailToolId::Logs => &[("logs-source", "rr-logs-source")],
            ToolRailToolId::Containers => &[
                ("containers-runtime", "rr-containers-runtime"),
                ("containers-group", "rr-containers-group"),
            ],
            _ => &[],
        };
        for (surface, selector) in menu_specs {
            menus.push(
                menus::capture_menu(
                    cx,
                    window,
                    output_directory,
                    theme_name,
                    surface,
                    surface,
                    selector,
                )
                .await?,
            );
        }
    }

    let snippet_feedback = snippet_feedback::run(cx, root, window, capture, theme_name).await?;

    // Capture the modal-owned snippet flows before target-bound state probes can fail independently.
    let mut snippet_dialogs = Vec::with_capacity(3);
    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::Snippets,
        fixture_host_id,
        "snippets",
    )
    .await?;
    let snippet_manager_open = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_snippet_manager(root_cx)
        })
    })?;
    if !snippet_manager_open {
        return Err(io::Error::other("片段库管理器生产入口未能打开").into());
    }
    let snippet_manager_file = format!("dialog-{theme_name}-snippet-library-manager.png");
    let snippet_manager_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&snippet_manager_file),
        None,
        "snippet library manager",
    )
    .await?;
    if snippet_manager_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(
            io::Error::other(format!("{theme_name} 主题下片段库管理器截图与基线完全相同")).into(),
        );
    }
    dismiss_dialog_with_native_keys(cx, window)?;
    wait_for_acceptance_dialog_closed(cx, root, window, "片段库管理器", |root, root_cx| {
        root.right_rail_acceptance_snippet_manager_closed(root_cx)
    })
    .await?;
    snippet_dialogs.push(DialogCaptureRecord {
        surface: "snippet-library-manager",
        capture: snippet_manager_capture,
        open: snippet_manager_open,
        dismissal: "native_tab_reverse_tab_escape_verified_closed",
    });

    let snippet_editor_open = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_snippet_editor(window, root_cx)
        })
    })?;
    if !snippet_editor_open {
        return Err(io::Error::other("新建片段编辑器生产入口未能打开").into());
    }
    let snippet_editor_file = format!("dialog-{theme_name}-snippet-editor.png");
    let snippet_editor_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&snippet_editor_file),
        None,
        "new snippet editor",
    )
    .await?;
    if snippet_editor_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(io::Error::other(format!(
            "{theme_name} 主题下新建片段编辑器截图与基线完全相同"
        ))
        .into());
    }
    dismiss_dialog_with_native_keys(cx, window)?;
    wait_for_acceptance_dialog_closed(
        cx,
        root,
        window,
        "新建片段编辑器",
        |root, root_cx| root.right_rail_acceptance_snippet_editor_closed(root_cx),
    )
    .await?;
    snippet_dialogs.push(DialogCaptureRecord {
        surface: "new-snippet-editor",
        capture: snippet_editor_capture,
        open: snippet_editor_open,
        dismissal: "native_tab_reverse_tab_escape_verified_closed",
    });
    snippet_dialogs.push(snippet_import::capture(cx, root, window, capture, theme_name).await?);

    let mut states = Vec::with_capacity(5);
    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::System,
        fixture_host_id,
        "system",
    )
    .await?;
    for (page, surface) in [
        ("resources", "system-resources"),
        ("processes", "system-processes"),
    ] {
        window
            .update(cx, |_, _, app| {
                root.update(app, |root, root_cx| {
                    root.select_right_rail_acceptance_system_page(page, fixture_host_id, root_cx)
                })
            })?
            .map_err(io::Error::other)?;
        wait_for_acceptance_state(cx, root, window, surface, |root, root_cx| {
            root.right_rail_acceptance_system_page_ready(page, fixture_host_id, root_cx)
        })
        .await?;
        states.push(
            capture_state(
                cx,
                window,
                output_directory,
                &baseline.pixel_sha256,
                StateCaptureMetadata {
                    theme_name,
                    surface,
                    host_id: fixture_host_id.as_str().to_owned(),
                    target_id: None,
                    interaction: "acceptance_page_selection_and_production_snapshot",
                },
            )
            .await?,
        );
    }

    container_presentation::capture_container_states(
        cx,
        root,
        window,
        capture,
        theme_name,
        &baseline.pixel_sha256,
        (&mut states, &mut menus),
    )
    .await?;

    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::Tmux,
        fixture_host_id,
        "tmux",
    )
    .await?;
    let session_id =
        wait_for_acceptance_value(cx, root, window, "fixture tmux session", |root, root_cx| {
            root.right_rail_acceptance_tmux_session_id(fixture_host_id, root_cx)
        })
        .await?;
    wait_for_acceptance_state(cx, root, window, "tmux session target", |root, root_cx| {
        root.right_rail_acceptance_tmux_session_ready(fixture_host_id, &session_id, root_cx)
    })
    .await?;
    let expanded = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.set_right_rail_acceptance_tmux_session_expanded(
                fixture_host_id,
                &session_id,
                false,
                root_cx,
            )
        })
    })?;
    expanded.map_err(io::Error::other)?;
    tmux_presentation::check_refresh_and_quickref(
        cx,
        root,
        window,
        capture,
        theme_name,
        &baseline.pixel_sha256,
        &session_id,
        &mut states,
    )
    .await?;
    let expanded = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.set_right_rail_acceptance_tmux_session_expanded(
                fixture_host_id,
                &session_id,
                true,
                root_cx,
            )
        })
    })?;
    if !expanded.map_err(io::Error::other)? {
        return Err(io::Error::other("tmux 生产折叠状态未进入展开态").into());
    }
    let tmux_expanded = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(format!("state-{theme_name}-tmux-session-expanded.png")),
        None,
        "tmux expanded session",
    )
    .await?;
    let tmux_collapsed_signatures = tmux_collapsed_signatures
        .ok_or_else(|| io::Error::other("tmux 详情截图缺少同主题折叠面板像素候选"))?;
    if tmux_collapsed_signatures
        .iter()
        .any(|signature| signature == &tmux_expanded.pixel_sha256)
    {
        return Err(io::Error::other(format!(
            "{theme_name} 主题下 tmux session 点击后没有展开可见详情"
        ))
        .into());
    }
    wait_for_acceptance_state(
        cx,
        root,
        window,
        "tmux session target after expansion",
        |root, root_cx| {
            root.right_rail_acceptance_tmux_session_ready(fixture_host_id, &session_id, root_cx)
        },
    )
    .await?;
    states.push(StateCaptureRecord {
        surface: "tmux-session-expanded",
        capture: tmux_expanded,
        host_id: fixture_host_id.as_str().to_owned(),
        target_id: Some(session_id.clone()),
        interaction: "production_tmux_expansion_state_with_pixel_difference",
    });
    let collapsed = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.set_right_rail_acceptance_tmux_session_expanded(
                fixture_host_id,
                &session_id,
                false,
                root_cx,
            )
        })
    })?;
    if collapsed.map_err(io::Error::other)? {
        return Err(io::Error::other("tmux 生产折叠状态未恢复折叠").into());
    }
    wait_for_acceptance_state(
        cx,
        root,
        window,
        "tmux collapsed session target",
        |root, root_cx| {
            root.right_rail_acceptance_tmux_session_ready(fixture_host_id, &session_id, root_cx)
        },
    )
    .await?;
    wait_for_expected_frame_candidates(
        cx,
        window,
        &tmux_collapsed_signatures,
        "tmux collapsed session",
    )
    .await?;

    let opened = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_customizer(window, root_cx)
        })
    })?;
    if !opened {
        return Err(io::Error::other("右栏生产 customizer 打开失败").into());
    }
    let dialog_file = format!("dialog-{theme_name}-tool-rail-customizer.png");
    let dialog_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&dialog_file),
        None,
        "tool rail customizer",
    )
    .await?;
    if dialog_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(
            io::Error::other(format!("{theme_name} 主题下 customizer 截图与基线完全相同")).into(),
        );
    }
    let closed = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.close_right_rail_acceptance_customizer(window, root_cx)
        })
    })?;
    if !closed {
        return Err(io::Error::other("右栏 customizer 未能在截图后关闭").into());
    }

    let mut dialogs = vec![DialogCaptureRecord {
        surface: "tool-rail-customizer",
        capture: dialog_capture,
        open: opened,
        dismissal: "production_close_action",
    }];

    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::AgentLauncher,
        fixture_host_id,
        "agent-launcher",
    )
    .await?;
    let agent_manager_open = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_agent_manager(window, root_cx)
        })
    })?;
    if !agent_manager_open {
        return Err(io::Error::other("Agent 管理器生产入口未能打开").into());
    }
    let agent_manager_file = format!("dialog-{theme_name}-agent-manager.png");
    let agent_manager_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&agent_manager_file),
        None,
        "Agent manager",
    )
    .await?;
    if agent_manager_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(io::Error::other(format!(
            "{theme_name} 主题下 Agent 管理器截图与基线完全相同"
        ))
        .into());
    }
    dismiss_dialog_with_native_keys(cx, window)?;
    wait_for_acceptance_dialog_closed(cx, root, window, "Agent 管理器", |root, _| {
        root.right_rail_acceptance_agent_manager_closed()
    })
    .await?;
    dialogs.push(DialogCaptureRecord {
        surface: "agent-manager",
        capture: agent_manager_capture,
        open: agent_manager_open,
        dismissal: "native_tab_reverse_tab_escape_verified_closed",
    });
    dialogs.extend(snippet_dialogs);

    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::Tmux,
        fixture_host_id,
        "tmux",
    )
    .await?;
    let tmux_create_open = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_tmux_create(window, root_cx)
        })
    })?;
    if !tmux_create_open {
        return Err(io::Error::other("tmux 创建确认生产入口未能打开").into());
    }
    let tmux_create_file = format!("dialog-{theme_name}-tmux-create.png");
    let tmux_create_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&tmux_create_file),
        None,
        "tmux create session",
    )
    .await?;
    if tmux_create_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(io::Error::other(format!(
            "{theme_name} 主题下 tmux 创建弹框截图与基线完全相同"
        ))
        .into());
    }
    dismiss_dialog_with_native_keys(cx, window)?;
    wait_for_acceptance_dialog_closed(cx, root, window, "tmux 创建弹框", |root, root_cx| {
        root.right_rail_acceptance_tmux_create_closed(root_cx)
    })
    .await?;
    dialogs.push(DialogCaptureRecord {
        surface: "tmux-create-session",
        capture: tmux_create_capture,
        open: tmux_create_open,
        dismissal: "native_tab_reverse_tab_escape_verified_closed",
    });

    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::Ports,
        fixture_host_id,
        "ports",
    )
    .await?;
    let forward_add_open = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_forward_add(window, root_cx)
        })
    })?;
    if !forward_add_open {
        return Err(io::Error::other("SSH 隧道新增表单生产入口未能打开").into());
    }
    let forward_add_file = format!("dialog-{theme_name}-forward-add.png");
    let forward_add_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&forward_add_file),
        None,
        "forward add form",
    )
    .await?;
    if forward_add_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(io::Error::other(format!(
            "{theme_name} 主题下 SSH 隧道新增表单截图与基线完全相同"
        ))
        .into());
    }
    dismiss_dialog_with_native_keys(cx, window)?;
    wait_for_acceptance_dialog_closed(
        cx,
        root,
        window,
        "SSH 隧道新增表单",
        |root, root_cx| root.right_rail_acceptance_forward_add_closed(root_cx),
    )
    .await?;
    dialogs.push(DialogCaptureRecord {
        surface: "forward-add",
        capture: forward_add_capture,
        open: forward_add_open,
        dismissal: "native_tab_reverse_tab_escape_verified_closed",
    });

    // SFTP readiness requires the fixture path; mount first, then navigate before checking the exact listing.
    window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.activate_right_rail_tool_for_acceptance(ToolRailToolId::Sftp, window, root_cx);
        })
    })?;
    navigate_and_wait_for_sftp_directory(cx, root, window, fixture_host_id, remote_sftp_directory)
        .await?;
    let file_create_open = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_file_create_directory(window, root_cx)
        })
    })?;
    if !file_create_open {
        return Err(io::Error::other("文件新建目录生产入口未能打开全局弹框").into());
    }
    let file_create_file = format!("dialog-{theme_name}-file-create-directory.png");
    let file_create_capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(&file_create_file),
        None,
        "file create directory",
    )
    .await?;
    if file_create_capture.pixel_sha256 == baseline.pixel_sha256 {
        return Err(io::Error::other(format!(
            "{theme_name} 主题下文件新建目录弹框截图与基线完全相同"
        ))
        .into());
    }
    functional::poll_root(
        cx,
        root,
        window,
        "文件弹框初始关闭按钮焦点",
        |root, window, cx| {
            if root.right_rail_acceptance_file_create_directory_closed(cx) {
                return Err("文件弹框在初始焦点就绪前已关闭".to_owned());
            }
            Ok(root
                .right_rail_acceptance_file_dialog_close_focused(window, cx)
                .then_some(()))
        },
    )
    .await?;
    dismiss_dialog_with_native_keys(cx, window)?;
    wait_for_acceptance_dialog_closed(
        cx,
        root,
        window,
        "文件新建目录弹框",
        |root, root_cx| root.right_rail_acceptance_file_create_directory_closed(root_cx),
    )
    .await?;
    dialogs.push(DialogCaptureRecord {
        surface: "file-create-directory",
        capture: file_create_capture,
        open: file_create_open,
        dismissal: "native_tab_reverse_tab_escape_verified_closed",
    });

    Ok(ThemeCaptureRecord {
        mode: theme_name,
        window_appearance,
        baseline,
        panels,
        states,
        dialogs,
        menus,
        snippet_feedback,
    })
}

/// Exercises Tab, reverse Tab and Escape through the real native window dispatch tree without moving the OS cursor or foreground focus.
/// The caller separately waits for the production overlay owner to be released, so an ignored Escape fails acceptance.
/// Raw key pairs avoid dispatch_keystroke's simulated IME text fallback for Tab.
///
/// @author kongweiguang
fn dismiss_dialog_with_native_keys(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    for key in ["tab", "shift-tab", "escape"] {
        let keystroke = gpui_kit::Keystroke::parse(key)?;
        window.update(cx, |_, window, app| {
            let contexts = window.context_stack();
            let result = window.dispatch_event(
                gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                app,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::KeyUp(gpui_kit::KeyUpEvent { keystroke }),
                app,
            );
            eprintln!(
                "acceptance keyboard key={key} handled={} contexts={contexts:?}",
                !result.propagate
            );
        })?;
        let _ = frame_signature(cx, window)?;
    }
    Ok(())
}

/// Draws and polls Root after close requests because feature and Root overlay events settle asynchronously.
///
/// @author kongweiguang
async fn wait_for_acceptance_dialog_closed<F>(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    surface: &str,
    is_closed: F,
) -> Result<(), Box<dyn Error>>
where
    F: Fn(&RootView, &Context<RootView>) -> bool,
{
    let deadline = Instant::now() + PANEL_FRAME_TIMEOUT;
    loop {
        let closed = window.update(cx, |_, _, app| {
            root.update(app, |root, root_cx| is_closed(root, root_cx))
        })?;
        if closed {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待 {surface} 关闭超时")).into());
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }
}

/// The first frame completes SFTP production lazy assembly first, then navigates the fixture directory and waits for the exact endpoint listing commit.
///
/// @author kongweiguang
async fn navigate_and_wait_for_sftp_directory(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    fixture_host_id: &HostId,
    remote_sftp_directory: &str,
) -> Result<(), Box<dyn Error>> {
    let _ = frame_signature(cx, window)?;
    let navigation = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.navigate_right_rail_acceptance_sftp_directory(
                fixture_host_id,
                remote_sftp_directory,
                root_cx,
            )
        })
    })?;
    navigation.map_err(io::Error::other)?;
    wait_for_acceptance_state(
        cx,
        root,
        window,
        "fixture SFTP directory",
        |root, root_cx| {
            root.right_rail_acceptance_sftp_directory_ready(
                fixture_host_id,
                remote_sftp_directory,
                root_cx,
            )
        },
    )
    .await
}

/// Polls production readiness for the selected fixture target before pixel stability can accept a panel.
///
/// @author kongweiguang
async fn wait_for_panel_readiness(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tool: ToolRailToolId,
    fixture_host_id: &HostId,
    tool_name: &str,
) -> Result<(), Box<dyn Error>> {
    let _ = frame_signature(cx, window)?;
    let deadline = Instant::now() + PANEL_FRAME_TIMEOUT;
    loop {
        let readiness = window.update(cx, |_, _, app| {
            root.update(app, |root, root_cx| {
                if root.right_rail_acceptance_active_tool() != Some(tool) {
                    return Err(format!("{tool_name} 面板已不再是活动工具"));
                }
                root.right_rail_acceptance_panel_ready(tool, fixture_host_id, root_cx)
            })
        })?;
        match readiness {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(message) => {
                return Err(io::Error::other(format!(
                    "读取 {tool_name} 面板就绪状态失败：{message}"
                ))
                .into());
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待 {tool_name} 面板就绪超时")).into());
        }
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }
}

/// Waits for a production-state predicate to become ready while propagating target mismatches as immediate failures.
///
/// @author kongweiguang
async fn wait_for_acceptance_state<F>(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    surface: &str,
    is_ready: F,
) -> Result<(), Box<dyn Error>>
where
    F: Fn(&RootView, &Context<RootView>) -> Result<bool, String>,
{
    let deadline = Instant::now() + PANEL_FRAME_TIMEOUT;
    loop {
        let result = window.update(cx, |_, _, app| {
            root.update(app, |root, root_cx| is_ready(root, root_cx))
        })?;
        match result {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(message) => {
                return Err(
                    io::Error::other(format!("读取 {surface} 验收状态失败：{message}")).into(),
                );
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待 {surface} 验收状态超时")).into());
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }
}

/// Waits for an actual fixture identity to appear; empty service snapshots never get replaced with synthetic UI data.
///
/// @author kongweiguang
async fn wait_for_acceptance_value<T, F>(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    surface: &str,
    read_value: F,
) -> Result<T, Box<dyn Error>>
where
    F: Fn(&RootView, &Context<RootView>) -> Result<Option<T>, String>,
{
    let deadline = Instant::now() + FIXTURE_READY_TIMEOUT;
    loop {
        let result = window.update(cx, |_, _, app| {
            root.update(app, |root, root_cx| read_value(root, root_cx))
        })?;
        match result {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(message) => {
                return Err(
                    io::Error::other(format!("读取 {surface} 验收目标失败：{message}")).into(),
                );
            }
        }
        if Instant::now() >= deadline {
            return Err(
                io::Error::other(format!("隔离 fixture 未提供 {surface}，拒绝使用假目标")).into(),
            );
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(ACCEPTANCE_POLL).await;
    }
}

/// Captures a named right-rail state and rejects a byte-identical closed-window baseline.
///
/// @author kongweiguang
async fn capture_state(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    output_directory: &Path,
    baseline_signature: &str,
    metadata: StateCaptureMetadata,
) -> Result<StateCaptureRecord, Box<dyn Error>> {
    let capture = wait_for_stable_frame(
        cx,
        window,
        output_directory.join(format!(
            "state-{}-{}.png",
            metadata.theme_name, metadata.surface
        )),
        None,
        metadata.surface,
    )
    .await?;
    if capture.pixel_sha256 == baseline_signature {
        return Err(io::Error::other(format!(
            "{} 主题下 {} 与右栏关闭基线完全相同",
            metadata.theme_name, metadata.surface
        ))
        .into());
    }
    Ok(StateCaptureRecord {
        surface: metadata.surface,
        capture,
        host_id: metadata.host_id,
        target_id: metadata.target_id,
        interaction: metadata.interaction,
    })
}

/// Tracks repeated matches against a fixed, already-stable full-frame baseline.
///
/// @author kongweiguang
struct ExpectedFrameRestoration {
    signatures: Vec<String>,
    stable_samples: usize,
}

impl ExpectedFrameRestoration {
    /// Copies only previously accepted baseline phases; later observations cannot widen this set.
    ///
    /// @author kongweiguang
    fn new(signatures: &[String]) -> Self {
        Self {
            signatures: signatures.to_vec(),
            stable_samples: 0,
        }
    }

    /// Counts consecutive whole-frame matches and resets on every pixel signature outside the baseline.
    ///
    /// @author kongweiguang
    fn observe(&mut self, signature: &str) -> bool {
        if self.signatures.iter().any(|expected| expected == signature) {
            self.stable_samples += 1;
        } else {
            self.stable_samples = 0;
        }
        self.stable_samples >= PANEL_STABLE_FRAME_COUNT
    }
}

/// Waits for the exact prior whole-window content, allowing only phases proven stable in its baseline.
///
/// @author kongweiguang
async fn wait_for_expected_frame_candidates(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    expected: &[String],
    surface: &str,
) -> Result<(), Box<dyn Error>> {
    if expected.is_empty() {
        return Err(io::Error::other(format!("{surface} 缺少已验证的全窗像素基线")).into());
    }
    let deadline = Instant::now() + PANEL_FRAME_TIMEOUT;
    let mut restoration = ExpectedFrameRestoration::new(expected);
    loop {
        let signature = frame_signature(cx, window)?;
        if restoration.observe(&signature) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待 {surface} 恢复到已验证基线帧超时")).into());
        }
        cx.background_executor().timer(PANEL_FRAME_POLL).await;
    }
}

/// Tracks only the two known complete pixel phases caused by a focused input caret.
/// A third phase starts a fresh run, so unrelated animation or loading cannot be hidden.
///
/// @author kongweiguang
#[derive(Default)]
struct StableFrameCandidates {
    signatures: Vec<String>,
    stable_samples: usize,
}

impl StableFrameCandidates {
    /// The first frame establishes a baseline; recurring samples from either known phase advance stability.
    /// The second phase's first appearance is not recurrence, and a third phase replaces both candidates.
    ///
    /// @author kongweiguang
    fn observe(&mut self, signature: &str) -> bool {
        if self.signatures.is_empty() {
            self.signatures.push(signature.to_owned());
        } else if self.contains(signature) {
            self.stable_samples += 1;
        } else if self.signatures.len() < PANEL_MAX_FRAME_PHASES {
            self.signatures.push(signature.to_owned());
        } else {
            self.signatures.clear();
            self.signatures.push(signature.to_owned());
            self.stable_samples = 0;
        }
        self.is_stable()
    }

    /// Confirms the exact saved frame is one of the renderer phases that converged before capture.
    ///
    /// @author kongweiguang
    fn contains(&self, signature: &str) -> bool {
        self.signatures
            .iter()
            .any(|candidate| candidate == signature)
    }

    /// Allows a saved image only after convergence and only for one of the two observed pixel phases.
    ///
    /// @author kongweiguang
    fn accepts_saved_capture(&self, signature: &str) -> bool {
        self.is_stable() && self.contains(signature)
    }

    /// Requires two observations after the initial baseline, preserving the existing stability threshold.
    ///
    /// @author kongweiguang
    fn is_stable(&self) -> bool {
        self.stable_samples >= PANEL_STABLE_FRAME_COUNT
    }
}

/// Requires recurring complete renderer frames after business readiness, allowing the focused input's two cursor phases.
/// Every pixel must belong to those two candidates; unrelated animation or loading resets the run.
///
/// @author kongweiguang
async fn wait_for_stable_frame(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    path: PathBuf,
    initial_frame: Option<String>,
    surface: &str,
) -> Result<CaptureRecord, Box<dyn Error>> {
    let (capture, _) =
        wait_for_stable_frame_with_candidates(cx, window, path, initial_frame, surface).await?;
    Ok(capture)
}

/// The activity first-frame screenshot allows the main window to be visible/active on a proven private desktop, still requiring the same stable frame and pixel digest.
///
/// @author kongweiguang
async fn wait_for_stable_frame_visible(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    path: PathBuf,
    initial_frame: Option<String>,
    surface: &str,
) -> Result<CaptureRecord, Box<dyn Error>> {
    let (capture, _) = wait_for_stable_frame_with_candidates_and_validation(
        cx,
        window,
        path,
        initial_frame,
        surface,
        true,
    )
    .await?;
    Ok(capture)
}

/// Returns the exact phases that stabilized the saved frame so state restoration can match only that baseline.
///
/// @author kongweiguang
async fn wait_for_stable_frame_with_candidates(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    path: PathBuf,
    initial_frame: Option<String>,
    surface: &str,
) -> Result<(CaptureRecord, Vec<String>), Box<dyn Error>> {
    wait_for_stable_frame_with_candidates_and_validation(
        cx,
        window,
        path,
        initial_frame,
        surface,
        false,
    )
    .await
}

/// Hidden sampling and activity sampling share the same stable frame loop, differing only in the isolation check allowing visible windows.
///
/// @author kongweiguang
async fn wait_for_stable_frame_with_candidates_and_validation(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    path: PathBuf,
    initial_frame: Option<String>,
    surface: &str,
    allow_visible: bool,
) -> Result<(CaptureRecord, Vec<String>), Box<dyn Error>> {
    let deadline = Instant::now() + PANEL_FRAME_TIMEOUT;
    let mut first_panel_frame = None;
    let mut content_ready = initial_frame.is_none();
    let mut frame_candidates = StableFrameCandidates::default();

    loop {
        let frame = if allow_visible {
            frame_signature_visible(cx, window)?
        } else {
            frame_signature(cx, window)?
        };
        if let Some(initial_frame) = initial_frame.as_ref() {
            match first_panel_frame.as_ref() {
                Some(first_panel_frame) if frame != *first_panel_frame => content_ready = true,
                None if frame != *initial_frame => first_panel_frame = Some(frame.clone()),
                _ => {}
            }
        }

        if content_ready && frame_candidates.observe(&frame) {
            let capture = if allow_visible {
                save_frame_visible(cx, window, path.clone())?
            } else {
                save_frame(cx, window, path.clone())?
            };
            if frame_candidates.accepts_saved_capture(&capture.pixel_sha256) {
                let (logical_width, logical_height, scale_factor) =
                    window.update(cx, |_, window, _| {
                        let bounds = window.bounds();
                        (
                            bounds.size.width.as_f32(),
                            bounds.size.height.as_f32(),
                            window.scale_factor(),
                        )
                    })?;
                let expected_width = logical_width * scale_factor;
                let expected_height = logical_height * scale_factor;
                if (capture.width as f32 - expected_width).abs() > 1.0
                    || (capture.height as f32 - expected_height).abs() > 1.0
                {
                    return Err(io::Error::other(format!(
                            "{surface} renderer 尺寸与 GPUI 窗口不匹配：窗口 {:.0}x{:.0} 逻辑像素、scale {:.2}，截图 {}x{} 像素",
                            logical_width,
                            logical_height,
                            scale_factor,
                            capture.width,
                            capture.height
                        ))
                        .into());
                }
                return Ok((capture, frame_candidates.signatures));
            }
            frame_candidates.observe(&capture.pixel_sha256);
        }

        if Instant::now() >= deadline {
            let reason = if initial_frame.is_some() && first_panel_frame.is_none() {
                "面板未能渲染首屏"
            } else if !content_ready {
                "面板仍停留在初始内容"
            } else {
                "面板帧未能稳定"
            };
            if allow_visible {
                save_frame_visible(cx, window, path.with_extension("unstable-before.png"))?;
            } else {
                save_frame(cx, window, path.with_extension("unstable-before.png"))?;
            }
            cx.background_executor().timer(PANEL_FRAME_POLL).await;
            if allow_visible {
                save_frame_visible(cx, window, path.with_extension("unstable-after.png"))?;
            } else {
                save_frame(cx, window, path.with_extension("unstable-after.png"))?;
            }
            return Err(io::Error::other(format!("等待 {surface} 稳定超时（{reason}）")).into());
        }
        cx.background_executor().timer(PANEL_FRAME_POLL).await;
    }
}

#[cfg(test)]
#[path = "../unit/right_rail_frame_stability.rs"]
mod frame_stability_tests;

/// Compare the actual raster with the current logical viewport, avoiding treating the offscreen GPU's initial 1x1 target as a valid stable frame.
///
/// @author kongweiguang
fn validate_capture_viewport(window: &gpui::Window, width: u32, height: u32) -> io::Result<()> {
    let viewport = window.viewport_size();
    let scale = window.scale_factor();
    let expected_width = viewport.width.as_f32() * scale;
    let expected_height = viewport.height.as_f32() * scale;
    if !scale.is_finite()
        || scale <= 0.0
        || !expected_width.is_finite()
        || !expected_height.is_finite()
        || expected_width < 1.0
        || expected_height < 1.0
        || width != expected_width.round() as u32
        || height != expected_height.round() as u32
    {
        return Err(io::Error::other(format!(
            "原生截图与视口不匹配：预期={expected_width:.3}x{expected_height:.3}，实测={width}x{height}，scale={scale}"
        )));
    }
    Ok(())
}

/// Sample the current window pixel digest from the native renderer; stability wait and final screenshot use the same frame evidence source.
/// A hidden HWND has no visible frame loop; after drawing, explicitly deliver Kit's next-frame callback so production focus transfer matches visible windows.
/// Check platform state immediately after each sample; on unexpected activation stop the current step instead of waiting for the whole screenshot batch.
///
/// @author kongweiguang
fn frame_signature(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
) -> Result<String, Box<dyn Error>> {
    frame_signature_with_validation(cx, window_handle, false)
}

/// Activity acceptance allows the main window to be visible/active on a proven private desktop, still reusing the same first-frame draw and pixel digest.
///
/// @author kongweiguang
fn frame_signature_visible(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
) -> Result<String, Box<dyn Error>> {
    frame_signature_with_validation(cx, window_handle, true)
}

/// Hidden sampling and activity sampling share the same draw/screenshot path, differing only in the isolation check allowing visible windows.
///
/// @author kongweiguang
fn frame_signature_with_validation(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
    allow_visible: bool,
) -> Result<String, Box<dyn Error>> {
    let signature = window_handle.update(cx, |_, window, app| {
        let visible = window.is_visible();
        let active = window.is_window_active();
        let isolation = isolation::capture()?;
        if allow_visible {
            isolation.validate_activity_window_state(visible, active)?;
        } else {
            isolation.validate_window_state(visible, active)?;
        }
        let clear = window.draw(app);
        clear.clear(app);
        if window.simulate_next_frame(app) > 0 {
            let clear = window.draw(app);
            clear.clear(app);
        }
        let image = window.render_to_image().map_err(io::Error::other)?;
        validate_capture_viewport(window, image.width(), image.height())?;
        if !image
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
        {
            return Err(io::Error::other("原生 renderer 返回全透明截图"));
        }
        Ok::<_, io::Error>(kerminal_infrastructure::encode_lower_hex(&Sha256::digest(
            image.as_raw(),
        )))
    })??;
    Ok(signature)
}

/// Force render and save the final acceptance frame; frames not matching the current viewport or fully transparent are not success evidence.
///
/// @author kongweiguang
fn save_frame(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
    path: PathBuf,
) -> Result<CaptureRecord, Box<dyn Error>> {
    save_frame_with_validation(cx, window_handle, path, false)
}

/// The activity first-frame screenshot allows the main window to be visible/active on a proven private desktop, still saving the same pixel digest.
///
/// @author kongweiguang
fn save_frame_visible(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
    path: PathBuf,
) -> Result<CaptureRecord, Box<dyn Error>> {
    save_frame_with_validation(cx, window_handle, path, true)
}

/// Hidden sampling and activity sampling share the same render/save path, differing only in the isolation check allowing visible windows.
///
/// @author kongweiguang
fn save_frame_with_validation(
    cx: &mut AsyncApp,
    window_handle: AnyWindowHandle,
    path: PathBuf,
    allow_visible: bool,
) -> Result<CaptureRecord, Box<dyn Error>> {
    let file = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "截图文件名无效"))?
        .to_owned();
    let capture = window_handle.update(cx, |_, window, app| {
        let visible = window.is_visible();
        let active = window.is_window_active();
        let isolation = isolation::capture()?;
        if allow_visible {
            isolation.validate_activity_window_state(visible, active)?;
        } else {
            isolation.validate_window_state(visible, active)?;
        }
        let clear = window.draw(app);
        clear.clear(app);
        let image = window.render_to_image().map_err(io::Error::other)?;
        let width = image.width();
        let height = image.height();
        validate_capture_viewport(window, width, height)?;
        if !image
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
        {
            return Err(io::Error::other("原生 renderer 返回全透明截图"));
        }
        let pixel_sha256 =
            kerminal_infrastructure::encode_lower_hex(&Sha256::digest(image.as_raw()));
        image.save(&path).map_err(io::Error::other)?;
        Ok::<_, io::Error>((width, height, pixel_sha256))
    })??;
    Ok(CaptureRecord {
        file,
        width: capture.0,
        height: capture.1,
        pixel_sha256: capture.2,
    })
}

/// Async UI tasks set the primary failure cause only once, keeping the first receipt that locates the issue.
///
/// @author kongweiguang
fn set_failure(failure: &Mutex<Option<String>>, message: String) {
    let mut slot = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = Some(message);
    }
}

#[cfg(test)]
#[path = "../unit/right_rail_acceptance_args.rs"]
mod option_tests;

#[cfg(test)]
#[path = "../unit/right_rail_acceptance_outcome.rs"]
mod outcome_tests;

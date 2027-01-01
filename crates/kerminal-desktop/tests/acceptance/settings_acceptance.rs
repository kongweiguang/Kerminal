//! Hidden native-window acceptance for the production Settings modal and its controls.
//!
//! @author kongweiguang

use std::{
    error::Error,
    ffi::OsStr,
    fs, io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use gpui::{App, Bounds, ElementId, WindowBounds, px, size};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, AsyncApp, Entity, FocusHandle, InputEvent, Keystroke,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollDelta, ScrollEvent,
    TitlebarOptions, TouchPhase, WindowBackgroundAppearance, WindowOptions, component::TitleBar,
    point,
};
use kerminal_application::preferences::{
    InterfaceDensity, TerminalKeywordHighlightMatchMode, TerminalKeywordHighlightRule, ThemeMode,
};
use kerminal_ui::{RootView, SettingsAcceptanceState};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{composition::DesktopComposition, runtime::ApplicationRuntime};

#[path = "settings_acceptance/app_theme.rs"]
mod app_theme;
#[path = "settings_acceptance/keywords.rs"]
mod keywords;
#[path = "settings_acceptance/local_hosts.rs"]
mod local_hosts;
#[path = "settings_acceptance/mcp.rs"]
mod mcp;
#[path = "settings_acceptance/profiles.rs"]
mod profiles;
#[path = "settings_acceptance/shortcuts.rs"]
mod shortcuts;
#[path = "settings_acceptance/suggestions.rs"]
mod suggestions;
#[path = "settings_acceptance/sync.rs"]
mod sync;
#[path = "settings_acceptance/terminal.rs"]
mod terminal;
#[path = "settings_acceptance/workbench.rs"]
mod workbench;
pub(crate) use workbench::prepare_capture_surface_for_title;

const READY_TIMEOUT: Duration = Duration::from_secs(45);
const ACTION_TIMEOUT: Duration = Duration::from_secs(20);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(12);
const WINDOW_RESIZE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(120);
const DEFAULT_WIDTH: u32 = 1440;
const DEFAULT_HEIGHT: u32 = 900;
const MIN_WIDTH: u32 = 800;
const MAX_WIDTH: u32 = 3840;
const MIN_HEIGHT: u32 = 600;
const MAX_HEIGHT: u32 = 2160;
const REPORT_FILE: &str = "report.json";
/// Verify platform default shortcuts for opening settings and a new tab, consistent with `preferences/settings/keybindings.rs`.
#[cfg(target_os = "macos")]
const OPEN_SETTINGS_SHORTCUT: &str = "cmd-,";
#[cfg(not(target_os = "macos"))]
const OPEN_SETTINGS_SHORTCUT: &str = "ctrl-alt-s";
#[cfg(target_os = "macos")]
const NEW_TAB_SHORTCUT: &str = "cmd-shift-t";
#[cfg(not(target_os = "macos"))]
const NEW_TAB_SHORTCUT: &str = "ctrl-shift-t";

const SETTINGS_PAGES: [(&str, &str); 12] = [
    ("appearance", "appearance"),
    ("terminal", "terminal"),
    ("profiles", "profiles"),
    ("keywords", "keywords"),
    ("suggestions", "suggestions"),
    ("sftp", "sftp"),
    ("external-launch", "external-launch"),
    ("mcp", "mcp"),
    ("sync", "sync"),
    ("desktop", "desktop"),
    ("shortcuts", "shortcuts"),
    ("about", "about"),
];

const THEMES: [(ThemeMode, &str, &str); 3] = [
    (ThemeMode::Light, "light", "theme-light"),
    (ThemeMode::Dark, "dark", "theme-dark"),
    (ThemeMode::System, "system", "theme-system"),
];

#[derive(Default)]
struct AcceptanceOptions {
    output_directory: Option<PathBuf>,
    width: Option<u32>,
    height: Option<u32>,
}

struct AcceptanceContext {
    output_directory: PathBuf,
    width: u32,
    height: u32,
    sync_fixture: sync::SyncFixture,
    mcp_port_reservation: Arc<Mutex<Option<std::net::TcpListener>>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AcceptanceReport {
    schema_version: u32,
    capture_mode: &'static str,
    capture_backend: &'static str,
    native_isolation: crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
    config_directory: String,
    window_visible: bool,
    window_active: bool,
    window_width: f32,
    window_height: f32,
    settings_modal_generation: u64,
    language_escape_check: LanguageEscapeCheck,
    themes: Vec<ThemeCapture>,
    disclosure_checks: Vec<SettingCheck>,
    density_checks: Vec<SettingCheck>,
    terminal_checks: Vec<SettingCheck>,
    shortcut_checks: Vec<SettingCheck>,
    keyword_rule_check: SettingCheck,
    keyword_lifecycle_checks: Vec<KeywordLifecycleCheck>,
    keyword_adjustment_checks: Vec<SettingCheck>,
    sync_checks: Vec<SettingCheck>,
    mcp_checks: Vec<SettingCheck>,
    profile_checks: Vec<SettingCheck>,
    profile_host_checks: Vec<SettingCheck>,
    screenshots: Vec<CaptureRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ThemeCapture {
    requested_mode: &'static str,
    persisted_mode: &'static str,
    window_appearance: String,
    effective_theme: String,
    pages: Vec<PageCapture>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PageCapture {
    page_id: &'static str,
    navigation_selector: String,
    observed_page_id: &'static str,
    settings_ready: bool,
    capture: CaptureRecord,
    bottom_capture: CaptureRecord,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CaptureRecord {
    file: String,
    width: u32,
    height: u32,
    pixel_sha256: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingCheck {
    action: &'static str,
    passed: bool,
    expected: String,
    observed: String,
    capture: Option<CaptureRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeywordLifecycleCheck {
    action: &'static str,
    passed: bool,
    expected: String,
    observed: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LanguageEscapeCheck {
    action: &'static str,
    passed: bool,
    expected_language: String,
    observed_language: String,
    first_escape_closed_select: bool,
    first_escape_preserved_modal: bool,
    first_escape_preserved_language: bool,
    second_escape_closed_modal: bool,
    focus_returned_to_trigger: bool,
    modal_reopened: bool,
    dropdown_open_capture: CaptureRecord,
    dropdown_closed_capture: CaptureRecord,
}

/// Detects only the dedicated command so ordinary desktop startup stays on its production path.
pub fn requested() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == OsStr::new("--settings-acceptance"))
}

/// Specialty entries reuse the real composition root; suggestion acceptance pre-creates a subprocess-redirected KnownFolder, isolating Shell history while keeping normal shutdown.
///
/// @author kongweiguang
pub fn run() -> Result<(), Box<dyn Error>> {
    if app_theme::requested() {
        return app_theme::run();
    }
    if workbench::requested() {
        return workbench::run();
    }
    let options = requested_options()?;
    let output_directory = match options.output_directory {
        Some(path) => create_requested_output_directory(&path)?,
        None => create_unique_output_directory(
            Path::new("target")
                .join("diagnostics")
                .join("settings-parity"),
        )?,
    };
    let config_directory = output_directory.join("config");
    fs::create_dir(&config_directory)?;
    if std::env::var("KERMINAL_SETTINGS_ACCEPTANCE_SCOPE").is_ok_and(|scope| scope == "suggestions")
    {
        for directory in ["AppData/Local", "AppData/Roaming", "Documents"] {
            fs::create_dir_all(config_directory.join(directory))?;
        }
    }
    let mcp_port_reservation =
        Arc::new(Mutex::new(Some(seed_isolated_mcp_port(&config_directory)?)));
    let runtime = ApplicationRuntime::new()?;
    let mut composition = match runtime.block_on(DesktopComposition::build(
        runtime.handle(),
        &config_directory,
    )) {
        Ok(composition) => composition,
        Err(error) => {
            runtime.shutdown();
            return Err(error.into());
        }
    };
    let services = composition.app_services();
    let ui_result = match runtime.block_on(sync::prepare(&services, &output_directory)) {
        Ok(sync_fixture) => {
            let context = AcceptanceContext {
                output_directory: output_directory.clone(),
                width: options.width.unwrap_or(DEFAULT_WIDTH),
                height: options.height.unwrap_or(DEFAULT_HEIGHT),
                sync_fixture,
                mcp_port_reservation,
            };
            catch_unwind(AssertUnwindSafe(|| run_hidden_window(services, context))).unwrap_or_else(
                |_| Err(io::Error::other("settings acceptance event loop panicked").into()),
            )
        }
        Err(error) => Err(error),
    };
    let shutdown_result = runtime
        .block_on(composition.shutdown_until(tokio::time::Instant::now() + SHUTDOWN_TIMEOUT));
    runtime.shutdown();

    ui_result?;
    shutdown_result?;
    println!(
        "Settings parity report: {}",
        output_directory.join(REPORT_FILE).display()
    );
    Ok(())
}

/// Reserve a unique loopback port in the fresh isolated config root until just before the acceptance click starts, then hand it back to MCP.
/// The same logic is reused by Agent continuity acceptance, avoiding contention with the running user Kerminal for the fixed port.
///
/// @author kongweiguang
pub(super) fn seed_isolated_mcp_port(
    config_directory: &Path,
) -> Result<std::net::TcpListener, io::Error> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let settings = format!("schema_version = 1\n\n[mcp]\nbindMode = \"loopback\"\nport = {port}\n");
    fs::write(config_directory.join("settings.toml"), settings)?;
    Ok(listener)
}

/// Rejects duplicate, malformed, and unknown options before creating an isolated output root.
fn requested_options() -> Result<AcceptanceOptions, io::Error> {
    parse_options(std::env::args_os().skip(2))
}

/// Parses an explicit argument stream so boundary cases remain testable without mutating process arguments.
fn parse_options(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<AcceptanceOptions, io::Error> {
    let mut arguments = arguments.into_iter();
    let mut options = AcceptanceOptions::default();
    while let Some(flag) = arguments.next() {
        let (slot, name, minimum, maximum) = if flag == OsStr::new("--output-dir") {
            if options.output_directory.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--output-dir repeated",
                ));
            }
            let Some(path) = arguments.next() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--output-dir requires a path",
                ));
            };
            options.output_directory = Some(PathBuf::from(path));
            continue;
        } else if flag == OsStr::new("--width") {
            (&mut options.width, "--width", MIN_WIDTH, MAX_WIDTH)
        } else if flag == OsStr::new("--height") {
            (&mut options.height, "--height", MIN_HEIGHT, MAX_HEIGHT)
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "supported options: --settings-acceptance [--output-dir <new-dir>] [--width <logical-px>] [--height <logical-px>]",
            ));
        };
        if slot.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} repeated"),
            ));
        }
        let Some(value) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} requires a logical-pixel value"),
            ));
        };
        *slot = Some(parse_dimension(value, name, minimum, maximum)?);
    }
    Ok(options)
}

/// Parses a bounded logical dimension to keep acceptance windows useful on common displays.
fn parse_dimension(
    value: std::ffi::OsString,
    name: &str,
    minimum: u32,
    maximum: u32,
) -> Result<u32, io::Error> {
    let value = value.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{name} must be UTF-8"))
    })?;
    let dimension = value.parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be an integer"),
        )
    })?;
    if !(minimum..=maximum).contains(&dimension) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} range is {minimum}..={maximum} logical pixels"),
        ));
    }
    Ok(dimension)
}

/// Creates only a new leaf directory, preserving all prior screenshots and reports.
fn create_requested_output_directory(path: &Path) -> Result<PathBuf, io::Error> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    fs::create_dir_all(absolute.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "output directory has no parent",
        )
    })?)?;
    fs::create_dir(&absolute)?;
    Ok(absolute)
}

/// Allocates a timestamped leaf under the dedicated diagnostics root without replacing evidence.
fn create_unique_output_directory(base: PathBuf) -> Result<PathBuf, io::Error> {
    fs::create_dir_all(&base)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    for suffix in 0..100_u32 {
        let name = if suffix == 0 {
            format!("run-{now}-{}", std::process::id())
        } else {
            format!("run-{now}-{}-{suffix}", std::process::id())
        };
        let path = base.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique settings parity output directory",
    ))
}

/// Open a hidden window at the fixed acceptance size; minimum size matches the request, avoiding isolated-desktop screen tracking limits clamping screenshots.
/// The window neither shows nor switches desktops; exit uniformly after drawing and read-back.
fn run_hidden_window(
    services: kerminal_ui::AppServices,
    context: AcceptanceContext,
) -> Result<(), Box<dyn Error>> {
    let failure = Arc::new(Mutex::new(None::<String>));
    let failure_for_app = Arc::clone(&failure);
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            kerminal_ui::init(cx);
            let bounds = match acceptance_bounds(cx, context.width, context.height) {
                Ok(bounds) => bounds,
                Err(error) => {
                    set_failure(&failure_for_app, error.to_string());
                    cx.quit();
                    return;
                }
            };
            let window_options = WindowOptions {
                window_background: WindowBackgroundAppearance::Transparent,
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(context.width as f32), px(context.height as f32))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Kerminal Settings Parity Acceptance".into()),
                    ..TitleBar::title_bar_options()
                }),
                show: false,
                focus: false,
                ..TitleBar::window_options()
            };
            let open_failure = Arc::clone(&failure_for_app);
            let open_task = gpui_kit::open_window(window_options, cx, move |window, cx| {
                window.set_background_appearance(WindowBackgroundAppearance::Transparent);
                window.resize(size(px(context.width as f32), px(context.height as f32)));
                let root = cx.new(|cx| RootView::new(services.clone(), window, cx));
                if let Err(error) =
                    crate::right_rail_acceptance::isolation::capture().and_then(|evidence| {
                        evidence
                            .validate_window_state(window.is_visible(), window.is_window_active())
                    })
                {
                    set_failure(
                        &failure_for_app,
                        format!("settings acceptance window isolation failed: {error}"),
                    );
                    cx.quit();
                    return root;
                }
                let window_handle = window.window_handle();
                let capture_root = root.clone();
                let capture_services = services.clone();
                let capture_failure = Arc::clone(&failure_for_app);
                let capture_context = AcceptanceContext {
                    output_directory: context.output_directory.clone(),
                    width: context.width,
                    height: context.height,
                    sync_fixture: context.sync_fixture.clone(),
                    mcp_port_reservation: Arc::clone(&context.mcp_port_reservation),
                };
                cx.spawn(async move |cx| {
                    let failure_capture = capture_context.output_directory.join("failure.png");
                    let result = capture_settings(
                        cx,
                        capture_root,
                        window_handle,
                        capture_services,
                        capture_context,
                    )
                    .await;
                    if let Err(error) = result {
                        let _ = save_frame(cx, window_handle, failure_capture);
                        set_failure(&capture_failure, error.to_string());
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
                root
            });
            cx.spawn(async move |cx| {
                if let Err(error) = open_task.await {
                    set_failure(&open_failure, error.to_string());
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    if let Some(message) = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        return Err(io::Error::other(message).into());
    }
    Ok(())
}

/// Centers explicit logical bounds so hidden captures do not depend on the user's saved window layout.
fn acceptance_bounds(cx: &App, width: u32, height: u32) -> Result<Bounds<gpui::Pixels>, io::Error> {
    let display = cx.primary_display().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "no primary display is available")
    })?;
    Ok(Bounds::centered_at(
        display.visible_bounds().center(),
        size(px(width as f32), px(height as f32)),
    ))
}

/// The first settings load may async-restore old window geometry; after resetting size wait for Win32 async resize confirmation, avoiding screenshots at default bounds.
///
/// @author kongweiguang
async fn resize_acceptance_window(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    width: u32,
    height: u32,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.resize(size(px(width as f32), px(height as f32)));
        window.refresh();
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(())
    })??;

    let expected_width = width as f32;
    let expected_height = height as f32;
    let deadline = Instant::now() + WINDOW_RESIZE_TIMEOUT;
    loop {
        let (visible, active, actual_width, actual_height, viewport_width, viewport_height, scale) =
            window.update(cx, |_, window, _| {
                let bounds = window.bounds();
                let viewport = window.visual_viewport_bounds();
                (
                    window.is_visible(),
                    window.is_window_active(),
                    bounds.size.width.as_f32(),
                    bounds.size.height.as_f32(),
                    viewport.size.width.as_f32(),
                    viewport.size.height.as_f32(),
                    window.scale_factor(),
                )
            })?;
        if visible || active {
            window.update(cx, |_, window, _| ensure_hidden_window(window))??;
        }
        if actual_width == expected_width && actual_height == expected_height {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "settings window resize timed out: requested={width}x{height}, platform_client={actual_width:.1}x{actual_height:.1} logical ({:.0}x{:.0} device px at scale {scale:.3}), viewport={viewport_width:.1}x{viewport_height:.1} logical",
                actual_width * scale,
                actual_height * scale,
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Use real shortcuts and wheel on the isolated production Root; save the Profile first so three-theme screenshots cover real records.
/// In compact windows entries and fields must first enter the visible area.
/// Specialty only narrows scenarios, still using the same production entries, private desktop, and resource cleanup boundary.
/// A hidden window may screenshot only after the native GPU target matches the viewport, avoiding logical size readiness masking a 1x1 target.
///
/// @author kongweiguang
async fn capture_settings(
    cx: &mut AsyncApp,
    root: Entity<RootView>,
    window: AnyWindowHandle,
    services: kerminal_ui::AppServices,
    context: AcceptanceContext,
) -> Result<(), Box<dyn Error>> {
    let mcp_only =
        std::env::var("KERMINAL_SETTINGS_ACCEPTANCE_SCOPE").is_ok_and(|scope| scope == "mcp");
    let suggestions_only = std::env::var("KERMINAL_SETTINGS_ACCEPTANCE_SCOPE")
        .is_ok_and(|scope| scope == "suggestions");
    let deadline = Instant::now() + READY_TIMEOUT;
    let initial = wait_for_state(cx, &root, window, deadline, |state| {
        state.settings_ready() && state.draft_ready() && state.workspace_ready()
    })
    .await?;
    if initial.modal_open() {
        return Err(io::Error::other(
            "settings modal was already open before the acceptance click",
        )
        .into());
    }
    workbench::prepare_capture_surface_for_title(
        cx,
        window,
        context.width,
        context.height,
        "Kerminal Settings Parity Acceptance",
    )
    .await?;
    if !mcp_only && initial.ready_local_session_ids().is_empty() {
        press_key(cx, window, NEW_TAB_SHORTCUT)?;
        wait_for_state(cx, &root, window, Instant::now() + READY_TIMEOUT, |state| {
            !state.ready_local_session_ids().is_empty()
                && state.rendered_terminal_palette().is_some()
        })
        .await?;
    }
    if suggestions_only {
        return suggestions::capture_only(cx, &root, window, &services, &context).await;
    }
    if std::env::var("KERMINAL_SETTINGS_ACCEPTANCE_SCOPE")
        .is_ok_and(|scope| scope == "terminal-shortcuts")
    {
        shortcuts::verify_terminal_input(cx, &root, window, &services, &context).await?;
        // Reuse the real-window recording flow; shortcut specialty need not first run settings pages and screenshots unrelated to keybindings.
        press_key(cx, window, OPEN_SETTINGS_SHORTCUT)?;
        wait_for_state(
            cx,
            &root,
            window,
            Instant::now() + ACTION_TIMEOUT,
            |state| state.modal_open() && state.settings_ready() && state.draft_ready(),
        )
        .await?;
        let mut captures = Vec::new();
        let checks =
            shortcuts::verify(cx, &root, window, &services, &context, &mut captures).await?;
        fs::write(
            context.output_directory.join("shortcut-settings.json"),
            serde_json::to_vec_pretty(&checks)?,
        )?;
        return Ok(());
    }
    let mut themes = Vec::with_capacity(THEMES.len());
    let mut screenshots = Vec::with_capacity(THEMES.len() * SETTINGS_PAGES.len() * 2 + 10);
    press_key(cx, window, OPEN_SETTINGS_SHORTCUT)?;
    let _opened = wait_for_state(cx, &root, window, deadline, |state| {
        state.modal_open() && state.settings_ready() && state.draft_ready()
    })
    .await?;
    screenshots.push(save_frame(
        cx,
        window,
        context.output_directory.join("settings-opened.png"),
    )?);
    let opened = wait_for_state(
        cx,
        &root,
        window,
        Instant::now() + ACTION_TIMEOUT,
        |state| state.modal_open() && state.settings_ready() && state.draft_ready(),
    )
    .await?;
    let modal_generation = opened.modal_generation();
    if mcp_only {
        return mcp::capture_only(cx, &root, window, &services, &context, &mut screenshots).await;
    }
    let profile_checks =
        profiles::verify(cx, &root, window, &services, &context, &mut screenshots).await?;
    let profile_host_checks =
        local_hosts::verify(cx, &root, window, &services, &context, &mut screenshots).await?;
    for (theme, name, selector) in THEMES {
        ensure_page(cx, &root, window, "appearance", "appearance").await?;
        reveal_settings_selector(cx, &root, window, "appearance", selector).await?;
        click_selector(cx, window, selector)?;
        let theme_stage = format!("theme selector {selector} should select {name}");
        let stable_draft = wait_for_state_with_stage(
            cx,
            &root,
            window,
            Instant::now() + ACTION_TIMEOUT,
            &theme_stage,
            |state| {
                state.modal_open()
                    && state.draft_theme_mode() == Some(name)
                    && !state.draft_dirty()
                    && state.draft_ready()
            },
        )
        .await?;
        let persisted = load_persisted_settings(&services).await?;
        let persisted_mode = theme_mode_id(persisted.settings.theme_mode);
        if persisted_mode != name {
            return Err(io::Error::other(format!(
                "theme save readback mismatch: requested={name}, persisted={persisted_mode}"
            ))
            .into());
        }
        let (window_appearance, effective_theme) = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            Ok::<_, io::Error>((
                format!("{:?}", window.appearance()),
                if gpui_kit::component::Theme::global(app).is_dark() {
                    "dark"
                } else {
                    "light"
                }
                .to_owned(),
            ))
        })??;
        let expected_appearance = match theme {
            ThemeMode::Dark => Some("dark"),
            ThemeMode::Light => Some("light"),
            ThemeMode::System => None,
        };
        if expected_appearance.is_some_and(|expected| effective_theme != expected) {
            return Err(io::Error::other(format!(
                "component theme did not follow saved theme {name}: {effective_theme}"
            ))
            .into());
        }
        let mut pages = Vec::with_capacity(SETTINGS_PAGES.len());
        for (page_id, _) in SETTINGS_PAGES {
            let state = ensure_page(cx, &root, window, page_id, page_id).await?;
            if !state.settings_ready() || !state.draft_ready() {
                return Err(io::Error::other(format!(
                    "settings page {page_id} rendered before its draft was ready"
                ))
                .into());
            }
            scroll_settings_content(cx, &root, window, page_id, 5_000.)?;
            let file_name = format!("settings-{name}-{page_id}.png");
            let capture = save_frame(cx, window, context.output_directory.join(&file_name))?;
            screenshots.push(capture.clone());
            scroll_settings_content(cx, &root, window, page_id, -5_000.)?;
            let bottom_file_name = format!("settings-{name}-{page_id}-bottom.png");
            let bottom_capture =
                save_frame(cx, window, context.output_directory.join(&bottom_file_name))?;
            screenshots.push(bottom_capture.clone());
            pages.push(PageCapture {
                page_id,
                navigation_selector: format!("preferences-nav-{page_id}"),
                observed_page_id: state.page_id(),
                settings_ready: state.settings_ready(),
                capture,
                bottom_capture,
            });
        }
        themes.push(ThemeCapture {
            requested_mode: name,
            persisted_mode,
            window_appearance,
            effective_theme,
            pages,
        });
        let _ = stable_draft;
    }

    verify_capture_dimensions(cx, window, context.width, context.height, &screenshots)?;
    let language_escape_check =
        verify_language_select_escape(cx, &root, window, &context, &mut screenshots).await?;
    let disclosure_checks =
        capture_expanded_disclosures(cx, &root, window, &context, &mut screenshots).await?;
    let mcp_checks = mcp::verify(
        cx,
        &root,
        window,
        &services,
        &context,
        &mut screenshots,
        false,
    )
    .await?;
    let terminal_checks =
        terminal::verify(cx, &root, window, &services, &context, &mut screenshots).await?;
    let shortcut_checks =
        shortcuts::verify(cx, &root, window, &services, &context, &mut screenshots).await?;

    let mut density_checks = Vec::with_capacity(2);
    ensure_page(cx, &root, window, "appearance", "appearance").await?;
    for (density, selector) in [
        (InterfaceDensity::Spacious, "density-spacious"),
        (InterfaceDensity::Compact, "density-compact"),
    ] {
        let expected = density_id(density);
        reveal_settings_selector(cx, &root, window, "appearance", selector).await?;
        click_selector(cx, window, selector)?;
        wait_for_state(
            cx,
            &root,
            window,
            Instant::now() + ACTION_TIMEOUT,
            |state| {
                state.modal_open()
                    && state.draft_density() == Some(expected)
                    && !state.draft_dirty()
                    && state.draft_ready()
            },
        )
        .await?;
        let persisted = load_persisted_settings(&services).await?;
        let persisted_density = density_id(persisted.settings.interface_density);
        if persisted_density != expected {
            return Err(io::Error::other(format!(
                "density save readback mismatch: requested={expected}, persisted={persisted_density}"
            ))
            .into());
        }
        let file_name = format!("settings-density-{expected}.png");
        let capture = save_frame(cx, window, context.output_directory.join(file_name))?;
        screenshots.push(capture.clone());
        density_checks.push(SettingCheck {
            action: "click-and-readback-density",
            passed: persisted_density == expected,
            expected: expected.to_owned(),
            observed: persisted_density.to_owned(),
            capture: Some(capture),
        });
    }

    let fixture_rules = keywords::seed_rules(&services).await?;
    wait_for_state(
        cx,
        &root,
        window,
        Instant::now() + ACTION_TIMEOUT,
        |state| {
            state.draft_keyword_rule_count() == Some(fixture_rules.len())
                && state.draft_ready()
                && !state.draft_dirty()
        },
    )
    .await?;
    let (keyword_rule_check, keyword_lifecycle_checks, keyword_adjustment_checks) =
        add_keyword_rule(
            cx,
            &root,
            window,
            &services,
            &context,
            &mut screenshots,
            &fixture_rules,
        )
        .await?;
    let sync_checks =
        sync::verify(cx, &root, window, &services, &context, &mut screenshots).await?;
    let final_state = root_state(cx, &root, window)?;
    if !final_state.modal_open() {
        return Err(
            io::Error::other("settings modal closed before final lifecycle readback").into(),
        );
    }
    click_selector(cx, window, "preferences-close")?;
    keywords::wait_close_confirmation(cx, window, true).await?;
    click_selector(cx, window, "preferences-close-discard")?;
    wait_for_state(
        cx,
        &root,
        window,
        Instant::now() + ACTION_TIMEOUT,
        |state| !state.modal_open(),
    )
    .await?;
    let closed_state = root_state(cx, &root, window)?;
    if closed_state.modal_open() {
        return Err(io::Error::other(
            "settings modal did not close through its production control",
        )
        .into());
    }
    let parked_rule_id = fixture_rules
        .last()
        .ok_or_else(|| io::Error::other("keyword fixture has no parked draft rule"))?;
    let persisted_after_discard = load_persisted_settings(&services).await?;
    if !persisted_after_discard
        .settings
        .terminal
        .keyword_highlights
        .rules
        .iter()
        .any(|rule| rule.id == *parked_rule_id && rule.note == "fixture")
    {
        return Err(
            io::Error::other("discarding the parked keyword draft changed its saved rule").into(),
        );
    }
    verify_capture_dimensions(cx, window, context.width, context.height, &screenshots)?;

    let (visible, active, bounds, native_isolation) = window.update(cx, |_, window, _| {
        let visible = window.is_visible();
        let active = window.is_window_active();
        let native_isolation = crate::right_rail_acceptance::isolation::capture()?;
        native_isolation.validate_window_state(visible, active)?;
        Ok::<_, io::Error>((visible, active, window.bounds(), native_isolation))
    })??;
    let report = AcceptanceReport {
        schema_version: 6,
        capture_mode: "hidden_native_window",
        capture_backend: "gpui_window_render_to_image",
        native_isolation,
        config_directory: context
            .output_directory
            .join("config")
            .display()
            .to_string(),
        window_visible: visible,
        window_active: active,
        window_width: bounds.size.width.as_f32(),
        window_height: bounds.size.height.as_f32(),
        settings_modal_generation: modal_generation,
        language_escape_check,
        themes,
        disclosure_checks,
        density_checks,
        terminal_checks,
        shortcut_checks,
        keyword_rule_check,
        keyword_lifecycle_checks,
        keyword_adjustment_checks,
        sync_checks,
        mcp_checks,
        profile_checks,
        profile_host_checks,
        screenshots,
    };
    let report_path = context.output_directory.join(REPORT_FILE);
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    Ok(())
}

/// The config repository uses the Tokio blocking pool; acceptance read-back must also go through the production executor, avoiding missing reactor on the GPUI thread.
///
/// @author kongweiguang
async fn load_persisted_settings(
    services: &kerminal_ui::AppServices,
) -> kerminal_application::AppResult<kerminal_application::preferences::VersionedSettings> {
    let preferences = services.preferences.clone();
    services
        .executor
        .run(move |_| async move { preferences.load_settings().await })
        .await
}

/// Create timeout timers inside the production Tokio executor; the GPUI future's thread has no Tokio reactor.
/// Undo windows use the remaining time limit, avoiding config read-back exhausting the user's actual 15-second undo time.
///
/// @author kongweiguang
async fn load_persisted_settings_with_timeout(
    services: &kerminal_ui::AppServices,
    timeout: Duration,
) -> kerminal_application::AppResult<kerminal_application::preferences::VersionedSettings> {
    let preferences = services.preferences.clone();
    services
        .executor
        .run(move |_| async move {
            tokio::time::timeout(timeout, preferences.load_settings())
                .await
                .map_err(|source| {
                    kerminal_application::AppError::infrastructure_with_source(
                        "Settings acceptance readback timed out",
                        source,
                    )
                })?
        })
        .await
}
/// Distinguish Select close from settings popup close via the production popup stack and real focus handle.
///
/// @author kongweiguang
async fn verify_language_select_escape(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    context: &AcceptanceContext,
    screenshots: &mut Vec<CaptureRecord>,
) -> Result<LanguageEscapeCheck, Box<dyn Error>> {
    ensure_page(cx, root, window, "appearance", "appearance").await?;
    let before = wait_for_state_with_stage(
        cx,
        root,
        window,
        Instant::now() + ACTION_TIMEOUT,
        "language Select draft and selected value synchronization",
        |state| {
            state.modal_open()
                && state.page_id() == "appearance"
                && state.draft_interface_language().is_some()
                && state.draft_interface_language() == state.selected_interface_language()
        },
    )
    .await?;
    let expected_language = before
        .draft_interface_language()
        .ok_or_else(|| io::Error::other("appearance page has no interface-language draft"))?
        .to_owned();
    let select_focus = before.language_select_focus().clone();
    let return_focus = before
        .modal_return_focus()
        .cloned()
        .ok_or_else(|| io::Error::other("settings modal did not remember its opening focus"))?;
    if deferred_popover_open(cx, window)? {
        return Err(io::Error::other(
            "a deferred popup was already open before the language Select check",
        )
        .into());
    }

    reveal_settings_selector(
        cx,
        root,
        window,
        "appearance",
        "settings-interface-language-select",
    )
    .await?;
    click_selector(cx, window, "settings-interface-language-select")?;
    wait_for_deferred_context(cx, window, true, Instant::now() + ACTION_TIMEOUT).await?;
    let dropdown_open_capture = save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-language-select-open.png"),
    )?;
    screenshots.push(dropdown_open_capture.clone());

    press_key(cx, window, "escape")?;
    wait_for_deferred_context(cx, window, false, Instant::now() + ACTION_TIMEOUT).await?;
    let first_escape_state =
        wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
            state.modal_open()
                && state.page_id() == "appearance"
                && state.draft_interface_language() == Some(expected_language.as_str())
                && state.selected_interface_language() == Some(expected_language.as_str())
        })
        .await?;
    wait_for_window_focus(cx, window, &select_focus, Instant::now() + ACTION_TIMEOUT).await?;
    let first_escape_closed_select = !deferred_popover_open(cx, window)?;
    if !first_escape_closed_select {
        return Err(io::Error::other("first Escape left the language Select popup open").into());
    }
    let dropdown_closed_capture = save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-language-select-dismissed.png"),
    )?;
    screenshots.push(dropdown_closed_capture.clone());

    press_key(cx, window, "escape")?;
    let closed = wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        !state.modal_open()
    })
    .await?;
    wait_for_window_focus(cx, window, &return_focus, Instant::now() + ACTION_TIMEOUT).await?;
    let focus_returned_to_trigger = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        Ok::<_, io::Error>(window.focused(app).as_ref() == Some(&return_focus))
    })??;
    if !focus_returned_to_trigger {
        return Err(io::Error::other("modal close did not restore focus to its trigger").into());
    }

    press_key(cx, window, OPEN_SETTINGS_SHORTCUT)?;
    let reopened = wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.modal_generation() > closed.modal_generation()
            && state.settings_ready()
            && state.draft_ready()
    })
    .await?;
    if reopened.draft_interface_language() != Some(expected_language.as_str())
        || reopened.selected_interface_language() != Some(expected_language.as_str())
    {
        return Err(
            io::Error::other("reopened settings changed the committed interface language").into(),
        );
    }

    Ok(LanguageEscapeCheck {
        action: "escape-select-then-modal-and-restore-focus",
        passed: true,
        expected_language: expected_language.clone(),
        observed_language: first_escape_state
            .selected_interface_language()
            .unwrap_or_default()
            .to_owned(),
        first_escape_closed_select,
        first_escape_preserved_modal: first_escape_state.modal_open(),
        first_escape_preserved_language: first_escape_state
            .draft_interface_language()
            .is_some_and(|language| language == expected_language)
            && first_escape_state
                .selected_interface_language()
                .is_some_and(|language| language == expected_language),
        second_escape_closed_modal: !closed.modal_open(),
        focus_returned_to_trigger,
        modal_reopened: reopened.modal_open(),
        dropdown_open_capture,
        dropdown_closed_capture,
    })
}

/// Capture only still-existing production expanded items and restore initial state after screenshots, avoiding affecting later actions.
///
/// @author kongweiguang
async fn capture_expanded_disclosures(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    context: &AcceptanceContext,
    screenshots: &mut Vec<CaptureRecord>,
) -> Result<Vec<SettingCheck>, Box<dyn Error>> {
    let disclosures = [
        ("sftp", "preferences-sftp-advanced", "sftp-advanced"),
        (
            "external-launch",
            "external-launch-compatibility-toggle",
            "external-launch-compatibility",
        ),
        ("mcp", "mcp-connection-info-toggle", "mcp-connection-info"),
        (
            "desktop",
            "desktop-notifications-advanced-toggle",
            "desktop-notifications-advanced",
        ),
    ];
    let mut checks = Vec::with_capacity(disclosures.len());
    for (index, (page_id, selector, capture_id)) in disclosures.into_iter().enumerate() {
        ensure_page(cx, root, window, page_id, page_id).await?;
        if page_id == "mcp" {
            reveal_settings_selector(cx, root, window, "mcp", "mcp-access-mode-http").await?;
            click_selector(cx, window, "mcp-access-mode-http")?;
        }
        let before = root_state(cx, root, window)?;
        if before.expanded_disclosures()[index] {
            return Err(io::Error::other(format!(
                "disclosure {capture_id} was unexpectedly expanded before its capture"
            ))
            .into());
        }

        reveal_settings_selector(cx, root, window, page_id, selector).await?;
        click_selector(cx, window, selector)?;
        wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
            state.modal_open() && state.expanded_disclosures()[index]
        })
        .await?;
        scroll_settings_content(cx, root, window, page_id, -240.)?;
        let capture = save_frame(
            cx,
            window,
            context
                .output_directory
                .join(format!("settings-disclosure-system-{capture_id}.png")),
        )?;
        screenshots.push(capture.clone());

        reveal_settings_selector(cx, root, window, page_id, selector).await?;
        click_selector(cx, window, selector)?;
        wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
            state.modal_open() && !state.expanded_disclosures()[index]
        })
        .await?;
        let expected = format!("{capture_id}:expanded");
        checks.push(SettingCheck {
            action: "capture-expanded-disclosure",
            passed: true,
            expected: expected.clone(),
            observed: expected,
            capture: Some(capture),
        });
    }
    Ok(checks)
}

/// Locate long pages only with the real wheel; nested areas page by actual visible height and precisely adjust partially exposed targets.
/// The target must fully enter the intersection of body and sub-scroll area, including the final scroll, with a bounded budget covering dense rule lists.
/// Long lists keep a wider time budget and report geometry on failure, avoiding page-by-page drawing being misreported as layout hang.
/// Fully visible targets keep the current scroll position, avoiding repeatedly traversing from the top when operating on the last row.
///
/// @author kongweiguang
async fn reveal_settings_selector(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    page_id: &str,
    selector: &str,
) -> Result<(), Box<dyn Error>> {
    eprintln!("settings reveal start: page={page_id:?}, selector={selector:?}");
    let nested_region = keyword_scroll_region(page_id, selector);
    let already_visible = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let viewport = root.update(app, |root, cx| root.settings_acceptance_content_bounds(cx));
        let clip = match nested_region {
            Some(region) => window
                .debug_selector_bounds(region)
                .map(|bounds| viewport.intersect(&bounds)),
            None => Some(viewport),
        };
        Ok::<_, io::Error>(clip.is_some_and(|clip| {
            !clip.is_empty()
                && selector_bounds(window, selector)
                    .is_ok_and(|bounds| bounds_inside_viewport(bounds, clip))
        }))
    })??;
    if already_visible {
        return Ok(());
    }
    let deadline =
        Instant::now() + Duration::from_secs(if nested_region.is_some() { 180 } else { 60 });
    scroll_settings_content(cx, root, window, page_id, 5_000.)?;
    if let Some(region) = nested_region {
        for _ in 0..16 {
            if scroll_keyword_region(cx, root, window, region, 5_000.)? {
                break;
            }
            scroll_settings_content(cx, root, window, page_id, -280.)?;
            cx.background_executor().timer(POLL_INTERVAL).await;
        }
    }
    let max_scrolls = if nested_region.is_some() { 512 } else { 16 };
    let mut last_geometry = String::new();
    let mut observed_scrolls = 0;
    for scrolls in 0..=max_scrolls {
        observed_scrolls = scrolls;
        let (visible, nested_delta, geometry) = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            let viewport = root.update(app, |root, cx| root.settings_acceptance_content_bounds(cx));
            let clipped_viewport = match nested_region {
                Some(region) => window
                    .debug_selector_bounds(region)
                    .map(|bounds| viewport.intersect(&bounds)),
                None => Some(viewport),
            };
            let Some(clipped_viewport) = clipped_viewport.filter(|bounds| !bounds.is_empty())
            else {
                return Ok::<_, io::Error>((
                    false,
                    None,
                    format!("viewport={viewport:?}, nested={nested_region:?}:not-visible"),
                ));
            };
            let target = selector_bounds(window, selector).ok();
            let visible =
                target.is_some_and(|bounds| bounds_inside_viewport(bounds, clipped_viewport));
            let nested_delta = nested_region.map(|_| {
                let limit = clipped_viewport.size.height.as_f32().clamp(1., 280.);
                target.map_or(-limit, |bounds| {
                    let top = bounds.origin.y.as_f32();
                    let bottom = top + bounds.size.height.as_f32();
                    let visible_top = clipped_viewport.origin.y.as_f32();
                    let visible_bottom = visible_top + clipped_viewport.size.height.as_f32();
                    if top < visible_top {
                        (visible_top - top).clamp(1., limit)
                    } else if bottom > visible_bottom {
                        -(bottom - visible_bottom).clamp(1., limit)
                    } else {
                        -limit
                    }
                })
            });
            Ok::<_, io::Error>((
                visible,
                nested_delta,
                format!("viewport={viewport:?}, clipped={clipped_viewport:?}, target={target:?}, delta={nested_delta:?}"),
            ))
        })??;
        last_geometry = geometry;
        if visible {
            return Ok(());
        }
        if scrolls == max_scrolls || Instant::now() >= deadline {
            break;
        }
        if let Some(region) = nested_region {
            let scrolled = match nested_delta {
                Some(delta) => scroll_keyword_region(cx, root, window, region, delta)?,
                None => false,
            };
            if !scrolled {
                scroll_settings_content(cx, root, window, page_id, -280.)?;
            }
        } else {
            scroll_settings_content(cx, root, window, page_id, -280.)?;
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    Err(io::Error::other(format!(
        "settings control {selector:?} could not be revealed on page {page_id:?}; scrolls={observed_scrolls}, timed_out={}, {last_geometry}",
        Instant::now() >= deadline,
    ))
    .into())
}

/// Rule list and detail each receive the wheel; fixed footer and page title are still located by the outer page.
///
/// @author kongweiguang
fn keyword_scroll_region(page_id: &str, selector: &str) -> Option<&'static str> {
    if page_id != "keywords" {
        return None;
    }
    if selector == "keyword-rule-enabled-draft"
        || selector.starts_with("keyword-pattern-")
        || selector.starts_with("keyword-note-")
        || selector.starts_with("keyword-style-")
        || selector.starts_with("keyword-mode-")
        || selector.starts_with("keyword-color-")
    {
        return Some("keyword-rule-editor-viewport");
    }
    if selector.starts_with("keyword-rule-")
        && !selector.starts_with("keyword-rule-editor-")
        && selector != "keyword-rule-list-scroll"
        && selector != "keyword-rule-list-viewport"
    {
        return Some("keyword-rule-list-viewport");
    }
    None
}

/// Send wheel only where the nested area intersects the actual body clip area, preventing scrolling another column or the current desktop.
///
/// @author kongweiguang
fn scroll_keyword_region(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    region: &str,
    delta: f32,
) -> Result<bool, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let viewport = root.update(app, |root, cx| root.settings_acceptance_content_bounds(cx));
        let Some(region_bounds) = window.debug_selector_bounds(region) else {
            return Ok::<_, io::Error>(false);
        };
        let clipped = viewport.intersect(&region_bounds);
        if clipped.is_empty() {
            return Ok(false);
        }
        let event = ScrollEvent {
            position: clipped.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
            touch_phase: TouchPhase::Moved,
            ..ScrollEvent::default()
        };
        let _ = window.dispatch_event(event.to_platform_input(), app);
        Ok(true)
    })??)
}

/// Checks the shared popup registry so the Escape probe proves the Select closed its real overlay.
fn deferred_popover_open(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<bool, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        Ok::<_, io::Error>(gpui_kit::base::GlobalState::is_in_deferred_context(app))
    })??)
}

/// Waits for the Select's registered popup to open or close before dispatching the next Escape.
async fn wait_for_deferred_context(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    expected_open: bool,
    deadline: Instant,
) -> Result<(), Box<dyn Error>> {
    loop {
        if deferred_popover_open(cx, window)? == expected_open {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "deferred Select popup did not reach open={expected_open}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Each poll drives the hidden window's next-frame callback, then compares the raw GPUI focus handle identity.
///
/// @author kongweiguang
async fn wait_for_window_focus(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    expected: &FocusHandle,
    deadline: Instant,
) -> Result<(), Box<dyn Error>> {
    loop {
        let focused = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            window.refresh();
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(window.focused(app))
        })??;
        if focused.as_ref() == Some(expected) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(
                io::Error::other("window focus did not return to the saved trigger").into(),
            );
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Compare persisted acceptance fields of keyword rules, avoiding treating UI echo as save evidence.
///
/// @author kongweiguang
fn acceptance_keyword_rule_matches(rule: &TerminalKeywordHighlightRule, enabled: bool) -> bool {
    rule.pattern == "settings-parity-keyword"
        && rule.note == "isolated acceptance"
        && rule.enabled == enabled
        && rule.match_mode == TerminalKeywordHighlightMatchMode::WholeWord
        && rule
            .custom_colors
            .as_ref()
            .is_some_and(|colors| colors.light.foreground.as_deref() == Some("#2F80ED"))
}

/// Verify narrow-window rule lifecycle with real controls and wheel; field echo and persistence read-back are asserted separately.
///
/// @author kongweiguang
async fn add_keyword_rule(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    services: &kerminal_ui::AppServices,
    context: &AcceptanceContext,
    screenshots: &mut Vec<CaptureRecord>,
    fixture_rules: &[String],
) -> Result<(SettingCheck, Vec<KeywordLifecycleCheck>, Vec<SettingCheck>), Box<dyn Error>> {
    ensure_page(cx, root, window, "keywords", "keywords").await?;
    let before = load_persisted_settings(services).await?;
    let before_count = before.settings.terminal.keyword_highlights.rules.len();
    if before_count >= 64 {
        return Err(io::Error::other(
            "isolated keyword acceptance settings already reached the 64-rule limit",
        )
        .into());
    }
    reveal_settings_selector(cx, root, window, "keywords", "keyword-new").await?;
    click_selector(cx, window, "keyword-new")?;
    let new_rule = wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.keyword_editor_open()
            && state.keyword_editor_is_new()
            && state.keyword_editor_pattern() == Some("")
            && state.keyword_editor_note() == Some("")
            && !state.keyword_save_pending()
    })
    .await?;
    let new_rule_id = new_rule
        .keyword_editor_rule_id()
        .ok_or_else(|| io::Error::other("new keyword editor did not expose its stable rule ID"))?
        .to_owned();

    reveal_settings_selector(cx, root, window, "keywords", "keyword-pattern-field").await?;
    click_and_type(
        cx,
        window,
        "keyword-pattern-field",
        "settings-parity-keyword",
    )?;
    reveal_settings_selector(cx, root, window, "keywords", "keyword-note-field").await?;
    click_and_type(cx, window, "keyword-note-field", "isolated acceptance")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.keyword_editor_open()
            && state.keyword_editor_is_new()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.keyword_editor_pattern() == Some("settings-parity-keyword")
            && state.keyword_editor_note() == Some("isolated acceptance")
            && !state.keyword_save_pending()
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;

    let mut adjustment_checks = keywords::verify_draft_switch(
        cx,
        root,
        window,
        context,
        screenshots,
        &new_rule_id,
        fixture_rules,
    )
    .await?;

    let before_save = load_persisted_settings(services).await?;
    let before_save_rules = &before_save.settings.terminal.keyword_highlights.rules;
    if before_save_rules.len() != before_count
        || before_save_rules.iter().any(|rule| rule.id == new_rule_id)
    {
        return Err(io::Error::other(
            "new keyword draft reached persisted settings before Save was clicked",
        )
        .into());
    }

    reveal_settings_selector(cx, root, window, "keywords", "keyword-style-Custom").await?;
    click_selector(cx, window, "keyword-style-Custom")?;
    reveal_settings_selector(cx, root, window, "keywords", "keyword-mode-WholeWord").await?;
    click_selector(cx, window, "keyword-mode-WholeWord")?;
    reveal_settings_selector(
        cx,
        root,
        window,
        "keywords",
        "keyword-color-field-light-foreground",
    )
    .await?;
    click_and_type(
        cx,
        window,
        "keyword-color-field-light-foreground",
        "#2F80ED",
    )?;
    reveal_settings_selector(
        cx,
        root,
        window,
        "keywords",
        "keyword-color-picker-light-foreground",
    )
    .await?;
    screenshots.push(save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-keyword-colors.png"),
    )?);
    click_selector(cx, window, "keyword-color-picker-light-foreground")?;
    wait_for_deferred_context(cx, window, true, Instant::now() + ACTION_TIMEOUT).await?;
    screenshots.push(save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-keyword-color-picker.png"),
    )?);
    press_key(cx, window, "escape")?;
    wait_for_deferred_context(cx, window, false, Instant::now() + ACTION_TIMEOUT).await?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open() && state.keyword_editor_open() && state.keyword_editor_is_new()
    })
    .await?;
    reveal_settings_selector(cx, root, window, "keywords", "keyword-save").await?;
    click_selector(cx, window, "keyword-save")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.keyword_editor_open()
            && !state.keyword_editor_is_new()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.keyword_editor_pattern() == Some("settings-parity-keyword")
            && state.keyword_editor_note() == Some("isolated acceptance")
            && state.draft_keyword_rule_count() == Some(before_count + 1)
            && !state.keyword_save_pending()
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;

    let persisted_after_save = load_persisted_settings(services).await?;
    let saved_rule = persisted_after_save
        .settings
        .terminal
        .keyword_highlights
        .rules
        .iter()
        .find(|rule| rule.id == new_rule_id);
    let saved_color =
        saved_rule.and_then(|rule| rule.custom_colors.as_ref()?.light.foreground.as_deref());
    let saved_mode = saved_rule.map(|rule| rule.match_mode);
    let saved_fields_match =
        saved_rule.is_some_and(|rule| acceptance_keyword_rule_matches(rule, true));
    if persisted_after_save
        .settings
        .terminal
        .keyword_highlights
        .rules
        .len()
        != before_count + 1
        || !saved_fields_match
    {
        return Err(io::Error::other(format!(
            "keyword save readback mismatch: expected WholeWord and #2F80ED on rule {new_rule_id}"
        ))
        .into());
    }
    adjustment_checks.push(
        keywords::verify_rule_limit_and_footer(
            cx,
            root,
            window,
            services,
            context,
            screenshots,
            &persisted_after_save
                .settings
                .terminal
                .keyword_highlights
                .rules,
        )
        .await?,
    );

    let saved_mode_id = match saved_mode {
        Some(TerminalKeywordHighlightMatchMode::Literal) => "Literal",
        Some(TerminalKeywordHighlightMatchMode::WholeWord) => "WholeWord",
        Some(TerminalKeywordHighlightMatchMode::Regex) => "Regex",
        None => "missing",
    };
    let saved_color_id = saved_color.unwrap_or("missing");
    let saved_fields = format!("{saved_mode_id}|{saved_color_id}|enabled=true");
    let mut lifecycle_checks = vec![KeywordLifecycleCheck {
        action: "save-whole-word-and-custom-hex-readback",
        passed: true,
        expected: "WholeWord|#2F80ED|enabled=true".to_owned(),
        observed: saved_fields,
        elapsed_ms: None,
    }];

    let capture = save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-keyword-saved.png"),
    )?;
    screenshots.push(capture.clone());

    let saved_rule_selector = format!("keyword-rule-{new_rule_id}");
    reveal_settings_selector(cx, root, window, "keywords", &saved_rule_selector).await?;
    click_selector(cx, window, &saved_rule_selector)?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.keyword_editor_open()
            && !state.keyword_editor_is_new()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.keyword_editor_pattern() == Some("settings-parity-keyword")
    })
    .await?;
    reveal_settings_selector(cx, root, window, "keywords", "keyword-pattern-field").await?;
    click_and_type(
        cx,
        window,
        "keyword-pattern-field",
        "settings-parity-keyword-cancelled",
    )?;
    reveal_settings_selector(cx, root, window, "keywords", "keyword-note-field").await?;
    click_and_type(cx, window, "keyword-note-field", "discard this local edit")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.keyword_editor_pattern() == Some("settings-parity-keyword-cancelled")
            && state.keyword_editor_note() == Some("discard this local edit")
            && !state.keyword_save_pending()
    })
    .await?;

    let before_cancel = load_persisted_settings(services).await?;
    let before_cancel_rule = before_cancel
        .settings
        .terminal
        .keyword_highlights
        .rules
        .iter()
        .find(|rule| rule.id == new_rule_id);
    if !before_cancel_rule.is_some_and(|rule| acceptance_keyword_rule_matches(rule, true)) {
        return Err(io::Error::other(format!(
            "keyword editor changed persisted settings before Cancel for rule {new_rule_id}"
        ))
        .into());
    }

    reveal_settings_selector(cx, root, window, "keywords", "keyword-cancel").await?;
    click_selector(cx, window, "keyword-cancel")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.keyword_editor_open()
            && !state.keyword_editor_is_new()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.keyword_editor_pattern() == Some("settings-parity-keyword")
            && state.keyword_editor_note() == Some("isolated acceptance")
            && !state.keyword_save_pending()
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;

    let persisted_after_cancel = load_persisted_settings(services).await?;
    let final_rule = persisted_after_cancel
        .settings
        .terminal
        .keyword_highlights
        .rules
        .iter()
        .find(|rule| rule.id == new_rule_id)
        .ok_or_else(|| io::Error::other(format!("saved keyword rule {new_rule_id} disappeared")))?;
    if persisted_after_cancel
        .settings
        .terminal
        .keyword_highlights
        .rules
        .len()
        != before_count + 1
        || !acceptance_keyword_rule_matches(final_rule, true)
    {
        return Err(io::Error::other(format!(
            "keyword cancel readback mismatch: saved rule {new_rule_id} did not retain its original fields"
        ))
        .into());
    }

    let enabled_selector = format!("keyword-rule-enabled-{new_rule_id}");
    reveal_settings_selector(cx, root, window, "keywords", &enabled_selector).await?;
    click_selector(cx, window, &enabled_selector)?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.page_id() == "keywords"
            && state.keyword_editor_open()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.draft_keyword_rule_count() == Some(before_count + 1)
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;
    let disabled_settings = load_persisted_settings(services).await?;
    let disabled_rule = disabled_settings
        .settings
        .terminal
        .keyword_highlights
        .rules
        .iter()
        .find(|rule| rule.id == new_rule_id)
        .ok_or_else(|| {
            io::Error::other(format!("disabled keyword rule {new_rule_id} disappeared"))
        })?;
    if !acceptance_keyword_rule_matches(disabled_rule, false) {
        return Err(io::Error::other(format!(
            "keyword disable readback mismatch for rule {new_rule_id}"
        ))
        .into());
    }
    lifecycle_checks.push(KeywordLifecycleCheck {
        action: "disable-keyword-rule-readback",
        passed: true,
        expected: "enabled=false".to_owned(),
        observed: "enabled=false".to_owned(),
        elapsed_ms: None,
    });

    reveal_settings_selector(cx, root, window, "keywords", &enabled_selector).await?;
    click_selector(cx, window, &enabled_selector)?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.page_id() == "keywords"
            && state.keyword_editor_open()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.draft_keyword_rule_count() == Some(before_count + 1)
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;
    let enabled_settings = load_persisted_settings(services).await?;
    let enabled_rule = enabled_settings
        .settings
        .terminal
        .keyword_highlights
        .rules
        .iter()
        .find(|rule| rule.id == new_rule_id)
        .ok_or_else(|| {
            io::Error::other(format!("enabled keyword rule {new_rule_id} disappeared"))
        })?;
    if !acceptance_keyword_rule_matches(enabled_rule, true) {
        return Err(io::Error::other(format!(
            "keyword enable readback mismatch for rule {new_rule_id}"
        ))
        .into());
    }
    lifecycle_checks.push(KeywordLifecycleCheck {
        action: "enable-keyword-rule-readback",
        passed: true,
        expected: "enabled=true".to_owned(),
        observed: "enabled=true".to_owned(),
        elapsed_ms: None,
    });

    let before_delete_rules = enabled_settings
        .settings
        .terminal
        .keyword_highlights
        .rules
        .clone();
    if before_delete_rules.len() != before_count + 1
        || !before_delete_rules
            .iter()
            .any(|rule| rule.id == new_rule_id && acceptance_keyword_rule_matches(rule, true))
    {
        return Err(io::Error::other(format!(
            "keyword delete baseline did not contain the saved rule {new_rule_id}"
        ))
        .into());
    }

    reveal_settings_selector(cx, root, window, "keywords", "keyword-delete").await?;
    let undo_started_at = Instant::now();
    let undo_deadline = undo_started_at + Duration::from_secs(14);
    click_selector(cx, window, "keyword-delete")?;
    wait_for_state(cx, root, window, undo_deadline, |state| {
        state.modal_open()
            && state.page_id() == "keywords"
            && state.draft_keyword_rule_count() == Some(before_count)
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;

    let remaining = undo_deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "keyword delete readback exceeded the 14-second undo budget",
        )
        .into());
    }
    let deleted_settings = load_persisted_settings_with_timeout(services, remaining).await?;
    let deleted_rules = &deleted_settings.settings.terminal.keyword_highlights.rules;
    let expected_remaining_order = before_delete_rules
        .iter()
        .filter(|rule| rule.id != new_rule_id)
        .map(|rule| rule.id.as_str())
        .collect::<Vec<_>>()
        .join("|");
    let observed_remaining_order = deleted_rules
        .iter()
        .map(|rule| rule.id.as_str())
        .collect::<Vec<_>>()
        .join("|");
    if deleted_rules.len() != before_delete_rules.len() - 1
        || deleted_rules.iter().any(|rule| rule.id == new_rule_id)
        || observed_remaining_order != expected_remaining_order
    {
        return Err(io::Error::other(format!(
            "keyword delete readback mismatch for rule {new_rule_id}"
        ))
        .into());
    }
    lifecycle_checks.push(KeywordLifecycleCheck {
        action: "delete-keyword-rule-readback",
        passed: true,
        expected: format!("removed={new_rule_id}|remaining={expected_remaining_order}"),
        observed: format!("removed={new_rule_id}|remaining={observed_remaining_order}"),
        elapsed_ms: None,
    });

    if Instant::now() >= undo_deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "keyword delete undo control was not activated within the acceptance budget",
        )
        .into());
    }
    reveal_settings_selector(cx, root, window, "keywords", "keyword-undo-delete").await?;
    click_selector(cx, window, "keyword-undo-delete")?;
    wait_for_state(cx, root, window, undo_deadline, |state| {
        state.modal_open()
            && state.page_id() == "keywords"
            && state.keyword_editor_open()
            && state.keyword_editor_rule_id() == Some(new_rule_id.as_str())
            && state.keyword_editor_pattern() == Some("settings-parity-keyword")
            && state.keyword_editor_note() == Some("isolated acceptance")
            && state.draft_keyword_rule_count() == Some(before_count + 1)
            && !state.draft_dirty()
            && state.draft_ready()
    })
    .await?;
    let remaining = undo_deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "keyword undo readback exceeded the 14-second acceptance budget",
        )
        .into());
    }
    let restored_settings = load_persisted_settings_with_timeout(services, remaining).await?;
    let restored_rules = &restored_settings.settings.terminal.keyword_highlights.rules;
    if restored_rules != &before_delete_rules {
        return Err(io::Error::other(format!(
            "keyword undo readback did not restore rule identity, fields, and order for {new_rule_id}"
        ))
        .into());
    }
    let undo_elapsed_ms = undo_started_at.elapsed().as_millis() as u64;
    if undo_elapsed_ms >= 15_000 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("keyword undo completed outside the 15-second window: {undo_elapsed_ms}ms"),
        )
        .into());
    }
    let restored_order = restored_rules
        .iter()
        .map(|rule| rule.id.as_str())
        .collect::<Vec<_>>()
        .join("|");
    let expected_order = before_delete_rules
        .iter()
        .map(|rule| rule.id.as_str())
        .collect::<Vec<_>>()
        .join("|");
    let lifecycle_expected = format!("restored={new_rule_id}|order={expected_order}");
    let lifecycle_observed = format!("restored={new_rule_id}|order={restored_order}");
    lifecycle_checks.push(KeywordLifecycleCheck {
        action: "undo-keyword-deletion-within-15-seconds",
        passed: true,
        expected: lifecycle_expected,
        observed: lifecycle_observed,
        elapsed_ms: Some(undo_elapsed_ms),
    });

    Ok((
        SettingCheck {
            action: "save-keyword-and-cancel-unsaved-edit",
            passed: true,
            expected: "settings-parity-keyword|isolated acceptance".to_owned(),
            observed: format!("{}|{}", final_rule.pattern, final_rule.note),
            capture: Some(capture),
        },
        lifecycle_checks,
        adjustment_checks,
    ))
}

/// Selects a production category and waits for protocol reads so screenshots retain settled runtime state.
async fn ensure_page(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    page_id: &str,
    expected_section: &str,
) -> Result<SettingsAcceptanceState, Box<dyn Error>> {
    let current = root_state(cx, root, window)?;
    if !current.modal_open() {
        return Err(io::Error::other("settings modal was unexpectedly closed").into());
    }
    if current.page_id() != expected_section {
        let selector = format!("preferences-nav-{page_id}");
        reveal_navigation_selector(cx, window, &selector).await?;
        click_selector(cx, window, &selector)?;
    }
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open()
            && state.page_id() == expected_section
            && (page_id != "external-launch" || state.protocol_settled())
            && (page_id != "sync" || state.sync_ready())
    })
    .await
}

/// Compact windows clip items below the sidebar; scroll per real clip bounds, never judging clickability by in-window coordinates alone.
///
/// @author kongweiguang
async fn reveal_navigation_selector(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> Result<(), Box<dyn Error>> {
    for _ in 0..16 {
        let revealed = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            let viewport = selector_bounds(window, "preferences-navigation-viewport")?;
            let id: ElementId = selector.to_owned().into();
            let target = gpui_kit::base::test_support::find(window, &[], &id)
                .ok_or_else(|| io::Error::other(format!("missing navigation {selector}")))?
                .bounds();
            if bounds_inside_viewport(target, viewport) {
                return Ok::<_, io::Error>(true);
            }
            let delta = if target.origin.y < viewport.origin.y {
                180.
            } else {
                -180.
            };
            let event = ScrollEvent {
                position: viewport.center(),
                delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
                touch_phase: TouchPhase::Moved,
                ..ScrollEvent::default()
            };
            let _ = window.dispatch_event(event.to_platform_input(), app);
            Ok(false)
        })??;
        if revealed {
            return Ok(());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    Err(io::Error::other(format!(
        "navigation {selector} did not enter its scroll viewport"
    ))
    .into())
}

/// Wait for the restricted state and on timeout output safe runtime state and settings transaction phase, distinguishing save errors, theme projection, and terminal snapshot issues.
///
/// @author kongweiguang
async fn wait_for_state<F>(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    deadline: Instant,
    mut condition: F,
) -> Result<SettingsAcceptanceState, Box<dyn Error>>
where
    F: FnMut(&SettingsAcceptanceState) -> bool,
{
    loop {
        let state = root_state(cx, root, window)?;
        if condition(&state) {
            return Ok(state);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "settings state wait timed out: page={}, modal={}, ready={}, loading={}, draft_ready={}, dirty={}, draft_diagnostic={}, theme={:?}, app_draft={:?}, app_applied={:?}, kit_matches={}, terminal_generation={}, rendered_terminal={}, sessions={}, density={:?}, rules={:?}, language={:?}, selected_language={:?}, protocol_settled={}, sync_ready={}, sync_busy={}, sync_outcome={:?}, sync_error_present={}",
                state.page_id(),
                state.modal_open(),
                state.settings_ready(),
                state.settings_loading(),
                state.draft_ready(),
                state.draft_dirty(),
                state.draft_diagnostic(),
                state.draft_theme_mode(),
                state.draft_app_color_scheme(),
                state.applied_app_color_scheme(),
                state.kit_theme_matches_app_color(),
                state.terminal_palette_update_generation(),
                state.rendered_terminal_palette().is_some(),
                state.ready_local_session_ids().len(),
                state.draft_density(),
                state.draft_keyword_rule_count(),
                state.draft_interface_language(),
                state.selected_interface_language(),
                state.protocol_settled(),
                state.sync_ready(),
                state.sync_busy(),
                state.sync_result().map(|result| result.outcome),
                state.sync_error().is_some(),
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Attach a phase to waits with explicit targets, avoiding timeouts only guessing the failed step from the final Root snapshot.
///
/// @author kongweiguang
async fn wait_for_state_with_stage<F>(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    deadline: Instant,
    stage: &str,
    condition: F,
) -> Result<SettingsAcceptanceState, Box<dyn Error>>
where
    F: FnMut(&SettingsAcceptanceState) -> bool,
{
    match wait_for_state(cx, root, window, deadline, condition).await {
        Ok(state) => Ok(state),
        Err(error) => Err(io::Error::other(format!("{stage}: {error}")).into()),
    }
}

/// First drive the hidden window to draw a production Root frame, then read state, ensuring render-derived selection values are synced.
///
/// @author kongweiguang
fn root_state(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> Result<SettingsAcceptanceState, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        window.refresh();
        draw_acceptance_frame(window, app);
        root.update(app, |root, cx| root.settings_acceptance_state(cx))
    })?)
}

/// Explicitly run the GPUI next-frame callback in the hidden acceptance window and draw an extra frame when the callback updates state.
///
/// @author kongweiguang
fn draw_acceptance_frame(window: &mut gpui::Window, app: &mut App) {
    let frame = window.draw(app);
    frame.clear(app);
    if window.simulate_next_frame(app) > 0 {
        let frame = window.draw(app);
        frame.clear(app);
    }
}

/// Verify Root's logical size matches the request and that each PNG uses raster size matching the current display scale.
///
/// @author kongweiguang
fn verify_capture_dimensions(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    width: u32,
    height: u32,
    captures: &[CaptureRecord],
) -> Result<(), Box<dyn Error>> {
    let (logical_width, logical_height, scale_factor) = window.update(cx, |_, window, _| {
        (
            window.bounds().size.width.as_f32(),
            window.bounds().size.height.as_f32(),
            window.scale_factor(),
        )
    })?;
    if logical_width != width as f32 || logical_height != height as f32 {
        return Err(io::Error::other(format!(
            "settings window logical size mismatch: requested={}x{}, observed={logical_width:.1}x{logical_height:.1}",
            width, height
        ))
        .into());
    }
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return Err(io::Error::other(format!(
            "settings window scale factor is invalid: {scale_factor}"
        ))
        .into());
    }
    let expected_width = (width as f32 * scale_factor).round() as u32;
    let expected_height = (height as f32 * scale_factor).round() as u32;
    if let Some(capture) = captures
        .iter()
        .find(|capture| capture.width != expected_width || capture.height != expected_height)
    {
        return Err(io::Error::other(format!(
            "settings screenshot size mismatch: file={}, expected={}x{} at scale {scale_factor:.3}, observed={}x{}",
            capture.file, expected_width, expected_height, capture.width, capture.height
        ))
        .into());
    }
    Ok(())
}

/// Send clicks using real control layout bounds; plain containers only serve as scopes and do not pretend to be interactive controls.
///
/// @author kongweiguang
fn click_selector(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        let frame = window.draw(app);
        frame.clear(app);
        let bounds = selector_bounds(window, selector)?;
        click_bounds(window, app, bounds, selector)
    })??;
    Ok(())
}

/// Distinguish Kit numeric controls' shared increment/decrement child buttons by parent container identity.
///
/// @author kongweiguang
fn click_scoped_selector(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    parent: &str,
    child: &str,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let parent_id: ElementId = parent.to_owned().into();
        let child_id: ElementId = child.to_owned().into();
        let matches = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|element| {
                element.visible()
                    && element.path().contains(&parent_id)
                    && element.path().last() == Some(&child_id)
            })
            .collect::<Vec<_>>();
        if matches.len() != 1 {
            return Err(io::Error::other(format!(
                "expected one visible {parent:?}/{child:?} control, found {}",
                matches.len()
            )));
        }
        click_bounds(window, app, matches[0].bounds(), child)
    })??;
    Ok(())
}

/// All native clicks share the same window bounds and input order, avoiding treating off-screen geometry as valid operations.
///
/// @author kongweiguang
fn click_bounds(
    window: &mut gpui::Window,
    app: &mut App,
    bounds: Bounds<gpui::Pixels>,
    selector: &str,
) -> Result<(), io::Error> {
    if !bounds_inside_viewport(bounds, window.visual_viewport_bounds()) {
        return Err(io::Error::other(format!(
            "selector {selector:?} is outside the visible viewport"
        )));
    }
    let position = bounds.center();
    for event in [
        MouseMoveEvent {
            position,
            ..MouseMoveEvent::default()
        }
        .to_platform_input(),
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            click_count: 1,
            ..MouseDownEvent::default()
        }
        .to_platform_input(),
        MouseUpEvent {
            button: MouseButton::Left,
            position,
            click_count: 1,
            ..MouseUpEvent::default()
        }
        .to_platform_input(),
    ] {
        let _ = window.dispatch_event(event, app);
    }
    Ok(())
}

/// Uses an observed child fully inside the production body clip so wheel events cannot hit the header or sidebar.
fn scroll_settings_content(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    page_id: &str,
    delta: f32,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        let frame = window.draw(app);
        frame.clear(app);
        let viewport = root.update(app, |root, cx| root.settings_acceptance_content_bounds(cx));
        let position = observed_settings_scroll_position(window, page_id, viewport)?;
        let event = ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
            touch_phase: TouchPhase::Moved,
            ..ScrollEvent::default()
        };
        let _ = window.dispatch_event(event.to_platform_input(), app);
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Locate inputs inside containers by full GPUI identity path, then fall back to debug selectors for ordinary layout.
/// Kit numeric inputs use input IDs with entity numbers, which must be supported alongside plain string inputs.
///
/// @author kongweiguang
fn selector_bounds(
    window: &gpui::Window,
    selector: &str,
) -> Result<Bounds<gpui::Pixels>, io::Error> {
    let selector_id: ElementId = selector.to_owned().into();
    let element = gpui_kit::base::test_support::find(window, &[], &selector_id).or_else(|| {
        let matches = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|element| is_scoped_input_path(element.path(), &selector_id))
            .collect::<Vec<_>>();
        (matches.len() == 1).then(|| matches[0].clone())
    });
    if let Some(element) = element {
        if !element.visible() {
            return Err(io::Error::other(format!(
                "observed ElementId {selector:?} is not visible"
            )));
        }
        return Ok(element.bounds());
    }
    window
        .debug_selector_bounds(selector)
        .ok_or_else(|| {
            let registered = gpui_kit::base::test_support::registered_paths(window);
            io::Error::other(format!(
                "missing observed ElementId or debug selector {selector:?}; registered paths: {registered}"
            ))
        })
}

/// Recognize only input leaves under the specified container; entity numbers distinguish multiple Kit numeric inputs on the same page.
///
/// @author kongweiguang
fn is_scoped_input_path(path: &[ElementId], selector: &ElementId) -> bool {
    path.contains(selector)
        && matches!(
            path.last(),
            Some(ElementId::Name(name) | ElementId::NamedInteger(name, _))
                if name.as_ref() == "input"
        )
}

/// Maps each settings section to the real scroll container already present in its production page tree.
fn settings_scroll_root(page_id: &str) -> Option<&'static str> {
    match page_id {
        "appearance" => Some("preferences-appearance"),
        "terminal" => Some("preferences-terminal"),
        "profiles" => Some("preferences-profile-form-scroll"),
        "keywords" => Some("settings-keyword-highlights-panel"),
        "suggestions" => Some("settings-suggestions-panel"),
        "sftp" => Some("preferences-sftp"),
        "external-launch" => Some("preferences-external-launch"),
        "mcp" => Some("preferences-mcp-settings"),
        "sync" => Some("preferences-configuration-sync"),
        "desktop" => Some("settings-desktop-page"),
        "shortcuts" => Some("settings-shortcuts-page"),
        "about" => Some("settings-about-page"),
        _ => None,
    }
}

/// Outer wheel avoids MCP preview and keyword sub-scroll areas, ensuring the page itself receives locating events.
///
/// @author kongweiguang
fn observed_settings_scroll_position(
    window: &gpui::Window,
    page_id: &str,
    viewport: Bounds<gpui::Pixels>,
) -> Result<gpui::Point<gpui::Pixels>, io::Error> {
    let root_name = settings_scroll_root(page_id)
        .ok_or_else(|| io::Error::other(format!("unknown settings scroll page {page_id:?}")))?;
    let root_id: gpui::ElementId = root_name.into();
    let nested_scroll_roots: &[&str] = match page_id {
        "mcp" => &["mcp-json-preview", "mcp-stdio-config-preview"],
        "keywords" => &["keyword-rule-list-scroll", "keyword-rule-editor-content"],
        _ => &[],
    };
    let viewport_center = viewport.center();
    let mut nearest: Option<(f32, gpui::Point<gpui::Pixels>)> = None;

    for element in gpui_kit::base::test_support::snapshots(window) {
        if !element.visible()
            || !element.path().contains(&root_id)
            || nested_scroll_roots
                .iter()
                .any(|nested_id| element.path().contains(&gpui::ElementId::from(*nested_id)))
        {
            continue;
        }
        let bounds = element.bounds();
        if !bounds_inside_viewport(bounds, viewport) {
            continue;
        }
        let center = bounds.center();
        let delta_x = center.x.as_f32() - viewport_center.x.as_f32();
        let delta_y = center.y.as_f32() - viewport_center.y.as_f32();
        let distance_squared = delta_x * delta_x + delta_y * delta_y;
        if nearest
            .as_ref()
            .is_none_or(|(nearest_distance, _)| distance_squared < *nearest_distance)
        {
            nearest = Some((distance_squared, center));
        }
    }

    nearest.map(|(_, position)| position).ok_or_else(|| {
        let registered = gpui_kit::base::test_support::registered_paths(window);
        io::Error::other(format!(
            "settings page {page_id:?} has no visible observed control for scrolling; registered paths: {registered}"
        ))
    })
}

/// After clicking, draw the focus handoff frame first, then clear and type via real keys; hidden windows have no automatic system frames,
/// so not drawing explicitly sends text to the previous frame's input handler, causing false native acceptance failures.
///
/// @author kongweiguang
fn click_and_type(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
    value: &str,
) -> Result<(), Box<dyn Error>> {
    click_selector(cx, window, selector)?;
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(())
    })??;
    press_key(cx, window, "secondary-a")?;
    press_key(cx, window, "backspace")?;
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        for character in value.chars() {
            let key = character.to_string();
            let keystroke = Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: key.clone(),
                key_char: Some(key),
            };
            window.dispatch_keystroke(keystroke, app);
        }
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Dispatches a named GPUI keystroke to the focused production control.
fn press_key(cx: &mut AsyncApp, window: AnyWindowHandle, key: &str) -> Result<(), Box<dyn Error>> {
    let os = kerminal_ui::KeybindingPlatform::current().operating_system();
    let keystroke = Keystroke::parse_with_os(key, os)
        .map_err(|error| io::Error::other(format!("invalid acceptance key {key}: {error}")))?;
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.dispatch_keystroke(keystroke, app);
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Re-send program-simulated long press and release, specifically covering cases where the first press already changed focus or closed the overlay.
///
/// @author kongweiguang
fn repeat_then_release_key(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    key: &str,
) -> Result<(), Box<dyn Error>> {
    let os = kerminal_ui::KeybindingPlatform::current().operating_system();
    let keystroke = Keystroke::parse_with_os(key, os)
        .map_err(|error| io::Error::other(format!("invalid acceptance key {key}: {error}")))?;
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.dispatch_event(
            gpui_kit::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: true,
                prefer_character_input: false,
            }
            .to_platform_input(),
            app,
        );
        window.dispatch_event(gpui_kit::KeyUpEvent { keystroke }.to_platform_input(), app);
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Advance layout in the hidden window first, then reject screenshots not matching the current physical viewport, avoiding recording the initial 1x1 target as visual acceptance success.
///
/// @author kongweiguang
fn save_frame(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    path: PathBuf,
) -> Result<CaptureRecord, Box<dyn Error>> {
    let file = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid screenshot filename"))?
        .to_owned();
    let (width, height, pixel_sha256) = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let image = window.render_to_image().map_err(io::Error::other)?;
        let width = image.width();
        let height = image.height();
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
                "native screenshot does not match viewport: expected={expected_width:.3}x{expected_height:.3}, observed={width}x{height}, scale={scale}"
            )));
        }
        if !image
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
        {
            return Err(io::Error::other(
                "native renderer returned a fully transparent image",
            ));
        }
        let hash = kerminal_infrastructure::encode_lower_hex(&Sha256::digest(image.as_raw()));
        image.save(&path).map_err(io::Error::other)?;
        Ok::<_, io::Error>((width, height, hash))
    })??;
    Ok(CaptureRecord {
        file,
        width,
        height,
        pixel_sha256,
    })
}

/// Tolerate only float rounding of fractional-scale layout, still rejecting actually clipped controls and empty viewports.
/// Locating wheel keeps a one-logical-pixel minimum step, avoiding ineffective micro-scrolls repeatedly consuming the acceptance budget.
///
/// @author kongweiguang
fn bounds_inside_viewport(bounds: Bounds<gpui::Pixels>, viewport: Bounds<gpui::Pixels>) -> bool {
    let rounding = px(0.001);
    !bounds.is_empty()
        && !viewport.is_empty()
        && bounds.origin.x + rounding >= viewport.origin.x
        && bounds.origin.y + rounding >= viewport.origin.y
        && bounds.origin.x + bounds.size.width <= viewport.origin.x + viewport.size.width + rounding
        && bounds.origin.y + bounds.size.height
            <= viewport.origin.y + viewport.size.height + rounding
}

/// Reuses the native isolation proof: visible windows always fail, while active windows pass only on a proven private desktop.
fn ensure_hidden_window(window: &gpui::Window) -> Result<(), io::Error> {
    let evidence = crate::right_rail_acceptance::isolation::capture()?;
    ensure_hidden_state(&evidence, window.is_visible(), window.is_window_active())
}

/// Routes the native probe and deterministic tests through one isolation policy.
fn ensure_hidden_state(
    evidence: &crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
    visible: bool,
    active: bool,
) -> Result<(), io::Error> {
    evidence.validate_window_state(visible, active)
}

/// Maps the tested enum to the same lowercase value written by settings.
fn density_id(value: InterfaceDensity) -> &'static str {
    match value {
        InterfaceDensity::Compact => "compact",
        InterfaceDensity::Comfortable => "comfortable",
        InterfaceDensity::Spacious => "spacious",
    }
}

/// Maps theme modes to the stable lower-case settings representation used by readback checks.
fn theme_mode_id(value: ThemeMode) -> &'static str {
    match value {
        ThemeMode::System => "system",
        ThemeMode::Light => "light",
        ThemeMode::Dark => "dark",
    }
}

/// Stores only the first failure so shutdown errors cannot hide the interaction that failed.
fn set_failure(failure: &Arc<Mutex<Option<String>>>, message: String) {
    let mut failure = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if failure.is_none() {
        *failure = Some(message);
    }
}

#[cfg(test)]
#[path = "../unit/settings_acceptance_args.rs"]
mod args_tests;

#[cfg(test)]
#[path = "../unit/settings_acceptance_selectors.rs"]
mod selector_tests;

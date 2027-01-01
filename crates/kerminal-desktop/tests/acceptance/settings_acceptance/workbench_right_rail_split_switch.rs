//! Right-rail split-switch acceptance in isolated native windows.
//!
//! Switch pane focus and split targets only via production controls, then prove with exact command history entry IDs that
//! right-rail data follows the current pane; fixed-area geometry and pixel hashes are recorded separately, with no single screenshot replacing transition evidence.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    error::Error,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gpui::{Bounds, Pixels, px};
use gpui_kit::{
    AnyWindowHandle, AsyncApp, Entity, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent,
};
use kerminal_application::preferences::{ProfileDraft, ToolRailToolId};
use kerminal_domain::{
    commands::{CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget},
    identity::{PaneId, SessionId},
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::*;

const RIGHT_RAIL_SPLIT_SWITCH_ENV: &str = "KERMINAL_RIGHT_RAIL_SPLIT_SWITCH_ACCEPTANCE";
pub(super) const REPORT_FILE: &str = "right-rail-split-switch-report.json";
pub(super) const CLEANUP_FILE: &str = "right-rail-split-switch-cleanup.json";
const FIRST_SAMPLE_COVERAGE: &str = "single-draw-after-click-dispatch-in-same-window-update; renderer-first-present-and-first-gpui-draw-not-proven";
// The timing start precedes actual click_bounds and excludes pre-click selector lookup/pre-draw; first sample and transition frames
// both count from the same click instant, but each reads elapsed after its own screenshot, hash, and persistence complete.
const TIMING_ORIGIN: &str = "Instant::now immediately before synthetic click dispatch, after pre-click selector lookup and viewport validation; first-sample duration includes click dispatch, one explicit draw/clear, render_to_image, region hashing, PNG save, and row checks; transition/settled durations use the same click origin and include each frame's settle wait, capture work, and final copy";
const TIMING_PRECISION: &str = "microseconds";
const ROW_EVIDENCE_SCOPE: &str =
    "rendered-logs-page-selectors; not-a-full-history-or-backing-store-enumeration";
const INTERMEDIATE_CLAIM: &str =
    "target-data-visible-old-data-absent-intermediate-sample-not-animation";
// workbench_motion's show_private_motion_window compiles only under the acceptance-metrics feature,
// and validates by left-sidebar motion window title/focus semantics; the current right-rail build lacks that feature and does not allow turning hidden
// sampling into a visible window, so it is not borrowed here and normal-window present remains explicitly marked unverified.
const TARGET_DATA_BOUNDARY: &str = "hidden-window-manual-draw; window is hidden and may be OS-inactive; its active state is reported separately and is not a normal-window present proof; intermediate target-data samples only; normal-window present, opacity, running state, and 140ms fade are not instrumented or proven; hash difference is not an animation measurement";
const FADE_LIMITATION: &str = "target-data intermediate samples only; normal-window present, opacity, running state, and 140ms fade duration are not instrumented or proven; hash difference is not an animation measurement";
const NO_INTERMEDIATE_LIMITATION: &str = "no transition sample showed the active target pane with the new row visible/present and the old row absent; normal-window present, opacity, running state, and 140ms fade duration are also not instrumented or proven";
const OBSERVATION_BOUNDARY: &str = "hidden-window; window is hidden and may be OS-inactive; acceptance-active override enabled; manual draw_acceptance_frame/window.draw+clear; window active state is reported separately and is not a normal-window present proof; target-data intermediate samples only; normal-window present, opacity, running state, and 140ms fade are not proven; KnownFolder paths are not redirected and the process is not a file sandbox";
const STATUS_SCOPE: &str = "right-rail-target-data-switch-and-environment; not-animation-not-window-present-not-file-sandbox";
const PIXEL_MIN_DISTINCT_RGB: u32 = 8;
const PIXEL_MIN_LUMA_RANGE: u8 = 8;
const LOGS_LIST_MIN_DISTINCT_RGB: u32 = 4;
const LOGS_LIST_MIN_LUMA_RANGE: u8 = 4;
const ENVIRONMENT_PROBE_SCOPE: &str = "outer-isolated-pwsh-probe-only; child shell inherits trusted modules and is not separately probed";
const PSREADLINE_HISTORY_SCOPE: &str = "outer-isolated-pwsh-probe-plus-run-root-env-mapping; child shell actual path is inferred, not probed";
const KNOWN_FOLDER_GUARD: &str = "checkpoints only: initial active tool must be None or Logs and final active tool must be Logs; transient activation and other components' KnownFolder access are not proven";
const TRUSTED_MODULE_COMMANDS_SCOPE: &str = "outer-isolated-pwsh-probe-only; child shell inherits trusted modules but is not separately probed";
const PROFILE_B_ID: &str = "acceptance-right-rail-split-b";
const PROFILE_B_NAME: &str = "Acceptance Right Rail Split B";
const PROFILE_B_CWD_DIR: &str = "right-rail-split-b-cwd";
const SPLIT_TARGET_B_KEY: &str = "local:acceptance-right-rail-split-b";
const MARKER_A: &str = "echo KERMINAL_RIGHT_RAIL_SPLIT_A";
const MARKER_B: &str = "echo KERMINAL_RIGHT_RAIL_SPLIT_B";
const ROW_A: &str = "a";
const ROW_B: &str = "b";
const SWITCH_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_TRANSITION_FRAMES: usize = 24;
const GEOMETRY_TOLERANCE: f32 = 0.6;
const FIXED_REGIONS: [(&str, &str); 5] = [
    ("navigationRail", "workbench-tool-rail"),
    ("workspaceTabs", "workspace-tabs-view"),
    ("rightRailCard", "rr-logs-card"),
    ("rightRailToolbar", "rr-logs-source"),
    ("logsList", "rr-logs-list"),
];

/// Environment isolation evidence only covers the child process env whitelist; Windows KnownFolder APIs do not guarantee honoring these values,
/// so known_folder_api_covered is fixed false, avoiding describing path simulation as system-level global isolation.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EnvironmentIsolationEvidence {
    scope: &'static str,
    validated_before_composition: bool,
    home: String,
    appdata: String,
    localappdata: String,
    temp: String,
    ps_module_path: String,
    psreadline_history_expected_path: String,
    psreadline_history_scope: &'static str,
    psreadline_history_child_actual_verified: bool,
    module_probe_verified: bool,
    module_probe_scope: &'static str,
    config_root: String,
    program_data: String,
    public: String,
    known_folder_api_covered: bool,
}

/// KnownFolder APIs are not redirected by process env vars; record only two boundary checkpoints here, without claiming
/// no other tool was briefly activated during capture or that other components never accessed KnownFolder paths.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KnownFolderEvidence {
    redirected: bool,
    content_access_guard: &'static str,
    initial_active_tool_checked: bool,
    final_active_tool_is_logs: bool,
    transient_activation_verified: bool,
    psreadline_history_expected_path: String,
    psreadline_history_expected_under_isolated_appdata: bool,
    psreadline_history_child_actual_verified: bool,
    trusted_modules: String,
    trusted_module_commands_verified: bool,
    trusted_module_commands_scope: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RightRailSplitSwitchReport {
    schema_version: u32,
    capture_mode: &'static str,
    capture_backend: &'static str,
    input_source: &'static str,
    native_isolation: crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
    config_directory: String,
    temp_directory: String,
    debug_build: bool,
    environment_isolation: EnvironmentIsolationEvidence,
    known_folder_evidence: KnownFolderEvidence,
    local_profile_shell: String,
    scale_factor: f32,
    window_visible: bool,
    window_active: bool,
    window_width: f32,
    window_height: f32,
    row_evidence_scope: &'static str,
    system_appearance_verified: bool,
    fixed_regions: Vec<FixedRegionSpec>,
    profile_a: ProfileEvidence,
    profile_b: ProfileEvidence,
    profile_markers_distinct: bool,
    pane_sessions_distinct: bool,
    workspace_preserved: bool,
    themes: Vec<ThemeSwitchEvidence>,
    target_data_observation: TargetDataObservation,
    status_scope: &'static str,
    window_hidden_verified: bool,
    acceptance_active_override: bool,
    manual_draw_used: bool,
    normal_window_present_verified: bool,
    observation_boundary: &'static str,
    status: &'static str,
}

/// Intermediate state only proves target data was really rendered during switching, not transparency, normal-window present, or 140ms fade-in;
/// these uninstrumented items are fixed reported false, avoiding exaggerating "data visible" into "animation seen".
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetDataObservation {
    observed: bool,
    observed_directions: usize,
    total_directions: usize,
    claim: &'static str,
    opacity_observed: bool,
    fade_duration_verified: bool,
    window_present_verified: bool,
    measurement_boundary: &'static str,
    limitation: &'static str,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FixedRegionSpec {
    key: &'static str,
    selector: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProfileEvidence {
    profile_id: String,
    profile_name: String,
    split_target_key: Option<&'static str>,
    pane_id: String,
    session_id: String,
    marker_command: &'static str,
    history_entry_id: String,
    history_profile_id: Option<String>,
    cwd: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ThemeSwitchEvidence {
    theme: &'static str,
    effective_theme: String,
    theme_claim: &'static str,
    system_follow_verified: bool,
    a_baseline: FrameEvidence,
    a_to_b: TransitionEvidence,
    b_to_a: TransitionEvidence,
    fixed_geometry_stable: bool,
    target_hashes_distinct: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FrameEvidence {
    requested_focus_pane_id: String,
    active_pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample_elapsed_ms: Option<u64>,
    // Milliseconds truncate to 0; microsecond fields keep real measurements and are used for script ordering checks.
    #[serde(skip_serializing_if = "Option::is_none")]
    sample_elapsed_micros: Option<u64>,
    a_marker_row_visible_in_current_page: bool,
    b_marker_row_visible_in_current_page: bool,
    a_marker_row_present_in_current_page: bool,
    b_marker_row_present_in_current_page: bool,
    // Uniformly gate pixel content of the area and log list; fully transparent, pure black, or uniform blank frames cannot fake valid samples by differing hashes.
    pixel_content: Vec<PixelContentEvidence>,
    regions: Vec<RegionEvidence>,
    capture: CaptureRecord,
}

/// Per-pixel stats only look at color count and brightness span of the sampled area, not interpreting color semantics;
/// thresholds only reject fully transparent, pure black, or uniform blank, not extending "content exists" into "target data correct".
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PixelContentEvidence {
    key: &'static str,
    physical_bounds: PhysicalBoundsEvidence,
    sampled_pixels: u64,
    distinct_rgb_colors: u32,
    luma_min: u8,
    luma_max: u8,
    fully_transparent: bool,
    required_min_distinct_rgb_colors: u32,
    required_min_luma_range: u8,
    content_verified: bool,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhysicalBoundsEvidence {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

#[derive(Clone, Copy)]
struct PhysicalRect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RegionEvidence {
    key: &'static str,
    selector: &'static str,
    bounds: BoundsEvidence,
    pixel_sha256: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct BoundsEvidence {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TransitionEvidence {
    from_pane_id: String,
    to_pane_id: String,
    expected_row: &'static str,
    forbidden_row: &'static str,
    expected_row_visible_in_current_page: bool,
    forbidden_row_absent_from_current_page: bool,
    first_sample: FrameEvidence,
    first_sample_coverage: &'static str,
    transition_frames: Vec<FrameEvidence>,
    settled_frame: FrameEvidence,
    elapsed_ms: u64,
    elapsed_micros: u64,
    timing_origin: &'static str,
    timing_precision: &'static str,
    intermediate_state_observed: bool,
    intermediate_frame_count: usize,
    first_intermediate_elapsed_ms: Option<u64>,
    // Milliseconds also truncate; intermediate frame ordering uses microseconds, and milliseconds remain readable info only.
    first_intermediate_elapsed_micros: Option<u64>,
    intermediate_claim: &'static str,
    opacity_observed: bool,
    fade_duration_verified: bool,
    limitation: &'static str,
    target_hash_changed: bool,
    fixed_geometry_stable: bool,
    data_transition_passed: bool,
}

/// One render carries both row state for observation and optional persisted records, avoiding observe and capture
/// drawing separately and the wait loop consuming the "first post-click sample" early.
struct LogsSnapshot {
    active_pane_id: Option<String>,
    a_marker_row_visible_in_current_page: bool,
    b_marker_row_visible_in_current_page: bool,
    a_marker_row_present_in_current_page: bool,
    b_marker_row_present_in_current_page: bool,
    pixel_content: Vec<PixelContentEvidence>,
    regions: Vec<RegionEvidence>,
    capture: Option<CaptureRecord>,
}

struct LogsObservation {
    active_pane_id: Option<String>,
    expected_row_visible: bool,
    expected_row_present: bool,
    forbidden_row_visible: bool,
    forbidden_row_present: bool,
    regions: Vec<RegionEvidence>,
}

struct HistoryEvidence {
    entry_id: String,
    profile_id: Option<String>,
}

/// Inputs, identity, and fixed-area references for one A/B switch are grouped in one request,
/// avoiding long parameter lists misaligning direction, row target, and source frame at call sites.
struct SwitchRequest<'a> {
    output_directory: &'a Path,
    theme_name: &'a str,
    direction: &'static str,
    from_pane: &'a str,
    to_pane: &'a str,
    expected_row: &'static str,
    entry_a: &'a str,
    entry_b: &'a str,
    source_frame: &'a FrameEvidence,
    reference: &'a [RegionEvidence],
}

impl BoundsEvidence {
    /// Fixed areas store only logical coordinates with pixel hashes separate, so scripts can check different scales with the same tolerance.
    ///
    /// @author kongweiguang
    fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        Self {
            x: bounds.origin.x.as_f32(),
            y: bounds.origin.y.as_f32(),
            width: bounds.size.width.as_f32(),
            height: bounds.size.height.as_f32(),
        }
    }
}

/// Specialty entries must be explicitly enabled by the private desktop runner; ordinary workbench acceptance bears no extra split or command input.
///
/// @author kongweiguang
pub(super) fn requested() -> bool {
    std::env::var_os(RIGHT_RAIL_SPLIT_SWITCH_ENV).as_deref() == Some(OsStr::new("1"))
}

/// Kerminal's `--output-dir` entry requires the leaf run root not to exist yet, so the parent must not pre-create
/// HOME/TEMP and other subdirectories. Here whitelist directories are created after the child creates the run root, ensuring env checks
/// see real writable directories rather than paths declared only in env vars but absent on the filesystem.
///
/// @author kongweiguang
pub(super) fn prepare_isolated_environment(output_directory: &Path) -> Result<(), Box<dyn Error>> {
    for relative in [
        "home/AppData/Roaming",
        "home/AppData/Roaming/Microsoft/Windows/PowerShell/PSReadLine",
        "home/AppData/Local",
        "home/AppData/Local/Microsoft/Windows/PowerShell",
        "temp",
        "program-data",
        "public",
    ] {
        fs::create_dir_all(output_directory.join(relative)).map_err(|error| {
            io::Error::other(format!(
                "right-rail isolated directory {relative} cannot be created: {error}"
            ))
        })?;
    }
    Ok(())
}

/// Child env is rebuilt whitelist-style by PowerShell; here before DesktopComposition and PTY startup,
/// verify HOME, KnownFolder simulated directories, TEMP, PowerShell module directory, config root, and GIT isolation values item by item.
/// Checking only env vars cannot prove Windows KnownFolder APIs also honor them, so global metadata isolation is not claimed.
///
/// @author kongweiguang
pub(super) fn validate_isolated_environment(
    output_directory: &Path,
    config_directory: &Path,
) -> Result<EnvironmentIsolationEvidence, Box<dyn Error>> {
    if !cfg!(windows) {
        return Err(io::Error::other(
            "right-rail split acceptance environment isolation is only defined on Windows",
        )
        .into());
    }
    let home = output_directory.join("home");
    let appdata = home.join("AppData").join("Roaming");
    let localappdata = home.join("AppData").join("Local");
    let temp = output_directory.join("temp");
    let program_data = output_directory.join("program-data");
    let public = output_directory.join("public");
    // The module directory cannot point to an empty run-local directory: shell integration depends on pwsh's bundled
    // PSReadLine/Utility/Management. Here accept only the single trusted PSHOME\Modules given by the parent probe.
    let trusted_modules = PathBuf::from(required_environment_string(
        "KERMINAL_RIGHT_RAIL_TRUSTED_MODULES",
    )?);
    let psreadline_history = PathBuf::from(required_environment_string(
        "KERMINAL_RIGHT_RAIL_PSREADLINE_HISTORY",
    )?);
    for (label, directory) in [
        ("home", home.as_path()),
        ("APPDATA", appdata.as_path()),
        ("LOCALAPPDATA", localappdata.as_path()),
        ("TEMP", temp.as_path()),
        ("PSModulePath", trusted_modules.as_path()),
        ("ProgramData", program_data.as_path()),
        ("PUBLIC", public.as_path()),
        ("config", config_directory),
    ] {
        let metadata = fs::metadata(directory).map_err(|error| {
            io::Error::other(format!("{label} directory is unavailable: {error}"))
        })?;
        if !metadata.is_dir() {
            return Err(io::Error::other(format!("{label} is not a directory")).into());
        }
    }
    for module in [
        "PSReadLine",
        "Microsoft.PowerShell.Utility",
        "Microsoft.PowerShell.Management",
    ] {
        if !trusted_modules.join(module).is_dir() {
            return Err(io::Error::other(format!(
                "trusted PowerShell module directory is missing {module}"
            ))
            .into());
        }
    }

    for (name, expected) in [
        ("USERPROFILE", home.as_path()),
        ("HOME", home.as_path()),
        ("APPDATA", appdata.as_path()),
        ("LOCALAPPDATA", localappdata.as_path()),
        ("TEMP", temp.as_path()),
        ("TMP", temp.as_path()),
        ("TMPDIR", temp.as_path()),
        ("KERMINAL_CONFIG_ROOT", config_directory),
        ("ProgramData", program_data.as_path()),
        ("PUBLIC", public.as_path()),
    ] {
        require_same_environment_path(name, expected)?;
    }
    // PSModulePath must be a single trusted directory, without appending user module paths or run-local empty directories.
    let ps_module_path = required_environment_string("PSModulePath")?;
    if ps_module_path.contains(';') {
        return Err(io::Error::other(
            "right-rail PSModulePath must contain exactly one trusted pwsh module directory",
        )
        .into());
    }
    require_same_environment_path("PSModulePath", &trusted_modules)?;
    let expected_history = appdata
        .join("Microsoft")
        .join("Windows")
        .join("PowerShell")
        .join("PSReadLine")
        .join("ConsoleHost_history.txt");
    if normalize_lexical_path(&psreadline_history) != normalize_lexical_path(&expected_history) {
        return Err(
            io::Error::other("PSReadLine history path escaped the isolated APPDATA root").into(),
        );
    }
    if required_environment_string("KERMINAL_RIGHT_RAIL_MODULE_PROBE_VERIFIED")? != "1" {
        return Err(io::Error::other(
            "right-rail trusted PowerShell module probe was not verified",
        )
        .into());
    }

    let home_drive = required_environment_string("HOMEDRIVE")?;
    let home_path = required_environment_string("HOMEPATH")?;
    if !home_drive.ends_with(':') || !home_path.starts_with('\\') {
        return Err(io::Error::other("HOMEDRIVE/HOMEPATH are not in Windows drive form").into());
    }
    let combined_home = PathBuf::from(format!(
        "{}{}",
        home_drive.trim_end_matches('\\'),
        home_path
    ));
    if !same_path(&combined_home, &home) {
        return Err(
            io::Error::other("HOMEDRIVE/HOMEPATH do not resolve to the isolated HOME").into(),
        );
    }

    for (name, expected) in [
        ("USERNAME", "acceptance"),
        ("USERDOMAIN", "KERMINAL_ACCEPTANCE"),
        ("COMPUTERNAME", "KERMINAL-ACCEPTANCE"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_SYSTEM", "NUL"),
        ("GIT_ALLOW_PROTOCOL", "file"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ] {
        let actual = required_environment_string(name)?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(io::Error::other(format!(
                "right-rail isolated environment value {name} is not {expected}"
            ))
            .into());
        }
    }

    // Profile Shell is the only executable in the whitelist allowed outside run root; it must be given as an absolute path
    // by the private desktop runner and truly exist, otherwise the child may fail to find a shell in the isolated environment
    // or fall back to another implementation, and later pane behavior is no longer attributable to this round's acceptance.
    let acceptance_shell = required_environment_string("KERMINAL_WORKBENCH_ACCEPTANCE_POWERSHELL")?;
    let acceptance_shell = Path::new(&acceptance_shell);
    if !acceptance_shell.is_absolute() || !acceptance_shell.is_file() {
        return Err(io::Error::other(
            "right-rail acceptance PowerShell must be an existing absolute file",
        )
        .into());
    }

    let expected_git_config = config_directory
        .join(".acceptance-sync")
        .join("global.gitconfig");
    let actual_git_config = required_environment_string("GIT_CONFIG_GLOBAL")?;
    if normalize_lexical_path(Path::new(&actual_git_config))
        != normalize_lexical_path(&expected_git_config)
    {
        return Err(
            io::Error::other("GIT_CONFIG_GLOBAL escaped the isolated configuration root").into(),
        );
    }

    let system_root = PathBuf::from(required_environment_string("SystemRoot")?);
    let system_root = system_root.canonicalize().map_err(|error| {
        io::Error::other(format!("SystemRoot cannot be canonicalized: {error}"))
    })?;
    // WINDIR is another common Windows system directory alias; when inconsistent with SystemRoot,
    // although the whitelist only allows system PATH, the child may resolve components from the other directory, so reject directly.
    let windows_dir = PathBuf::from(required_environment_string("WINDIR")?);
    if !same_path(&windows_dir, &system_root) {
        return Err(io::Error::other("WINDIR does not resolve to SystemRoot").into());
    }
    let path_value = required_environment_string("PATH")?;
    let mut path_entries = 0_usize;
    for entry in path_value.split(';') {
        if entry.trim().is_empty() {
            return Err(io::Error::other("isolated PATH contains an empty entry").into());
        }
        let canonical = Path::new(entry).canonicalize().map_err(|error| {
            io::Error::other(format!(
                "isolated PATH entry cannot be canonicalized: {error}"
            ))
        })?;
        if !canonical.starts_with(&system_root) {
            return Err(io::Error::other(format!(
                "isolated PATH entry escaped SystemRoot: {entry}"
            ))
            .into());
        }
        path_entries += 1;
    }
    if path_entries == 0 {
        return Err(io::Error::other("isolated PATH is empty").into());
    }
    Ok(EnvironmentIsolationEvidence {
        // The native app child uses a strict whitelist; outer pwsh only rewrites controlled values without clearing other inherited vars,
        // so scope cannot be written as full isolation of the whole chain.
        scope: "native-child-process-environment-whitelist; outer-pwsh-rewrites-controlled-values-but-does-not-scrub-inherited-variables; known-folder-api-not-covered",
        validated_before_composition: true,
        home: home.to_string_lossy().into_owned(),
        appdata: appdata.to_string_lossy().into_owned(),
        localappdata: localappdata.to_string_lossy().into_owned(),
        temp: temp.to_string_lossy().into_owned(),
        ps_module_path: trusted_modules.to_string_lossy().into_owned(),
        // The outer probe only proves pwsh version, PSModulePath, and parent history paths; real child shell history
        // files are inferred from the env mapping and not read back inside the child shell, so expected paths are not measured values.
        psreadline_history_expected_path: psreadline_history.to_string_lossy().into_owned(),
        psreadline_history_scope: PSREADLINE_HISTORY_SCOPE,
        psreadline_history_child_actual_verified: false,
        module_probe_verified: true,
        module_probe_scope: ENVIRONMENT_PROBE_SCOPE,
        config_root: config_directory.to_string_lossy().into_owned(),
        program_data: program_data.to_string_lossy().into_owned(),
        public: public.to_string_lossy().into_owned(),
        known_folder_api_covered: false,
    })
}

/// Env vars must point to the caller-given exclusive directory, not relying on string prefixes or user default directories.
///
/// @author kongweiguang
fn require_same_environment_path(name: &str, expected: &Path) -> Result<(), Box<dyn Error>> {
    let actual = std::env::var_os(name).ok_or_else(|| {
        io::Error::other(format!("right-rail isolated environment is missing {name}"))
    })?;
    if !same_path(&PathBuf::from(actual), expected) {
        return Err(io::Error::other(format!(
            "right-rail isolated environment {name} does not point to its run-local directory"
        ))
        .into());
    }
    Ok(())
}

/// Read required env vars and treat empty as failure, avoiding blank values counted as isolated.
///
/// @author kongweiguang
fn required_environment_string(name: &str) -> Result<String, Box<dyn Error>> {
    let value = std::env::var_os(name).ok_or_else(|| {
        io::Error::other(format!("right-rail isolated environment is missing {name}"))
    })?;
    let value = value.to_string_lossy();
    if value.trim().is_empty() {
        return Err(
            io::Error::other(format!("right-rail isolated environment {name} is empty")).into(),
        );
    }
    Ok(value.into_owned())
}

/// When the path exists canonicalize removes `..` and case differences; on failure treat as untrusted.
///
/// @author kongweiguang
fn same_path(actual: &Path, expected: &Path) -> bool {
    match (actual.canonicalize(), expected.canonicalize()) {
        (Ok(actual), Ok(expected)) => {
            normalize_lexical_path(&actual) == normalize_lexical_path(&expected)
        }
        _ => false,
    }
}

/// Lexical normalization only compares script-written absolute paths and does not replace actual filesystem isolation proof.
///
/// @author kongweiguang
fn normalize_lexical_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// The second local Profile must be written before the default Profile's revision list is generated,
/// otherwise setting default misses it and makes the split target catalog inconsistent with persisted revisions.
/// Set B a separate starting directory inside the isolated config root, readable at runtime from the pane's OSC7 directory,
/// distinguishing "B Profile truly used" from silent fallback to default Profile.
///
/// @author kongweiguang
pub(super) async fn prepare_profile(
    services: &kerminal_ui::AppServices,
    config_directory: &Path,
) -> Result<(), Box<dyn Error>> {
    if std::env::var_os(super::WORKBENCH_POWERSHELL_ENV).is_none() {
        return Err(io::Error::other(
            "right-rail split acceptance requires an explicit PowerShell path",
        )
        .into());
    }
    let working_directory = config_directory.join(PROFILE_B_CWD_DIR);
    fs::create_dir_all(&working_directory)?;
    let working_directory = working_directory.to_string_lossy().into_owned();
    let profile_service = services.profiles.clone();
    services
        .executor
        .clone()
        .run(move |_| async move {
            profile_service
                .save_profile(
                    ProfileDraft {
                        id: Some(PROFILE_B_ID.to_owned()),
                        name: PROFILE_B_NAME.to_owned(),
                        shell: acceptance_profile_shell(),
                        args: vec!["-NoLogo".to_owned(), "-NoProfile".to_owned()],
                        cwd: Some(working_directory),
                        env: Default::default(),
                        sidebar_group_id: None,
                        sort_order: 1,
                    },
                    None,
                )
                .await
        })
        .await?;
    Ok(())
}

/// Both local Profiles exist only in the isolated config root; command history distinguishes by exact pane/session,
/// and right-rail switch evidence depends on no real hosts, credentials, or the user's current window.
///
/// @author kongweiguang
pub(super) async fn capture(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    services: &kerminal_ui::AppServices,
    context: &WorkbenchContext,
    first_session: WorkbenchState,
) -> Result<(), Box<dyn Error>> {
    if std::env::var_os(super::WORKBENCH_POWERSHELL_ENV).is_none() {
        return Err(io::Error::other(
            "right-rail split acceptance requires an explicit PowerShell path",
        )
        .into());
    }
    split_directory::prepare_capture_surface(cx, window, context.width, context.height).await?;
    let output_directory = if context.output_directory.is_absolute() {
        context.output_directory.clone()
    } else {
        std::env::current_dir()?.join(&context.output_directory)
    };

    let initial_panes = wait_for_panes(cx, root, window, "initial local prompt", |panes| {
        panes.len() == 1
            && Some(panes[0].0.as_str()) == first_session.active_local_pane_id.as_deref()
            && panes[0].2.is_some()
    })
    .await?;
    let pane_a = initial_panes[0].0.clone();
    let session_a = initial_panes[0].1.clone();
    let cwd_a = initial_panes[0].2.clone();

    // Initial layout must have no open tool, or only Logs open; any mounted Files/SFTP may consume
    // real user directories returned by KnownFolder and must be rejected before first data collection.
    let initial_tool = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(root.read(app).right_rail_acceptance_active_tool())
    })??;
    if !matches!(initial_tool, None | Some(ToolRailToolId::Logs)) {
        return Err(io::Error::other(format!(
            "right-rail KnownFolder guard failed before capture: unexpected active tool {initial_tool:?}"
        ))
        .into());
    }

    activate_logs(cx, root, window).await?;
    focus_terminal_pane(cx, root, window, &pane_a, "source pane A focus").await?;
    type_terminal_command(cx, window, MARKER_A)?;
    let history_a = wait_for_history_entry(
        cx,
        services,
        &pane_a,
        &session_a,
        MARKER_A,
        "pane A history",
    )
    .await?;

    split_to_profile_b(cx, window, &pane_a).await?;
    let split_panes = wait_for_panes(cx, root, window, "profile B split readiness", |panes| {
        panes.len() == 2
            && panes
                .iter()
                .any(|pane| pane.0 == pane_a && pane.1 == session_a)
            && panes
                .iter()
                .any(|pane| pane.0 != pane_a && pane.1 != session_a && pane.2.is_some())
    })
    .await?;
    let split_pane = split_panes
        .into_iter()
        .find(|pane| pane.0 != pane_a)
        .ok_or_else(|| io::Error::other("right-rail split pane was not observed"))?;
    let pane_b = split_pane.0;
    let session_b = split_pane.1;
    let cwd_b = split_pane.2;
    let expected_b_cwd = context.config_directory.join(PROFILE_B_CWD_DIR);
    if !directory_matches(cwd_b.as_deref(), &expected_b_cwd) {
        return Err(io::Error::other(format!(
            "right-rail split profile B did not start in its configured directory: observed={cwd_b:?}, expected={}",
            expected_b_cwd.display()
        ))
        .into());
    }

    focus_terminal_pane(cx, root, window, &pane_b, "profile B pane focus").await?;
    type_terminal_command(cx, window, MARKER_B)?;
    let history_b = wait_for_history_entry(
        cx,
        services,
        &pane_b,
        &session_b,
        MARKER_B,
        "pane B history",
    )
    .await?;

    let mut themes = Vec::new();
    for (theme, name, selector) in THEMES {
        let effective_theme =
            split_directory::change_theme(cx, root, window, services, theme, name, selector)
                .await?;
        activate_logs(cx, root, window).await?;
        focus_terminal_pane(cx, root, window, &pane_a, "theme baseline pane A focus").await?;
        wait_for_logs_data(
            cx,
            root,
            window,
            &pane_a,
            &history_a.entry_id,
            &history_b.entry_id,
            "theme baseline A history",
        )
        .await?;
        let a_baseline = capture_logs_frame(
            cx,
            root,
            window,
            output_directory.join(format!("right-rail-{name}-a-baseline.png")),
            &pane_a,
            true,
            Instant::now(),
            &history_a.entry_id,
            &history_b.entry_id,
        )?;
        validate_frame_geometry(&a_baseline.regions)?;

        let a_to_b = capture_switch(
            cx,
            root,
            window,
            SwitchRequest {
                output_directory: &output_directory,
                theme_name: name,
                direction: "a-to-b",
                from_pane: &pane_a,
                to_pane: &pane_b,
                expected_row: ROW_B,
                entry_a: &history_a.entry_id,
                entry_b: &history_b.entry_id,
                source_frame: &a_baseline,
                reference: &a_baseline.regions,
            },
        )
        .await?;
        let b_to_a = capture_switch(
            cx,
            root,
            window,
            SwitchRequest {
                output_directory: &output_directory,
                theme_name: name,
                direction: "b-to-a",
                from_pane: &pane_b,
                to_pane: &pane_a,
                expected_row: ROW_A,
                entry_a: &history_a.entry_id,
                entry_b: &history_b.entry_id,
                source_frame: &a_to_b.settled_frame,
                reference: &a_baseline.regions,
            },
        )
        .await?;

        let target_hashes_distinct = a_to_b.target_hash_changed && b_to_a.target_hash_changed;
        if !target_hashes_distinct {
            return Err(io::Error::other(format!(
                "right-rail split theme {name} did not expose distinct target data in both directions"
            ))
            .into());
        }
        themes.push(ThemeSwitchEvidence {
            theme: name,
            effective_theme,
            // system only proves the settings mode was saved and actually rendered light/dark palettes, without reading OS appearance,
            // so the system name cannot be treated as "follow system passed".
            theme_claim: if name == "system" {
                "mode-only"
            } else {
                "palette-verified"
            },
            system_follow_verified: false,
            a_baseline,
            a_to_b,
            b_to_a,
            fixed_geometry_stable: true,
            target_hashes_distinct,
        });
    }

    let final_panes = wait_for_panes(cx, root, window, "final split workspace", |panes| {
        panes.len() == 2
            && panes
                .iter()
                .any(|pane| pane.0 == pane_a && pane.1 == session_a)
            && panes
                .iter()
                .any(|pane| pane.0 == pane_b && pane.1 == session_b)
            && panes.iter().all(|pane| pane.2.is_some())
    })
    .await?;
    let final_active =
        wait_for_active_pane(cx, root, window, &pane_a, "final pane A focus").await?;
    if final_active != pane_a {
        return Err(io::Error::other("right-rail split did not return focus to pane A").into());
    }
    let (failed_pane_ids, ready_session_ids) = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let (_, _, ready_session_ids, failed_pane_ids) =
            root.read(app).workbench_acceptance_local_state();
        Ok::<_, io::Error>((failed_pane_ids, ready_session_ids))
    })??;
    let workspace_preserved = failed_pane_ids.is_empty()
        && ready_session_ids.len() == 2
        && final_panes.iter().all(|pane| pane.2.is_some());

    let (window_visible, window_active, window_width, window_height, scale_factor) = window
        .update(cx, |_, window, _| {
            ensure_hidden_window(window)?;
            Ok::<_, io::Error>((
                window.is_visible(),
                window.is_window_active(),
                window.bounds().size.width.as_f32(),
                window.bounds().size.height.as_f32(),
                window.scale_factor(),
            ))
        })??;
    let native_isolation = crate::right_rail_acceptance::isolation::capture()?;
    native_isolation.validate_window_state(window_visible, window_active)?;
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return Err(io::Error::other("right-rail split scale factor is invalid").into());
    }

    let profile_a = ProfileEvidence {
        profile_id: super::WORKBENCH_PROFILE_ID.to_owned(),
        profile_name: super::WORKBENCH_PROFILE_NAME.to_owned(),
        split_target_key: None,
        pane_id: pane_a.clone(),
        session_id: session_a.clone(),
        marker_command: MARKER_A,
        history_entry_id: history_a.entry_id,
        history_profile_id: history_a.profile_id,
        cwd: cwd_a,
    };
    let profile_b = ProfileEvidence {
        profile_id: PROFILE_B_ID.to_owned(),
        profile_name: PROFILE_B_NAME.to_owned(),
        split_target_key: Some(SPLIT_TARGET_B_KEY),
        pane_id: pane_b.clone(),
        session_id: session_b.clone(),
        marker_command: MARKER_B,
        history_entry_id: history_b.entry_id,
        history_profile_id: history_b.profile_id,
        cwd: cwd_b,
    };
    let profile_markers_distinct = profile_a.marker_command != profile_b.marker_command;
    let pane_sessions_distinct = profile_a.pane_id != profile_b.pane_id
        && profile_a.session_id != profile_b.session_id
        && profile_a.history_entry_id != profile_b.history_entry_id;
    if !workspace_preserved || !profile_markers_distinct || !pane_sessions_distinct {
        return Err(io::Error::other(
            "right-rail split workspace or profile evidence did not remain distinct",
        )
        .into());
    }

    let total_directions = themes.len() * 2;
    let observed_directions = themes
        .iter()
        .map(|theme| {
            usize::from(theme.a_to_b.intermediate_state_observed)
                + usize::from(theme.b_to_a.intermediate_state_observed)
        })
        .sum::<usize>();
    let target_data_observed = observed_directions == total_directions;
    let target_data_observation = TargetDataObservation {
        observed: target_data_observed,
        observed_directions,
        total_directions,
        claim: if target_data_observed {
            INTERMEDIATE_CLAIM
        } else {
            "not-observed"
        },
        opacity_observed: false,
        fade_duration_verified: false,
        window_present_verified: false,
        measurement_boundary: TARGET_DATA_BOUNDARY,
        limitation: if target_data_observed {
            FADE_LIMITATION
        } else {
            NO_INTERMEDIATE_LIMITATION
        },
    };
    let status = if target_data_observed {
        "passed"
    } else {
        "insufficient-target-data-intermediate-evidence"
    };

    // KnownFolder APIs are not redirected by HOME/APPDATA; here only at initial and final checkpoints
    // reject tools other than Logs becoming active, which cannot prove no brief activation in between and is not a file sandbox.
    let final_active_tool_is_logs = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(
            root.read(app).right_rail_acceptance_active_tool() == Some(ToolRailToolId::Logs),
        )
    })??;
    if !final_active_tool_is_logs {
        return Err(io::Error::other(
            "right-rail KnownFolder checkpoint failed: Logs is not the final active tool",
        )
        .into());
    }

    let environment_isolation = context
        .right_rail_environment
        .as_ref()
        .ok_or_else(|| {
            io::Error::other(
                "right-rail environment isolation was not validated before composition",
            )
        })?
        .clone();
    let known_folder_evidence = KnownFolderEvidence {
        redirected: false,
        content_access_guard: KNOWN_FOLDER_GUARD,
        // Reaching report construction means the initial checkpoint at capture start passed; here record only two
        // checkpoint facts, not writing "never briefly activated in between" as a verified conclusion.
        initial_active_tool_checked: true,
        final_active_tool_is_logs,
        transient_activation_verified: false,
        psreadline_history_expected_under_isolated_appdata: Path::new(
            &environment_isolation.psreadline_history_expected_path,
        )
        .starts_with(Path::new(&environment_isolation.appdata)),
        psreadline_history_expected_path: environment_isolation
            .psreadline_history_expected_path
            .clone(),
        psreadline_history_child_actual_verified: false,
        trusted_modules: environment_isolation.ps_module_path.clone(),
        trusted_module_commands_verified: environment_isolation.module_probe_verified,
        trusted_module_commands_scope: TRUSTED_MODULE_COMMANDS_SCOPE,
    };
    let report = RightRailSplitSwitchReport {
        schema_version: 1,
        capture_mode: "hidden-native-window",
        capture_backend: "gpui-root-pane-focus-split-and-logs-readback",
        input_source: "gpui-key-and-mouse-events-on-private-desktop",
        native_isolation,
        config_directory: context.config_directory.to_string_lossy().into_owned(),
        temp_directory: std::env::temp_dir().to_string_lossy().into_owned(),
        debug_build: cfg!(debug_assertions),
        environment_isolation,
        known_folder_evidence,
        local_profile_shell: acceptance_profile_shell(),
        scale_factor,
        window_visible,
        window_active,
        window_width,
        window_height,
        row_evidence_scope: ROW_EVIDENCE_SCOPE,
        system_appearance_verified: false,
        fixed_regions: FIXED_REGIONS
            .into_iter()
            .map(|(key, selector)| FixedRegionSpec { key, selector })
            .collect(),
        profile_a,
        profile_b,
        profile_markers_distinct,
        pane_sessions_distinct,
        workspace_preserved,
        themes,
        target_data_observation,
        status_scope: STATUS_SCOPE,
        window_hidden_verified: !window_visible,
        acceptance_active_override: true,
        manual_draw_used: true,
        normal_window_present_verified: false,
        observation_boundary: OBSERVATION_BOUNDARY,
        status,
    };
    fs::write(
        output_directory.join(REPORT_FILE),
        serde_json::to_vec_pretty(&report)?,
    )?;
    Ok(())
}

/// Clicks in hidden windows must draw first then resolve real control bounds; right-click follows the same path to open the production split target picker.
///
/// @author kongweiguang
fn right_click_selector(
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
                button: MouseButton::Right,
                position,
                click_count: 1,
                ..MouseDownEvent::default()
            }
            .to_platform_input(),
            MouseUpEvent {
                button: MouseButton::Right,
                position,
                click_count: 1,
                ..MouseUpEvent::default()
            }
            .to_platform_input(),
        ] {
            let _ = window.dispatch_event(event, app);
        }
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// The production split button right-click only selects a target without reusing the default Profile; explicitly click B's stable option key
/// so subsequent new pane, session, and A's independent history form a checkable split target.
///
/// @author kongweiguang
async fn split_to_profile_b(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    source_pane: &str,
) -> Result<(), Box<dyn Error>> {
    right_click_selector(
        cx,
        window,
        &format!("pane-split-horizontal-after-{source_pane}-trigger"),
    )?;
    let option = format!("split-target-picker-options-option-{SPLIT_TARGET_B_KEY}");
    wait_for_selector(cx, window, &option, "split target profile B option").await?;
    click_selector(cx, window, &option)?;
    Ok(())
}

/// The terminal Canvas debug selector comes from real production layout; clicking center both activates the pane and gives keyboard focus to that terminal,
/// without relying on title bar text or unexported pane geometry.
///
/// @author kongweiguang
async fn focus_terminal_pane(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    pane_id: &str,
    stage: &str,
) -> Result<(), Box<dyn Error>> {
    click_selector(cx, window, &format!("workspace-terminal-canvas-{pane_id}"))?;
    let active = wait_for_active_pane(cx, root, window, pane_id, stage).await?;
    if active != pane_id {
        return Err(io::Error::other(format!(
            "right-rail split focus mismatch during {stage}: expected={pane_id}, observed={active}"
        ))
        .into());
    }
    Ok(())
}

/// Proceed only when the active pane is still the target, avoiding right-side logs already following another split.
///
/// @author kongweiguang
async fn wait_for_active_pane(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    pane_id: &str,
    stage: &str,
) -> Result<String, Box<dyn Error>> {
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    loop {
        let active = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            window.refresh();
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(root.read(app).workbench_acceptance_active_local_pane_id())
        })??;
        if active.as_deref() == Some(pane_id) {
            return Ok(active.unwrap_or_default());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "right-rail split timed out during {stage}: expected_pane={pane_id}, active={active:?}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Right rail must be opened via the production tool entry and stay active; enable the acceptance activity gate before activation
/// so log reads in hidden windows advance like visible windows.
///
/// @author kongweiguang
async fn activate_logs(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        root.update(app, |root, cx| {
            root.enable_right_rail_acceptance_activity(cx);
            root.activate_right_rail_tool_for_acceptance(ToolRailToolId::Logs, window, cx);
        });
        window.refresh();
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(())
    })??;
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    loop {
        let active = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            window.refresh();
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(root.read(app).right_rail_acceptance_active_tool())
        })??;
        if active == Some(ToolRailToolId::Logs) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "right-rail logs panel did not become active: {active:?}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Commands enter the current pane's terminal input handler via real keyboard events; fail immediately when a character is rejected,
/// not treating undelivered keys as history write success.
///
/// @author kongweiguang
fn type_terminal_command(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    command: &str,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        draw_acceptance_frame(window, app);
        for character in command.chars() {
            let key = character.to_string();
            let keystroke = Keystroke {
                modifiers: Default::default(),
                key: key.clone(),
                key_char: Some(key),
            };
            if !window.dispatch_keystroke(keystroke, app) {
                return Err(io::Error::other(format!(
                    "terminal rejected right-rail marker character {character:?}"
                )));
            }
        }
        draw_acceptance_frame(window, app);
        let enter = Keystroke::parse("enter")
            .map_err(|error| io::Error::other(format!("invalid enter keystroke: {error}")))?;
        if !window.dispatch_keystroke(enter, app) {
            return Err(io::Error::other(
                "terminal rejected the right-rail marker Enter key",
            ));
        }
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// History repository profile_id is currently not filled by UI submission, so use pane, session, and exact command body
/// three-way match as entry identity, avoiding similar text or old records from other panes as this round's evidence.
///
/// @author kongweiguang
async fn wait_for_history_entry(
    cx: &mut AsyncApp,
    services: &kerminal_ui::AppServices,
    pane_id: &str,
    session_id: &str,
    command: &'static str,
    stage: &str,
) -> Result<HistoryEvidence, Box<dyn Error>> {
    let pane = PaneId::parse(pane_id)?;
    let session = SessionId::parse(session_id)?;
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    loop {
        let commands = services
            .commands
            .clone()
            .ok_or_else(|| io::Error::other("command history service is unavailable"))?;
        let request = CommandHistoryListRequest {
            query: Some(command.to_owned()),
            source: Some(CommandHistorySource::User),
            target: Some(CommandHistoryTarget::Local),
            pane_id: Some(pane.clone()),
            session_id: Some(session.clone()),
            limit: Some(50),
            ..Default::default()
        };
        let entries = services
            .executor
            .clone()
            .run(move |_| async move { commands.list_history(request).await })
            .await?;
        let matching = entries
            .iter()
            .filter(|entry| {
                entry.command == command
                    && entry.pane_id.as_ref() == Some(&pane)
                    && entry.session_id.as_ref() == Some(&session)
            })
            .collect::<Vec<_>>();
        if matching.len() == 1 {
            return Ok(HistoryEvidence {
                entry_id: matching[0].id.clone(),
                profile_id: matching[0].profile_id.clone(),
            });
        }
        if matching.len() > 1 {
            return Err(io::Error::other(format!(
                "right-rail split found ambiguous history entries during {stage}"
            ))
            .into());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "right-rail split timed out waiting for history during {stage}: pane={pane_id}, session={session_id}, command={command:?}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Split readiness requires two Ready local panes and each one's OSC7 directory,
/// otherwise commands may be sent to a PowerShell not yet started and history evidence is masked by false failures.
///
/// @author kongweiguang
async fn wait_for_panes<F>(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    stage: &str,
    mut condition: F,
) -> Result<Vec<(String, String, Option<String>)>, Box<dyn Error>>
where
    F: FnMut(&[(String, String, Option<String>)]) -> bool,
{
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    loop {
        let panes = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            window.refresh();
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(root.read(app).workbench_acceptance_local_panes())
        })??;
        if condition(&panes) {
            return Ok(panes);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "right-rail split timed out during {stage}: panes={panes:?}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// The baseline frame must first see the target row, not the other pane's row, and keep identical geometry and data hash for two consecutive frames;
/// thus later frame differences come from real pane switching rather than unfinished theme or panel entrance animation.
///
/// @author kongweiguang
async fn wait_for_logs_data(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    pane_id: &str,
    expected_entry: &str,
    forbidden_entry: &str,
    stage: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    let mut previous: Option<LogsObservation> = None;
    loop {
        let observation = observe_logs(cx, root, window, expected_entry, forbidden_entry)?;
        let stable = previous.as_ref().is_some_and(|previous| {
            previous.active_pane_id.as_deref() == Some(pane_id)
                && previous.expected_row_visible
                && previous.expected_row_present
                && !previous.forbidden_row_visible
                && !previous.forbidden_row_present
                && observation.active_pane_id.as_deref() == Some(pane_id)
                && observation.expected_row_visible
                && observation.expected_row_present
                && !observation.forbidden_row_visible
                && !observation.forbidden_row_present
                && geometry_matches(&previous.regions, &observation.regions)
                && region_sha256(&previous.regions, "navigationRail")
                    .ok()
                    .zip(region_sha256(&observation.regions, "navigationRail").ok())
                    .is_some_and(|(previous, current)| previous == current)
                && region_sha256(&previous.regions, "logsList")
                    .ok()
                    .zip(region_sha256(&observation.regions, "logsList").ok())
                    .is_some_and(|(previous, current)| previous == current)
        });
        if stable {
            return Ok(());
        }
        previous = Some(observation);
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "right-rail split timed out waiting for stable logs data during {stage}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Observation and screenshots share the same draw and viewport check path; optional persistence lets the first post-click sample and stability polling
/// use exactly the same pixel source, avoiding two draw orders pushing the "first sample" after the wait loop.
///
/// @author kongweiguang
fn render_logs_snapshot(
    window: &mut gpui::Window,
    app: &mut gpui::App,
    root: &Entity<RootView>,
    entry_a: &str,
    entry_b: &str,
    save_path: Option<PathBuf>,
    single_draw: bool,
) -> Result<LogsSnapshot, io::Error> {
    ensure_hidden_window(window)?;
    window.refresh();
    if single_draw {
        // The first post-click sample allows only one draw/clear; the shared path's simulate_next_frame may draw another frame,
        // pushing the sample later, so narrow it separately here to avoid passing a second draw off as the first sample dispatched by the same click.
        let frame = window.draw(app);
        frame.clear(app);
    } else {
        draw_acceptance_frame(window, app);
    }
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
            "right-rail screenshot does not match viewport: expected={expected_width:.3}x{expected_height:.3}, observed={width}x{height}, scale={scale}"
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
            "right-rail renderer returned a fully transparent image",
        ));
    }
    let list_bounds = selector_bounds(window, "rr-logs-list")?;
    let regions = collect_regions(image.as_raw(), width, height, window, scale)?;
    // Fully transparent frames are already rejected above; here additionally gate color/brightness of the whole frame and log list,
    // preventing pure black or uniform blank renders from being valid samples of "target data appeared".
    let pixel_content = vec![
        pixel_content_evidence(
            image.as_raw(),
            width,
            height,
            PhysicalRect {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            "frame",
            PIXEL_MIN_DISTINCT_RGB,
            PIXEL_MIN_LUMA_RANGE,
        )?,
        pixel_content_evidence(
            image.as_raw(),
            width,
            height,
            physical_rect(width, height, list_bounds, scale, "rr-logs-list")?,
            "logsList",
            LOGS_LIST_MIN_DISTINCT_RGB,
            LOGS_LIST_MIN_LUMA_RANGE,
        )?,
    ];
    let capture = if let Some(path) = save_path {
        let file = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid screenshot filename")
            })?
            .to_owned();
        let pixel_sha256 =
            kerminal_infrastructure::encode_lower_hex(&Sha256::digest(image.as_raw()));
        image.save(&path).map_err(io::Error::other)?;
        Some(CaptureRecord {
            file,
            width,
            height,
            pixel_sha256,
        })
    } else {
        None
    };
    Ok(LogsSnapshot {
        active_pane_id: root.read(app).workbench_acceptance_active_local_pane_id(),
        a_marker_row_visible_in_current_page: row_visible(window, entry_a, list_bounds),
        b_marker_row_visible_in_current_page: row_visible(window, entry_b, list_bounds),
        a_marker_row_present_in_current_page: row_present(window, entry_a),
        b_marker_row_present_in_current_page: row_present(window, entry_b),
        pixel_content,
        regions,
        capture,
    })
}

/// Polling without screenshots still uses real drawing and fixed-area hashes, with minimal extra artifacts to judge whether animation settled.
///
/// @author kongweiguang
fn observe_logs(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    expected_entry: &str,
    forbidden_entry: &str,
) -> Result<LogsObservation, Box<dyn Error>> {
    let snapshot = window.update(cx, |_, window, app| {
        render_logs_snapshot(
            window,
            app,
            root,
            expected_entry,
            forbidden_entry,
            None,
            false,
        )
    })??;
    require_pixel_content(&snapshot.pixel_content)?;
    Ok(LogsObservation {
        active_pane_id: snapshot.active_pane_id,
        expected_row_visible: snapshot.a_marker_row_visible_in_current_page,
        expected_row_present: snapshot.a_marker_row_present_in_current_page,
        forbidden_row_visible: snapshot.b_marker_row_visible_in_current_page,
        forbidden_row_present: snapshot.b_marker_row_present_in_current_page,
        regions: snapshot.regions,
    })
}

/// One screenshot saves whole-frame pixel digest, logical bounds of five fixed areas, and area digests together;
/// existence and viewport visibility of the two marker rows are recorded separately, distinguishing data mixing from mere scroll clipping.
/// The first sample allows the active pane to still be the source or switched to target within the same event; stable frames enforce target focus.
///
/// @author kongweiguang
fn capture_logs_frame(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    path: PathBuf,
    requested_focus_pane_id: &str,
    require_focus: bool,
    started: Instant,
    entry_a: &str,
    entry_b: &str,
) -> Result<FrameEvidence, Box<dyn Error>> {
    let snapshot = window.update(cx, |_, window, app| {
        render_logs_snapshot(window, app, root, entry_a, entry_b, Some(path), false)
    })??;
    let capture = snapshot
        .capture
        .ok_or_else(|| io::Error::other("right-rail capture did not produce a frame record"))?;
    require_pixel_content(&snapshot.pixel_content)?;
    let active_pane_id = snapshot.active_pane_id.unwrap_or_default();
    if require_focus && active_pane_id != requested_focus_pane_id {
        return Err(io::Error::other(format!(
            "right-rail frame focus mismatch: expected={requested_focus_pane_id}, active={active_pane_id}"
        ))
        .into());
    }
    // Timing is taken once after screenshot, hash, pixel gate, and focus check all finish; ms and us come from the same
    // Duration, avoiding two elapsed calls describing different intervals.
    let sample_elapsed = started.elapsed();
    Ok(FrameEvidence {
        requested_focus_pane_id: requested_focus_pane_id.to_owned(),
        active_pane_id,
        sample_elapsed_ms: Some(sample_elapsed.as_millis().min(u64::MAX as u128) as u64),
        sample_elapsed_micros: Some(sample_elapsed.as_micros().min(u64::MAX as u128) as u64),
        a_marker_row_visible_in_current_page: snapshot.a_marker_row_visible_in_current_page,
        b_marker_row_visible_in_current_page: snapshot.b_marker_row_visible_in_current_page,
        a_marker_row_present_in_current_page: snapshot.a_marker_row_present_in_current_page,
        b_marker_row_present_in_current_page: snapshot.b_marker_row_present_in_current_page,
        pixel_content: snapshot.pixel_content,
        regions: snapshot.regions,
        capture,
    })
}

/// Switch evidence separates "first sample within the same update after click dispatch" from "transition samples after focus takes effect".
/// The first sample draws only once but is not the renderer's first internal present nor a provable first GPUI draw;
/// the report explicitly marks this coverage boundary. Transition frames must also prove the active target pane, new target row visible/present, and old row absent
/// before claiming intermediate target data observed; transparency, runtime state, and 140ms fade-in remain explicitly unproven.
///
/// @author kongweiguang
async fn capture_switch(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    request: SwitchRequest<'_>,
) -> Result<TransitionEvidence, Box<dyn Error>> {
    let SwitchRequest {
        output_directory,
        theme_name,
        direction,
        from_pane,
        to_pane,
        expected_row,
        entry_a,
        entry_b,
        source_frame,
        reference,
    } = request;
    let first_path = output_directory.join(format!(
        "right-rail-{theme_name}-{direction}-first-sample.png"
    ));
    // Timing start moves into the first-sample function, adjacent to click dispatch; path joins and filename string
    // construction before the call are not part of the post-click measurement interval.
    let (first_sample, started) =
        click_and_capture_first_sample(cx, root, window, first_path, to_pane, entry_a, entry_b)?;
    if !geometry_matches(reference, &first_sample.regions) {
        return Err(io::Error::other(format!(
            "right-rail split {theme_name} {direction} first sample changed fixed geometry"
        ))
        .into());
    }
    let active = wait_for_active_pane(
        cx,
        root,
        window,
        to_pane,
        &format!("right-rail switch {theme_name} {direction} focus"),
    )
    .await?;
    if active != to_pane {
        return Err(io::Error::other(format!(
            "right-rail split {theme_name} {direction} did not focus the target pane: expected={to_pane}, observed={active}"
        ))
        .into());
    }

    let mut transition_frames = Vec::new();
    let mut previous_list_hash: Option<String> = None;
    let mut index = 0_usize;
    loop {
        if index >= MAX_TRANSITION_FRAMES || started.elapsed() >= SWITCH_TIMEOUT {
            return Err(io::Error::other(format!(
                "right-rail split {theme_name} {direction} did not settle: samples={index}, elapsed_ms={}",
                started.elapsed().as_millis()
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
        let path = output_directory.join(format!(
            "right-rail-{theme_name}-{direction}-transition-{index:02}.png"
        ));
        let frame = capture_logs_frame(
            cx, root, window, path, to_pane, true, started, entry_a, entry_b,
        )?;
        if !geometry_matches(reference, &frame.regions) {
            return Err(io::Error::other(format!(
                "right-rail split {theme_name} {direction} changed fixed geometry during transition"
            ))
            .into());
        }
        let expected_visible = frame_row_visible(&frame, expected_row);
        let expected_present = frame_row_present(&frame, expected_row);
        let forbidden_visible = frame_row_visible(&frame, forbidden_row(expected_row));
        let forbidden_present = frame_row_present(&frame, forbidden_row(expected_row));
        transition_frames.push(frame.clone());
        if expected_visible && expected_present && !forbidden_visible && !forbidden_present {
            let list_hash = region_sha256(&frame.regions, "logsList")?.to_owned();
            if previous_list_hash.as_deref() == Some(list_hash.as_str()) {
                transition_frames.pop();
                let settled_path = output_directory
                    .join(format!("right-rail-{theme_name}-{direction}-settled.png"));
                let settled_file = settled_path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid settled screenshot filename",
                        )
                    })?
                    .to_owned();
                fs::copy(output_directory.join(&frame.capture.file), &settled_path)?;
                let total_elapsed = started.elapsed();
                let total_elapsed_ms = total_elapsed.as_millis().min(u64::MAX as u128) as u64;
                let total_elapsed_micros = total_elapsed.as_micros().min(u64::MAX as u128) as u64;
                let mut settled_frame = frame;
                settled_frame.capture.file = settled_file;
                settled_frame.sample_elapsed_ms = Some(total_elapsed_ms);
                settled_frame.sample_elapsed_micros = Some(total_elapsed_micros);
                let source_hash = region_sha256(&source_frame.regions, "logsList")?;
                let settled_hash = region_sha256(&settled_frame.regions, "logsList")?;
                if source_hash == settled_hash {
                    return Err(io::Error::other(format!(
                        "right-rail split {theme_name} {direction} did not change logs target data"
                    ))
                    .into());
                }
                // `settled_frame` is later moved into TransitionEvidence, while settled_hash borrows its
                // area snapshot; the comparison result must be frozen into a bool before the move, otherwise comparing again after
                // constructing the struct fails to compile due to expired borrow.
                let target_hash_changed = source_hash != settled_hash;
                let first_hash = region_sha256(&first_sample.regions, "logsList")?;
                let mut intermediate_frame_count = 0_usize;
                let mut first_intermediate_elapsed_ms = None;
                let mut first_intermediate_elapsed_micros = None;
                for sample in &transition_frames {
                    let sample_hash = region_sha256(&sample.regions, "logsList")?;
                    // Blank loading state or layout changes may also alter the image; only when the active target pane took effect
                    // and the new target row is visible/present while the old target row is absent does it count as intermediate data state.
                    if sample.active_pane_id == to_pane
                        && frame_row_visible(sample, expected_row)
                        && frame_row_present(sample, expected_row)
                        && !frame_row_visible(sample, forbidden_row(expected_row))
                        && !frame_row_present(sample, forbidden_row(expected_row))
                        && sample_hash != first_hash
                        && sample_hash != settled_hash
                    {
                        intermediate_frame_count += 1;
                        first_intermediate_elapsed_ms =
                            first_intermediate_elapsed_ms.or(sample.sample_elapsed_ms);
                        first_intermediate_elapsed_micros =
                            first_intermediate_elapsed_micros.or(sample.sample_elapsed_micros);
                    }
                }
                let intermediate_state_observed = intermediate_frame_count > 0;
                if transition_frames.is_empty() {
                    return Err(io::Error::other(format!(
                        "right-rail split {theme_name} {direction} has no transition frame"
                    ))
                    .into());
                }
                let intermediate_claim = if intermediate_state_observed {
                    INTERMEDIATE_CLAIM
                } else {
                    "not-observed"
                };
                return Ok(TransitionEvidence {
                    from_pane_id: from_pane.to_owned(),
                    to_pane_id: to_pane.to_owned(),
                    expected_row,
                    forbidden_row: forbidden_row(expected_row),
                    expected_row_visible_in_current_page: true,
                    forbidden_row_absent_from_current_page: true,
                    first_sample,
                    first_sample_coverage: FIRST_SAMPLE_COVERAGE,
                    transition_frames,
                    settled_frame,
                    elapsed_ms: total_elapsed_ms,
                    elapsed_micros: total_elapsed_micros,
                    timing_origin: TIMING_ORIGIN,
                    timing_precision: TIMING_PRECISION,
                    intermediate_state_observed,
                    intermediate_frame_count,
                    first_intermediate_elapsed_ms,
                    first_intermediate_elapsed_micros,
                    intermediate_claim,
                    opacity_observed: false,
                    fade_duration_verified: false,
                    limitation: if intermediate_state_observed {
                        FADE_LIMITATION
                    } else {
                        NO_INTERMEDIATE_LIMITATION
                    },
                    target_hash_changed,
                    fixed_geometry_stable: true,
                    data_transition_passed: true,
                });
            }
            previous_list_hash = Some(list_hash);
        } else {
            previous_list_hash = None;
        }
        index += 1;
    }
}

/// After clicking the target terminal no wait loop runs; within the same update, draw once after click dispatch and sample.
/// The active pane may still be source or already switched to target; requestedFocusPaneId is only a request record,
/// and real focus is proven only by activePaneId and the subsequent wait_for_active_pane.
///
/// @author kongweiguang
fn click_and_capture_first_sample(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    path: PathBuf,
    to_pane: &str,
    entry_a: &str,
    entry_b: &str,
) -> Result<(FrameEvidence, Instant), Box<dyn Error>> {
    let selector = format!("workspace-terminal-canvas-{to_pane}");
    let frame = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        window.refresh();
        // Draw once before clicking to ensure selector bounds come from real layout; this draw occurs before dispatch
        // and does not count toward the first post-click sample.
        draw_acceptance_frame(window, app);
        let bounds = selector_bounds(window, &selector)?;
        if !bounds_inside_viewport(bounds, window.visual_viewport_bounds()) {
            return Err(io::Error::other(format!(
                "selector {selector:?} is outside the visible viewport"
            )));
        }
        // Start is adjacent to dispatch: selector lookup, viewport check, and pre-click drawing all belong to preparation
        // and cannot count toward the "first post-click sample" duration.
        let started = Instant::now();
        click_bounds(window, app, bounds, &selector)?;
        let snapshot = render_logs_snapshot(window, app, root, entry_a, entry_b, Some(path), true)?;
        require_pixel_content(&snapshot.pixel_content)?;
        // After drawing, screenshot, area hash, PNG save, and row checks all complete, take Duration once,
        // so ms and us fields describe the same interval.
        let sample_elapsed = started.elapsed();
        let capture = snapshot.capture.ok_or_else(|| {
            io::Error::other("right-rail first sample did not produce a frame record")
        })?;
        Ok::<_, io::Error>((
            FrameEvidence {
                requested_focus_pane_id: to_pane.to_owned(),
                active_pane_id: snapshot.active_pane_id.unwrap_or_default(),
                sample_elapsed_ms: Some(
                    sample_elapsed.as_millis().min(u64::MAX as u128) as u64,
                ),
                sample_elapsed_micros: Some(
                    sample_elapsed.as_micros().min(u64::MAX as u128) as u64,
                ),
                a_marker_row_visible_in_current_page: snapshot
                    .a_marker_row_visible_in_current_page,
                b_marker_row_visible_in_current_page: snapshot
                    .b_marker_row_visible_in_current_page,
                a_marker_row_present_in_current_page: snapshot
                    .a_marker_row_present_in_current_page,
                b_marker_row_present_in_current_page: snapshot
                    .b_marker_row_present_in_current_page,
                pixel_content: snapshot.pixel_content,
                regions: snapshot.regions,
                capture,
            },
            started,
        ))
    })??;
    Ok(frame)
}

/// OSC7 and config writes may use different separators or case; compare after normalization, avoiding judging the same isolated path as B launch failure.
///
/// @author kongweiguang
fn directory_matches(observed: Option<&str>, expected: &Path) -> bool {
    let expected = expected.to_string_lossy().replace('\\', "/");
    observed.is_some_and(|path| {
        path.replace('\\', "/")
            .trim_end_matches('/')
            .eq_ignore_ascii_case(expected.trim_end_matches('/'))
    })
}

/// Direction decides target and forbidden pane; both directions share one implementation, avoiding A/B rule divergence.
///
/// @author kongweiguang
fn forbidden_row(expected_row: &str) -> &'static str {
    if expected_row == ROW_A { ROW_B } else { ROW_A }
}

/// Read only visibility of two exact history entries on the current rendered log page from saved frames, with no fuzzy text matching.
///
/// @author kongweiguang
fn frame_row_visible(frame: &FrameEvidence, row: &str) -> bool {
    if row == ROW_A {
        frame.a_marker_row_visible_in_current_page
    } else if row == ROW_B {
        frame.b_marker_row_visible_in_current_page
    } else {
        false
    }
}

/// Only read whether the exact row exists in the current log page layout; it cannot prove old data absent from the full history repository,
/// so report fields and error copy are limited to "current page", avoiding calling paging/virtualization results globally missing.
///
/// @author kongweiguang
fn frame_row_present(frame: &FrameEvidence, row: &str) -> bool {
    if row == ROW_A {
        frame.a_marker_row_present_in_current_page
    } else if row == ROW_B {
        frame.b_marker_row_present_in_current_page
    } else {
        false
    }
}

/// Fixed areas must fall fully inside the log list and physical viewport; rows with layout bounds but clipped by scroll
/// cannot count as target data shown.
///
/// @author kongweiguang
fn row_visible(window: &gpui::Window, entry_id: &str, list_bounds: Bounds<Pixels>) -> bool {
    selector_bounds(window, &format!("rr-logs-row-{entry_id}"))
        .ok()
        .is_some_and(|bounds| {
            bounds_within(bounds, list_bounds)
                && bounds_inside_viewport(bounds, window.visual_viewport_bounds())
        })
}

/// Whether a row enters the current log page layout; only use it to prove no other pane's entries mixed into the current page,
/// not extending to the full history repository or all pages missing the row.
///
/// @author kongweiguang
fn row_present(window: &gpui::Window, entry_id: &str) -> bool {
    selector_bounds(window, &format!("rr-logs-row-{entry_id}")).is_ok()
}

/// The target row must fall in both log list and visible viewport; control existence alone cannot judge data shown.
///
/// @author kongweiguang
fn bounds_within(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    let tolerance = px(GEOMETRY_TOLERANCE);
    !inner.is_empty()
        && !outer.is_empty()
        && inner.origin.x + tolerance >= outer.origin.x
        && inner.origin.y + tolerance >= outer.origin.y
        && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width + tolerance
        && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height + tolerance
}

/// Fixed areas are collected in logical coordinates then mapped to physical pixels at the current scale and hashed per row;
/// empty or out-of-bounds areas fail directly, avoiding zero-pixel digests as fixed-area evidence.
///
/// @author kongweiguang
fn collect_regions(
    raw: &[u8],
    width: u32,
    height: u32,
    window: &gpui::Window,
    scale: f32,
) -> Result<Vec<RegionEvidence>, io::Error> {
    let mut regions = Vec::with_capacity(FIXED_REGIONS.len());
    for (key, selector) in FIXED_REGIONS {
        let bounds = selector_bounds(window, selector)?;
        if bounds.is_empty() {
            return Err(io::Error::other(format!(
                "right-rail fixed region {selector:?} has empty bounds"
            )));
        }
        let pixel_sha256 = region_pixel_sha256(raw, width, height, bounds, scale, selector)?;
        regions.push(RegionEvidence {
            key,
            selector,
            bounds: BoundsEvidence::from_bounds(bounds),
            pixel_sha256,
        });
    }
    Ok(regions)
}

/// Every sample requires both whole frame and log list to pass the content gate; checking only in the final report would let
/// pure black/uniform blank intermediate frames keep participating in hash comparison, faking a "data switched" sample sequence.
///
/// @author kongweiguang
fn require_pixel_content(content: &[PixelContentEvidence]) -> Result<(), io::Error> {
    for evidence in content {
        if !evidence.content_verified {
            return Err(io::Error::other(format!(
                "right-rail pixel content gate failed for {:?}: sampled={}, distinct_rgb={} (need {}), luma_range={} (need {}), fully_transparent={}",
                evidence.key,
                evidence.sampled_pixels,
                evidence.distinct_rgb_colors,
                evidence.required_min_distinct_rgb_colors,
                evidence.luma_max.saturating_sub(evidence.luma_min),
                evidence.required_min_luma_range,
                evidence.fully_transparent
            )));
        }
    }
    Ok(())
}

/// The logical-to-physical pixel mapping keeps one implementation: area hash and pixel content gate must
/// sample the same pixels, otherwise "area changed" and "content valid" may refer to different screenshot positions.
///
/// @author kongweiguang
fn physical_rect(
    width: u32,
    height: u32,
    bounds: Bounds<Pixels>,
    scale: f32,
    selector: &str,
) -> Result<PhysicalRect, io::Error> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(io::Error::other(format!(
            "right-rail fixed region {selector:?} has invalid scale {scale}"
        )));
    }
    let left_f = (bounds.origin.x.as_f32() * scale).floor().max(0.0);
    let top_f = (bounds.origin.y.as_f32() * scale).floor().max(0.0);
    let right_f = ((bounds.origin.x.as_f32() + bounds.size.width.as_f32()) * scale).ceil();
    let bottom_f = ((bounds.origin.y.as_f32() + bounds.size.height.as_f32()) * scale).ceil();
    if !left_f.is_finite() || !top_f.is_finite() || !right_f.is_finite() || !bottom_f.is_finite() {
        return Err(io::Error::other(format!(
            "right-rail fixed region {selector:?} has non-finite pixel bounds"
        )));
    }
    let left = left_f.min(width as f32) as u32;
    let top = top_f.min(height as f32) as u32;
    let right = (right_f as i64).clamp(left as i64, width as i64) as u32;
    let bottom = (bottom_f as i64).clamp(top as i64, height as i64) as u32;
    if right <= left || bottom <= top {
        return Err(io::Error::other(format!(
            "right-rail fixed region {selector:?} has no physical pixels"
        )));
    }
    Ok(PhysicalRect {
        left,
        top,
        right,
        bottom,
    })
}

/// Count transparent pixels, distinct RGB count, and brightness span of the sampled area; color semantics do not participate,
/// using only minimal thresholds to exclude pure black, fully transparent, and uniform blank, avoiding treating "has pixels" as "has target data".
///
/// @author kongweiguang
fn pixel_content_evidence(
    raw: &[u8],
    width: u32,
    height: u32,
    rect: PhysicalRect,
    key: &'static str,
    required_min_distinct_rgb_colors: u32,
    required_min_luma_range: u8,
) -> Result<PixelContentEvidence, io::Error> {
    let stride = width as usize * 4;
    if raw.len() < stride * height as usize {
        return Err(io::Error::other(
            "right-rail rendered image buffer is shorter than its dimensions",
        ));
    }
    let mut colors = HashSet::new();
    let mut luma_min = u8::MAX;
    let mut luma_max = u8::MIN;
    let mut sampled_pixels = 0_u64;
    let mut fully_transparent = true;
    for row in rect.top..rect.bottom {
        let start = row as usize * stride + rect.left as usize * 4;
        let end = row as usize * stride + rect.right as usize * 4;
        for pixel in raw[start..end].as_chunks::<4>().0 {
            sampled_pixels += 1;
            if pixel[3] == 0 {
                continue;
            }
            // Compute color and brightness only for opaque pixels, avoiding transparent background RGB residue faking content span.
            fully_transparent = false;
            // The gate only needs "at least N colors"; stop recording after reaching threshold, avoiding millions of colors per frame
            // growing the set on every poll.
            if (colors.len() as u32) < required_min_distinct_rgb_colors {
                colors.insert(
                    u32::from(pixel[0]) << 16 | u32::from(pixel[1]) << 8 | u32::from(pixel[2]),
                );
            }
            let luma = ((u32::from(pixel[0]) * 299
                + u32::from(pixel[1]) * 587
                + u32::from(pixel[2]) * 114)
                / 1000) as u8;
            luma_min = luma_min.min(luma);
            luma_max = luma_max.max(luma);
        }
    }
    if sampled_pixels == 0 {
        return Err(io::Error::other(format!(
            "right-rail pixel content region {key:?} sampled no pixels"
        )));
    }
    let distinct_rgb_colors = colors.len().min(u32::MAX as usize) as u32;
    let luma_range = luma_max.saturating_sub(luma_min);
    let content_verified = !fully_transparent
        && distinct_rgb_colors >= required_min_distinct_rgb_colors
        && luma_range >= required_min_luma_range;
    Ok(PixelContentEvidence {
        key,
        physical_bounds: PhysicalBoundsEvidence {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        },
        sampled_pixels,
        distinct_rgb_colors,
        luma_min,
        luma_max,
        fully_transparent,
        required_min_distinct_rgb_colors,
        required_min_luma_range,
        content_verified,
    })
}

/// Area hashes read raw RGBA directly from the render buffer, avoiding PNG encoding differences masking pixel changes;
/// per row take only the area column width, neither copying the whole frame nor counting adjacent area pixels in the digest.
///
/// @author kongweiguang
fn region_pixel_sha256(
    raw: &[u8],
    width: u32,
    height: u32,
    bounds: Bounds<Pixels>,
    scale: f32,
    selector: &str,
) -> Result<String, io::Error> {
    let rect = physical_rect(width, height, bounds, scale, selector)?;
    let stride = width as usize * 4;
    if raw.len() < stride * height as usize {
        return Err(io::Error::other(
            "right-rail rendered image buffer is shorter than its dimensions",
        ));
    }
    let mut hasher = Sha256::new();
    for row in rect.top..rect.bottom {
        let start = row as usize * stride + rect.left as usize * 4;
        let end = row as usize * stride + rect.right as usize * 4;
        hasher.update(&raw[start..end]);
    }
    Ok(kerminal_infrastructure::encode_lower_hex(
        &hasher.finalize(),
    ))
}

/// Fixed areas first check key and selector in order, then require all logical bounds finite and non-empty;
/// later frames may vary only within 0.6 logical pixels; theme and text content changes are not relaxed here.
///
/// @author kongweiguang
fn validate_frame_geometry(regions: &[RegionEvidence]) -> Result<(), Box<dyn Error>> {
    if regions.len() != FIXED_REGIONS.len() {
        return Err(io::Error::other(format!(
            "right-rail frame has {} fixed regions, expected {}",
            regions.len(),
            FIXED_REGIONS.len()
        ))
        .into());
    }
    for (region, (key, selector)) in regions.iter().zip(FIXED_REGIONS) {
        if region.key != key || region.selector != selector {
            return Err(io::Error::other(format!(
                "right-rail fixed region order mismatch: expected={key}/{selector}, observed={}/{}",
                region.key, region.selector
            ))
            .into());
        }
        let bounds = region.bounds;
        if !bounds.x.is_finite()
            || !bounds.y.is_finite()
            || !bounds.width.is_finite()
            || !bounds.height.is_finite()
            || bounds.width <= 0.0
            || bounds.height <= 0.0
        {
            return Err(io::Error::other(format!(
                "right-rail fixed region {key} has invalid bounds"
            ))
            .into());
        }
    }
    Ok(())
}

/// Only fixed-area geometry may vary within tolerance; target text, hover, and log content do not participate in geometry consistency.
///
/// @author kongweiguang
fn geometry_matches(reference: &[RegionEvidence], candidate: &[RegionEvidence]) -> bool {
    reference.len() == candidate.len()
        && reference.iter().zip(candidate).all(|(left, right)| {
            left.key == right.key
                && left.selector == right.selector
                && (left.bounds.x - right.bounds.x).abs() <= GEOMETRY_TOLERANCE
                && (left.bounds.y - right.bounds.y).abs() <= GEOMETRY_TOLERANCE
                && (left.bounds.width - right.bounds.width).abs() <= GEOMETRY_TOLERANCE
                && (left.bounds.height - right.bounds.height).abs() <= GEOMETRY_TOLERANCE
        })
}

/// Fixed keys must be unique; missing returns a typed error, avoiding mistaking "no areas" for stable content.
///
/// @author kongweiguang
fn region_sha256<'a>(regions: &'a [RegionEvidence], key: &str) -> Result<&'a str, io::Error> {
    regions
        .iter()
        .find(|region| region.key == key)
        .map(|region| region.pixel_sha256.as_str())
        .ok_or_else(|| io::Error::other(format!("right-rail fixed region {key} is missing")))
}

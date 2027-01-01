//! Native present sampling for short workbench sidebar transitions; offscreen drawing or PTY time is not frame latency.
//!
//! @author kongweiguang

use super::*;

#[cfg(feature = "acceptance-metrics")]
#[path = "workbench_motion_intervals.rs"]
mod intervals;

const MOTION_ACCEPTANCE_ENV: &str = "KERMINAL_WORKBENCH_MOTION_ACCEPTANCE";

/// Run the time-consuming motion specialty only when explicitly enabled; ordinary workbench acceptance changes no sampling conditions.
///
/// @author kongweiguang
pub(super) fn requested() -> bool {
    std::env::var_os(MOTION_ACCEPTANCE_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
}

#[cfg(feature = "acceptance-metrics")]
const TOGGLE_CYCLES: usize = 20;
#[cfg(feature = "acceptance-metrics")]
const WARMUP_TOGGLES: usize = 4;
#[cfg(feature = "acceptance-metrics")]
const MIN_ANIMATION_SAMPLES: u64 = 100;
#[cfg(feature = "acceptance-metrics")]
const SETTLE_DURATION: Duration = Duration::from_millis(240);
#[cfg(feature = "acceptance-metrics")]
const TARGET_OBSERVATION_INTERVAL: Duration = Duration::from_millis(8);

#[cfg(feature = "acceptance-metrics")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MotionReport {
    schema_version: u32,
    capture_mode: &'static str,
    measurement_boundary: &'static str,
    native_isolation: crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
    motion_window_handle: usize,
    native_window_visible: bool,
    native_focus_window_handle: Option<usize>,
    config_directory: String,
    window_visible: bool,
    window_active: bool,
    window_width: f32,
    window_height: f32,
    scale_factor: f32,
    ui_font_family: String,
    ui_font_size: f32,
    terminal_font_preference: String,
    terminal_font_size: u16,
    terminal_line_height: f64,
    refresh_interval_ns: Option<u64>,
    target_p95_ns: Option<u64>,
    warmup_toggles: usize,
    toggle_cycles: usize,
    completed_transitions: usize,
    initial_sidebar_visible: bool,
    final_sidebar_visible: bool,
    session_and_pane_preserved: bool,
    minimum_animation_samples: u64,
    status: &'static str,
    input_source: &'static str,
    gpui_input: kerminal_ui::acceptance_metrics::WindowInputMetrics,
    animation_intervals: intervals::MotionIntervalReport,
    frame: kerminal_ui::acceptance_metrics::WindowFrameMetrics,
}

/// Record both the HWND show flag and UI-thread focus, avoiding inferring native window visibility from GPUI cache alone.
#[cfg(feature = "acceptance-metrics")]
#[cfg_attr(not(windows), allow(dead_code))]
struct MotionNativeWindowState {
    visible: bool,
    iconic: bool,
    focus_window_handle: Option<usize>,
    owner_process_id: Option<u32>,
    owner_thread_id: Option<u32>,
}

/// Reuse production buttons and real platform frame callbacks; input and frames share the warmed interval, not calling program dispatch physical input.
/// Automatic sampling never switches the user desktop or forces frames under test.
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
pub(super) async fn capture(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    services: &kerminal_ui::AppServices,
    context: &WorkbenchContext,
    initial_session: WorkbenchState,
) -> Result<(), Box<dyn Error>> {
    use kerminal_ui::acceptance_metrics::{
        FrameMetricsEnvironment, RendererKind, capture_window_frame_metrics,
        summarize_input_metrics,
    };

    if context.width < 1280 {
        return Err(io::Error::other("motion acceptance requires a non-compact workbench").into());
    }
    let terminal_settings = load_persisted_settings(services).await?.settings.terminal;
    let motion_window = show_private_motion_window(cx, window).await?;
    let initial_sidebar_visible = wait_initial_sidebar(cx, window, motion_window).await?;
    let mut expected_visible = initial_sidebar_visible;
    for _ in 0..WARMUP_TOGGLES {
        toggle_sidebar(cx, window, motion_window)?;
        expected_visible = !expected_visible;
        cx.background_executor().timer(SETTLE_DURATION).await;
        if sidebar_visible(cx, window, motion_window)? != expected_visible {
            return Err(
                io::Error::other("sidebar warmup did not reach the requested state").into(),
            );
        }
    }

    let (baseline, input_baseline, refresh_interval_ns, mut timeline, baseline_environment) =
        window.update(cx, |_, window, app| {
            ensure_motion_window(window, motion_window)?;
            let origin = Instant::now();
            Ok::<_, io::Error>((
                window.frame_duration_snapshot(),
                window.input_latency_snapshot(),
                window
                    .refresh_interval(app)
                    .and_then(|interval| u64::try_from(interval.as_nanos()).ok()),
                intervals::MotionTimeline::new(window, app, origin),
                intervals::MotionEnvironment::capture(window, app),
            ))
        })??;

    let mut completed_transitions = 0;
    let mut toggle_observations = Vec::with_capacity(TOGGLE_CYCLES * 2);
    for _ in 0..TOGGLE_CYCLES * 2 {
        let (requested_at, before) = toggle_sidebar(cx, window, motion_window)?;
        expected_visible = !expected_visible;
        let mut observation =
            intervals::ToggleObservation::new(requested_at, expected_visible, before);
        let settle_deadline = Instant::now() + SETTLE_DURATION;
        loop {
            let now = Instant::now();
            let remaining = settle_deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                break;
            }
            let observing = !observation.observed()
                && now.saturating_duration_since(requested_at) < intervals::MOTION_DURATION;
            let delay = if observing {
                remaining.min(TARGET_OBSERVATION_INTERVAL)
            } else {
                remaining
            };
            cx.background_executor().timer(delay).await;
            if observing {
                let observed = window.update(cx, |_, window, app| {
                    timeline.drain();
                    let visible = selector_bounds(window, "host-navigation-refresh").is_ok();
                    if visible == expected_visible && timeline.has_drawn_present_since(requested_at)
                    {
                        let environment = intervals::MotionEnvironment::capture(window, app);
                        Some((Instant::now(), environment))
                    } else {
                        None
                    }
                })?;
                if let Some((at, environment)) = observed {
                    observation.observe(at, environment);
                }
            }
        }
        let (visible, settled_at, settled_environment) =
            window.update(cx, |_, window, app| {
                ensure_motion_window(window, motion_window)?;
                timeline.drain();
                let visible = selector_bounds(window, "host-navigation-refresh").is_ok();
                let environment = intervals::MotionEnvironment::capture(window, app);
                Ok::<_, io::Error>((visible, Instant::now(), environment))
            })??;
        observation.settle(settled_at, settled_environment);
        if visible != expected_visible {
            return Err(io::Error::other(format!(
                "sidebar transition {} did not reach the requested state",
                completed_transitions + 1
            ))
            .into());
        }
        toggle_observations.push(observation);
        completed_transitions += 1;
    }

    let (
        frame,
        gpui_input,
        window_visible,
        window_active,
        window_width,
        window_height,
        scale_factor,
        ui_font_family,
        ui_font_size,
        native_isolation,
        native_window,
    ) = window.update(cx, |_, window, app| {
        let (native_isolation, native_window) = ensure_motion_window(window, motion_window)?;
        timeline.drain();
        let environment = FrameMetricsEnvironment::new(
            "isolated-native-desktop",
            "workbench-sidebar-motion",
            RendererKind::Unknown,
        );
        let frame = capture_window_frame_metrics(window, Some(&baseline), environment)
            .map_err(io::Error::other)?;
        let gpui_input =
            summarize_input_metrics(&window.input_latency_snapshot(), Some(&input_baseline))
                .map_err(io::Error::other)?;
        let bounds = window.bounds();
        Ok::<_, io::Error>((
            frame,
            gpui_input,
            window.is_visible(),
            window.is_window_active(),
            bounds.size.width.as_f32(),
            bounds.size.height.as_f32(),
            window.scale_factor(),
            gpui_kit::component::Theme::global(app)
                .font_family
                .to_string(),
            gpui_kit::component::Theme::global(app).font_size.as_f32(),
            native_isolation,
            native_window,
        ))
    })??;
    let final_sidebar_visible = sidebar_visible(cx, window, motion_window)?;
    let session_and_pane_preserved = window.update(cx, |_, window, app| {
        ensure_motion_window(window, motion_window)?;
        let root = root.read(app);
        let (tabs, panes, sessions, _) = root.workbench_acceptance_local_state();
        Ok::<_, io::Error>(
            initial_session.ready_session_ids == sessions
                && initial_session.local_tab_count == tabs
                && initial_session.local_pane_count == panes
                && initial_session.active_local_pane_id
                    == root.workbench_acceptance_active_local_pane_id(),
        )
    })??;
    let target_p95_ns = refresh_interval_ns.map(|interval| interval.saturating_add(interval / 2));
    let animation = &frame.gpui_animated_present_interval;
    let status = if !window_active || !session_and_pane_preserved {
        "state_changed"
    } else if animation.sample_count < MIN_ANIMATION_SAMPLES || animation.p95.is_none() {
        "insufficient_samples"
    } else if target_p95_ns.is_none() {
        "unknown_refresh_interval"
    } else if animation.p95 > target_p95_ns {
        "target_missed"
    } else {
        "passed"
    };
    let animation_intervals = timeline.finish(
        toggle_observations,
        baseline_environment,
        TOGGLE_CYCLES * 2,
        session_and_pane_preserved && final_sidebar_visible == initial_sidebar_visible,
        animation.sample_count,
        MIN_ANIMATION_SAMPLES,
        target_p95_ns,
    );
    let report = MotionReport {
        schema_version: 1,
        capture_mode: "private-visible-native-window",
        measurement_boundary: "gpui-platform-present-submission-not-screen-scanout",
        native_isolation,
        motion_window_handle: motion_window,
        native_window_visible: native_window.visible,
        native_focus_window_handle: native_window.focus_window_handle,
        config_directory: context.config_directory.to_string_lossy().into_owned(),
        window_visible,
        window_active,
        window_width,
        window_height,
        scale_factor,
        ui_font_family,
        ui_font_size,
        terminal_font_preference: terminal_settings.font_family,
        terminal_font_size: terminal_settings.font_size,
        terminal_line_height: terminal_settings.line_height,
        refresh_interval_ns,
        target_p95_ns,
        warmup_toggles: WARMUP_TOGGLES,
        toggle_cycles: TOGGLE_CYCLES,
        completed_transitions,
        initial_sidebar_visible,
        final_sidebar_visible,
        session_and_pane_preserved,
        minimum_animation_samples: MIN_ANIMATION_SAMPLES,
        status,
        input_source: "in-process-gpui-dispatched-pointer-events",
        gpui_input,
        animation_intervals,
        frame,
    };
    fs::write(
        context
            .output_directory
            .join("workbench-motion-report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    if status != "passed" || final_sidebar_visible != initial_sidebar_visible {
        return Err(io::Error::other(format!("workbench motion acceptance: {status}")).into());
    }
    Ok(())
}

/// Dispatch clicks in existing production frames and record their lead time, keeping a conservative lower bound for real animation start.
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
fn toggle_sidebar(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
    motion_window: usize,
) -> Result<(Instant, intervals::MotionEnvironment), Box<dyn Error>> {
    Ok(handle.update(cx, |_, window, app| {
        ensure_motion_window(window, motion_window)?;
        let bounds = selector_bounds(window, "workbench-toggle-host-sidebar")?;
        let environment = intervals::MotionEnvironment::capture(window, app);
        let requested_at = Instant::now();
        click_bounds(window, app, bounds, "workbench-toggle-host-sidebar")?;
        Ok::<_, io::Error>((requested_at, environment))
    })??)
}

/// Read sidebar ownership from the last really presented UI and reject mixing sparse frames of unfocused windows into performance samples.
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
fn sidebar_visible(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
    motion_window: usize,
) -> Result<bool, Box<dyn Error>> {
    Ok(handle.update(cx, |_, window, _| {
        ensure_motion_window(window, motion_window)?;
        Ok::<_, io::Error>(selector_bounds(window, "host-navigation-refresh").is_ok())
    })??)
}

/// Must first observe a registered button inside the real sidebar before treating its unmount as close, avoiding unregistered container IDs always returning fake values.
///
/// @author kongweiguang
#[cfg(feature = "acceptance-metrics")]
async fn wait_initial_sidebar(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    motion_window: usize,
) -> Result<bool, Box<dyn Error>> {
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    loop {
        if sidebar_visible(cx, window, motion_window)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("motion sidebar refresh button never appeared").into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Only perform real show on a private window with proven ownership, letting GPUI update cache via system visibility events.
/// The platform SetWindowPos show path does not sync cache in this acceptance environment; native flags cannot impersonate GPUI state.
///
/// @author kongweiguang
#[cfg(all(windows, feature = "acceptance-metrics"))]
async fn show_private_motion_window(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<usize, Box<dyn Error>> {
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError},
        UI::{
            Input::KeyboardAndMouse::{SetActiveWindow, SetFocus},
            WindowsAndMessaging::{SW_SHOWNA, ShowWindow},
        },
    };

    let (hwnd, activation_attempt) = window.update(cx, |_, _, _| {
        let evidence = crate::right_rail_acceptance::isolation::capture()?;
        evidence.validate_motion_desktop()?;
        let hwnd = owned_motion_window(&evidence)?;
        let native_window = native_motion_window_state(hwnd);
        if native_window.visible || native_window.iconic {
            return Err(io::Error::other(
                "motion window was visible or minimized before explicit private-window show",
            ));
        }
        // SAFETY: HWND was verified for this process, current UI thread, and non-input desktop; showing does not switch the user desktop or inject input.
        let activation_attempt = unsafe {
            // ShowWindow's return value is the previous visibility state; actual show result is verified by the later double gate.
            let previously_visible = ShowWindow(hwnd as _, SW_SHOWNA) != 0;
            SetLastError(0);
            let previous_active = SetActiveWindow(hwnd as _);
            let active_last_error = GetLastError();
            SetLastError(0);
            let previous_focus = SetFocus(hwnd as _);
            let focus_last_error = GetLastError();
            (
                previously_visible,
                (!previous_active.is_null()).then_some(previous_active as usize),
                active_last_error,
                (!previous_focus.is_null()).then_some(previous_focus as usize),
                focus_last_error,
            )
        };
        Ok::<_, io::Error>((hwnd, activation_attempt))
    })??;
    let deadline = Instant::now() + WORKBENCH_ACTION_TIMEOUT;
    loop {
        let (gpui_visible, gpui_active, native_window, evidence) =
            window.update(cx, |_, window, _| {
                let evidence = crate::right_rail_acceptance::isolation::capture()?;
                evidence.validate_motion_desktop()?;
                if owned_motion_window(&evidence)? != hwnd {
                    return Err(io::Error::other("motion window identity changed"));
                }
                let native_window = native_motion_window_state(hwnd);
                Ok::<_, io::Error>((
                    window.is_visible(),
                    window.is_window_active(),
                    native_window,
                    evidence,
                ))
            })??;
        if gpui_visible
            && gpui_active
            && evidence.get_active_window_handle == Some(hwnd)
            && native_window.visible
            && native_window.focus_window_handle == Some(hwnd)
        {
            return Ok(hwnd);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "private motion window did not become visible, active, and focused: \
                 hwnd={hwnd}, gpui_visible={gpui_visible}, gpui_active={gpui_active}, \
                 native_visible={}, native_iconic={}, native_focus={:?}, \
                 native_owner_process={:?}, native_owner_thread={:?}, \
                 activation_attempt=(previously_visible, previous_active, active_last_error, previous_focus, focus_last_error) \
                 {activation_attempt:?}, desktop={evidence:?}",
                native_window.visible,
                native_window.iconic,
                native_window.focus_window_handle,
                native_window.owner_process_id,
                native_window.owner_thread_id,
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Query only HWND show, minimized, ownership, and calling-thread focus, distinguishing native state from delayed GPUI updates.
///
/// @author kongweiguang
#[cfg(all(windows, feature = "acceptance-metrics"))]
fn native_motion_window_state(hwnd: usize) -> MotionNativeWindowState {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::GetFocus,
        WindowsAndMessaging::{GetWindowThreadProcessId, IsIconic, IsWindowVisible},
    };

    // SAFETY: HWND ownership was verified by the caller; the API only reads state and writes the local PID slot.
    let mut process_id = 0;
    let (visible, iconic, focus, thread_id) = unsafe {
        (
            IsWindowVisible(hwnd as _) != 0,
            IsIconic(hwnd as _) != 0,
            GetFocus(),
            GetWindowThreadProcessId(hwnd as _, &mut process_id),
        )
    };
    MotionNativeWindowState {
        visible,
        iconic,
        focus_window_handle: (!focus.is_null()).then_some(focus as usize),
        owner_process_id: (process_id != 0).then_some(process_id),
        owner_thread_id: (thread_id != 0).then_some(thread_id),
    }
}

/// Look up HWND by fixed title and verify current process and GPUI UI thread each time; never set focus on other windows.
///
/// @author kongweiguang
#[cfg(all(windows, feature = "acceptance-metrics"))]
fn owned_motion_window(
    evidence: &crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
) -> Result<usize, io::Error> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};

    let title: Vec<u16> = "Kerminal Workbench Acceptance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: The title is NUL-terminated; Win32 reads only strings valid during the call and the PID output pointer.
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if hwnd.is_null() {
        return Err(io::Error::other("private motion window was not found"));
    }
    let mut process_id = 0;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, &mut process_id) };
    if evidence.process_id != Some(process_id) || evidence.ui_thread_id != Some(thread_id) {
        return Err(io::Error::other(format!(
            "private motion window owner changed: hwnd={}, owner_process={process_id}, \
             owner_thread={thread_id}, desktop={evidence:?}",
            hwnd as usize,
        )));
    }
    Ok(hwnd as usize)
}

/// Recheck desktop, window ownership, and focus on every input and frame read; stop sampling immediately when isolation is lost.
///
/// @author kongweiguang
#[cfg(all(windows, feature = "acceptance-metrics"))]
fn ensure_motion_window(
    window: &gpui::Window,
    expected_hwnd: usize,
) -> Result<
    (
        crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
        MotionNativeWindowState,
    ),
    io::Error,
> {
    let evidence = crate::right_rail_acceptance::isolation::capture()?;
    if owned_motion_window(&evidence)? != expected_hwnd {
        return Err(io::Error::other("private motion window identity changed"));
    }
    evidence.validate_motion_window(
        window.is_visible(),
        window.is_window_active(),
        expected_hwnd,
    )?;
    let native_window = native_motion_window_state(expected_hwnd);
    if !native_window.visible || native_window.focus_window_handle != Some(expected_hwnd) {
        return Err(io::Error::other(
            "private motion window lost native visibility or UI-thread focus",
        ));
    }
    Ok((evidence, native_window))
}

/// Other platforms lack the Win32 private desktop evidence needed here; visible windows cannot be mistaken for isolated.
///
/// @author kongweiguang
#[cfg(all(not(windows), feature = "acceptance-metrics"))]
async fn show_private_motion_window(
    _cx: &mut AsyncApp,
    _window: AnyWindowHandle,
) -> Result<usize, Box<dyn Error>> {
    Err(io::Error::other("motion acceptance requires a Windows private desktop").into())
}

/// Non-Windows platforms fail closed, preventing collection continuing without a native isolation implementation.
///
/// @author kongweiguang
#[cfg(all(not(windows), feature = "acceptance-metrics"))]
fn ensure_motion_window(
    _window: &gpui::Window,
    _expected_hwnd: usize,
) -> Result<
    (
        crate::right_rail_acceptance::isolation::DesktopIsolationEvidence,
        MotionNativeWindowState,
    ),
    io::Error,
> {
    Err(io::Error::other(
        "motion acceptance requires a Windows private desktop",
    ))
}

/// Fail explicitly when the specialty is requested but the profiler is not compiled, avoiding zero samples being recorded as pass.
///
/// @author kongweiguang
#[cfg(not(feature = "acceptance-metrics"))]
pub(super) async fn capture(
    _cx: &mut AsyncApp,
    _root: &Entity<RootView>,
    _window: AnyWindowHandle,
    _services: &kerminal_ui::AppServices,
    _context: &WorkbenchContext,
    _initial_session: WorkbenchState,
) -> Result<(), Box<dyn Error>> {
    Err(io::Error::other("motion acceptance requires the acceptance-metrics feature").into())
}

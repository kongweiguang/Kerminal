#![cfg(feature = "acceptance-metrics")]
//! Explicitly enabled native GPUI frame sampler; default desktop startup creates no timing task.
//!
//! @author kongweiguang

use std::{
    env, fmt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use gpui_kit::{App, Window};
use kerminal_application::{AppError, AppResult, executor::ApplicationTaskExecutor};
use kerminal_ui::acceptance_metrics::{
    FrameMetricsEnvironment, RendererKind, TERMINAL_ECHO_EXPECTED_SESSIONS_ENV,
    TerminalEchoProbeDiagnostics, TerminalEchoProbeMeasurement, TerminalEchoSample,
    TerminalWheelDiagnostics, WindowFrameMetrics, WindowInputMetrics,
    parse_terminal_echo_expected_sessions, summarize_frame_metrics, summarize_input_metrics,
    terminal_echo_probe_registry,
};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const ENABLE_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS";
const WINDOW_TITLE_ENV: &str = "KERMINAL_ACCEPTANCE_WINDOW_TITLE";
const MAX_DIAGNOSTIC_WINDOW_TITLE_CHARS: usize = 120;
const DURATION_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_DURATION_MS";
const OUTPUT_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_OUTPUT";
const ENVIRONMENT_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_ENVIRONMENT";
const WORKLOAD_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_WORKLOAD";
const TERMINAL_ECHO_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_TERMINAL_ECHO";
const TERMINAL_ECHO_PROBE_SEMANTICS_VERSION: u32 = 2;
const WARMUP_DURATION_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_WARMUP_MS";
const DEFAULT_WARMUP_DURATION_MS: u64 = 5_000;
const MAX_WARMUP_DURATION_MS: u64 = 300_000;
const MAX_MEASUREMENT_DURATION_MS: u64 = 7_200_000;
const FRAME_PHASE_JOURNAL_DRAIN_INTERVAL: Duration = Duration::from_secs(1);
const FRAME_JOURNAL_FENCE_TIMEOUT: Duration = Duration::from_secs(3);
const RAW_FRAME_SAMPLES_ENV: &str = "KERMINAL_ACCEPTANCE_METRICS_RAW_FRAMES";
const MAX_FRAME_PHASE_SAMPLES_PER_PHASE: usize = 50_000;

static TEMPORARY_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Read the isolated window title only when explicit acceptance sampling is enabled, so regular desktop startup is unaffected by env vars.
///
/// Non-UTF-8, blank, overlong, or control-character titles all fall back to `None`, letting the window use the product default title.
///
/// @author kongweiguang
pub(crate) fn diagnostic_window_title() -> Option<String> {
    if env::var(ENABLE_ENV).ok().as_deref() != Some("1") {
        return None;
    }

    let title = env::var(WINDOW_TITLE_ENV).ok()?;
    is_valid_diagnostic_window_title(&title).then_some(title)
}

/// Limit diagnostic title length and content so newlines, terminal control characters, or blank values do not pollute the native window title.
///
/// @author kongweiguang
fn is_valid_diagnostic_window_title(title: &str) -> bool {
    !title.trim().is_empty()
        && title.chars().count() <= MAX_DIAGNOSTIC_WINDOW_TITLE_CHARS
        && !title.chars().any(char::is_control)
}

/// Whether the explicit acceptance variable created a sampling task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InstallDisposition {
    Disabled,
    Scheduled,
}

/// Retrievable error returned when sampling enablement config is incomplete or has invalid values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AcceptanceMetricsConfigError {
    InvalidEnableValue,
    MissingDuration,
    InvalidDuration,
    DurationOutOfRange,
    InvalidWarmupDuration,
    WarmupDurationOutOfRange,
    MissingOutput,
    OutputMustBeAbsoluteFile,
    InvalidTextEnvironmentValue,
    InvalidLabel,
    InvalidExpectedSessionCount,
}

impl fmt::Display for AcceptanceMetricsConfigError {
    /// Config errors report only stable reason codes, never env var content or output paths in logs.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidEnableValue => "启用标记必须为 1、0 或 false",
            Self::MissingDuration => "启用采样时必须设置有限测量时长",
            Self::InvalidDuration => "测量时长必须是毫秒整数",
            Self::DurationOutOfRange => "测量时长必须在 1 到 7200000 毫秒之间",
            Self::InvalidWarmupDuration => "预热时长必须是毫秒整数",
            Self::WarmupDurationOutOfRange => "预热时长必须在 1 到 300000 毫秒之间",
            Self::MissingOutput => "启用采样时必须设置报告输出文件",
            Self::OutputMustBeAbsoluteFile => "报告输出必须是绝对文件路径",
            Self::InvalidTextEnvironmentValue => "文本配置环境变量不是有效 UTF-8",
            Self::InvalidLabel => "环境或负载标签为空、过长或包含控制字符",
            Self::InvalidExpectedSessionCount => {
                "终端 echo expected session 数量必须为 1、10 或 50"
            }
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for AcceptanceMetricsConfigError {}

/// Install periodic sampling once on a real desktop window; with missing config, start no task and change no app behavior.
///
/// Window snapshots are read inside GPUI callbacks, warmed up with bounds then differenced over a fixed duration; only serialization and file operations go to
/// the shared application executor so measurement disk writes do not block the window thread. Start/end window metadata describes only the two sampling boundaries,
/// not stability across the whole measurement or physical display refresh rate. An independent journal collector takes a cursor at the warmup boundary
/// and writes only bounded segmented summaries of its measurement interval; window input and terminal PTY echo keep their own measurement semantics.
///
/// @author kongweiguang
pub(crate) fn install(
    window: &Window,
    cx: &App,
    executor: ApplicationTaskExecutor,
) -> Result<InstallDisposition, AcceptanceMetricsConfigError> {
    let Some(config) = AcceptanceMetricsConfig::from_environment()? else {
        return Ok(InstallDisposition::Disabled);
    };

    window
        .spawn(cx, async move |window_cx| {
            window_cx
                .background_executor()
                .timer(config.warmup_duration)
                .await;
            let baseline = match window_cx.update(|window, cx| {
                // Cursor and start time are determined in the same window callback, avoiding mistaking background scheduling delay for sampling coverage.
                let collector = cx.foreground_journal().collector();
                let measurement_started_at = Instant::now();
                let raw_frames = (env::var(RAW_FRAME_SAMPLES_ENV).ok().as_deref() == Some("1"))
                    .then(|| RawFrameSamples::new(measurement_started_at));
                (
                    window.frame_duration_snapshot(),
                    window.input_latency_snapshot(),
                    WindowMetricsSnapshot::capture(window, cx),
                    window.window_handle().window_id(),
                    collector,
                    measurement_started_at,
                    raw_frames,
                )
            }) {
                Ok(baseline) => baseline,
                Err(error) => {
                    tracing::error!(
                        event = "NATIVE_WINDOW_METRICS_BASELINE_FAILED",
                        error = %error,
                    );
                    return;
                }
            };

            // Discard startup warmup results; the measurement interval and Canvas probe samples start at the same window boundary.
            terminal_echo_probe_registry().reset();

            let window_id = baseline.3;
            let mut journal_collector = baseline.4;
            let mut frame_phase_accumulator = FramePhaseAccumulator {
                raw_frames: baseline.6,
                ..FramePhaseAccumulator::default()
            };
            let measurement_started_at = baseline.5;
            let measurement_deadline = measurement_started_at + config.duration;
            loop {
                let remaining = measurement_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let drain_after = remaining.min(FRAME_PHASE_JOURNAL_DRAIN_INTERVAL);
                window_cx.background_executor().timer(drain_after).await;
                if let Err(error) = window_cx.update(|_, _| {
                    // Each second takes a segment at the window boundary and merges immediately, avoiding a final drain exceeding ring capacity.
                    frame_phase_accumulator
                        .merge_drained(journal_collector.collect_unseen(), window_id);
                }) {
                    tracing::error!(
                        event = "NATIVE_WINDOW_METRICS_JOURNAL_DRAIN_FAILED",
                        error = %error,
                    );
                    return;
                }
            }

            let current = match window_cx.update(|window, cx| {
                // The last segment and final window snapshot are collected in the same callback so report counts cover the full measurement window.
                frame_phase_accumulator
                    .merge_drained(journal_collector.collect_unseen(), window_id);
                let frame = window.frame_duration_snapshot();
                let input = window.input_latency_snapshot();
                let metadata = WindowMetricsSnapshot::capture(window, cx);
                let echo = terminal_echo_probe_registry().take_measurement();
                // The end boundary comes from the final drain, not later serialization or background scheduling time.
                let measurement_ended_at = Instant::now();
                if let Some(raw) = &mut frame_phase_accumulator.raw_frames {
                    raw.mark_end(measurement_ended_at);
                }
                (frame, input, metadata, echo, measurement_ended_at)
            }) {
                Ok(current) => current,
                Err(error) => {
                    tracing::error!(
                        event = "NATIVE_WINDOW_METRICS_FINAL_SNAPSHOT_FAILED",
                        error = %error,
                    );
                    return;
                }
            };

            // The journal exposes only published sequences; later real frames serve as an ordered publish fence, proving the tail is not unpublished data.
            if frame_phase_accumulator.raw_frames.is_some() {
                let fence_deadline = Instant::now() + FRAME_JOURNAL_FENCE_TIMEOUT;
                while !frame_phase_accumulator.journal_fence_observed
                    && Instant::now() < fence_deadline
                {
                    window_cx
                        .background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    if let Err(error) = window_cx.update(|_, _| {
                        frame_phase_accumulator.merge_fence_drained(
                            journal_collector.collect_unseen(),
                            window_id,
                            current.4,
                        );
                    }) {
                        tracing::error!(
                            event = "NATIVE_WINDOW_METRICS_JOURNAL_FENCE_FAILED",
                            error = %error,
                        );
                        return;
                    }
                }
            }

            let environment = FrameMetricsEnvironment::new(
                config.environment_id,
                config.workload,
                RendererKind::Unknown,
            );
            let frame = match capture_window_frame_metrics_from_snapshots(
                &current.0,
                &baseline.0,
                environment,
            ) {
                Ok(frame) => frame,
                Err(error) => {
                    tracing::error!(
                        event = "NATIVE_WINDOW_METRICS_FRAME_DIFFERENCE_FAILED",
                        error = %error,
                    );
                    return;
                }
            };
            let input = match summarize_window_input(&current.1, &baseline.1) {
                Ok(input) => input,
                Err(error) => {
                    tracing::error!(
                        event = "NATIVE_WINDOW_METRICS_INPUT_DIFFERENCE_FAILED",
                        error = %error,
                    );
                    return;
                }
            };
            let frame_phases = frame_phase_accumulator.finish();

            let report = NativeWindowMetricsReport {
                schema_version: 4,
                status: CaptureStatus::from_frame_samples(frame.gpui_dirty_to_present.sample_count),
                warmup_duration_ms: config.warmup_duration.as_millis() as u64,
                target_measurement_duration_ms: config.duration.as_millis() as u64,
                actual_measurement_duration_ms: u64::try_from(
                    current.4.duration_since(measurement_started_at).as_millis(),
                )
                .unwrap_or(u64::MAX),
                window_metadata: WindowMetricsBoundary {
                    start: baseline.2,
                    end: current.2,
                },
                frame,
                frame_phases,
                gpui_input: input,
                terminal_wheel: current.3.terminal_wheel,
                terminal_echo: summarize_terminal_echo_measurement(
                    config.terminal_echo_enabled,
                    config.terminal_echo_expected_total,
                    current.3,
                ),
            };
            let output_path = config.output_path;
            let result = executor
                .run(move |cancellation| async move {
                    persist_report(output_path, report, cancellation).await
                })
                .await;

            if let Err(error) = result {
                tracing::error!(
                    event = "NATIVE_WINDOW_METRICS_REPORT_WRITE_FAILED",
                    code = error.public_code().as_str(),
                    message = error.public_message(),
                );
            }
        })
        .detach();

    Ok(InstallDisposition::Scheduled)
}

/// Read acceptance config only when the enablement marker is exact; other env vars never start sampling, and warmup defaults to five seconds.
///
/// @author kongweiguang
fn parse_config(
    enabled: Option<&str>,
    duration_ms: Option<&str>,
    output_path: Option<&Path>,
    environment_id: Option<&str>,
    workload: Option<&str>,
) -> Result<Option<AcceptanceMetricsConfig>, AcceptanceMetricsConfigError> {
    match enabled {
        None | Some("0") | Some("false") => return Ok(None),
        Some("1") => {}
        Some(_) => return Err(AcceptanceMetricsConfigError::InvalidEnableValue),
    }

    let duration_ms = duration_ms.ok_or(AcceptanceMetricsConfigError::MissingDuration)?;
    let duration_ms = duration_ms
        .parse::<u64>()
        .map_err(|_| AcceptanceMetricsConfigError::InvalidDuration)?;
    if duration_ms == 0 || duration_ms > MAX_MEASUREMENT_DURATION_MS {
        return Err(AcceptanceMetricsConfigError::DurationOutOfRange);
    }

    let output_path = output_path.ok_or(AcceptanceMetricsConfigError::MissingOutput)?;
    if !output_path.is_absolute() || output_path.file_name().is_none() {
        return Err(AcceptanceMetricsConfigError::OutputMustBeAbsoluteFile);
    }

    Ok(Some(AcceptanceMetricsConfig {
        duration: Duration::from_millis(duration_ms),
        warmup_duration: Duration::from_millis(DEFAULT_WARMUP_DURATION_MS),
        output_path: output_path.to_path_buf(),
        environment_id: parse_label(environment_id, "unknown")?,
        workload: parse_label(workload, "manual")?,
        terminal_echo_enabled: false,
        terminal_echo_expected_total: None,
    }))
}

/// Parse the optional warmup milliseconds; keep five seconds by default, and reject sampling start on out-of-range or non-integer values.
///
/// @author kongweiguang
fn parse_warmup_duration(value: Option<&str>) -> Result<Duration, AcceptanceMetricsConfigError> {
    let duration_ms = match value {
        None => DEFAULT_WARMUP_DURATION_MS,
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| AcceptanceMetricsConfigError::InvalidWarmupDuration)?,
    };
    if !(1..=MAX_WARMUP_DURATION_MS).contains(&duration_ms) {
        return Err(AcceptanceMetricsConfigError::WarmupDurationOutOfRange);
    }
    Ok(Duration::from_millis(duration_ms))
}

/// Build config from env vars and reject undecodable labels so reports are not silently rewritten.
///
/// @author kongweiguang
fn parse_label(value: Option<&str>, default: &str) -> Result<String, AcceptanceMetricsConfigError> {
    let value = value.unwrap_or(default);
    if value.trim().is_empty() || value.chars().count() > 256 || value.chars().any(char::is_control)
    {
        return Err(AcceptanceMetricsConfigError::InvalidLabel);
    }
    Ok(value.to_owned())
}

/// Read an optional UTF-8 env value; raw values are never written to error logs.
///
/// @author kongweiguang
fn read_text_environment(name: &str) -> Result<Option<String>, AcceptanceMetricsConfigError> {
    env::var(name).map(Some).or_else(|error| match error {
        env::VarError::NotPresent => Ok(None),
        env::VarError::NotUnicode(_) => {
            Err(AcceptanceMetricsConfigError::InvalidTextEnvironmentValue)
        }
    })
}

/// Use only the absolute path configured in the env for report output; never infer or write into the user config directory.
///
/// @author kongweiguang
fn output_path_from_environment() -> Option<PathBuf> {
    env::var_os(OUTPUT_ENV).map(PathBuf::from)
}

/// Allow the probe to run only for exact `1`; default off and reject ambiguous booleans.
///
/// @author kongweiguang
fn parse_terminal_echo_opt_in(value: Option<&str>) -> Result<bool, AcceptanceMetricsConfigError> {
    match value {
        None | Some("0") | Some("false") => Ok(false),
        Some("1") => Ok(true),
        Some(_) => Err(AcceptanceMetricsConfigError::InvalidEnableValue),
    }
}

/// Summarize baseline and final values for the same window; local UI input is GPUI input-to-frame metrics, not PTY echo.
///
/// @author kongweiguang
fn summarize_window_input(
    current: &gpui_kit::InputLatencySnapshot,
    baseline: &gpui_kit::InputLatencySnapshot,
) -> Result<WindowInputMetrics, kerminal_ui::acceptance_metrics::InputMetricsError> {
    summarize_input_metrics(current, Some(baseline))
}

/// Difference frame data from profiler snapshots of the same GPUI Window, preserving snapshot source and semantics.
///
/// @author kongweiguang
fn capture_window_frame_metrics_from_snapshots(
    current: &gpui_kit::FrameDurationSnapshot,
    baseline: &gpui_kit::FrameDurationSnapshot,
    environment: FrameMetricsEnvironment,
) -> Result<WindowFrameMetrics, kerminal_ui::acceptance_metrics::FrameMetricsError> {
    summarize_frame_metrics(current, Some(baseline), environment)
}

/// State of this native window performance sample; does not indicate passing a performance threshold.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CaptureStatus {
    FrameSamplesCollected,
    InsufficientFrameSamples,
}

impl CaptureStatus {
    /// Mark data availability only by real differenced sample count; do not confuse "collected" with passing a performance threshold.
    ///
    /// @author kongweiguang
    fn from_frame_samples(sample_count: u64) -> Self {
        if sample_count == 0 {
            Self::InsufficientFrameSamples
        } else {
            Self::FrameSamplesCollected
        }
    }
}

/// Persistable native window report, explicitly keeping separate fields for generic GPUI input and frame data.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeWindowMetricsReport {
    schema_version: u32,
    status: CaptureStatus,
    warmup_duration_ms: u64,
    target_measurement_duration_ms: u64,
    actual_measurement_duration_ms: u64,
    window_metadata: WindowMetricsBoundary,
    frame: WindowFrameMetrics,
    frame_phases: FramePhaseDiagnostics,
    gpui_input: WindowInputMetrics,
    terminal_wheel: TerminalWheelDiagnostics,
    terminal_echo: TerminalEchoMetricsReport,
}

/// Summarize bounded GPUI journal segments for the same window; does not treat callback time or refresh metadata as real VSync.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FramePhaseDiagnostics {
    journal_entries_seen: u64,
    journal_entries_lost: u64,
    journal_fence_observed: bool,
    journal_fence_dirty_at_ns: Option<i64>,
    journal_fence_draw_start_ns: Option<i64>,
    journal_fence_present_end_ns: Option<i64>,
    journal_cross_boundary_frames: u64,
    power_transitions: u64,
    presented_frame_count: u64,
    gpui_callback_count: u64,
    callbacks_with_signal_timestamp: u64,
    reentrant_frame_skips: u64,
    actual_dwm_vsync_interarrival_measured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_frames: Option<RawFrameReport>,
    first_invalidation_to_frame_signal: TimingDistribution,
    frame_signal_to_gpui_callback: TimingDistribution,
    frame_signal_to_draw_start: TimingDistribution,
    gpui_draw: TimingDistribution,
    draw_end_to_platform_present_start: TimingDistribution,
    platform_present_submission: TimingDistribution,
    first_invalidation_to_platform_present_end: TimingDistribution,
}

/// Report total, retained, and dropped sample counts separately; quantiles use only retained samples.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TimingDistribution {
    sample_count: u64,
    retained_sample_count: usize,
    sample_dropped: u64,
    p50_ns: Option<u64>,
    p95_ns: Option<u64>,
    max_ns: Option<u64>,
}

/// Bounded-merge phase samples and lifecycle counts for the same window across multiple journal drains.
#[derive(Default)]
struct FramePhaseAccumulator {
    journal_entries_seen: u64,
    journal_entries_lost: u64,
    journal_fence_observed: bool,
    journal_fence_dirty_at_ns: Option<i64>,
    journal_fence_draw_start_ns: Option<i64>,
    journal_fence_present_end_ns: Option<i64>,
    journal_cross_boundary_frames: u64,
    power_transitions: u64,
    presented_frame_count: u64,
    gpui_callback_count: u64,
    callbacks_with_signal_timestamp: u64,
    reentrant_frame_skips: u64,
    samples: FramePhaseDurationSamples,
    raw_frames: Option<RawFrameSamples>,
}

impl FramePhaseAccumulator {
    /// Discard raw entries immediately after each drain; phase data keeps only the first 10,000 samples per category.
    ///
    /// @author kongweiguang
    fn merge_drained(
        &mut self,
        drained: gpui_kit::profiler::journal::DrainedEntries,
        window_id: gpui_kit::WindowId,
    ) {
        use gpui_kit::profiler::journal::{ForegroundJournalEntry, IntervalBoundary};

        self.journal_entries_seen = self
            .journal_entries_seen
            .saturating_add(u64::try_from(drained.entries.len()).unwrap_or(u64::MAX));
        self.journal_entries_lost = self.journal_entries_lost.saturating_add(drained.lost);

        for entry in drained.entries {
            match entry {
                ForegroundJournalEntry::Boundary(IntervalBoundary::Presented(presented))
                    if presented.frame.window_id == window_id
                        || presented.presentation.window_id == window_id =>
                {
                    self.presented_frame_count = self.presented_frame_count.saturating_add(1);
                    if let Some(raw) = &mut self.raw_frames {
                        raw.push(presented);
                    }
                    if let (Some(dirty_at), Some(signal_at)) =
                        (presented.frame.dirty_at, presented.frame.signal_at)
                    {
                        push_duration_sample(
                            &mut self.samples.first_invalidation_to_frame_signal,
                            dirty_at,
                            signal_at,
                        );
                    }
                    if let Some(signal_at) = presented.frame.signal_at {
                        push_duration_sample(
                            &mut self.samples.frame_signal_to_draw_start,
                            signal_at,
                            presented.frame.draw_start,
                        );
                    }
                    push_duration_sample(
                        &mut self.samples.gpui_draw,
                        presented.frame.draw_start,
                        presented.frame.draw_end,
                    );
                    push_duration_sample(
                        &mut self.samples.draw_end_to_platform_present_start,
                        presented.frame.draw_end,
                        presented.presentation.present_start,
                    );
                    push_duration_sample(
                        &mut self.samples.platform_present_submission,
                        presented.presentation.present_start,
                        presented.presentation.present_end,
                    );
                    if let Some(dirty_at) = presented.frame.dirty_at {
                        push_duration_sample(
                            &mut self.samples.first_invalidation_to_platform_present_end,
                            dirty_at,
                            presented.presentation.present_end,
                        );
                    }
                }
                ForegroundJournalEntry::Boundary(IntervalBoundary::PowerTransition { .. }) => {
                    self.power_transitions = self.power_transitions.saturating_add(1);
                }
                ForegroundJournalEntry::PlatformSignal(signal) if signal.window_id == window_id => {
                    self.gpui_callback_count = self.gpui_callback_count.saturating_add(1);
                    if let Some(signal_at) = signal.signal_at {
                        self.callbacks_with_signal_timestamp =
                            self.callbacks_with_signal_timestamp.saturating_add(1);
                        push_duration_sample(
                            &mut self.samples.frame_signal_to_gpui_callback,
                            signal_at,
                            signal.handled_at,
                        );
                    }
                }
                ForegroundJournalEntry::ReentrantFrameSkipped {
                    window_id: skipped_window,
                    ..
                } if skipped_window == window_id => {
                    self.reentrant_frame_skips = self.reentrant_frame_skips.saturating_add(1);
                }
                _ => {}
            }
        }
    }

    /// Keep raw evidence for frames crossing the deadline; later frames in the same window only prove earlier journal sequences were published.
    /// Power events in fence drains must also be counted, because the detection time cannot rule out interruption during sampling.
    ///
    /// @author kongweiguang
    fn merge_fence_drained(
        &mut self,
        drained: gpui_kit::profiler::journal::DrainedEntries,
        window_id: gpui_kit::WindowId,
        measurement_end: Instant,
    ) {
        use gpui_kit::profiler::journal::{ForegroundJournalEntry, IntervalBoundary};

        let mut entries = Vec::new();
        for entry in drained.entries {
            let retain = match entry {
                ForegroundJournalEntry::Boundary(IntervalBoundary::Presented(presented)) => {
                    let targets_window = presented.frame.window_id == window_id
                        || presented.presentation.window_id == window_id;
                    let crosses_boundary = targets_window
                        && presented.frame.draw_start <= measurement_end
                        && presented.presentation.present_end > measurement_end;
                    if crosses_boundary {
                        self.journal_cross_boundary_frames =
                            self.journal_cross_boundary_frames.saturating_add(1);
                    }
                    if !self.journal_fence_observed
                        && presented.frame.window_id == window_id
                        && presented.presentation.window_id == window_id
                        && presented.frame.draw_start > measurement_end
                        && presented.frame.draw_start <= presented.frame.draw_end
                        && presented.frame.draw_end <= presented.presentation.present_start
                        && presented.presentation.present_start
                            <= presented.presentation.present_end
                    {
                        if let Some(raw) = &self.raw_frames {
                            self.journal_fence_draw_start_ns =
                                raw_frame_offset_ns(raw.origin, presented.frame.draw_start);
                            self.journal_fence_present_end_ns =
                                raw_frame_offset_ns(raw.origin, presented.presentation.present_end);
                        }
                        self.journal_fence_dirty_at_ns = self.raw_frames.as_ref().and_then(|raw| {
                            presented.frame.dirty_at.and_then(|dirty_at| {
                                if dirty_at <= presented.frame.draw_start {
                                    raw_frame_offset_ns(raw.origin, dirty_at)
                                } else {
                                    None
                                }
                            })
                        });
                        self.journal_fence_observed = true;
                    }
                    presented.presentation.present_end <= measurement_end || crosses_boundary
                }
                // Detection time is not necessarily the actual interruption time; all power events in the fence drain are conservatively counted.
                ForegroundJournalEntry::Boundary(IntervalBoundary::PowerTransition { .. }) => true,
                ForegroundJournalEntry::PlatformSignal(signal) => {
                    signal.handled_at <= measurement_end
                }
                ForegroundJournalEntry::ReentrantFrameSkipped { at, .. } => at <= measurement_end,
                _ => false,
            };
            if retain {
                entries.push(entry);
            }
        }
        self.merge_drained(
            gpui_kit::profiler::journal::DrainedEntries {
                entries,
                // Even when the loss location is unknown, never call a gap during the fence a complete sample.
                lost: drained.lost,
            },
            window_id,
        );
    }

    /// Finish accumulation and compute quantiles over the deterministic prefix retained per phase; never average segment p95 values together.
    ///
    /// @author kongweiguang
    fn finish(self) -> FramePhaseDiagnostics {
        FramePhaseDiagnostics {
            journal_entries_seen: self.journal_entries_seen,
            journal_entries_lost: self.journal_entries_lost,
            journal_fence_observed: self.journal_fence_observed,
            journal_fence_dirty_at_ns: self.journal_fence_dirty_at_ns,
            journal_fence_draw_start_ns: self.journal_fence_draw_start_ns,
            journal_fence_present_end_ns: self.journal_fence_present_end_ns,
            journal_cross_boundary_frames: self.journal_cross_boundary_frames,
            power_transitions: self.power_transitions,
            presented_frame_count: self.presented_frame_count,
            gpui_callback_count: self.gpui_callback_count,
            callbacks_with_signal_timestamp: self.callbacks_with_signal_timestamp,
            reentrant_frame_skips: self.reentrant_frame_skips,
            actual_dwm_vsync_interarrival_measured: false,
            raw_frames: self.raw_frames.map(RawFrameSamples::finish),
            first_invalidation_to_frame_signal: summarize_timing_distribution(
                self.samples.first_invalidation_to_frame_signal,
            ),
            frame_signal_to_gpui_callback: summarize_timing_distribution(
                self.samples.frame_signal_to_gpui_callback,
            ),
            frame_signal_to_draw_start: summarize_timing_distribution(
                self.samples.frame_signal_to_draw_start,
            ),
            gpui_draw: summarize_timing_distribution(self.samples.gpui_draw),
            draw_end_to_platform_present_start: summarize_timing_distribution(
                self.samples.draw_end_to_platform_present_start,
            ),
            platform_present_submission: summarize_timing_distribution(
                self.samples.platform_present_submission,
            ),
            first_invalidation_to_platform_present_end: summarize_timing_distribution(
                self.samples.first_invalidation_to_platform_present_end,
            ),
        }
    }
}

/// Each time comes from the same journal PresentedFrame; a platform call return does not guarantee composition or physical display.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RawFrameSample {
    dirty_at_ns: Option<i64>,
    draw_start_ns: i64,
    draw_end_ns: i64,
    present_start_ns: i64,
    present_end_ns: i64,
    window_ids_match: bool,
}

/// Raw boundaries and clock read durations conservatively align cross-process load; losses and anomalies are reported separately.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RawFrameReport {
    origin_unix_ms: Option<u64>,
    origin_clock_read_delay_ns: Option<u64>,
    measurement_end_ns: Option<u64>,
    measurement_end_unix_ms: Option<u64>,
    end_clock_read_delay_ns: Option<u64>,
    dropped: u64,
    invalid: u64,
    samples: Vec<RawFrameSample>,
}

struct RawFrameSamples {
    origin: Instant,
    origin_unix_ms: Option<u64>,
    origin_clock_read_delay_ns: Option<u64>,
    measurement_end_ns: Option<u64>,
    measurement_end_unix_ms: Option<u64>,
    end_clock_read_delay_ns: Option<u64>,
    dropped: u64,
    invalid: u64,
    samples: Vec<RawFrameSample>,
}

impl RawFrameSamples {
    /// Keep the monotonic baseline and read duration around the wall-clock read, avoiding assuming two syscalls happen simultaneously.
    ///
    /// @author kongweiguang
    fn new(origin: Instant) -> Self {
        let (origin_unix_ms, origin_clock_read_delay_ns) = raw_frame_clock_anchor(origin);
        Self {
            origin,
            origin_unix_ms,
            origin_clock_read_delay_ns,
            measurement_end_ns: None,
            measurement_end_unix_ms: None,
            end_clock_read_delay_ns: None,
            dropped: 0,
            invalid: 0,
            samples: Vec::new(),
        }
    }

    /// Fields within one PresentedFrame cannot be combined across frames; anomalous order is kept as-is for diagnostics and marked invalid.
    ///
    /// @author kongweiguang
    fn push(&mut self, presented: gpui_kit::profiler::journal::PresentedFrame) {
        if self.samples.len() >= MAX_FRAME_PHASE_SAMPLES_PER_PHASE {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let frame = presented.frame;
        let presentation = presented.presentation;
        let dirty_at_ns = match frame.dirty_at {
            Some(at) => match raw_frame_offset_ns(self.origin, at) {
                Some(offset) => Some(offset),
                None => {
                    self.dropped = self.dropped.saturating_add(1);
                    return;
                }
            },
            None => None,
        };
        let values = raw_frame_offset_ns(self.origin, frame.draw_start)
            .zip(raw_frame_offset_ns(self.origin, frame.draw_end))
            .zip(raw_frame_offset_ns(self.origin, presentation.present_start))
            .zip(raw_frame_offset_ns(self.origin, presentation.present_end));
        let Some((((draw_start_ns, draw_end_ns), present_start_ns), present_end_ns)) = values
        else {
            self.dropped = self.dropped.saturating_add(1);
            return;
        };
        let window_ids_match = frame.window_id == presentation.window_id;
        if !window_ids_match
            || dirty_at_ns.is_some_and(|at| at > draw_start_ns)
            || draw_start_ns > draw_end_ns
            || draw_end_ns > present_start_ns
            || present_start_ns > present_end_ns
        {
            self.invalid = self.invalid.saturating_add(1);
        }
        self.samples.push(RawFrameSample {
            dirty_at_ns,
            draw_start_ns,
            draw_end_ns,
            present_start_ns,
            present_end_ns,
            window_ids_match,
        });
    }

    /// Record the end wall clock with the monotonic baseline so callers can detect clock jumps and incomplete coverage.
    ///
    /// @author kongweiguang
    fn mark_end(&mut self, end: Instant) {
        self.measurement_end_ns = end
            .checked_duration_since(self.origin)
            .and_then(|duration| u64::try_from(duration.as_nanos()).ok());
        (self.measurement_end_unix_ms, self.end_clock_read_delay_ns) = raw_frame_clock_anchor(end);
    }

    /// Do not sort raw frames; keep actual submission order and failure counts for load-window alignment.
    ///
    /// @author kongweiguang
    fn finish(self) -> RawFrameReport {
        RawFrameReport {
            origin_unix_ms: self.origin_unix_ms,
            origin_clock_read_delay_ns: self.origin_clock_read_delay_ns,
            measurement_end_ns: self.measurement_end_ns,
            measurement_end_unix_ms: self.measurement_end_unix_ms,
            end_clock_read_delay_ns: self.end_clock_read_delay_ns,
            dropped: self.dropped,
            invalid: self.invalid,
            samples: self.samples,
        }
    }
}

/// Wall clock only provides millisecond alignment and read duration must be visible; on failure keep unknown instead of inventing zero.
///
/// @author kongweiguang
fn raw_frame_clock_anchor(at: Instant) -> (Option<u64>, Option<u64>) {
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    let delay_ns = Instant::now()
        .checked_duration_since(at)
        .and_then(|duration| u64::try_from(duration.as_nanos()).ok());
    (unix_ms, delay_ns)
}

/// Real invalidations before the start keep negative offsets; frames crossing the baseline must not be clamped to zero delay.
///
/// @author kongweiguang
fn raw_frame_offset_ns(origin: Instant, at: Instant) -> Option<i64> {
    if let Some(after) = at.checked_duration_since(origin) {
        i64::try_from(after.as_nanos()).ok()
    } else {
        i64::try_from(origin.duration_since(at).as_nanos())
            .ok()
            .and_then(i64::checked_neg)
    }
}

/// `handled_at` is the GPUI callback time; the existing journal does not record real DWM VSync arrival samples.
#[derive(Default)]
struct FramePhaseDurationSamples {
    first_invalidation_to_frame_signal: BoundedTimingSamples,
    frame_signal_to_gpui_callback: BoundedTimingSamples,
    frame_signal_to_draw_start: BoundedTimingSamples,
    gpui_draw: BoundedTimingSamples,
    draw_end_to_platform_present_start: BoundedTimingSamples,
    platform_present_submission: BoundedTimingSamples,
    first_invalidation_to_platform_present_end: BoundedTimingSamples,
}

#[derive(Default)]
struct BoundedTimingSamples {
    sample_count: u64,
    sample_dropped: u64,
    retained_ns: Vec<u64>,
}

impl BoundedTimingSamples {
    /// Count all valid observations but keep only the first fixed number to maintain deterministic, explainable quantile input.
    ///
    /// @author kongweiguang
    fn push(&mut self, nanos: u64) {
        self.sample_count = self.sample_count.saturating_add(1);
        if self.retained_ns.len() < MAX_FRAME_PHASE_SAMPLES_PER_PHASE {
            self.retained_ns.push(nanos);
        } else {
            self.sample_dropped = self.sample_dropped.saturating_add(1);
        }
    }
}

/// Ignore out-of-order timestamps or ones outside the report integer range, and pass valid values to the bounded sample container.
///
/// @author kongweiguang
fn push_duration_sample(samples: &mut BoundedTimingSamples, start: Instant, end: Instant) {
    if let Some(nanos) = end
        .checked_duration_since(start)
        .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
    {
        samples.push(nanos);
    }
}

/// Use nearest-rank over the fixed prefix; when sampleDropped is nonzero, quantiles represent only the retained subset.
///
/// @author kongweiguang
fn summarize_timing_distribution(mut samples: BoundedTimingSamples) -> TimingDistribution {
    samples.retained_ns.sort_unstable();
    let percentile = |percent: usize| {
        samples
            .retained_ns
            .len()
            .checked_mul(percent)
            .and_then(|rank| rank.checked_add(99))
            .map(|rank| rank / 100)
            .and_then(|rank| rank.checked_sub(1))
            .and_then(|index| samples.retained_ns.get(index).copied())
    };
    TimingDistribution {
        sample_count: samples.sample_count,
        retained_sample_count: samples.retained_ns.len(),
        sample_dropped: samples.sample_dropped,
        p50_ns: percentile(50),
        p95_ns: percentile(95),
        max_ns: samples.retained_ns.last().copied(),
    }
}
/// Distinguish opt-in not enabled, no matching draw, and real Canvas submit samples collected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TerminalEchoCaptureStatus {
    Disabled,
    InsufficientSamples,
    SamplesCollected,
}

/// Explicitly document that the v2 probe is triggered by a single ASCII `x`, preventing old shell-output markers from being interpreted as character input samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TerminalEchoSampleKind {
    SingleAsciiCharacterUiFifoToCanvasTextPaint,
}

/// The echo latency endpoint is GPUI Canvas text paint submission, not OS present or screen scan-out.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TerminalEchoMetricsReport {
    enabled: bool,
    /// Copy the workload gate from config so reports self-describe the probe's session-count admission criteria.
    expected_total: Option<usize>,
    status: TerminalEchoCaptureStatus,
    sample_count: usize,
    /// Version probe semantics separately so desktop report schema changes are not conflated with sampling behavior.
    probe_semantics_version: u32,
    /// Fixed sample kind; v2 only represents single-character UI input and does not accept old shell-output markers.
    sample_kind: TerminalEchoSampleKind,
    /// Fixed description: duration from Root-tracked character FIFO enqueue to Canvas text paint submission.
    measurement_boundary: TerminalEchoMeasurementBoundary,
    /// The current collection point does not observe OS compositor present or screen scan-out.
    os_screen_present_measured: bool,
    /// The 95th percentile comes only from samples associating probe markers with real Canvas paint in the same session/revision.
    p95_latency_ns: Option<u64>,
    /// poll/admission and input/Canvas lifecycle counts, containing no input text or marker text.
    probe_diagnostics: TerminalEchoProbeDiagnostics,
    samples: Vec<TerminalEchoSample>,
}

/// The terminal echo timing boundary is GPUI Canvas paint submission, not OS present or scan-out.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TerminalEchoMeasurementBoundary {
    RootTrackedCharacterFifoEnqueueStartToGpuiCanvasTextPaintSubmission,
}

/// Summarize v2 single-character Canvas matches, admission counts, and expectedTotal from config, keeping insufficient samples and rejection reasons.
///
/// @author kongweiguang
fn summarize_terminal_echo_measurement(
    enabled: bool,
    expected_total: Option<usize>,
    measurement: TerminalEchoProbeMeasurement,
) -> TerminalEchoMetricsReport {
    let TerminalEchoProbeMeasurement {
        samples,
        diagnostics,
        ..
    } = measurement;
    let mut latencies = samples
        .iter()
        .map(|sample| sample.latency_ns)
        .collect::<Vec<_>>();
    latencies.sort_unstable();
    let p95_index = latencies
        .len()
        .checked_mul(95)
        .and_then(|scaled| scaled.checked_add(99))
        .map(|scaled| scaled / 100)
        .and_then(|rank| rank.checked_sub(1));
    let sample_count = samples.len();
    TerminalEchoMetricsReport {
        enabled,
        expected_total,
        status: if !enabled {
            TerminalEchoCaptureStatus::Disabled
        } else if sample_count == 0 {
            TerminalEchoCaptureStatus::InsufficientSamples
        } else {
            TerminalEchoCaptureStatus::SamplesCollected
        },
        sample_count,
        probe_semantics_version: TERMINAL_ECHO_PROBE_SEMANTICS_VERSION,
        sample_kind: TerminalEchoSampleKind::SingleAsciiCharacterUiFifoToCanvasTextPaint,
        measurement_boundary: TerminalEchoMeasurementBoundary::RootTrackedCharacterFifoEnqueueStartToGpuiCanvasTextPaintSubmission,
        os_screen_present_measured: false,
        p95_latency_ns: p95_index.and_then(|index| latencies.get(index).copied()),
        probe_diagnostics: diagnostics,
        samples,
    }
}

/// Keep only the two GPUI window observations at measurement start and end; do not extend boundary values into whole-run stability claims.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowMetricsBoundary {
    start: WindowMetricsSnapshot,
    end: WindowMetricsSnapshot,
}

/// GPUI reports the current window's logical size, associated display scale, and optional refresh interval.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowMetricsSnapshot {
    /// From `Window::bounds()`, in GPUI logical pixels.
    logical_width: f32,
    /// From `Window::bounds()`, in GPUI logical pixels.
    logical_height: f32,
    /// Scale factor GPUI reports for the current window's associated display.
    scale_factor: f32,
    /// Whether the window was active at sampling time; describes only that boundary instant.
    window_active: bool,
    /// Optional refresh interval reported by GPUI in nanoseconds; does not represent scan-out or photon-level refresh.
    reported_refresh_interval_ns: Option<u64>,
}

impl WindowMetricsSnapshot {
    /// Read size, focus state, and display parameters synchronously in the existing window snapshot callback; adds no probe task or privacy identifier.
    /// Active state is only for analyzing measurement boundaries and does not affect sampling semantics or window behavior.
    ///
    /// @author kongweiguang
    fn capture(window: &Window, cx: &App) -> Self {
        let bounds = window.bounds();
        Self {
            logical_width: bounds.size.width.as_f32(),
            logical_height: bounds.size.height.as_f32(),
            scale_factor: window.scale_factor(),
            window_active: window.is_window_active(),
            reported_refresh_interval_ns: window
                .refresh_interval(cx)
                .and_then(|interval| u64::try_from(interval.as_nanos()).ok()),
        }
    }
}

/// Environment config for a single bounded-duration sample; sampling is always controlled by explicit env vars.
struct AcceptanceMetricsConfig {
    duration: Duration,
    warmup_duration: Duration,
    output_path: PathBuf,
    environment_id: String,
    workload: String,
    terminal_echo_enabled: bool,
    terminal_echo_expected_total: Option<usize>,
}

impl AcceptanceMetricsConfig {
    /// Validate enablement, duration, and output parameters together; warmup override applies only via an explicit opt-in env var.
    ///
    /// @author kongweiguang
    fn from_environment() -> Result<Option<Self>, AcceptanceMetricsConfigError> {
        let enabled = read_text_environment(ENABLE_ENV)?;
        match enabled.as_deref() {
            None | Some("0") | Some("false") => return Ok(None),
            Some("1") => {}
            Some(_) => return Err(AcceptanceMetricsConfigError::InvalidEnableValue),
        }

        let duration = read_text_environment(DURATION_ENV)?;
        let warmup_value = read_text_environment(WARMUP_DURATION_ENV)?;
        let warmup_duration = parse_warmup_duration(warmup_value.as_deref())?;
        let environment_id = read_text_environment(ENVIRONMENT_ENV)?;
        let workload = read_text_environment(WORKLOAD_ENV)?;
        let terminal_echo_enabled_value = read_text_environment(TERMINAL_ECHO_ENV)?;
        let terminal_echo_enabled =
            parse_terminal_echo_opt_in(terminal_echo_enabled_value.as_deref())?;
        let terminal_echo_expected_total = if terminal_echo_enabled {
            let expected_total_value = read_text_environment(TERMINAL_ECHO_EXPECTED_SESSIONS_ENV)?;
            parse_terminal_echo_expected_sessions(expected_total_value.as_deref())
                .map_err(|_| AcceptanceMetricsConfigError::InvalidExpectedSessionCount)?
        } else {
            None
        };
        let output_path = output_path_from_environment();
        let mut config = parse_config(
            enabled.as_deref(),
            duration.as_deref(),
            output_path.as_deref(),
            environment_id.as_deref(),
            workload.as_deref(),
        )?;
        if let Some(config) = &mut config {
            config.warmup_duration = warmup_duration;
            config.terminal_echo_enabled = terminal_echo_enabled;
            config.terminal_echo_expected_total = terminal_echo_expected_total;
        }
        Ok(config)
    }
}

/// Atomically write the JSON report in the application runtime; a same-directory hard link ensures full commit without overwriting existing files.
///
/// @author kongweiguang
async fn persist_report(
    output_path: PathBuf,
    report: NativeWindowMetricsReport,
    cancellation: CancellationToken,
) -> AppResult<()> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("原生窗口性能报告写入"));
    }

    let payload = serde_json::to_vec_pretty(&report)
        .map_err(|error| AppError::infrastructure_with_source("原生窗口性能报告序列化", error))?;
    let parent = output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| AppError::infrastructure("原生窗口性能报告没有父目录"))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| AppError::infrastructure_with_source("原生窗口性能报告目录创建", error))?;

    if tokio::fs::try_exists(&output_path)
        .await
        .map_err(|error| AppError::infrastructure_with_source("原生窗口性能报告目标检查", error))?
    {
        return Err(AppError::conflict("原生窗口性能报告目标已存在"));
    }

    let temporary_path = next_temporary_path(&output_path)
        .ok_or_else(|| AppError::infrastructure("原生窗口性能报告临时文件名无效"))?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .await
        .map_err(|error| {
            AppError::infrastructure_with_source("原生窗口性能报告临时文件创建", error)
        })?;

    if let Err(error) = file.write_all(&payload).await {
        drop(file);
        cleanup_temporary_file(&temporary_path).await;
        return Err(AppError::infrastructure_with_source(
            "原生窗口性能报告写入",
            error,
        ));
    }
    if let Err(error) = file.sync_all().await {
        drop(file);
        cleanup_temporary_file(&temporary_path).await;
        return Err(AppError::infrastructure_with_source(
            "原生窗口性能报告同步",
            error,
        ));
    }
    drop(file);

    if cancellation.is_cancelled() {
        cleanup_temporary_file(&temporary_path).await;
        return Err(AppError::cancelled("原生窗口性能报告写入"));
    }
    match tokio::fs::hard_link(&temporary_path, &output_path).await {
        Ok(()) => {
            cleanup_temporary_file(&temporary_path).await;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            cleanup_temporary_file(&temporary_path).await;
            Err(AppError::conflict("原生窗口性能报告目标已存在"))
        }
        Err(error) => {
            cleanup_temporary_file(&temporary_path).await;
            Err(AppError::infrastructure_with_source(
                "原生窗口性能报告原子提交",
                error,
            ))
        }
    }
}

/// Generate non-conflicting temp file names for same-directory commit, never overwriting leftover diagnostic material.
///
/// @author kongweiguang
fn next_temporary_path(output_path: &Path) -> Option<PathBuf> {
    let mut temporary_name = output_path.file_name()?.to_os_string();
    let sequence = TEMPORARY_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    temporary_name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
    Some(output_path.with_file_name(temporary_name))
}

/// Clean up uncommitted temporary reports; on cleanup failure keep a stable log event for diagnostics.
///
/// @author kongweiguang
async fn cleanup_temporary_file(path: &Path) {
    if let Err(error) = tokio::fs::remove_file(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!(
            event = "NATIVE_WINDOW_METRICS_TEMP_FILE_CLEANUP_FAILED",
            error_kind = ?error.kind(),
        );
    }
}

#[cfg(test)]
#[path = "../unit/acceptance_metrics.rs"]
mod tests;

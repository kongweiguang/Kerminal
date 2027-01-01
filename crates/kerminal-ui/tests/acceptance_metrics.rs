#![cfg(feature = "acceptance-metrics")]
//! Standalone acceptance tests for the GPUI frame-timing adapter.
//!
//! @author kongweiguang

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use gpui_kit::{ScrollDelta, TouchPhase, WindowId, point, profiler::WindowProfiler, px};
use kerminal_application::sessions::TerminalCommandContextVersion;
use kerminal_ui::acceptance_metrics::{
    FrameMetricsEnvironment, FrameMetricsError, HistogramUnit, InputMetricsError,
    MeasurementInterval, RendererKind, TerminalEchoAdmissionRejection,
    TerminalEchoExpectedSessionsConfigError, TerminalEchoPaintObservation, TerminalEchoPhase,
    TerminalEchoProbeRegistry, TerminalEchoTarget, TerminalWheelDiagnostics,
    parse_terminal_echo_expected_sessions, summarize_frame_metrics, summarize_input_metrics,
};

static NEXT_WINDOW_ID: AtomicU64 = AtomicU64::new(1);

/// Verify the optional session total accepts only the explicit 1/10/50 workload matrix; absence keeps the legacy sampling behavior.
///
/// @author kongweiguang
#[test]
fn terminal_echo_expected_total_accepts_only_supported_session_counts() {
    assert_eq!(parse_terminal_echo_expected_sessions(None), Ok(None));
    for (value, expected) in [("1", 1), ("10", 10), ("50", 50)] {
        assert_eq!(
            parse_terminal_echo_expected_sessions(Some(value)),
            Ok(Some(expected))
        );
    }
    for value in ["", "0", "5", "01", " 50", "100"] {
        assert_eq!(
            parse_terminal_echo_expected_sessions(Some(value)),
            Err(TerminalEchoExpectedSessionsConfigError::InvalidValue)
        );
    }
}

/// Verify Canvas wheel counting records raw phase/delta, clears at reset/take boundaries, and never infers scroll success.
///
/// @author kongweiguang
#[test]
fn terminal_wheel_diagnostics_count_canvas_callback_phases_and_raw_delta() {
    let registry = TerminalEchoProbeRegistry::default();
    registry.record_canvas_wheel_callback(
        TouchPhase::Started,
        &ScrollDelta::Pixels(point(px(0.0), px(9.0))),
    );
    registry.reset();

    registry
        .record_canvas_wheel_callback(TouchPhase::Started, &ScrollDelta::Lines(point(0.0, 0.0)));
    registry.record_canvas_wheel_callback(TouchPhase::Moved, &ScrollDelta::Lines(point(0.0, 0.75)));
    registry.record_canvas_wheel_callback(
        TouchPhase::Moved,
        &ScrollDelta::Pixels(point(px(0.0), px(0.0))),
    );
    registry.record_canvas_wheel_callback(
        TouchPhase::Ended,
        &ScrollDelta::Pixels(point(px(2.0), px(0.0))),
    );
    registry.record_canvas_wheel_callback(
        TouchPhase::Cancelled,
        &ScrollDelta::Lines(point(f32::NAN, 0.0)),
    );

    let measured = registry.take_measurement();
    assert_eq!(
        measured.terminal_wheel,
        TerminalWheelDiagnostics {
            callbacks: 5,
            started: 1,
            moved: 2,
            ended: 1,
            cancelled: 1,
            raw_nonzero_delta_events: 2,
        }
    );
    assert_eq!(
        registry.take_measurement().terminal_wheel,
        TerminalWheelDiagnostics::default()
    );
}

/// Create a standalone profiler so tests do not depend on a native window or compositor.
///
/// @author kongweiguang
fn new_profiler() -> WindowProfiler {
    let id = WindowId::from(NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed));
    WindowProfiler::new(id).expect("GPUI window profiler should initialize")
}

/// Record samples through the real GPUI profiler's paint entry point instead of simulating histogram internals.
///
/// @author kongweiguang
fn record_draws(profiler: &mut WindowProfiler, count: usize) {
    for _ in 0..count {
        profiler.begin_draw();
        profiler.end_draw(None, 0);
    }
}

/// Verify warm-up baseline diffing, empty-sample semantics, and the incompatible-baseline failure path.
///
/// @author kongweiguang
#[test]
fn reports_delta_and_rejects_an_incompatible_baseline() {
    let environment =
        FrameMetricsEnvironment::new("ci-linux-vulkan", "terminal-output", RendererKind::Gpu);
    let mut profiler = new_profiler();

    let empty = profiler.frame_duration_snapshot();
    let empty_report = summarize_frame_metrics(&empty, None, environment.clone())
        .expect("empty window snapshot should be reportable");
    assert_eq!(
        empty_report.interval,
        MeasurementInterval::WindowLifetimeCumulative
    );
    assert_eq!(empty_report.gpui_window_draw.sample_count, 0);
    assert_eq!(empty_report.gpui_window_draw.p95, None);
    assert_eq!(empty_report.gpui_dirty_to_present.p95, None);
    assert!(
        empty_report
            .gpui_window_draw
            .buckets
            .iter()
            .all(|bucket| bucket.sample_count == 0)
    );

    record_draws(&mut profiler, 2);
    let warmup_baseline = profiler.frame_duration_snapshot();
    record_draws(&mut profiler, 3);
    let measured = profiler.frame_duration_snapshot();

    let report = summarize_frame_metrics(&measured, Some(&warmup_baseline), environment)
        .expect("same-window baseline should be subtracted");
    assert_eq!(report.interval, MeasurementInterval::SinceBaseline);
    assert_eq!(report.gpui_window_draw.sample_count, 3);
    assert!(report.gpui_window_draw.p95.is_some());
    assert_eq!(report.gpui_window_draw.unit, HistogramUnit::Nanoseconds);
    assert_eq!(
        report
            .gpui_window_draw
            .buckets
            .iter()
            .map(|bucket| bucket.sample_count)
            .sum::<u64>(),
        report.gpui_window_draw.sample_count
    );
    assert_eq!(report.environment.environment_id, "ci-linux-vulkan");
    assert_eq!(report.environment.renderer, RendererKind::Gpu);

    let other_window = new_profiler().frame_duration_snapshot();
    assert_eq!(
        summarize_frame_metrics(&other_window, Some(&warmup_baseline), report.environment)
            .unwrap_err(),
        FrameMetricsError::WindowDraw
    );
}

/// Verify the raw report structure serializes uniformly to camelCase so different platforms and scripts read it stably.
///
/// @author kongweiguang
#[test]
fn report_fields_use_camel_case() {
    let profiler = new_profiler();
    let report = summarize_frame_metrics(
        &profiler.frame_duration_snapshot(),
        None,
        FrameMetricsEnvironment::new("test", "manual", RendererKind::Unknown),
    )
    .expect("empty profiler snapshots should remain serializable");
    let serialized = serde_json::to_value(report).expect("metrics should serialize");

    assert!(serialized.get("gpuiDirtyToPresent").is_some());
    assert!(
        serialized["gpuiDirtyToPresent"]
            .get("sampleCount")
            .is_some()
    );
    assert!(serialized["environment"].get("environmentId").is_some());
}

/// Verify window-level input distribution diffing keeps independent units and stays in the untested state on zero samples.
///
/// @author kongweiguang
#[test]
fn reports_generic_window_input_separately_from_terminal_echo() {
    let profiler = new_profiler();
    let mut baseline = profiler.input_latency_snapshot();
    baseline
        .latency_histogram
        .record(1_000_000)
        .expect("latency sample should fit the profiler histogram");
    baseline
        .events_per_frame_histogram
        .record(1)
        .expect("event sample should fit the profiler histogram");

    let mut current = baseline.clone();
    current
        .latency_histogram
        .record(2_000_000)
        .expect("latency sample should fit the profiler histogram");
    current
        .events_per_frame_histogram
        .record(3)
        .expect("event sample should fit the profiler histogram");
    current.mid_draw_events_dropped = 2;

    let metrics = summarize_input_metrics(&current, Some(&baseline))
        .expect("same-window profiler snapshots should subtract their histograms");
    assert_eq!(metrics.interval, MeasurementInterval::SinceBaseline);
    assert_eq!(metrics.gpui_input_to_frame.sample_count, 1);
    assert_eq!(metrics.gpui_input_to_frame.unit, HistogramUnit::Nanoseconds);
    assert_eq!(metrics.gpui_input_events_per_frame.sample_count, 1);
    assert_eq!(
        metrics.gpui_input_events_per_frame.unit,
        HistogramUnit::EventsPerFrame
    );
    assert_eq!(metrics.mid_draw_events_dropped, 2);

    let empty = profiler.input_latency_snapshot();
    let empty_metrics = summarize_input_metrics(&empty, Some(&empty))
        .expect("an empty post-baseline interval is valid but has no measured p95");
    assert_eq!(empty_metrics.gpui_input_to_frame.sample_count, 0);
    assert_eq!(empty_metrics.gpui_input_to_frame.p95, None);
    assert_eq!(empty_metrics.gpui_input_events_per_frame.sample_count, 0);
}

/// Verify input-snapshot fallback returns a diff error, avoiding generating seemingly successful window-level metrics.
///
/// @author kongweiguang
#[test]
fn rejects_input_baseline_that_exceeds_current_snapshot() {
    let profiler = new_profiler();
    let mut baseline = profiler.input_latency_snapshot();
    baseline
        .latency_histogram
        .record(100)
        .expect("latency sample should fit the profiler histogram");
    let current = profiler.input_latency_snapshot();

    assert_eq!(
        summarize_input_metrics(&current, Some(&baseline)).unwrap_err(),
        InputMetricsError::InputLatency
    );
}

/// Build a bodyless version ticket so the regression verifies only CAS generations without depending on shell or session services.
///
/// @author kongweiguang
fn echo_context(
    session_generation: u64,
    prompt_epoch: u64,
    input_generation: u64,
) -> TerminalCommandContextVersion {
    TerminalCommandContextVersion {
        session_generation,
        prompt_epoch,
        input_generation,
    }
}

/// Fix a target cell shared by registry-state tests, avoiding storing character content in probe objects.
///
/// @author kongweiguang
fn echo_target() -> TerminalEchoTarget {
    TerminalEchoTarget {
        viewport_row: 3,
        column: 9,
    }
}

/// Build geometry and activity-state evidence for a successful single-cell paint; failure and inactive variants are explicitly overridden at call sites.
///
/// @author kongweiguang
fn painted_character() -> TerminalEchoPaintObservation {
    TerminalEchoPaintObservation {
        target_cell_is_character: true,
        painted_run_covers_target: true,
        cursor_visible: true,
        cursor_row: 3,
        cursor_column: 10,
        at_bottom: true,
        window_active_at_paint: true,
    }
}

/// Verify a sample must correlate the same session/generation, exact cell, new revision, writer ACK and successful paint.
///
/// @author kongweiguang
#[test]
fn terminal_echo_requires_exact_writer_and_canvas_evidence() {
    let registry = TerminalEchoProbeRegistry::default();
    let probe = registry.issue_probe("session-a", 7, echo_target());
    let initial_context = echo_context(7, 2, 10);
    let writer_context = echo_context(7, 2, 11);
    let another_probe = registry.issue_probe("session-a", 7, echo_target());
    assert_ne!(probe.probe_id(), another_probe.probe_id());
    let submitted_at = Instant::now();
    assert!(registry.record_submission(&probe, "session-a", 7, initial_context, 40, submitted_at,));
    assert!(registry.record_enqueued(&probe));

    let paint_time = submitted_at + Duration::from_millis(11);
    let mut invalid = painted_character();
    invalid.target_cell_is_character = false;
    registry.record_canvas_character_paint("session-a", 7, 41, echo_target(), invalid, paint_time);
    registry.record_canvas_character_paint(
        "session-b",
        7,
        41,
        echo_target(),
        painted_character(),
        paint_time,
    );
    registry.record_canvas_character_paint(
        "session-a",
        8,
        41,
        echo_target(),
        painted_character(),
        paint_time,
    );
    registry.record_canvas_character_paint(
        "session-a",
        7,
        40,
        echo_target(),
        painted_character(),
        paint_time,
    );
    registry.record_canvas_character_paint(
        "session-a",
        7,
        41,
        TerminalEchoTarget {
            column: 8,
            ..echo_target()
        },
        painted_character(),
        paint_time,
    );
    assert!(!registry.sample_is_ready(&probe));
    assert!(!registry.record_writer_ack(&probe, echo_context(7, 2, 10), true, true, paint_time,));
    assert!(!registry.record_writer_ack(&probe, echo_context(7, 2, 12), true, true, paint_time,));

    // Even if Paint arrives first it can only store its revision/time; a sample is produced only after the exact ACK from the same writer arrives.
    let mut correct_paint = painted_character();
    correct_paint.painted_run_covers_target = false;
    registry.record_canvas_character_paint(
        "session-a",
        7,
        42,
        echo_target(),
        correct_paint,
        paint_time,
    );
    assert!(!registry.sample_is_ready(&probe));
    registry.record_canvas_character_paint(
        "session-a",
        7,
        42,
        echo_target(),
        TerminalEchoPaintObservation {
            window_active_at_paint: false,
            ..painted_character()
        },
        paint_time,
    );
    assert!(registry.record_writer_ack(
        &probe,
        writer_context,
        true,
        true,
        paint_time + Duration::from_millis(20),
    ));
    assert!(registry.sample_is_ready(&probe));

    let measurement = registry.take_measurement();
    assert_eq!(measurement.samples.len(), 1);
    assert_eq!(measurement.samples[0].session_id, "session-a");
    assert_eq!(measurement.samples[0].session_generation, 7);
    assert_eq!(measurement.samples[0].revision, 42);
    assert_eq!(measurement.samples[0].latency_ns, 11_000_000);
    assert!(!measurement.samples[0].window_active_at_paint);
}

/// Verify cleanup can only be queued after the character writer ACK and exact projection; samples and debug output never store input characters.
///
/// @author kongweiguang
#[test]
fn terminal_echo_cleanup_requires_exact_character_ack_and_empty_backspace_ack() {
    let registry = TerminalEchoProbeRegistry::default();
    let completed = registry.issue_probe("session-ok", 5, echo_target());
    assert!(!format!("{completed:?}").contains("x"));
    let initial = echo_context(5, 3, 8);
    let character_ack = echo_context(5, 3, 9);
    let submitted_at = Instant::now();
    assert!(registry.record_submission(&completed, "session-ok", 5, initial, 3, submitted_at));
    assert!(registry.record_enqueued(&completed));
    registry.record_canvas_character_paint(
        "session-ok",
        5,
        4,
        echo_target(),
        painted_character(),
        submitted_at + Duration::from_millis(1),
    );
    assert!(registry.record_writer_ack(&completed, character_ack, true, true, submitted_at));
    assert!(!registry.authorize_cleanup(&completed, character_ack, false, true));
    assert!(!registry.authorize_cleanup(&completed, character_ack, true, false));
    assert!(registry.authorize_cleanup(&completed, character_ack, true, true));
    assert!(registry.record_cleanup_enqueued(&completed));
    assert!(!registry.record_cleanup_ack(&completed, echo_context(5, 3, 11), true, true,));
    assert!(!registry.record_cleanup_ack(&completed, echo_context(5, 3, 10), false, true,));
    assert!(registry.record_cleanup_ack(&completed, echo_context(5, 3, 10), true, true,));
    let measured = registry.take_measurement();
    assert_eq!(measured.samples.len(), 1);
    assert!(measured.samples[0].window_active_at_paint);
    let serialized = serde_json::to_string(&measured.samples).expect("sample DTO should serialize");
    assert!(!serialized.contains("ordinary keyboard text"));
    assert!(registry.take_samples().is_empty());
}

/// Verify measurement distinguishes rejection, enqueue, writer ACK, Canvas paint and cleanup; timeout still closes the loop safely.
///
/// In the case of an explicit reset, the rejected requests will be recorded in the admission_rejections column. Those rejects that occurred before the reset will remain in the startup period count.
///
/// @author kongweiguang
#[test]
fn terminal_echo_diagnostics_distinguish_admission_enqueue_paint_and_timeout() {
    let registry = TerminalEchoProbeRegistry::default();
    registry.reset();
    registry.record_poll();
    registry
        .record_admission_rejection(TerminalEchoAdmissionRejection::UiInputProjectionInvalidated);
    let probe = registry.issue_probe("isolated-session", 9, echo_target());
    let initial_context = echo_context(9, 1, 4);
    let writer_context = echo_context(9, 1, 5);
    let submitted_at = Instant::now();
    assert!(registry.record_submission(
        &probe,
        "isolated-session",
        9,
        initial_context,
        22,
        submitted_at
    ));
    assert!(registry.record_enqueued(&probe));
    registry.record_canvas_character_paint(
        "isolated-session",
        9,
        23,
        echo_target(),
        painted_character(),
        submitted_at + Duration::from_millis(5),
    );
    assert!(registry.record_writer_ack(
        &probe,
        writer_context,
        true,
        true,
        submitted_at + Duration::from_millis(6)
    ));
    assert!(registry.authorize_cleanup(&probe, writer_context, true, true));
    assert!(registry.record_cleanup_enqueued(&probe));
    assert!(registry.record_cleanup_ack(&probe, echo_context(9, 1, 6), true, true));

    let pending = registry.issue_probe("isolated-session", 9, echo_target());
    assert!(registry.record_submission(
        &pending,
        "isolated-session",
        9,
        echo_context(9, 1, 6),
        23,
        submitted_at - Duration::from_secs(20),
    ));
    assert!(registry.record_enqueued(&pending));
    assert_eq!(registry.expire_probes(Instant::now()), 1);

    let measurement = registry.take_measurement();
    assert_eq!(measurement.samples.len(), 1);
    assert_eq!(measurement.diagnostics.polls, 1);
    assert_eq!(measurement.diagnostics.issued, 2);
    assert_eq!(measurement.diagnostics.enqueued, 2);
    assert_eq!(measurement.diagnostics.paint_matched, 1);
    assert_eq!(measurement.diagnostics.timed_out, 1);
    assert_eq!(measurement.diagnostics.writer_acknowledged, 1);
    assert_eq!(measurement.diagnostics.cleanup_acknowledged, 1);
    assert_eq!(measurement.diagnostics.cleanup_stopped, 1);
    assert_eq!(
        measurement
            .diagnostics
            .admission_rejections
            .get(&TerminalEchoAdmissionRejection::UiInputProjectionInvalidated),
        Some(&1)
    );
}

/// Verify probes explicitly rejected by the Root FIFO are counted separately and never misread as echo samples by later marker paints.
///
/// @author kongweiguang
#[test]
fn terminal_echo_queue_rejection_cannot_become_a_paint_match() {
    let registry = TerminalEchoProbeRegistry::default();
    let probe = registry.issue_probe("isolated-session", 2, echo_target());
    let submitted_at = Instant::now();
    assert!(registry.record_submission(
        &probe,
        "isolated-session",
        2,
        echo_context(2, 1, 1),
        4,
        submitted_at,
    ));
    assert!(registry.record_queue_rejected(&probe));
    assert!(registry.paint_target("isolated-session", 2).is_none());
    let measurement = registry.take_measurement();
    assert_eq!(measurement.diagnostics.issued, 1);
    assert_eq!(measurement.diagnostics.enqueued, 0);
    assert_eq!(measurement.diagnostics.queue_rejected, 1);
    assert_eq!(measurement.diagnostics.paint_matched, 0);
}

/// Verify fresh hooks arriving before warm-up and rejection counts remain diagnosable after the desktop measurement reset.
///
/// @author kongweiguang
#[test]
fn terminal_echo_warmup_reset_preserves_startup_hook_diagnostics() {
    let registry = TerminalEchoProbeRegistry::default();
    registry.record_hook_invocation();
    registry.record_admission_rejection(TerminalEchoAdmissionRejection::FreshPaneHidden);
    registry.reset();
    registry.record_poll();
    registry.record_admission_rejection(TerminalEchoAdmissionRejection::ContextReadFailed);

    let measurement = registry.take_measurement();
    assert_eq!(measurement.diagnostics.hook_invocations, 1);
    assert_eq!(measurement.diagnostics.polls, 1);
    assert_eq!(
        measurement
            .diagnostics
            .startup_admission_rejections
            .get(&TerminalEchoAdmissionRejection::FreshPaneHidden),
        Some(&1)
    );
    assert_eq!(
        serde_json::to_value(TerminalEchoAdmissionRejection::FreshPaneHidden)
            .expect("admission rejection should serialize"),
        serde_json::json!("fresh_pane_hidden")
    );
    assert_eq!(
        measurement
            .diagnostics
            .admission_rejections
            .get(&TerminalEchoAdmissionRejection::ContextReadFailed),
        Some(&1)
    );
}

/// Proves phase association rejects stale identity/generation and preserves Canvas timing before ACK.
///
/// @author kongweiguang
#[test]
fn phase_journal_uses_matching_generation_and_original_paint_time() {
    let registry = TerminalEchoProbeRegistry::default();
    let target = TerminalEchoTarget {
        viewport_row: 0,
        column: 1,
    };
    let probe = registry.issue_probe("session-a", 7, target);
    let initial_context = TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 3,
        input_generation: 10,
    };
    let submitted_at = Instant::now();
    assert!(
        registry.record_submission(&probe, "session-a", 7, initial_context, 100, submitted_at,)
    );
    assert!(registry.record_enqueued(&probe));

    registry.record_phase_for_probe("stale-probe-id", TerminalEchoPhase::FifoDequeued, None);
    registry.record_phase_for_session("session-a", 6, TerminalEchoPhase::WatchReceived, Some(101));
    registry.record_phase_for_session("session-a", 7, TerminalEchoPhase::WatchReceived, Some(101));

    let painted_at = submitted_at + Duration::from_millis(12);
    registry.record_canvas_character_paint(
        "session-a",
        7,
        101,
        target,
        TerminalEchoPaintObservation {
            target_cell_is_character: true,
            painted_run_covers_target: true,
            cursor_visible: true,
            cursor_row: 0,
            cursor_column: 2,
            at_bottom: true,
            window_active_at_paint: true,
        },
        painted_at,
    );
    registry.record_phase_for_session(
        "session-a",
        7,
        TerminalEchoPhase::SnapshotReturned,
        Some(101),
    );

    let acknowledged_context = TerminalCommandContextVersion {
        input_generation: 11,
        ..initial_context
    };
    assert!(registry.record_writer_ack(
        &probe,
        acknowledged_context,
        true,
        true,
        submitted_at + Duration::from_millis(20),
    ));
    let measurement = registry.take_measurement();
    assert_eq!(measurement.samples.len(), 1);
    let sample = &measurement.samples[0];
    assert_eq!(sample.revision, 101);
    assert_eq!(sample.latency_ns, 12_000_000);
    assert!(sample.phase_events.iter().any(|event| {
        event.phase == TerminalEchoPhase::WatchReceived && event.revision == Some(101)
    }));
    assert!(sample.phase_events.iter().any(|event| {
        event.phase == TerminalEchoPhase::CanvasPainted && event.revision == Some(101)
    }));
    assert!(
        !sample
            .phase_events
            .iter()
            .any(|event| { event.phase == TerminalEchoPhase::SnapshotReturned })
    );
}

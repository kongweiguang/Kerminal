#![cfg(feature = "acceptance-metrics")]
//! GPUI window frames and adapters for handling isolated character input.
//!
//! The original histogram only covers the period from when the GPUI becomes ineffective until the
//! platform initiates rendering operations, as well as the intervals between window drawing and
//! animation rendering. It does not measure any delays related to the operating system synthesizer,
//! scan output, or photon-level delays.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use gpui_kit::{
    FrameDurationSnapshot, InputLatencySnapshot, ScrollDelta, TouchPhase, Window,
    profiler::{FRAME_DURATION_BUCKETS_MS, histogram_bucket_counts},
};
use serde::Serialize;

const MAX_PENDING_TERMINAL_ECHO_PROBES: usize = 256;
const MAX_TERMINAL_ECHO_SAMPLES: usize = 10_000;
const MAX_TERMINAL_ECHO_PHASE_EVENTS_PER_PROBE: usize = 64;
const TERMINAL_ECHO_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
pub const TERMINAL_ECHO_TEST_CHARACTER: &str = "x";

/// The Root Writer ACK shares this time limit with the Canvas paint process. This ensures that one stage does not need to discard the cleanup operations required by another stage prematurely.
///
/// @author kongweiguang
pub const fn terminal_echo_probe_timeout() -> std::time::Duration {
    TERMINAL_ECHO_PROBE_TIMEOUT
}
pub const TERMINAL_ECHO_EXPECTED_SESSIONS_ENV: &str =
    "KERMINAL_ACCEPTANCE_METRICS_TERMINAL_ECHO_EXPECTED_SESSIONS";

/// The stable error category returned when the expectedTotal configuration value is invalid. No original environment variable text is provided.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalEchoExpectedSessionsConfigError {
    InvalidValue,
}

/// Only three workload session sizes are accepted; by default, the sampling behavior of the original number of gateways is retained.
///
/// @author kongweiguang
pub fn parse_terminal_echo_expected_sessions(
    value: Option<&str>,
) -> Result<Option<usize>, TerminalEchoExpectedSessionsConfigError> {
    match value {
        None => Ok(None),
        Some("1") => Ok(Some(1)),
        Some("10") => Ok(Some(10)),
        Some("50") => Ok(Some(50)),
        Some(_) => Err(TerminalEchoExpectedSessionsConfigError::InvalidValue),
    }
}

/// The probe for accepting a single ASCII character only carries the target cell, without caching any commands or terminal text.
#[derive(Clone)]
pub struct TerminalEchoProbe {
    probe_id: String,
    session_id: String,
    session_generation: u64,
    target: TerminalEchoTarget,
}

/// The Canvas and writer ACK must be associated with the same grid cell. The row and column coordinates refer to the coordinates of the terminal cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalEchoTarget {
    pub viewport_row: u16,
    pub column: u16,
}

/// Canvas only provides boolean indications of whether a single cell has been successfully matched and painted to the registry. It does not send any row text values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalEchoPaintObservation {
    pub target_cell_is_character: bool,
    pub painted_run_covers_target: bool,
    pub cursor_visible: bool,
    pub cursor_row: u16,
    pub cursor_column: u16,
    pub at_bottom: bool,
    /// Recorded together with the geometric facts of the same paint, not participating in probe admission or delay boundaries.
    pub window_active_at_paint: bool,
}

impl TerminalEchoProbe {
    /// The probe that does not contain the random identifier of the input text is used to record the submission status for acceptance purposes.
    ///
    /// @author kongweiguang
    pub fn probe_id(&self) -> &str {
        &self.probe_id
    }

    /// Returns the input generation bound to the random probe, allowing Root to verify the connection lifecycle again before sending it.
    ///
    /// @author kongweiguang
    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }

    /// Fixed-target cells are used for both Root requests and Canvas painting operations, allowing reuse of the same coordinate system between these processes.
    ///
    /// @author kongweiguang
    pub const fn target(&self) -> TerminalEchoTarget {
        self.target
    }
}

impl fmt::Debug for TerminalEchoProbe {
    /// The debugging logs only display information related to the probe and session, and never output any combined characters or terminal text.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TerminalEchoProbe")
            .field("probe_id", &self.probe_id)
            .field("session_id", &self.session_id)
            .field("session_generation", &self.session_generation)
            .field("target", &self.target)
            .finish()
    }
}

/// Finite echo path phase; only covers the areas visible on the UI interface. It cannot be considered as an internal PTY phase.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalEchoPhase {
    FifoDequeued,
    FifoEnqueueAccepted,
    SessionWriteStarted,
    SessionWriteReturned,
    WatchReceived,
    SnapshotRequested,
    SnapshotReturned,
    SnapshotAccepted,
    SnapshotRejected,
    CanvasPainted,
}

/// A bounded timestamp from the UI-visible probe path; `revision` is present only where sourced.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalEchoPhaseEvent {
    pub phase: TerminalEchoPhase,
    pub revision: Option<u64>,
    pub offset_ns: u64,
}

/// Single-character FIFO→Canvas actual results; retains session, snapshot revisions, and window state during painting, but does not save text or character rendering.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalEchoSample {
    pub probe_id: String,
    pub session_id: String,
    pub session_generation: u64,
    pub revision: u64,
    /// The time taken for the Root FIFO to submit actual text rendering to the GPUI Canvas does not reflect the real-time performance of the OS’s screen rendering capabilities.
    pub latency_ns: u64,
    /// It only records the window state during the actual painting process, and does not indicate that the focus remains fixed throughout the entire measurement period.
    pub window_active_at_paint: bool,
    /// Feature-only phase stamps; absent infrastructure stages are intentionally not inferred.
    pub phase_events: Vec<TerminalEchoPhaseEvent>,
    pub phase_events_dropped: u32,
}

/// A fixed category for rejecting requests. The value does not include any session text, commands, or other input details.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalEchoAdmissionRejection {
    ConfigurationRejected,
    BindingNotCurrent,
    FreshPaneHidden,
    DuplicateProbeLoop,
    MeasurementStartUnavailable,
    SessionCountReadFailed,
    SessionCountMismatch,
    ContextReadFailed,
    SessionMismatch,
    OwnerMismatch,
    GenerationMismatch,
    PromptNotReady,
    PromptLineNotEmpty,
    AlternateScreen,
    NonUiOwner,
    SessionNotRunning,
    ShellIntegrationDisabled,
    ShellIntegrationNotObserved,
    UnsupportedShellDialect,
    ExternalInputObserved,
    InputWritePending,
    UiInputProjectionInvalidated,
    ManagedCommandActive,
    ContextUnavailable,
    SnapshotUnavailable,
    LocalTargetUnavailable,
    ProbePreparationFailed,
    ProbeSubmissionRejected,
    EmptyProjectionUnavailable,
    SnapshotTargetUnavailable,
    InputQueueBusy,
    QueueRejected,
}

/// Cleanup can only be performed based on the current writer’s ACK information. When the status is unknown, the system will automatically shut down without attempting any guesses or retries.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalEchoCleanupStopReason {
    BindingChanged,
    ContextChanged,
    ProjectionChanged,
    QueueNotIdle,
    CharacterAckUnavailable,
    CleanupQueueRejected,
    CleanupAckUnavailable,
    MeasurementEndedBeforeCleanupAck,
}

/// The limited number of probes available for serialization in reports is recorded. The reasons for refusal are stored as a fixed enumeration and count.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalEchoProbeDiagnostics {
    pub hook_invocations: u64,
    pub polls: u64,
    pub issued: u64,
    pub enqueued: u64,
    pub queue_rejected: u64,
    pub writer_acknowledged: u64,
    pub paint_matched: u64,
    pub timed_out: u64,
    pub cleanup_enqueued: u64,
    pub cleanup_acknowledged: u64,
    pub cleanup_stopped: u64,
    pub cleanup_stop_reasons: BTreeMap<TerminalEchoCleanupStopReason, u64>,
    pub admission_rejections: BTreeMap<TerminalEchoAdmissionRejection, u64>,
    pub startup_admission_rejections: BTreeMap<TerminalEchoAdmissionRejection, u64>,
}

/// The count of Canvas wheel callback entries; only the number of stage-related and non-zero original delta events is retained, excluding coordinates or session information.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalWheelDiagnostics {
    pub callbacks: u64,
    pub started: u64,
    pub moved: u64,
    pub ended: u64,
    pub cancelled: u64,
    pub raw_nonzero_delta_events: u64,
}

/// When ending a measurement, both the samples and status counts should be removed to prevent any pending probes from being lost silently.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalEchoProbeMeasurement {
    pub samples: Vec<TerminalEchoSample>,
    pub diagnostics: TerminalEchoProbeDiagnostics,
    pub terminal_wheel: TerminalWheelDiagnostics,
}

struct PendingTerminalEchoProbe {
    probe_id: String,
    session_id: String,
    session_generation: u64,
    target: TerminalEchoTarget,
    submitted_after_revision: u64,
    submitted_at: Instant,
    enqueued: bool,
    initial_context: kerminal_application::sessions::TerminalCommandContextVersion,
    writer_ack_at: Option<Instant>,
    writer_context: Option<kerminal_application::sessions::TerminalCommandContextVersion>,
    paint: Option<(u64, Instant, bool)>,
    sample_recorded: bool,
    timed_out: bool,
    cleanup_authorized: bool,
    cleanup_enqueued: bool,
    phase_events: Vec<TerminalEchoPhaseEvent>,
    phase_events_dropped: u32,
}

#[derive(Default)]
struct TerminalEchoProbeState {
    pending: VecDeque<PendingTerminalEchoProbe>,
    completed: VecDeque<TerminalEchoSample>,
    measurement_started_at: Option<Instant>,
    diagnostics: TerminalEchoProbeDiagnostics,
    terminal_wheel: TerminalWheelDiagnostics,
}

/// A short-term, limited-use character probe associator that exists only during the `acceptance-metrics` build.
///
/// The sample must satisfy two conditions simultaneously: the writer ACK must be in a strictly increasing order, and the Canvas text-paint submission for the corresponding cell must be successful. Regular input texts never reach this state.
#[derive(Clone, Default)]
pub struct TerminalEchoProbeRegistry {
    state: Arc<Mutex<TerminalEchoProbeState>>,
}

impl TerminalEchoProbeRegistry {
    /// Count the number of original wheel callback stages received by Canvas, along with those with a non-zero delta. This count is calculated before processing/matchmaking/routing decisions are made.
    ///
    /// Non-limited components do not count as valid non-zero deltas. No row counts are performed here, nor is any inference made regarding whether the Root has processed the scrolling operations.
    ///
    /// @author kongweiguang
    pub fn record_canvas_wheel_callback(&self, phase: TouchPhase, delta: &ScrollDelta) {
        let has_nonzero_delta = match delta {
            ScrollDelta::Lines(lines) => [lines.x, lines.y]
                .into_iter()
                .any(|value| value.is_finite() && value != 0.0),
            ScrollDelta::Pixels(pixels) => [pixels.x.as_f32(), pixels.y.as_f32()]
                .into_iter()
                .any(|value| value.is_finite() && value != 0.0),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let diagnostics = &mut state.terminal_wheel;
        diagnostics.callbacks = diagnostics.callbacks.saturating_add(1);
        match phase {
            TouchPhase::Started => diagnostics.started = diagnostics.started.saturating_add(1),
            TouchPhase::Moved => diagnostics.moved = diagnostics.moved.saturating_add(1),
            TouchPhase::Ended => diagnostics.ended = diagnostics.ended.saturating_add(1),
            TouchPhase::Cancelled => {
                diagnostics.cancelled = diagnostics.cancelled.saturating_add(1)
            }
        }
        if has_nonzero_delta {
            diagnostics.raw_nonzero_delta_events =
                diagnostics.raw_nonzero_delta_events.saturating_add(1);
        }
    }

    /// Issuing a unique ticket for isolating the session; the ticket only stores the target coordinates, without storing any combined characters or user inputs.
    ///
    /// @author kongweiguang
    pub fn issue_probe(
        &self,
        session_id: impl Into<String>,
        session_generation: u64,
        target: TerminalEchoTarget,
    ) -> TerminalEchoProbe {
        let probe_id = uuid::Uuid::new_v4().to_string();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.diagnostics.issued = state.diagnostics.issued.saturating_add(1);
        TerminalEchoProbe {
            probe_id,
            session_id: session_id.into(),
            session_generation,
            target,
        }
    }

    /// It only accepts real submissions made on the sessions to which the probe is bound, and fixes the input revision as the lower limit for late frames.
    ///
    /// @author kongweiguang
    pub fn record_submission(
        &self,
        probe: &TerminalEchoProbe,
        session_id: &str,
        session_generation: u64,
        initial_context: kerminal_application::sessions::TerminalCommandContextVersion,
        after_revision: u64,
        submitted_at: Instant,
    ) -> bool {
        if probe.session_id != session_id
            || probe.session_generation != session_generation
            || initial_context.session_generation != session_generation
        {
            return false;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.pending.len() >= MAX_PENDING_TERMINAL_ECHO_PROBES
            || state
                .pending
                .iter()
                .any(|pending| pending.probe_id == probe.probe_id)
        {
            return false;
        }
        state.pending.push_back(PendingTerminalEchoProbe {
            probe_id: probe.probe_id.clone(),
            session_id: probe.session_id.clone(),
            session_generation: probe.session_generation,
            target: probe.target,
            submitted_after_revision: after_revision,
            submitted_at,
            enqueued: false,
            initial_context,
            writer_ack_at: None,
            writer_context: None,
            paint: None,
            sample_recorded: false,
            timed_out: false,
            cleanup_authorized: false,
            cleanup_enqueued: false,
            phase_events: Vec::new(),
            phase_events_dropped: 0,
        });
        true
    }

    /// The execution context is polled once at a time. When the window collector is closed, only the summaries from within the process are retained in the registry.
    ///
    /// @author kongweiguang
    pub fn record_poll(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.diagnostics.polls = state.diagnostics.polls.saturating_add(1);
    }

    /// Only the Root FIFO, SessionService, subscription, snapshot, and Canvas callback boundaries of existing probes are recorded. The internal stages of the PTY process are not inferred.
    ///
    /// @author kongweiguang
    pub fn record_phase_for_probe(
        &self,
        probe_id: &str,
        phase: TerminalEchoPhase,
        revision: Option<u64>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = state.pending.iter_mut().find(|pending| {
            pending.probe_id == probe_id
                && !pending.timed_out
                && pending.paint.is_none()
                && !pending.cleanup_enqueued
        }) {
            push_terminal_echo_phase(pending, phase, revision, Instant::now());
        }
    }

    /// Associate the callback functions for sessions without a DTO, such as session subscriptions/snapshots, with the activity probes that belong to the same session generation.
    ///
    /// Events related to “watch” and “snapshot” are stored in bounded revision logs. During analysis, it’s necessary to compare these events with the final paint revision of the Canvas interface.
    ///
    /// @author kongweiguang
    pub fn record_phase_for_session(
        &self,
        session_id: &str,
        session_generation: u64,
        phase: TerminalEchoPhase,
        revision: Option<u64>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = state.pending.iter_mut().find(|pending| {
            pending.session_id == session_id
                && pending.session_generation == session_generation
                && pending.enqueued
                && !pending.timed_out
                && pending.paint.is_none()
                && !pending.cleanup_enqueued
        }) {
            push_terminal_echo_phase(pending, phase, revision, Instant::now());
        }
    }

    /// Retain evidence that the “fresh hook” actually reached the Root node, even if it occurred before the desktop warmup reset process.
    ///
    /// @author kongweiguang
    pub fn record_hook_invocation(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.diagnostics.hook_invocations = state.diagnostics.hook_invocations.saturating_add(1);
    }

    /// Record the context or lifecycle of the gate using a fixed rejection code, without including any abnormal text in the native report.
    ///
    /// @author kongweiguang
    pub fn record_admission_rejection(&self, rejection: TerminalEchoAdmissionRejection) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rejections = if state.measurement_started_at.is_some() {
            &mut state.diagnostics.admission_rejections
        } else {
            &mut state.diagnostics.startup_admission_rejections
        };
        let count = rejections.entry(rejection).or_default();
        *count = count.saturating_add(1);
    }

    /// It is only marked as “enqueued” after being explicitly accepted by the Root FIFO. Even if the drawing happens quickly, it’s still impossible to forge this stage.
    ///
    /// @author kongweiguang
    pub fn record_enqueued(&self, probe: &TerminalEchoProbe) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pending) = state
            .pending
            .iter_mut()
            .find(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        if pending.enqueued {
            return false;
        }
        pending.enqueued = true;
        push_terminal_echo_phase(
            pending,
            TerminalEchoPhase::FifoEnqueueAccepted,
            None,
            Instant::now(),
        );
        state.diagnostics.enqueued = state.diagnostics.enqueued.saturating_add(1);
        true
    }

    /// The timeout of FIFO rejection is counted separately from the timeout of rendering; no cleanable tickets are generated when there is no write ACK.
    ///
    /// @author kongweiguang
    pub fn record_queue_rejected(&self, probe: &TerminalEchoProbe) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        state.pending.remove(index);
        state.diagnostics.queue_rejected = state.diagnostics.queue_rejected.saturating_add(1);
        let count = state
            .diagnostics
            .admission_rejections
            .entry(TerminalEchoAdmissionRejection::QueueRejected)
            .or_default();
        *count = count.saturating_add(1);
        true
    }

    /// The timeout only closes the Canvas timer, and does not automatically delete items in the pending cleanup state. The Root still needs to decide on a safe cleanup method based on the exact writer ACK.
    ///
    /// @author kongweiguang
    pub fn expire_probes(&self, now: Instant) -> u64 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut expired = 0_u64;
        for pending in &mut state.pending {
            if pending.enqueued
                && !pending.timed_out
                && now.saturating_duration_since(pending.submitted_at)
                    >= TERMINAL_ECHO_PROBE_TIMEOUT
            {
                pending.timed_out = true;
                expired = expired.saturating_add(1);
            }
        }
        state.diagnostics.timed_out = state.diagnostics.timed_out.saturating_add(expired);
        expired
    }

    /// Returns the only cell in the current session/generation that needs to be verified. Canvas only checks this coordinate, without copying any text content.
    ///
    /// @author kongweiguang
    pub fn paint_target(
        &self,
        session_id: &str,
        session_generation: u64,
    ) -> Option<TerminalEchoTarget> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .iter()
            .find(|pending| {
                pending.enqueued
                    && !pending.cleanup_enqueued
                    && pending.session_id == session_id
                    && pending.session_generation == session_generation
            })
            .map(|pending| pending.target)
    }

    /// Only when all of the following conditions are met can it be determined that the character input is complete: the UI interface is normal, the expected version matches the actual version, the projection is accurate, and the FIFO is not empty.
    ///
    /// @author kongweiguang
    pub fn record_writer_ack(
        &self,
        probe: &TerminalEchoProbe,
        actual_context: kerminal_application::sessions::TerminalCommandContextVersion,
        projection_matches: bool,
        queue_idle: bool,
        acknowledged_at: Instant,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !projection_matches || !queue_idle {
            return false;
        }
        let Some(pending) = state
            .pending
            .iter_mut()
            .find(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        let accepted_input_delta = actual_context
            .input_generation
            .checked_sub(pending.initial_context.input_generation);
        if !pending.enqueued
            || pending.session_id != probe.session_id
            || pending.session_generation != probe.session_generation
            || pending.writer_context.is_some()
            || accepted_input_delta != Some(1)
            || actual_context.session_generation != pending.initial_context.session_generation
            || actual_context.prompt_epoch != pending.initial_context.prompt_epoch
        {
            return false;
        }
        let probe_id = pending.probe_id.clone();
        pending.writer_ack_at = Some(acknowledged_at);
        pending.writer_context = Some(actual_context);
        state.diagnostics.writer_acknowledged =
            state.diagnostics.writer_acknowledged.saturating_add(1);
        record_completed_sample(&mut state, &probe_id);
        true
    }

    /// Before any asynchronous writes occur, paint operations involving different sessions, old
    /// revisions, incorrect cells, incorrect cursors, or those that move away from the bottom are
    /// rejected. The active status is only recorded for successfully matched paint operations; it
    /// does not affect the admission level, delay boundaries, or the process of clearing
    /// admissions.
    ///
    /// @author kongweiguang
    pub fn record_canvas_character_paint(
        &self,
        session_id: &str,
        session_generation: u64,
        revision: u64,
        target: TerminalEchoTarget,
        observation: TerminalEchoPaintObservation,
        painted_at: Instant,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pending) = state.pending.iter_mut().find(|pending| {
            pending.enqueued
                && !pending.cleanup_enqueued
                && pending.session_id == session_id
                && pending.session_generation == session_generation
                && pending.target == target
                && revision > pending.submitted_after_revision
                && painted_at >= pending.submitted_at
                && !pending.timed_out
        }) else {
            return;
        };
        if !observation.target_cell_is_character
            || !observation.painted_run_covers_target
            || !observation.cursor_visible
            || observation.cursor_row != target.viewport_row
            || observation.cursor_column != target.column.saturating_add(1)
            || !observation.at_bottom
        {
            return;
        }
        let probe_id = pending.probe_id.clone();
        if pending.paint.is_none() {
            pending.paint = Some((revision, painted_at, observation.window_active_at_paint));
            push_terminal_echo_phase(
                pending,
                TerminalEchoPhase::CanvasPainted,
                Some(revision),
                painted_at,
            );
        }
        record_completed_sample(&mut state, &probe_id);
    }

    /// After rechecking the same writer ACK context, single-character projection, and idle FIFO, the Root can obtain the admission for cleanup.
    ///
    /// @author kongweiguang
    pub fn authorize_cleanup(
        &self,
        probe: &TerminalEchoProbe,
        current_context: kerminal_application::sessions::TerminalCommandContextVersion,
        projection_is_exact_character: bool,
        queue_idle: bool,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pending) = state
            .pending
            .iter_mut()
            .find(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        if pending.writer_context != Some(current_context)
            || pending.cleanup_enqueued
            || !projection_is_exact_character
            || !queue_idle
        {
            return false;
        }
        pending.cleanup_authorized = true;
        true
    }

    /// Only those authorized cleanup tasks that are accepted by the Root FIFO will be counted towards the total number of tasks completed.
    ///
    /// @author kongweiguang
    pub fn record_cleanup_enqueued(&self, probe: &TerminalEchoProbe) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pending) = state
            .pending
            .iter_mut()
            .find(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        if !pending.cleanup_authorized || pending.cleanup_enqueued {
            return false;
        }
        pending.cleanup_enqueued = true;
        state.diagnostics.cleanup_enqueued = state.diagnostics.cleanup_enqueued.saturating_add(1);
        true
    }

    /// The backspace operation will only complete the end-to-end process when the next generation of inputs, empty lines, and FIFO availability all receive acknowledgments.
    ///
    /// @author kongweiguang
    pub fn record_cleanup_ack(
        &self,
        probe: &TerminalEchoProbe,
        actual_context: kerminal_application::sessions::TerminalCommandContextVersion,
        projection_is_empty: bool,
        queue_idle: bool,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        let pending = &state.pending[index];
        let input_delta = pending.writer_context.and_then(|context| {
            actual_context
                .input_generation
                .checked_sub(context.input_generation)
        });
        let valid = pending.cleanup_enqueued
            && input_delta == Some(1)
            && pending.writer_context.is_some_and(|context| {
                context.session_generation == actual_context.session_generation
                    && context.prompt_epoch == actual_context.prompt_epoch
            })
            && projection_is_empty
            && queue_idle;
        if !valid {
            return false;
        }
        state.pending.remove(index);
        state.diagnostics.cleanup_acknowledged =
            state.diagnostics.cleanup_acknowledged.saturating_add(1);
        true
    }

    /// Any unknown write results, changes in bindings, or discrepancies in projections will cause the probe to terminate. No repeated transmissions or attempts to guess deleted characters are allowed.
    ///
    /// @author kongweiguang
    pub fn record_cleanup_stop(
        &self,
        probe: &TerminalEchoProbe,
        reason: TerminalEchoCleanupStopReason,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| pending.probe_id == probe.probe_id)
        else {
            return false;
        };
        state.pending.remove(index);
        state.diagnostics.cleanup_stopped = state.diagnostics.cleanup_stopped.saturating_add(1);
        let count = state
            .diagnostics
            .cleanup_stop_reasons
            .entry(reason)
            .or_default();
        *count = count.saturating_add(1);
        true
    }

    /// Check whether a single probe simultaneously possesses both a valid writer ACK and a functioning Canvas paint function; continue waiting for the cleanup of the ACK after completion.
    ///
    /// @author kongweiguang
    pub fn sample_is_ready(&self, probe: &TerminalEchoProbe) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .iter()
            .any(|pending| pending.probe_id == probe.probe_id && pending.sample_recorded)
    }

    /// Reads and clears the limited samples from the current measurement range, preventing cross-validation of results across different iterations.
    ///
    /// @author kongweiguang
    pub fn take_samples(&self) -> Vec<TerminalEchoSample> {
        self.take_measurement().samples
    }

    /// When the measurement window ends, any unfinished tasks related to painting/cleanup are explicitly recorded. Additionally, the counts associated with Echo and Canvas Wheel are also cleared.
    ///
    /// @author kongweiguang
    pub fn take_measurement(&self) -> TerminalEchoProbeMeasurement {
        self.expire_probes(Instant::now());
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unresolved = u64::try_from(
            state
                .pending
                .iter()
                .filter(|pending| pending.enqueued && !pending.timed_out)
                .count(),
        )
        .unwrap_or(u64::MAX);
        let cleanup_unresolved = u64::try_from(state.pending.len()).unwrap_or(u64::MAX);
        if cleanup_unresolved > 0 {
            let count = state
                .diagnostics
                .cleanup_stop_reasons
                .entry(TerminalEchoCleanupStopReason::MeasurementEndedBeforeCleanupAck)
                .or_default();
            *count = count.saturating_add(cleanup_unresolved);
            state.diagnostics.cleanup_stopped = state
                .diagnostics
                .cleanup_stopped
                .saturating_add(cleanup_unresolved);
        }
        state.pending.clear();
        state.diagnostics.timed_out = state.diagnostics.timed_out.saturating_add(unresolved);
        TerminalEchoProbeMeasurement {
            samples: state.completed.drain(..).collect(),
            diagnostics: std::mem::take(&mut state.diagnostics),
            terminal_wheel: std::mem::take(&mut state.terminal_wheel),
        }
    }

    /// Clear any remaining residues from the previous cycle after the window baseline is established. Reset the wheel counter, and mark the common starting point of the measurement range.
    ///
    /// @author kongweiguang
    pub fn reset(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending.clear();
        state.completed.clear();
        let hook_invocations = state.diagnostics.hook_invocations;
        let startup_admission_rejections =
            std::mem::take(&mut state.diagnostics.startup_admission_rejections);
        state.diagnostics = TerminalEchoProbeDiagnostics {
            hook_invocations,
            startup_admission_rejections,
            ..TerminalEchoProbeDiagnostics::default()
        };
        state.terminal_wheel = TerminalWheelDiagnostics::default();
        state.measurement_started_at = Some(Instant::now());
    }

    /// Return to the desktop warmup baseline cleaning moment, ensuring that the Root probe is aligned with the same measurement window.
    ///
    /// @author kongweiguang
    pub fn measurement_started_at(&self) -> Option<Instant> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .measurement_started_at
    }
}

/// A sample is produced only when the same probe has received both a writer ACK and successfully mapped the target cell. The sample remains in the pending state until the end-to-end process is completed.
///
/// @author kongweiguang
fn record_completed_sample(state: &mut TerminalEchoProbeState, probe_id: &str) {
    let sample = {
        let Some(pending) = state
            .pending
            .iter_mut()
            .find(|pending| pending.probe_id == probe_id)
        else {
            return;
        };
        let (Some(_writer_ack_at), Some((revision, painted_at, window_active_at_paint))) =
            (pending.writer_ack_at, pending.paint)
        else {
            return;
        };
        if pending.sample_recorded || pending.timed_out || painted_at < pending.submitted_at {
            return;
        }
        pending.sample_recorded = true;
        TerminalEchoSample {
            probe_id: pending.probe_id.clone(),
            session_id: pending.session_id.clone(),
            session_generation: pending.session_generation,
            revision,
            latency_ns: u64::try_from(painted_at.duration_since(pending.submitted_at).as_nanos())
                .unwrap_or(u64::MAX),
            window_active_at_paint,
            phase_events: {
                let mut events = pending.phase_events.clone();
                events.sort_by_key(|event| event.offset_ns);
                events
            },
            phase_events_dropped: pending.phase_events_dropped,
        }
    };
    if state.completed.len() == MAX_TERMINAL_ECHO_SAMPLES {
        state.completed.pop_front();
    }
    state.completed.push_back(sample);
    state.diagnostics.paint_matched = state.diagnostics.paint_matched.saturating_add(1);
}

/// Add bounded diagnostic points based on the submitted benchmarks. Explicitly count any instances where budgets are exceeded, to prevent the diagnostic memory from growing indefinitely due to frequent refreshes.
///
/// @author kongweiguang
fn push_terminal_echo_phase(
    pending: &mut PendingTerminalEchoProbe,
    phase: TerminalEchoPhase,
    revision: Option<u64>,
    at: Instant,
) {
    if pending.phase_events.len() >= MAX_TERMINAL_ECHO_PHASE_EVENTS_PER_PROBE {
        if phase == TerminalEchoPhase::CanvasPainted {
            let replaceable = pending.phase_events.iter().position(|event| {
                matches!(
                    event.phase,
                    TerminalEchoPhase::WatchReceived
                        | TerminalEchoPhase::SnapshotRequested
                        | TerminalEchoPhase::SnapshotReturned
                        | TerminalEchoPhase::SnapshotAccepted
                        | TerminalEchoPhase::SnapshotRejected
                )
            });
            if let Some(index) = replaceable {
                pending.phase_events.remove(index);
                pending.phase_events_dropped = pending.phase_events_dropped.saturating_add(1);
            } else {
                pending.phase_events_dropped = pending.phase_events_dropped.saturating_add(1);
                return;
            }
        } else {
            pending.phase_events_dropped = pending.phase_events_dropped.saturating_add(1);
            return;
        }
    }
    let offset_ns = u64::try_from(
        at.saturating_duration_since(pending.submitted_at)
            .as_nanos(),
    )
    .unwrap_or(u64::MAX);
    pending.phase_events.push(TerminalEchoPhaseEvent {
        phase,
        revision,
        offset_ns,
    });
}

/// The Root, Canvas, and desktop reports share the same feature-only registry. This does not affect the default paths used in production environments.
///
/// @author kongweiguang
pub fn terminal_echo_probe_registry() -> &'static TerminalEchoProbeRegistry {
    static REGISTRY: OnceLock<TerminalEchoProbeRegistry> = OnceLock::new();
    REGISTRY.get_or_init(TerminalEchoProbeRegistry::default)
}

/// The time range for using the metrics; the baseline snapshot allows for the exclusion of preheated frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementInterval {
    /// It represents all the samples generated by the cumulative window profiler after its creation.
    WindowLifetimeCumulative,
    /// Only those samples that are added after the baseline is updated are counted.
    SinceBaseline,
}

/// The actual render backend category is clearly marked, driven by acceptance criteria.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RendererKind {
    Gpu,
    Cpu,
    Unknown,
}

/// A machine-independent privacy environment identifier, which facilitates association with the original acceptance report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameMetricsEnvironment {
    /// It represents the name of the stable environment provided by the person responsible for acceptance testing. The host name is not automatically retrieved from the system.
    pub environment_id: String,
    /// Load name, for example, terminal_output_10_sessions.
    pub workload: String,
    /// Rust is used for compiling the target operating system.
    pub os: String,
    /// Rust compiles the target architecture.
    pub architecture: String,
    /// The executor should fill in the values based on actual GPU/CPU backend information; the collector does not make any assumptions.
    pub renderer: RendererKind,
}

impl FrameMetricsEnvironment {
    /// It fixes the compilation target information and requires the caller to explicitly provide the environment, load, and renderer identifiers.
    pub fn new(
        environment_id: impl Into<String>,
        workload: impl Into<String>,
        renderer: RendererKind,
    ) -> Self {
        Self {
            environment_id: environment_id.into(),
            workload: workload.into(),
            os: std::env::consts::OS.to_owned(),
            architecture: std::env::consts::ARCH.to_owned(),
            renderer,
        }
    }
}

/// An example of a GPUI histogram, including the number of bars, the 95th percentile, and the difference between consecutive bars.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistogramSummary {
    pub sample_count: u64,
    /// The duration of the event is measured in nanoseconds, while the quantity of events involved is indicated by the number of events. The unit is determined by the field to which it belongs.
    pub p95: Option<u64>,
    pub unit: HistogramUnit,
    /// The upper limits of the HDR buckets are arranged according to the units specified in the field description. The suffix `None` indicates that the value should be greater than the last upper limit.
    pub buckets: Vec<HistogramBucket>,
}

/// A differential HDR histogram bucket; retains the aggregated distribution, preventing the incorrect interpretation of percentile differences as actual sample differences.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistogramBucket {
    /// The nanosecond metric refers to the number of nanoseconds, while the event batch metric indicates the number of events. `None` represents the overflow bucket.
    pub upper_bound: Option<u64>,
    pub sample_count: u64,
}

/// The unit used to represent the percentile of the histogram; this helps prevent mislabeling the number of frames per frame as a measure of time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistogramUnit {
    Nanoseconds,
    EventsPerFrame,
}

/// The independent recording of statistics related to global input events to windows does not reflect the PTY echo delay for a specific terminal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInputMetrics {
    pub interval: MeasurementInterval,
    /// GPUI: The delay between the submission of input events to the platform and their actual display on the screen. This does not include the time taken for input data to be processed by the local terminal.
    pub gpui_input_to_frame: HistogramSummary,
    /// The number of GPUI input events merged into each response frame.
    pub gpui_input_events_per_frame: HistogramSummary,
    /// The difference between the total number of input events processed by the profiler and those excluded during the drawing process.
    pub mid_draw_events_dropped: u64,
}

/// The result of sampling GPUI frames from a single window at one time.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowFrameMetrics {
    pub interval: MeasurementInterval,
    pub environment: FrameMetricsEnvironment,
    /// The interval between the first failure and the time when GPUI calls the draw/present function of the platform does not represent the actual screen rendering delay caused by the OS.
    pub gpui_dirty_to_present: HistogramSummary,
    /// The processing time taken by GPUI Window::draw itself.
    pub gpui_window_draw: HistogramSummary,
    /// When the window is in an animated state, there will be a gap between adjacent platforms during the process of calling functions.
    pub gpui_animated_present_interval: HistogramSummary,
}

/// The generation of results stops when the histogram baseline does not match the current snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameMetricsError {
    DirtyToPresent,
    WindowDraw,
    PresentInterval,
}

/// The specific difference error returned when the snapshot count cannot be deducted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputMetricsError {
    InputLatency,
    EventsPerFrame,
    MidDrawDropped,
}

impl fmt::Display for InputMetricsError {
    /// For window-level input statistics, it’s important to maintain stable, searchable error names that aren’t confused with those related to PTY output.
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let metric = match self {
            Self::InputLatency => "gpui_input_to_frame",
            Self::EventsPerFrame => "gpui_input_events_per_frame",
            Self::MidDrawDropped => "gpui_mid_draw_events_dropped",
        };
        write!(formatter, "无法从当前 {metric} 指标中扣除基线")
    }
}

impl std::error::Error for InputMetricsError {}

impl fmt::Display for FrameMetricsError {
    /// Provide stable and understandable explanations for any failures related to histogram differencing.
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let histogram = match self {
            Self::DirtyToPresent => "dirty_to_present",
            Self::WindowDraw => "window_draw",
            Self::PresentInterval => "animated_present_interval",
        };
        write!(formatter, "无法从当前 {histogram} 直方图中扣除基线")
    }
}

impl std::error::Error for FrameMetricsError {}

/// Calculate the original timing metrics based on snapshots from two GPUI instances within the same window.
///
/// The input baseline should be read after the preheating is completed; both the baseline and the
/// current snapshot must come from the same window. If the baseline is omitted, the cumulative data
/// of the window lifecycle will be retained. All differences are processed on a local histogram
/// clone. If one difference fails, the entire process will return an error, thereby avoiding the
/// output of partial or fabricated performance results.
///
/// @author kongweiguang
pub fn summarize_frame_metrics(
    current: &FrameDurationSnapshot,
    baseline: Option<&FrameDurationSnapshot>,
    environment: FrameMetricsEnvironment,
) -> Result<WindowFrameMetrics, FrameMetricsError> {
    let mut dirty_to_present = current.dirty_to_present_histogram.clone();
    let mut window_draw = current.draw_duration_histogram.clone();
    let mut animated_present_interval = current.present_interval_histogram.clone();

    if let Some(baseline) = baseline {
        dirty_to_present
            .subtract(&baseline.dirty_to_present_histogram)
            .map_err(|_| FrameMetricsError::DirtyToPresent)?;
        window_draw
            .subtract(&baseline.draw_duration_histogram)
            .map_err(|_| FrameMetricsError::WindowDraw)?;
        animated_present_interval
            .subtract(&baseline.present_interval_histogram)
            .map_err(|_| FrameMetricsError::PresentInterval)?;
    }

    let bounds_ns = FRAME_DURATION_BUCKETS_MS.map(|bound| bound * 1_000_000);
    Ok(WindowFrameMetrics {
        interval: if baseline.is_some() {
            MeasurementInterval::SinceBaseline
        } else {
            MeasurementInterval::WindowLifetimeCumulative
        },
        environment,
        gpui_dirty_to_present: histogram_summary(
            dirty_to_present.len(),
            (!dirty_to_present.is_empty()).then(|| dirty_to_present.value_at_quantile(0.95)),
            &bounds_ns,
            histogram_bucket_counts(&dirty_to_present, bounds_ns),
            HistogramUnit::Nanoseconds,
        ),
        gpui_window_draw: histogram_summary(
            window_draw.len(),
            (!window_draw.is_empty()).then(|| window_draw.value_at_quantile(0.95)),
            &bounds_ns,
            histogram_bucket_counts(&window_draw, bounds_ns),
            HistogramUnit::Nanoseconds,
        ),
        gpui_animated_present_interval: histogram_summary(
            animated_present_interval.len(),
            (!animated_present_interval.is_empty())
                .then(|| animated_present_interval.value_at_quantile(0.95)),
            &bounds_ns,
            histogram_bucket_counts(&animated_present_interval, bounds_ns),
            HistogramUnit::Nanoseconds,
        ),
    })
}

/// For snapshots of the same window, perform separate differencing on GPUI input snapshots to avoid confusing global input frame statistics with terminal echoes.
///
/// @author kongweiguang
pub fn summarize_input_metrics(
    current: &InputLatencySnapshot,
    baseline: Option<&InputLatencySnapshot>,
) -> Result<WindowInputMetrics, InputMetricsError> {
    let mut input_latency = current.latency_histogram.clone();
    let mut events_per_frame = current.events_per_frame_histogram.clone();
    let mut mid_draw_events_dropped = current.mid_draw_events_dropped;

    if let Some(baseline) = baseline {
        input_latency
            .subtract(&baseline.latency_histogram)
            .map_err(|_| InputMetricsError::InputLatency)?;
        events_per_frame
            .subtract(&baseline.events_per_frame_histogram)
            .map_err(|_| InputMetricsError::EventsPerFrame)?;
        mid_draw_events_dropped = mid_draw_events_dropped
            .checked_sub(baseline.mid_draw_events_dropped)
            .ok_or(InputMetricsError::MidDrawDropped)?;
    }

    let latency_bounds_ns = FRAME_DURATION_BUCKETS_MS.map(|bound| bound * 1_000_000);
    const EVENT_BOUNDS: [u64; 8] = [1, 2, 4, 8, 16, 32, 64, 128];
    Ok(WindowInputMetrics {
        interval: if baseline.is_some() {
            MeasurementInterval::SinceBaseline
        } else {
            MeasurementInterval::WindowLifetimeCumulative
        },
        gpui_input_to_frame: histogram_summary(
            input_latency.len(),
            (!input_latency.is_empty()).then(|| input_latency.value_at_quantile(0.95)),
            &latency_bounds_ns,
            histogram_bucket_counts(&input_latency, latency_bounds_ns),
            HistogramUnit::Nanoseconds,
        ),
        gpui_input_events_per_frame: histogram_summary(
            events_per_frame.len(),
            (!events_per_frame.is_empty()).then(|| events_per_frame.value_at_quantile(0.95)),
            &EVENT_BOUNDS,
            histogram_bucket_counts(&events_per_frame, EVENT_BOUNDS),
            HistogramUnit::EventsPerFrame,
        ),
        mid_draw_events_dropped,
    })
}

/// When the histogram is empty, no quantiles are calculated. Instead, a stable report DTO is generated that does not rely on any third-party serialization formats.
///
/// @author kongweiguang
fn histogram_summary(
    sample_count: u64,
    p95: Option<u64>,
    bounds: &[u64],
    bucket_counts: Vec<u64>,
    unit: HistogramUnit,
) -> HistogramSummary {
    HistogramSummary {
        sample_count,
        p95,
        unit,
        buckets: bounds
            .iter()
            .copied()
            .map(Some)
            .chain(std::iter::once(None))
            .zip(bucket_counts)
            .map(|(upper_bound, sample_count)| HistogramBucket {
                upper_bound,
                sample_count,
            })
            .collect(),
    }
}

/// Read the profiler snapshot once from the GPUI window, and then use the pure snapshot conversion path again.
///
/// Neither frame-by-frame callbacks are registered, nor are any active requests for repainting. The caller should read the data after the load is completed.
///
/// @author kongweiguang
pub fn capture_window_frame_metrics(
    window: &Window,
    baseline: Option<&FrameDurationSnapshot>,
    environment: FrameMetricsEnvironment,
) -> Result<WindowFrameMetrics, FrameMetricsError> {
    let current = window.frame_duration_snapshot();
    summarize_frame_metrics(&current, baseline, environment)
}

/// Obtain a snapshot of the general input from the actual GPUI window; this metric is not associated with SessionId or PTY output.
///
/// @author kongweiguang
pub fn capture_window_input_metrics(
    window: &Window,
    baseline: Option<&InputLatencySnapshot>,
) -> Result<WindowInputMetrics, InputMetricsError> {
    let current = window.input_latency_snapshot();
    summarize_input_metrics(&current, baseline)
}

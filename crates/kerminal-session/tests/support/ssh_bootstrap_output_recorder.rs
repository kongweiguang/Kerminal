//! Bounded full-stream statistics dedicated to SSH bootstrap acceptance, without storing, printing, or persisting raw terminal bytes.
//!
//! @author kongweiguang

use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    sessions::logging::{
        OutputRecordResult, SessionLogFailureReason, SessionLogState, SessionOutputRecorder,
    },
};
use kerminal_domain::identity::SessionId;

/// Full-stream evidence contains counts only; completeness means the recorder covered consecutive reader callbacks and finished teardown, not that the remote process exited.
#[derive(Clone, Copy, Default)]
pub(super) struct OutputStreamEvidence {
    pub(super) bytes: u64,
    pub(super) chunks: u64,
    pub(super) first_sequence: u64,
    pub(super) last_sequence: u64,
    pub(super) sequence_gap_count: u64,
    pub(super) recorder_failed_count: u64,
    pub(super) recorder_finished: bool,
    pub(super) output_after_finish_count: u64,
    pub(super) session_mismatch_count: u64,
    pub(super) literal_octal_prefix_present: bool,
    pub(super) literal_octal_escape_count: u64,
    pub(super) osc133_a_count: u64,
    pub(super) osc133_b_count: u64,
    pub(super) complete: bool,
}

/// A fixed set of pattern states carries across chunks, with no terminal text cached and no inference of full output from truncated snapshots.
#[derive(Default)]
struct OutputStreamScan {
    evidence: OutputStreamEvidence,
    octal_digits: u8,
    octal_value: u16,
    octal_prefix_tokens: u8,
    osc_active: bool,
    osc_escape: bool,
    osc_position: u8,
    osc_marker: u8,
    osc_valid: bool,
}

impl OutputStreamScan {
    /// Sequence starts at one and must be contiguous; gap counts track non-contiguous callbacks rather than guessing missing byte counts.
    ///
    /// @author kongweiguang
    fn push_chunk(&mut self, sequence: u64, bytes: &[u8]) {
        let expected = self.evidence.last_sequence.saturating_add(1);
        if sequence != expected {
            self.evidence.sequence_gap_count = self.evidence.sequence_gap_count.saturating_add(1);
        }
        if self.evidence.chunks == 0 {
            self.evidence.first_sequence = sequence;
        }
        self.evidence.last_sequence = sequence;
        self.evidence.chunks = self.evidence.chunks.saturating_add(1);
        self.evidence.bytes = self.evidence.bytes.saturating_add(bytes.len() as u64);
        for &byte in bytes {
            self.scan_octal_byte(byte);
            self.scan_osc_byte(byte);
        }
    }

    /// Stores only octal digits and matched token counts; adjacent three-segment escapes must be consecutive, avoiding false prefix matches across body text.
    ///
    /// @author kongweiguang
    fn scan_octal_byte(&mut self, byte: u8) {
        if byte == b'\\' {
            if self.octal_digits != 0 {
                self.octal_prefix_tokens = 0;
            }
            self.octal_digits = 1;
            self.octal_value = 0;
            return;
        }
        if self.octal_digits != 0 && (b'0'..=b'7').contains(&byte) {
            self.octal_value = self.octal_value * 8 + u16::from(byte - b'0');
            self.octal_digits += 1;
            if self.octal_digits == 4 {
                self.evidence.literal_octal_escape_count =
                    self.evidence.literal_octal_escape_count.saturating_add(1);
                self.octal_prefix_tokens = match (self.octal_prefix_tokens, self.octal_value) {
                    (1, 0o137) => 2,
                    (2, 0o160) => {
                        self.evidence.literal_octal_prefix_present = true;
                        0
                    }
                    (_, 0o154) => 1,
                    _ => 0,
                };
                self.octal_digits = 0;
            }
            return;
        }
        self.octal_digits = 0;
        self.octal_prefix_tokens = 0;
    }

    /// Only accepts fully terminated OSC 133 A/B, supporting BEL, ST, and chunk boundaries; a partial prefix must not count as a ready shell.
    ///
    /// @author kongweiguang
    fn scan_osc_byte(&mut self, byte: u8) {
        if self.osc_active {
            if byte == 0x07 || byte == 0x9c || (self.osc_escape && byte == b'\\') {
                if self.osc_valid && self.osc_position >= 5 {
                    match self.osc_marker {
                        b'A' => {
                            self.evidence.osc133_a_count =
                                self.evidence.osc133_a_count.saturating_add(1)
                        }
                        b'B' => {
                            self.evidence.osc133_b_count =
                                self.evidence.osc133_b_count.saturating_add(1)
                        }
                        _ => {}
                    }
                }
                self.osc_active = false;
                self.osc_escape = false;
                return;
            }
            if self.osc_escape {
                self.osc_valid = false;
                self.osc_escape = false;
            }
            if byte == 0x1b {
                self.osc_escape = true;
                return;
            }
            match self.osc_position {
                0..=3 => self.osc_valid &= byte == b"133;"[usize::from(self.osc_position)],
                4 => {
                    self.osc_marker = byte;
                    self.osc_valid &= matches!(byte, b'A' | b'B');
                }
                5 => self.osc_valid &= byte == b';',
                _ => {}
            }
            self.osc_position = self.osc_position.saturating_add(1);
            return;
        }
        if byte == 0x9d || (self.osc_escape && byte == b']') {
            self.osc_active = true;
            self.osc_escape = false;
            self.osc_position = 0;
            self.osc_marker = 0;
            self.osc_valid = true;
        } else {
            self.osc_escape = byte == 0x1b;
        }
    }
}

#[derive(Default)]
struct OutputRecorderState {
    session_id: Option<SessionId>,
    scan: OutputStreamScan,
}

/// Synchronously scans fixed state inside the reader with no queue, disk, or raw-text cache; lock contention must also become explicit incomplete evidence.
#[derive(Default)]
pub(super) struct FullStreamRecorder {
    state: Mutex<OutputRecorderState>,
    failed_callbacks: AtomicU64,
}

impl FullStreamRecorder {
    /// Reads statistics only after unified session shutdown, counting failed callbacks independently; dropping a chunk must not yield a false zero-leak conclusion.
    ///
    /// @author kongweiguang
    pub(super) fn evidence(&self) -> OutputStreamEvidence {
        let Ok(state) = self.state.try_lock() else {
            return OutputStreamEvidence {
                recorder_failed_count: self
                    .failed_callbacks
                    .load(Ordering::Acquire)
                    .saturating_add(1),
                ..OutputStreamEvidence::default()
            };
        };
        let mut evidence = state.scan.evidence;
        evidence.recorder_failed_count = self.failed_callbacks.load(Ordering::Acquire);
        evidence.complete = evidence.bytes > 0
            && evidence.chunks > 0
            && evidence.first_sequence == 1
            && evidence.sequence_gap_count == 0
            && evidence.recorder_failed_count == 0
            && evidence.recorder_finished
            && evidence.output_after_finish_count == 0
            && evidence.session_mismatch_count == 0;
        evidence
    }
}

#[async_trait]
impl SessionOutputRecorder for FullStreamRecorder {
    /// try_lock keeps the reader non-blocking; contention or poisoning reports failure and permanently marks this scan incomplete.
    ///
    /// @author kongweiguang
    fn try_record_output(
        &self,
        session_id: &SessionId,
        sequence: u64,
        bytes: &[u8],
    ) -> OutputRecordResult {
        let Ok(mut state) = self.state.try_lock() else {
            self.failed_callbacks.fetch_add(1, Ordering::AcqRel);
            return OutputRecordResult::Failed {
                first_missing_sequence: sequence,
                reason: SessionLogFailureReason::QueueFull,
            };
        };
        if let Some(expected) = &state.session_id {
            if expected != session_id {
                state.scan.evidence.session_mismatch_count =
                    state.scan.evidence.session_mismatch_count.saturating_add(1);
            }
        } else {
            state.session_id = Some(session_id.clone());
        }
        if state.scan.evidence.recorder_finished {
            state.scan.evidence.output_after_finish_count = state
                .scan
                .evidence
                .output_after_finish_count
                .saturating_add(1);
        }
        state.scan.push_chunk(sequence, bytes);
        OutputRecordResult::Queued
    }

    /// This test has no writer; it records lifecycle callbacks only and never equates them with remote process exit confirmation.
    ///
    /// @author kongweiguang
    async fn finish_session(
        &self,
        session_id: &SessionId,
        _deadline: std::time::Instant,
    ) -> AppResult<SessionLogState> {
        let Ok(mut state) = self.state.try_lock() else {
            self.failed_callbacks.fetch_add(1, Ordering::AcqRel);
            return Err(AppError::infrastructure(
                "acceptance output recorder was unavailable at close",
            ));
        };
        if state
            .session_id
            .as_ref()
            .is_some_and(|expected| expected != session_id)
        {
            state.scan.evidence.session_mismatch_count =
                state.scan.evidence.session_mismatch_count.saturating_add(1);
        }
        state.scan.evidence.recorder_finished = true;
        Ok(SessionLogState::inactive())
    }

    /// The scanner holds only bounded in-memory state, with no extra tasks to await and no log files to produce.
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, _deadline: std::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

/// Every possible chunking boundary must yield the same result, avoiding missed detections when bootstrap echo happens to split across reader chunks.
///
/// @author kongweiguang
#[test]
fn full_stream_scanner_preserves_patterns_across_every_chunk_boundary() {
    let bytes = b"\\154\\154\\137\\160\x1b]133;A;cl=m\x07prompt\x1b]133;B\x1b\\";
    for boundary in 1..bytes.len() {
        let mut scan = OutputStreamScan::default();
        scan.push_chunk(1, &bytes[..boundary]);
        scan.push_chunk(2, &bytes[boundary..]);
        assert_eq!(scan.evidence.bytes, bytes.len() as u64);
        assert_eq!(scan.evidence.literal_octal_escape_count, 4);
        assert!(scan.evidence.literal_octal_prefix_present);
        assert_eq!(scan.evidence.osc133_a_count, 1);
        assert_eq!(scan.evidence.osc133_b_count, 1);
        assert_eq!(scan.evidence.sequence_gap_count, 0);
    }
}

/// Ordinary body text interrupts octal sequences; partial or malformed OSC must never be promoted into an observed shell marker.
///
/// @author kongweiguang
#[test]
fn full_stream_scanner_rejects_interrupted_and_unterminated_markers() {
    let mut scan = OutputStreamScan::default();
    scan.push_chunk(1, b"\\154x\\137\\160\x1b]133;AB\x07\x1b]133;B");
    assert_eq!(scan.evidence.literal_octal_escape_count, 3);
    assert!(!scan.evidence.literal_octal_prefix_present);
    assert_eq!(scan.evidence.osc133_a_count, 0);
    assert_eq!(scan.evidence.osc133_b_count, 0);
    scan.push_chunk(3, b"\x1b\\");
    assert_eq!(scan.evidence.osc133_b_count, 1);
    assert_eq!(scan.evidence.sequence_gap_count, 1);
}

/// Even with one byte per chunk, a normally finished recorder produces complete redacted evidence.
///
/// @author kongweiguang
#[tokio::test]
async fn full_stream_recorder_finishes_contiguous_bytewise_output() {
    let recorder = FullStreamRecorder::default();
    let session_id = SessionId::new();
    let bytes = b"\x1b]133;A\x07\x9d133;B\x9c";
    for (index, byte) in bytes.iter().enumerate() {
        assert_eq!(
            recorder.try_record_output(&session_id, index as u64 + 1, &[*byte]),
            OutputRecordResult::Queued
        );
    }
    assert!(
        recorder
            .finish_session(&session_id, std::time::Instant::now())
            .await
            .is_ok()
    );
    let stream = recorder.evidence();
    assert!(stream.complete);
    assert_eq!(stream.osc133_a_count, 1);
    assert_eq!(stream.osc133_b_count, 1);
    assert_eq!(stream.bytes, bytes.len() as u64);

    let empty_recorder = FullStreamRecorder::default();
    assert_eq!(
        empty_recorder.try_record_output(&session_id, 1, &[]),
        OutputRecordResult::Queued
    );
    assert!(
        empty_recorder
            .finish_session(&session_id, std::time::Instant::now())
            .await
            .is_ok()
    );
    let empty_stream = empty_recorder.evidence();
    assert_eq!(empty_stream.bytes, 0);
    assert_eq!(empty_stream.chunks, 1);
    assert!(empty_stream.recorder_finished);
    assert!(!empty_stream.complete);
}

/// Duplicate sequences, lock contention, sequence gaps, and post-teardown callbacks are all visible; zero counts must not fake a complete scan.
///
/// @author kongweiguang
#[tokio::test]
async fn full_stream_recorder_marks_contention_and_late_output_incomplete() {
    let recorder = FullStreamRecorder::default();
    let session_id = SessionId::new();
    assert_eq!(
        recorder.try_record_output(&session_id, 1, &[]),
        OutputRecordResult::Queued
    );
    assert_eq!(
        recorder.try_record_output(&session_id, 1, b"first"),
        OutputRecordResult::Queued
    );
    {
        let _guard = recorder
            .state
            .lock()
            .expect("test owns the uncontended recorder");
        assert!(matches!(
            recorder.try_record_output(&session_id, 2, b"missing"),
            OutputRecordResult::Failed { .. }
        ));
    }
    assert!(
        recorder
            .finish_session(&session_id, std::time::Instant::now())
            .await
            .is_ok()
    );
    assert_eq!(
        recorder.try_record_output(&session_id, 3, b"late"),
        OutputRecordResult::Queued
    );
    let stream = recorder.evidence();
    assert!(!stream.complete);
    assert_eq!(stream.recorder_failed_count, 1);
    assert_eq!(stream.sequence_gap_count, 2);
    assert_eq!(stream.output_after_finish_count, 1);
    assert!(stream.recorder_finished);
}

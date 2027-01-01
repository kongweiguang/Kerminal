//! Bounded text transcript within OSC 133 command boundaries; does not try to rebuild the terminal grid or raw stdout.
//!
//! @author kongweiguang

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use vte::{Parser, Perform};

use crate::shell_integration::ShellIntegrationMarker;

/// Upper limit on the number of retained command blocks; evicted IDs are still explicitly reported as `Evicted`.
///
/// @author kongweiguang
pub const TRANSCRIPT_BLOCK_LIMIT: usize = 128;

/// Byte limit for the sanitized text retained per block, avoiding one command occupying too much memory for long.
///
/// @author kongweiguang
pub const TRANSCRIPT_BLOCK_BYTES_LIMIT: usize = 256 * 1024;

/// Total budget of sanitized text for all retained transcripts within the same engine.
///
/// @author kongweiguang
pub const TRANSCRIPT_SESSION_BYTES_LIMIT: usize = 2 * 1024 * 1024;

/// Raw PTY input limit accepted by the parser for a single block; extra margin accommodates the OSC 133 end marker.
///
/// @author kongweiguang
const TRANSCRIPT_INPUT_BYTES_LIMIT: usize = TRANSCRIPT_BLOCK_BYTES_LIMIT + 512;

/// Opaque transcript handle within the current TerminalEngine lifecycle.
///
/// The application layer should associate it with the session generation and its own CommandBlockId; it must not be persisted alone or reused across reconnect epochs.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TranscriptCaptureId(u64);

impl TranscriptCaptureId {
    /// Exposes a sequence number only for correlating events within the same terminal lifecycle, not defined as a cross-session business ID.
    ///
    /// @author kongweiguang
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Reason the transcript capture ended without fully observing OSC 133 D.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptIncompleteReason {
    Superseded,
    Closed,
    Disconnected,
    Reconnected,
}

/// Current run state of the transcript; text is always just a byte-stream projection with control sequences stripped.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalTranscriptState {
    Capturing,
    Complete { exit_code: Option<i32> },
    Incomplete(TranscriptIncompleteReason),
}

/// The query result is unavailable because the current engine no longer holds the corresponding ID.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptUnavailableReason {
    Evicted,
    UnknownCapture,
}

impl fmt::Display for TranscriptUnavailableReason {
    /// Returns a stable query failure description containing no terminal content.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Evicted => formatter.write_str("终端转录已超出保留预算"),
            Self::UnknownCapture => formatter.write_str("终端转录 ID 不属于当前引擎"),
        }
    }
}

impl std::error::Error for TranscriptUnavailableReason {}

/// A bounded transcript snapshot; `truncated` reflects both capture truncation and this read's budget truncation.
///
/// `captured_bytes` is the sanitized UTF-8 text length the engine still retains, and `returned_bytes` is the length returned this time.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalTranscriptSnapshot {
    pub capture_id: TranscriptCaptureId,
    pub revision: u64,
    pub state: TerminalTranscriptState,
    pub text: Arc<str>,
    pub captured_bytes: usize,
    pub returned_bytes: usize,
    pub truncated: bool,
}

/// Shell boundaries and transcript changes reported in wire order within the same PTY read.
///
/// C and its matching D carry the same capture ID; the old `shell_integration` field is only a marker compatibility projection.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalOutputEvent {
    ShellMarker {
        marker: ShellIntegrationMarker,
        capture_id: Option<TranscriptCaptureId>,
    },
    TranscriptChanged {
        capture_id: TranscriptCaptureId,
        revision: u64,
    },
    TranscriptEvicted {
        capture_id: TranscriptCaptureId,
    },
}

/// A cached transcript; only one active record additionally holds a streaming VTE parser.
struct TranscriptRecord {
    id: TranscriptCaptureId,
    revision: u64,
    state: TerminalTranscriptState,
    text: String,
    input_bytes: usize,
    truncated: bool,
}

/// Incremental UTF-8/ANSI parser state for a single active capture.
struct ActiveTranscript {
    id: TranscriptCaptureId,
    parser: Parser,
    pending_carriage_return: bool,
}

/// Bounded command output text cache; keeps the prefix and explicitly truncates, ensuring the copy result is stable and repeatable.
pub(crate) struct OutputCapture {
    records: VecDeque<TranscriptRecord>,
    active: Option<ActiveTranscript>,
    next_id: u64,
    retained_text_bytes: usize,
}

impl Default for OutputCapture {
    /// Starts with an empty record table; all capacity is bounded by fixed budgets, not by PTY output size.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            records: VecDeque::new(),
            active: None,
            next_id: 1,
            retained_text_bytes: 0,
        }
    }
}

impl OutputCapture {
    /// Opens a new capture at a real C marker; if the old command has not yet received D, keeps its partial text and marks it superseded.
    ///
    /// @author kongweiguang
    pub(crate) fn start(&mut self) -> (TranscriptCaptureId, Vec<TerminalOutputEvent>) {
        let mut events = Vec::new();
        events.extend(self.invalidate_active(TranscriptIncompleteReason::Superseded));

        while self.records.len() >= TRANSCRIPT_BLOCK_LIMIT {
            let Some(id) = self.evict_oldest_completed() else {
                break;
            };
            events.push(TerminalOutputEvent::TranscriptEvicted { capture_id: id });
        }

        let id = TranscriptCaptureId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.records.push_back(TranscriptRecord {
            id,
            revision: 0,
            state: TerminalTranscriptState::Capturing,
            text: String::new(),
            input_bytes: 0,
            truncated: false,
        });
        self.active = Some(ActiveTranscript {
            id,
            parser: Parser::new(),
            pending_carriage_return: false,
        });
        (id, events)
    }

    /// Returns the capture ID that has not yet received D, for the boundary marker event to associate the same command block.
    ///
    /// @author kongweiguang
    pub(crate) fn active_id(&self) -> Option<TranscriptCaptureId> {
        self.active.as_ref().map(|active| active.id)
    }

    /// Feeds only the active C..D fragment to the VTE tokenizer, appending printable text within the raw/text/session budgets.
    ///
    /// Locates the active record index once and prefers hitting the tail, avoiding three repeated linear scans of records per output block.
    ///
    /// @author kongweiguang
    pub(crate) fn advance(&mut self, bytes: &[u8]) -> Vec<TerminalOutputEvent> {
        let Some(active_id) = self.active.as_ref().map(|active| active.id) else {
            return Vec::new();
        };
        if bytes.is_empty() {
            return Vec::new();
        }
        let Some(record_index) = self.find_record_index(active_id) else {
            self.active = None;
            return Vec::new();
        };
        let record = &mut self.records[record_index];
        let input_remaining = TRANSCRIPT_INPUT_BYTES_LIMIT.saturating_sub(record.input_bytes);
        let text_remaining = TRANSCRIPT_BLOCK_BYTES_LIMIT.saturating_sub(record.text.len());
        let input_length = bytes.len().min(input_remaining);
        let accepted = &bytes[..input_length];
        record.input_bytes = record.input_bytes.saturating_add(input_length);

        let Some(active) = self.active.as_mut() else {
            return Vec::new();
        };
        let mut collector = PlainTextCollector::new(text_remaining, active.pending_carriage_return);
        active.parser.advance(&mut collector, accepted);
        active.pending_carriage_return = collector.pending_carriage_return;

        let parsed_text = collector.text;
        let collector_truncated = collector.truncated;
        let mut events = self.append_text(active_id, &parsed_text);
        if (input_length < bytes.len() || collector_truncated)
            && let Some(event) = self.mark_truncated(active_id)
        {
            events.push(event);
        }
        events
    }

    /// Checks the tail record first (the active capture is almost always last), falling back to a linear scan.
    ///
    /// @author kongweiguang
    fn find_record_index(&self, id: TranscriptCaptureId) -> Option<usize> {
        if let Some(last) = self.records.len().checked_sub(1)
            && self.records[last].id == id
        {
            return Some(last);
        }
        self.records.iter().position(|record| record.id == id)
    }

    /// Seals the current transcript after observing a complete D; the exit code is still provided as-is by shell integration.
    ///
    /// @author kongweiguang
    pub(crate) fn finish(&mut self, exit_code: Option<i32>) -> Vec<TerminalOutputEvent> {
        let Some(active) = self.active.take() else {
            return Vec::new();
        };
        let mut events =
            self.flush_pending_carriage_return(active.id, active.pending_carriage_return);
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|record| record.id == active.id)
        {
            record.state = TerminalTranscriptState::Complete { exit_code };
            record.revision = record.revision.wrapping_add(1);
            events.push(TerminalOutputEvent::TranscriptChanged {
                capture_id: active.id,
                revision: record.revision,
            });
        }
        events
    }

    /// Turns an unfinished command into an explicitly incomplete state on EOF, close, or reconnect, not disguising partial text as successful output.
    ///
    /// @author kongweiguang
    pub(crate) fn invalidate_active(
        &mut self,
        reason: TranscriptIncompleteReason,
    ) -> Vec<TerminalOutputEvent> {
        let Some(active) = self.active.take() else {
            return Vec::new();
        };
        let mut events =
            self.flush_pending_carriage_return(active.id, active.pending_carriage_return);
        let Some(record) = self
            .records
            .iter_mut()
            .find(|record| record.id == active.id)
        else {
            return events;
        };
        record.state = TerminalTranscriptState::Incomplete(reason);
        record.revision = record.revision.wrapping_add(1);
        events.push(TerminalOutputEvent::TranscriptChanged {
            capture_id: active.id,
            revision: record.revision,
        });
        events
    }

    /// Reads a UTF-8-safe prefix of a transcript; expired retention and unknown ID use different errors, not returning vague empty text.
    ///
    /// @author kongweiguang
    pub(crate) fn snapshot(
        &self,
        id: TranscriptCaptureId,
        max_bytes: usize,
    ) -> Result<TerminalTranscriptSnapshot, TranscriptUnavailableReason> {
        let record = self.records.iter().find(|record| record.id == id).ok_or(
            if id.0 != 0 && id.0 < self.next_id {
                TranscriptUnavailableReason::Evicted
            } else {
                TranscriptUnavailableReason::UnknownCapture
            },
        )?;
        let mut returned_bytes = record.text.len().min(max_bytes);
        while !record.text.is_char_boundary(returned_bytes) {
            returned_bytes = returned_bytes.saturating_sub(1);
        }
        Ok(TerminalTranscriptSnapshot {
            capture_id: id,
            revision: record.revision,
            state: record.state,
            text: Arc::from(&record.text[..returned_bytes]),
            captured_bytes: record.text.len(),
            returned_bytes,
            truncated: record.truncated || returned_bytes < record.text.len(),
        })
    }

    /// Projects carriage return, newline, and tab into copyable text, and trims block/session capacity at character boundaries.
    ///
    /// @author kongweiguang
    fn append_text(&mut self, id: TranscriptCaptureId, text: &str) -> Vec<TerminalOutputEvent> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut events = Vec::new();
        while self.retained_text_bytes.saturating_add(text.len()) > TRANSCRIPT_SESSION_BYTES_LIMIT {
            let Some(evicted) = self.evict_oldest_completed_except(id) else {
                break;
            };
            events.push(TerminalOutputEvent::TranscriptEvicted {
                capture_id: evicted,
            });
        }

        let session_remaining =
            TRANSCRIPT_SESSION_BYTES_LIMIT.saturating_sub(self.retained_text_bytes);
        let accepted_limit = text.len().min(session_remaining);
        let mut accepted_length = accepted_limit;
        while !text.is_char_boundary(accepted_length) {
            accepted_length = accepted_length.saturating_sub(1);
        }

        if let Some(record) = self.records.iter_mut().find(|record| record.id == id) {
            let block_remaining = TRANSCRIPT_BLOCK_BYTES_LIMIT.saturating_sub(record.text.len());
            let mut block_length = accepted_length.min(block_remaining);
            while !text.is_char_boundary(block_length) {
                block_length = block_length.saturating_sub(1);
            }
            if block_length > 0 {
                record.text.push_str(&text[..block_length]);
                self.retained_text_bytes = self.retained_text_bytes.saturating_add(block_length);
                record.revision = record.revision.wrapping_add(1);
                events.push(TerminalOutputEvent::TranscriptChanged {
                    capture_id: id,
                    revision: record.revision,
                });
            }
            if block_length < text.len() && !record.truncated {
                record.truncated = true;
                record.revision = record.revision.wrapping_add(1);
                events.push(TerminalOutputEvent::TranscriptChanged {
                    capture_id: id,
                    revision: record.revision,
                });
            }
        }
        events
    }

    /// Turns an unpaired CR at the end of a chunk into a newline, avoiding losing the last line in a completed or interrupted snapshot.
    ///
    /// @author kongweiguang
    fn flush_pending_carriage_return(
        &mut self,
        id: TranscriptCaptureId,
        pending: bool,
    ) -> Vec<TerminalOutputEvent> {
        if !pending {
            return Vec::new();
        }
        self.append_text(id, "\n")
    }

    /// Records truncation caused by hitting the raw input or text budget, avoiding misreporting a prefix as a complete transcript.
    ///
    /// @author kongweiguang
    fn mark_truncated(&mut self, id: TranscriptCaptureId) -> Option<TerminalOutputEvent> {
        let record = self.records.iter_mut().find(|record| record.id == id)?;
        if record.truncated {
            return None;
        }
        record.truncated = true;
        record.revision = record.revision.wrapping_add(1);
        Some(TerminalOutputEvent::TranscriptChanged {
            capture_id: id,
            revision: record.revision,
        })
    }

    /// Removes only the oldest completed/incomplete record; the active command is not removed by budget cleanup.
    ///
    /// @author kongweiguang
    fn evict_oldest_completed(&mut self) -> Option<TranscriptCaptureId> {
        self.evict_oldest_completed_except(TranscriptCaptureId(0))
    }

    /// Keeps the active ID for appended text; other oldest completed records can be evicted by the total budget or block-count budget.
    ///
    /// @author kongweiguang
    fn evict_oldest_completed_except(
        &mut self,
        protected_id: TranscriptCaptureId,
    ) -> Option<TranscriptCaptureId> {
        let index = self.records.iter().position(|record| {
            record.id != protected_id && !matches!(record.state, TerminalTranscriptState::Capturing)
        })?;
        let record = self.records.remove(index)?;
        self.retained_text_bytes = self.retained_text_bytes.saturating_sub(record.text.len());
        Some(record.id)
    }
}

/// Collects only characters the VTE parser has deemed printable, and keeps parser state across PTY chunks.
struct PlainTextCollector {
    text: String,
    remaining_bytes: usize,
    truncated: bool,
    pending_carriage_return: bool,
}

impl PlainTextCollector {
    /// Builds an output sink from the active record remaining budget, avoiding unbounded temporary text values from the tokenizer.
    ///
    /// @author kongweiguang
    fn new(remaining_bytes: usize, pending_carriage_return: bool) -> Self {
        Self {
            text: String::new(),
            remaining_bytes,
            truncated: false,
            pending_carriage_return,
        }
    }

    /// Appends a complete Unicode scalar; does not split UTF-8 code points, only records truncation after exceeding the limit.
    ///
    /// @author kongweiguang
    fn push_char(&mut self, character: char) {
        let bytes = character.len_utf8();
        if bytes > self.remaining_bytes {
            self.truncated = true;
            return;
        }
        self.text.push(character);
        self.remaining_bytes -= bytes;
    }

    /// Maps a preceding CR to a newline when the next printable character is not LF, preserving line boundaries for text copy.
    ///
    /// @author kongweiguang
    fn flush_carriage_return(&mut self) {
        if self.pending_carriage_return {
            self.push_char('\n');
            self.pending_carriage_return = false;
        }
    }
}

impl Perform for PlainTextCollector {
    /// Saves ordinary Unicode text confirmed by the tokenizer, without simulating cursor overwrite or screen erasure.
    ///
    /// @author kongweiguang
    fn print(&mut self, character: char) {
        if self.pending_carriage_return {
            if character == '\n' {
                self.push_char('\n');
                self.pending_carriage_return = false;
                return;
            }
            self.flush_carriage_return();
        }
        if character == '\r' {
            self.pending_carriage_return = true;
        } else {
            self.push_char(character);
        }
    }

    /// Keeps only newlines and tabs needed by text; other control functions do not masquerade as visible output.
    ///
    /// @author kongweiguang
    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => {
                self.pending_carriage_return = true;
            }
            b'\n' => {
                self.pending_carriage_return = false;
                self.push_char('\n');
            }
            b'\t' => {
                self.flush_carriage_return();
                self.push_char('\t');
            }
            _ => self.flush_carriage_return(),
        }
    }
}

//! Pure terminal emulation and protocol encoding; PTY, network I/O and rendering stay in adapters.
//!
//! @author kongweiguang

pub mod copy_mode;
mod cursor_style;
pub mod cursor_visibility;
pub mod engine;
pub mod input;
mod osc_filter;
pub mod output_capture;
pub mod primitives;
mod prompt_index;
pub mod quick_select;
pub mod shell_editing;
pub mod shell_integration;
pub mod snapshot;

pub use copy_mode::{
    CopyModeAction, CopyModeExitReason, CopyModeKey, CopyModeSelectionMode, CopyModeState,
};
pub use engine::{
    TerminalEngine, TerminalEngineError, TerminalHostEvent, TerminalLimits, TerminalOutput,
};
pub use output_capture::{
    TRANSCRIPT_BLOCK_BYTES_LIMIT, TRANSCRIPT_BLOCK_LIMIT, TRANSCRIPT_SESSION_BYTES_LIMIT,
    TerminalOutputEvent, TerminalTranscriptSnapshot, TerminalTranscriptState, TranscriptCaptureId,
    TranscriptIncompleteReason, TranscriptUnavailableReason,
};
pub use primitives::{DomainError, SessionId, TerminalSize, TerminalSizeError};
pub use quick_select::{
    QuickSelectFilter, QuickSelectKind, QuickSelectMatch, filter_quick_select, find_quick_select,
};
pub use shell_integration::ShellIntegrationMarker;
pub use snapshot::{
    PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot, RenderSnapshotRequest,
    TerminalColor, TerminalCursorCell, TerminalModes, TerminalPalette, TerminalPromptMarker,
    TerminalRgb, TerminalSearchRequest, TerminalSearchResult, TerminalSelection,
    TerminalSelectionSide,
};

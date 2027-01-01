//! Unique terminal session runtime: Includes reader/writer, VT engine, lifecycle, and merge update signals.
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use kerminal_application::sessions::logging::{OutputRecordResult, SessionOutputRecorder};
use kerminal_application::sessions::{
    AgentTerminalSubmissionRequest, AttachTransportRequest, COMMAND_BLOCK_RETENTION_LIMIT,
    CommandBlock, CommandBlockId, CommandBlockOutputIncompleteReason, CommandBlockOutputSnapshot,
    CommandBlockOutputState, CommandBlockOutputText, CommandBlockSnapshot, CommandBlockState,
    CommandBlockText, CommandBlockTextUnknownReason, CommandBlockUnknownReason,
    CreateSessionRequest, DEFAULT_SESSION_CLOSE_BUDGET, MAX_COMMAND_BLOCK_OUTPUT_BYTES,
    OutputRevision, ScrollRequest, SelectionViewport, SessionChange, SessionChangeKind,
    SessionCleanupPending, SessionFilter, SessionOpenCleanupOwner, SessionReconnectStatus,
    SessionRuntimeMetadata, SessionService, SessionSubscription, SessionTransport,
    SessionTransportControl, SessionTransportFactory, SessionTransportOpenError,
    ShellCommandOutcome, ShellCommandRequest, ShellCommandUnknownReason,
    TerminalCommandAvailability, TerminalCommandContext, TerminalCommandContextVersion,
    TerminalCommandUnavailableReason, TerminalHostSignal, TerminalResizeCapability,
    TerminalWriteAdmission, TerminalWriteReceipt, UiCommandLineRequest, UiInputProjection,
    UiSessionBinding, UiSnippetCommandLineRequest, UiTerminalCommandSubmissionReceipt,
    UiTerminalCommandSubmissionRequest, UiTerminalInputRequest, UiTerminalSearchRequest,
    UiTerminalSearchResult, UiTerminalSearchViewport, ZmodemDecision, ZmodemStatus,
    classify_command_block_text, io_transport_error, is_plain_command_enter,
};
use kerminal_domain::connections::RemoteShellDialect;
use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::{
    SessionExitStatus, SessionInfo, SessionLifecycle, SessionLifecycleEvent, SessionOwner,
    SessionTarget, TerminalSize,
};
use kerminal_terminal::ShellIntegrationMarker;
use kerminal_terminal::engine::{
    TerminalEngine, TerminalEngineError, TerminalLimits, TerminalResizePolicy,
};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyEvent, encode_input,
};
use kerminal_terminal::output_capture::{
    TerminalOutputEvent, TerminalTranscriptState, TranscriptCaptureId, TranscriptIncompleteReason,
    TranscriptUnavailableReason,
};
use kerminal_terminal::snapshot::{
    PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot, RenderSnapshotRequest,
    TerminalPalette, TerminalSearchRequest, TerminalSearchResult, TerminalSelection,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{
    Mutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore, broadcast, oneshot, watch,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::local_pty::resize_diagnostics_enabled;
use kerminal_application::{AppError, AppResult};

#[path = "sessions/auto_reconnect.rs"]
mod auto_reconnect;

#[path = "sessions/conpty_output_coalescer.rs"]
mod conpty_output_coalescer;
#[path = "sessions/editing_runtime.rs"]
mod editing_runtime;
#[path = "sessions/host_signals.rs"]
mod host_signals;
#[path = "sessions/zmodem_protocol.rs"]
mod zmodem_protocol;
#[path = "sessions/zmodem_runtime.rs"]
mod zmodem_runtime;

use auto_reconnect::{
    AutoReconnectContext, AutoReconnectDecision, AutoReconnectPolicy, HostReconnectCoordinator,
};
use conpty_output_coalescer::{ReaderEvent, SessionOutputReader};
use host_signals::HostSignalPublisher;

const SHELL_EVENT_CAPACITY: usize = 64;
const HOST_SIGNAL_CAPACITY: usize = 256;
const COMMAND_INTERRUPT_NONE: u8 = 0;
const COMMAND_INTERRUPT_USER_INPUT: u8 = 1;
const COMMAND_INTERRUPT_DISCONNECT: u8 = 2;
const AUTO_RECONNECT_STABILITY_WINDOW: Duration = Duration::from_secs(30);
/// Timeout ceiling for a single terminal input write/flush, preventing a half-open SSH connection or blocked PTY from occupying `writer` and `input_gate` indefinitely.
const TERMINAL_INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
static NEXT_RESIZE_DIAGNOSTIC_SESSION_SEQUENCE: AtomicU64 = AtomicU64::new(1);
const MAX_RESIZE_DIAGNOSTIC_READER_CHUNKS: u64 = 16;

#[path = "sessions/cleanup.rs"]
mod cleanup;
#[path = "sessions/frame_slot.rs"]
mod frame_slot;
#[path = "sessions/lifecycle.rs"]
mod lifecycle;
#[path = "sessions/reader.rs"]
mod reader;
#[path = "sessions/reconnect.rs"]
mod reconnect;
#[path = "sessions/registry.rs"]
mod registry;
#[path = "sessions/resize.rs"]
mod resize;
#[path = "sessions/service.rs"]
mod service;
#[path = "sessions/shell_commands.rs"]
mod shell_commands;
#[path = "sessions/types.rs"]
mod types;
#[path = "sessions/writer.rs"]
mod writer;

use cleanup::*;
use frame_slot::*;
use lifecycle::*;
use reader::*;
use registry::*;
use resize::*;
use shell_commands::*;
use types::*;
use writer::*;

pub use registry::SessionManager;
pub use types::{CompositeSessionTransportFactory, SessionRuntimeConfig, SessionTargetKind};

#[cfg(test)]
#[path = "../tests/unit/session_resize_diagnostics.rs"]
mod resize_diagnostic_tests;

#[cfg(test)]
#[path = "../tests/unit/conpty_output_coalescer.rs"]
mod conpty_output_coalescer_tests;

#[cfg(test)]
#[path = "../tests/unit/managed_shell_encoding.rs"]
mod managed_shell_encoding_tests;

#[cfg(test)]
#[path = "../tests/unit/host_signal_tests.rs"]
mod host_signal_tests;

#[cfg(test)]
#[path = "../tests/unit/session_reader_batch.rs"]
mod session_reader_batch_tests;

#[cfg(test)]
#[path = "../tests/unit/session_wheel_writer.rs"]
mod session_wheel_writer_tests;

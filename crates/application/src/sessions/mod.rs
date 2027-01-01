//! Application layer terminal session use cases and ports.
//!
//! UI, MCP, Agent, and operation-related functions all utilize this service. All operations explicitly use SessionId, thereby avoiding implicit switching between tabs.
//!
//! @author kongweiguang

pub mod agent_input;
pub mod broadcast;
pub mod command_blocks;
pub mod logging;
pub mod shell_editing;
mod transport;
mod zmodem;

#[cfg(test)]
#[path = "../../tests/unit/terminal_notification.rs"]
mod terminal_notification_tests;

pub use agent_input::{AgentTerminalSubmissionRequest, MAX_AGENT_TERMINAL_SUBMISSION_BYTES};
pub use command_blocks::{
    COMMAND_BLOCK_RETENTION_LIMIT, CommandBlock, CommandBlockId,
    CommandBlockOutputIncompleteReason, CommandBlockOutputSnapshot, CommandBlockOutputState,
    CommandBlockOutputText, CommandBlockSnapshot, CommandBlockState, CommandBlockText,
    CommandBlockTextUnknownReason, CommandBlockUnknownReason, MAX_COMMAND_BLOCK_OUTPUT_BYTES,
    MAX_COMMAND_BLOCK_TEXT_BYTES, UiTerminalCommandSubmissionRequest, classify_command_block_text,
    is_plain_command_enter,
};
pub use shell_editing::{
    SHELL_EDITING_INPUT_TOO_LONG_CONTEXT, SHELL_EDITING_MAX_INPUT_CHARACTERS,
    SHELL_EDITING_MAX_SUFFIX_BYTES, ShellEditingAvailability, ShellEditingShell,
    ShellEditingSnapshot, ShellEditingUnavailableReason,
};
pub use zmodem::{ZMODEM_INPUT_BUSY, ZmodemDecision, ZmodemDirection, ZmodemPhase, ZmodemStatus};

pub use kerminal_terminal::input::TerminalInputEvent;
pub use kerminal_terminal::snapshot::{
    OutputRevision, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
    RenderSnapshotRequest, SelectionViewport, TerminalPalette, TerminalSearchRequest,
    TerminalSearchResult, TerminalSelection,
};
pub use tokio::time::Instant as SessionDeadline;
pub use transport::{
    SessionOpenCleanupOwner, SessionTransport, SessionTransportControl, SessionTransportFactory,
    SessionTransportOpenError, TerminalResizeCapability, io_transport_error,
};

use async_trait::async_trait;
use kerminal_domain::sessions::{
    SessionInfo, SessionLifecycle, SessionOwner, SessionTarget, TerminalSize,
};
use kerminal_domain::{connections::RemoteShellDialect, identity::SessionId};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};

/// The serial port status and circuit conditions have been confirmed; for unknown circuits, the value “None” is used, as it’s not possible to determine the physical state of the device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialDebugSnapshot {
    pub display: kerminal_domain::sessions::SerialDisplayOptions,
    pub dtr: Option<bool>,
    pub rts: Option<bool>,
}

/// The debugging capabilities of a specific serial port transport; all write operations must be rejected after the handle becomes invalid.
#[async_trait]
pub trait SerialDebugControl: Send + Sync {
    /// Returns the last confirmed status of the device actor. There is no need to configure any fake routing acknowledgments using temporary connections.
    fn snapshot(&self) -> AppResult<SerialDebugSnapshot>;
    /// The displayed options are applicable to the same device instance, and do not affect subsequent connections to serial ports with the same name.
    fn update_display(
        &self,
        options: kerminal_domain::sessions::SerialDisplayOptions,
    ) -> AppResult<()>;
    /// Wait for the actual write operation to complete before considering the packet as successfully received. This prevents misinterpreting packets as being processed by the device.
    async fn send_hex(&self, text: &str) -> AppResult<usize>;
    /// Returned confirmed line status; some failures are retained as true results.
    async fn set_line_control(
        &self,
        control: kerminal_domain::sessions::SerialLineControl,
    ) -> AppResult<SerialDebugSnapshot>;
}

/// Obtain a unique transport handle from the session ID and the application session generation; it is not possible to guess the target based on the device name.
pub trait SerialDebugRegistry: Send + Sync {
    /// After closing or reconnecting, the old generation must return to None, and any previously retrieved handles must also be refused for new writes.
    fn for_session(
        &self,
        session_id: &SessionId,
        session_generation: u64,
    ) -> Option<Arc<dyn SerialDebugControl>>;
}

/// By default, sessions are not allowed to have budgets. For desktop scenarios involving batch shutdown operations, only one shared deadline should be generated.
///
/// @author kongweiguang
pub const DEFAULT_SESSION_CLOSE_BUDGET: Duration = Duration::from_secs(5);

/// Session creation request; the owner decides on the display strategy, while the target independently determines the actual transport method.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateSessionRequest {
    pub target: SessionTarget,
    pub owner: SessionOwner,
    pub size: TerminalSize,
    /// Optional first-frame color profile. This setting is applied before the PTY output reader starts up, preventing issues where the OSC color queries during program initialization result in default colors being displayed.
    pub initial_palette: Option<TerminalPalette>,
}

/// The request used to access the runtime registry through the transport mechanism has been established.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttachTransportRequest {
    pub target: SessionTarget,
    pub owner: SessionOwner,
    pub size: TerminalSize,
    /// Creates the first frame of the color palette that is reserved for use in certain scenarios. This data is applied by the engine before the reader starts running, and is used for rendering purposes as well as in OSC queries.
    pub initial_palette: Option<TerminalPalette>,
}

/// When the cleanup fails, the manager still holds the resources, and they will continue to be reclaimed during subsequent shutdowns.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionCleanupPending {
    pub primary_code: crate::PublicErrorCode,
    pub cleanup_code: crate::PublicErrorCode,
}

impl std::fmt::Display for SessionCleanupPending {
    /// Only the stable error categories are exposed; the underlying hosts, commands, or paths remain within the controlled diagnostic process.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "terminal operation {} failed while cleanup {} remains pending",
            self.primary_code.as_str(),
            self.cleanup_code.as_str()
        )
    }
}

impl std::error::Error for SessionCleanupPending {}

/// Session list filtering conditions; Fields not specified will not be inferred as the current UI target.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionFilter {
    pub owner: Option<SessionOwner>,
    pub target: Option<SessionTarget>,
}

/// The host signal parsed by the terminal is distributed using bounded broadcasts. Consumers can handle any delays and configure their own strategies accordingly.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalHostSignal {
    ClipboardWrite {
        session_id: SessionId,
        session_generation: u64,
        text: String,
    },
    Bell {
        session_id: SessionId,
        session_generation: u64,
        count: usize,
    },
    DesktopNotification {
        session_id: SessionId,
        session_generation: u64,
        title: Option<String>,
        body: String,
    },
    CommandCompleted {
        session_id: SessionId,
        session_generation: u64,
        exit_code: Option<i32>,
        duration_ms: u64,
    },
}

impl TerminalHostSignal {
    /// The same identity is used for all hosts' side effects. The consumer must verify the current session generation before processing the request.
    ///
    /// @author kongweiguang
    pub fn session_identity(&self) -> (&SessionId, u64) {
        match self {
            Self::ClipboardWrite {
                session_id,
                session_generation,
                ..
            }
            | Self::Bell {
                session_id,
                session_generation,
                ..
            }
            | Self::DesktopNotification {
                session_id,
                session_generation,
                ..
            }
            | Self::CommandCompleted {
                session_id,
                session_generation,
                ..
            } => (session_id, *session_generation),
        }
    }

    /// Verify the identity of the complete session to avoid using incorrect snapshots from other sessions or reconnecting with signals from the same SessionId.
    ///
    /// @author kongweiguang
    pub fn matches_session_context(&self, context: &TerminalCommandContext) -> bool {
        let (session_id, generation) = self.session_identity();
        context.session_id == *session_id && context.session_generation == generation
    }
}

/// Terminal outputs, lifecycle events, or geometric changes—Watch only retains the latest state, without accumulating notifications for unbounded UI situations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionChange {
    pub revision: u64,
    pub kind: SessionChangeKind,
}

/// Provide cancel-friendly changes for UI, MCP, and agents, without exposing the Tokio watch receiver to the consumption loop.
pub struct SessionSubscription {
    receiver: watch::Receiver<SessionChange>,
}

impl SessionSubscription {
    /// The merged state stream of the unique runtime is encapsulated as an application port. Consumers can only wait for changes through `recv`.
    ///
    /// @author kongweiguang
    pub fn from_receiver(receiver: watch::Receiver<SessionChange>) -> Self {
        Self { receiver }
    }

    /// Wait for a new revision, explicitly cancel it, or have the sender close it. After consuming the revision, the old value will not be returned again.
    ///
    /// @author kongweiguang
    pub async fn recv(
        &mut self,
        cancellation: &CancellationToken,
    ) -> AppResult<Option<SessionChange>> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AppError::cancelled("终端订阅已取消")),
            changed = self.receiver.changed() => match changed {
                Ok(()) => Ok(Some(*self.receiver.borrow_and_update())),
                Err(_) => Ok(None),
            },
        }
    }
}

/// The real-time operation state projection of the automatic reconnection of sessions; used for providing a stable UI display of reconnection progress, reasons for failures, and cancellation options.
///
/// `active` stays `true` throughout the automatic reconnect backoff and connect cycle, preventing the status from
/// flickering between disconnected and reconnecting while waiting on backoff.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionReconnectStatus {
    /// Is it currently undergoing automatic reconnection in the background? This includes stages such as backoff waiting and establishing a connection.
    pub active: bool,
    /// The serial number of the current or most recent attempt at reconnection (starting from 1; 0 indicates no attempt has been made).
    pub attempt: u8,
    /// The maximum number of attempts allowed for automatic reconnection in this round.
    pub max_attempts: u8,
    /// The reason for the masking that occurred due to the most recent disconnection or reconnect failure; it will be cleared once the session resumes running.
    pub last_error: Option<String>,
}

/// It only includes those metadata that can be directly confirmed to be operational, as determined by the transport and OSC 133 trackers.
///
/// The PID field for the remote transport is left empty. The prompt_ready field is only true when the actual shell integration marker is reached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionRuntimeMetadata {
    pub process_id: Option<u32>,
    pub shell_dialect: RemoteShellDialect,
    pub shell_integration_enabled: bool,
    pub shell_integration_observed: bool,
    pub prompt_ready: bool,
}

/// Bind the UI or Agent Owner that can be viewed in the terminal view to the runtime generation with the same SessionId.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSessionBinding {
    /// This shows the stable terminal sessions actually bound to this terminal view.
    pub session_id: SessionId,
    /// It must exactly match the Ui or Agent owner of that session. Backend, MCP, and service owners cannot be used for this purpose.
    pub owner: SessionOwner,
    /// Taken from the latest context; after the reconnect of generations, the old view requests must be refreshed and re-bound to avoid writing to the new runtime.
    pub session_generation: u64,
}

/// During the command suggestion request process, it is necessary to maintain the same session, prompt, and input versions.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalCommandContextVersion {
    pub session_generation: u64,
    pub prompt_epoch: u64,
    pub input_generation: u64,
}

/// Can the UI accurately maintain its transient command-line projection based on this input event?
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiInputProjection {
    /// The caller has updated the UI private input buffer based on the same event. This buffer does not enter the SessionService.
    Tracked,
    /// This event has unknown editing effects. The recommended context for handling this prompt will only be available again after the next OSC 133 A occurs.
    Invalidates,
}

/// Inline suggestions are only displayed when the prompt status is considered reliable. The main text is always maintained through explicit user input via the UI.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalCommandAvailability {
    Available,
    Unavailable(TerminalCommandUnavailableReason),
}

/// Unable to determine the reason for being in a supported shell prompt state; no screen text is read, nor can the password status be determined.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalCommandUnavailableReason {
    NonUiOwner,
    SessionNotRunning,
    ShellIntegrationDisabled,
    ShellIntegrationNotObserved,
    /// This includes processes where the shell has not yet issued any A/B commands, is currently executing commands, displaying password prompts, or performing any other interactive operations.
    PromptNotReady,
    AlternateScreen,
    UnsupportedShellDialect,
    ExternalInputObserved,
    InputWritePending,
    UiInputProjectionInvalidated,
    ManagedCommandActive,
}

/// It is recommended to only display the shell tracker, owner, and generations information in the terminal commands. Command line buffers that contain inferred or cached data should be omitted.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalCommandContext {
    pub session_id: SessionId,
    pub owner: SessionOwner,
    /// It increments each time reconnects to the same SessionId, isolating the asynchronous results of the old transport.
    pub session_generation: u64,
    /// Every time the real OSC 133 A prompt-start value increases.
    pub prompt_epoch: u64,
    /// All terminals that have been sent to the transport phase share a common increment in their input values. This value is used to discard outdated suggestions.
    pub input_generation: u64,
    pub shell_dialect: RemoteShellDialect,
    /// OSC 133 A/B tracker status; availability also takes into consideration the submitted and interactive context.
    pub prompt_ready: bool,
    /// It is true only when the runtime does not receive any input bytes after OSC 133 A. In this case, the readline buffer is not read from.
    pub prompt_line_empty: bool,
    pub alternate_screen: bool,
    /// The screen generation is locked together with the screen mode. The normal output remains unchanged, while the standby screen switching and rapid round-trip operations increase with the RIS reset.
    pub screen_epoch: u64,
    /// Commands can only be displayed or accepted when they are available.
    pub availability: TerminalCommandAvailability,
}

/// In the same UI command writer context, the associated bit is only set to true by the writer gate during the precise input phase.
///
/// This receipt does not indicate that the command has been executed or completed by the shell. A value of “false” means that the input may still have been sent, but the text cannot be used as reliable historical data.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiTerminalCommandSubmissionReceipt {
    pub context: TerminalCommandContext,
    pub command_associated: bool,
}

/// The trusted state before the single raw write operation is accepted by the runtime, along with the generation confirmation message. The actual command text is not saved.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalWriteAdmission {
    pub session_id: SessionId,
    pub owner: SessionOwner,
    pub lifecycle: SessionLifecycle,
    pub session_generation: u64,
    pub prompt_epoch: u64,
    pub input_generation_before: u64,
    pub accepted_input_generation: u64,
    pub shell_dialect: RemoteShellDialect,
    pub shell_integration_enabled: bool,
    pub shell_integration_observed: bool,
    pub prompt_ready: bool,
    pub prompt_line_empty: bool,
    pub alternate_screen: bool,
}

/// The number of bytes for the complete ack, as well as the input admission snapshot that is only provided by trusted runtimes.
///
/// `admission == None` indicates that the adapter only confirms the success of writes. This parameter cannot be used to infer the history of shell commands.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalWriteReceipt {
    pub acknowledged_bytes: usize,
    pub admission: Option<TerminalWriteAdmission>,
}

impl TerminalCommandContext {
    /// The return request includes an inline suggestion mechanism, which helps to prevent older results from overwriting the currently entered generation triples.
    ///
    /// @author kongweiguang
    pub const fn version(&self) -> TerminalCommandContextVersion {
        TerminalCommandContextVersion {
            session_generation: self.session_generation,
            prompt_epoch: self.prompt_epoch,
            input_generation: self.input_generation,
        }
    }
}

/// Users can input data from the visible terminals. The agent owner can write data, but their projections will become invalid once the system enters a synchronized state. Only when the UI maintains the correct state can the data be marked as “Tracked”.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiTerminalInputRequest {
    pub binding: UiSessionBinding,
    pub expected_context: Option<TerminalCommandContextVersion>,
    pub projection: UiInputProjection,
    pub event: TerminalInputEvent,
}

/// It is a regular command line submission initiated from the visible workbench. The authorization is tied to the request itself, allowing the server to verify the ownership of the writer accurately.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiCommandLineRequest {
    pub binding: UiSessionBinding,
    pub command: String,
}

/// You can directly submit the template text from the visible section interface. The multi-line coding format supports the same semantics as when using the “Paste” function in standard terminals.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiSnippetCommandLineRequest {
    pub binding: UiSessionBinding,
    pub command: String,
}

/// Reason for UI update: Terminal bytes are still being fully consumed in the bounded output path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionChangeKind {
    Output,
    Resized,
    Title,
    Lifecycle,
    Closed,
}

/// Explicit scrolling commands: A positive value indicates moving towards the beginning of the scrollback, while a negative value indicates returning to the newer content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollRequest {
    pub lines: i32,
}

/// UI search viewport policy: Preserve the preview viewport. Explicit navigation will allocate at least one safe row at the top of the overlay.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiTerminalSearchViewport {
    PreserveViewport,
    Reveal { safe_top_rows: u16 },
}

/// The synchronization one-time submission mechanism for search navigation; when canceling the competition with scroll submission, the party that completes CAS first will have the final status.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct UiTerminalSearchCommitGate {
    state: Arc<AtomicU8>,
}

impl UiTerminalSearchCommitGate {
    const PENDING: u8 = 0;
    const CANCELLED: u8 = 1;
    const COMMITTED: u8 = 2;

    /// Create a navigation entry that has not been submitted yet. The caller must call `cancel` when the request is replaced, closed, or becomes invalid.
    ///
    /// @author kongweiguang
    pub fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(Self::PENDING)),
        }
    }

    /// Only pending requests can be converted to cancelled status. False indicates that the request has already reached the cancelled or committed state.
    ///
    /// @author kongweiguang
    pub fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                Self::PENDING,
                Self::CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Only pending operations are allowed to be converted into committed state. Services must submit their requests after holding the engine lock, otherwise the viewport cannot be changed.
    ///
    /// @author kongweiguang
    pub fn try_commit(&self) -> bool {
        self.state
            .compare_exchange(
                Self::PENDING,
                Self::COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Check whether canceling will first result in a final state, to quickly reject invalid requests before entering scanning or positioning.
    ///
    /// @author kongweiguang
    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::CANCELLED
    }
}

impl Default for UiTerminalSearchCommitGate {
    /// By default, a “pending” door is created, maintaining the simplicity of using ordinary fixtures.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new()
    }
}

/// UI search request; `selected_match` refers to the target index for these new results. “None” indicates that no matches were found.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct UiTerminalSearchRequest {
    pub request: TerminalSearchRequest,
    pub selected_match: Option<usize>,
    pub viewport: UiTerminalSearchViewport,
    pub commit_gate: UiTerminalSearchCommitGate,
}

/// The engine revision after UI search completion and positioning is used by the rendering layer to determine whether the coordinates are valid or not.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiTerminalSearchResult {
    pub result: TerminalSearchResult,
    pub revision: OutputRevision,
    /// When Reveal is called, it indicates that the hit occurs below the currently protected floating row. If there are no historical obstacles to avoid, this value will be false.
    pub reveal_safe_margin_reached: Option<bool>,
}

/// It is an application command that is only injected when the current shell integration is ready and the input is empty.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellCommandRequest {
    pub session_id: SessionId,
    /// When the UI proxy is used to submit data, the pane/session configuration is fixed. The communication between the backend and MCP remains consistent, following the `None` protocol.
    pub expected_ui_binding: Option<UiSessionBinding>,
    pub command_id: String,
    pub command: String,
    pub timeout: Duration,
}

/// OSC 133 command results; use “Unknown” when the actual C/D value is missing. It is not allowed to forge exit codes using the “write” command.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShellCommandOutcome {
    Finished {
        command_id: String,
        exit_code: i32,
    },
    Unknown {
        command_id: String,
        reason: ShellCommandUnknownReason,
    },
}

/// An enumeration of the reasons why the execution results of terminal shells cannot be proven to be reliable.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellCommandUnknownReason {
    Cancelled,
    TimedOut,
    Disconnected,
    InputInterrupted,
    MissingCommandStart,
    MissingCompletion,
    EventLagged,
}

/// The unique terminal session service port is shared by desktop, agent, MCP, and operation and maintenance functions.
///
/// @author kongweiguang
#[async_trait]
pub trait SessionService: Send + Sync {
    /// The old adapter defaults to returning a closed bounded flow; the actual runtime overrides and broadcasts the host signal.
    ///
    /// @author kongweiguang
    fn subscribe_host_signals(&self) -> tokio::sync::broadcast::Receiver<TerminalHostSignal> {
        let (sender, receiver) = tokio::sync::broadcast::channel(1);
        drop(sender);
        receiver
    }

    /// Cleaned up the shared engine’s screens and historical data. Adapters that aren’t implemented properly are explicitly marked as unsupported.
    ///
    /// @author kongweiguang
    async fn clear_scrollback(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::unsupported("当前会话服务不支持清理终端历史"))
    }

    /// Reconnect the atomic nucleus verification owner/generation to the same visible terminal. Then clear the screen and history, eliminating the race condition caused by the reconnect window's TOCTOU.
    ///
    /// The adapter must perform the verification of owner/generation during the same session lock
    /// as the cleanup engine. Invalid bindings cannot be assigned to other sessions. By default,
    /// independent adapters that do not implement this atomic capability will be rejected.
    ///
    /// @author kongweiguang
    async fn clear_scrollback_ui(&self, _binding: UiSessionBinding) -> AppResult<()> {
        Err(AppError::unsupported(
            "当前会话服务不支持按可见终端绑定清理终端历史",
        ))
    }

    /// Search within the same engine for relevant results, and redirect to those results. This helps prevent the caller from using outdated grid coordinates.
    ///
    /// @author kongweiguang
    async fn jump_prompt(
        &self,
        _session_id: SessionId,
        _previous: bool,
    ) -> AppResult<Option<usize>> {
        Err(AppError::unsupported("当前会话服务不支持终端提示符跳转"))
    }

    /// Reading the bounded transcription of the most recent complete command; the old adapter does not generate empty outputs.
    ///
    /// @author kongweiguang
    async fn last_command_output(
        &self,
        _session_id: SessionId,
        _max_bytes: usize,
    ) -> AppResult<Option<String>> {
        Err(AppError::unsupported("当前会话服务不支持命令输出转录"))
    }

    /// By injecting the transport factory, a unique runtime session is created for Local, SSH, or other configured targets.
    ///
    /// @author kongweiguang
    async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo>;

    /// When creating a terminal, it is necessary to propagate the cancel signal for the UI or MCP. The implementing party is responsible for waiting for the provider to clean up any unpublished resources.
    ///
    /// @author kongweiguang
    async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo>;

    /// Stable SessionIds are allocated in advance for internal recovery purposes. By default, adapters without atomic reservation capabilities are denied access.
    ///
    /// @author kongweiguang
    async fn create_with_session_id(
        &self,
        _request: CreateSessionRequest,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported(
            "当前会话服务不支持预分配 SessionId 创建",
        ))
    }

    /// Only after the capacity is reclaimed and owned by the manager can a one-time transport be initiated. This prevents pre-established channels from being included in the closed reclaim process.
    ///
    /// By default, adapters that do not implement this ownership contract will be rejected. The static factory must be called within the manager path.
    ///
    /// @author kongweiguang
    async fn create_with_transport_factory(
        &self,
        _request: CreateSessionRequest,
        _factory: Arc<dyn SessionTransportFactory>,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported(
            "当前会话服务不支持 manager-owned transport 创建",
        ))
    }

    /// List sessions based on clear filtering criteria, without reading or guessing the current tab.
    ///
    /// @author kongweiguang
    async fn list(&self, filter: SessionFilter) -> AppResult<Vec<SessionInfo>>;

    /// Returns the transport PID, the confirmed shell dialect, and the actual status of OSC 133. The path to the startup script is not determined automatically.
    ///
    /// @author kongweiguang
    async fn runtime_metadata(&self, session_id: SessionId) -> AppResult<SessionRuntimeMetadata>;

    /// Returning the actual OSC 133 prompt status and generation information; the backend owner, password, and interactive prompts are unavailable. Unknown shells are also marked as “Unavailable”.
    ///
    /// @author kongweiguang
    async fn terminal_command_context(
        &self,
        _session_id: SessionId,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported(
            "当前会话服务不提供可信终端输入上下文",
        ))
    }

    /// The workbench uses the same observation criteria to determine whether to install writeable or read-only components, thereby avoiding the issue of transferring old lifecycle settings to new generations.
    ///
    /// @author kongweiguang
    async fn terminal_view_context(
        &self,
        session_id: SessionId,
        owner: SessionOwner,
    ) -> AppResult<Option<(SessionLifecycle, Option<TerminalCommandContext>)>> {
        let Some(info) = self
            .list(SessionFilter {
                owner: Some(owner),
                target: None,
            })
            .await?
            .into_iter()
            .find(|info| info.session_id == session_id)
        else {
            return Ok(None);
        };
        let context = if matches!(
            info.lifecycle,
            SessionLifecycle::Running | SessionLifecycle::Failed | SessionLifecycle::Exited
        ) {
            Some(self.terminal_command_context(session_id).await?)
        } else {
            None
        };
        Ok(Some((info.lifecycle, context)))
    }

    /// Query the ability of independent Shells to edit snapshots; the old adapter is explicitly downgraded by default, without affecting the input in regular terminals.
    ///
    /// @author kongweiguang
    async fn shell_editing_availability(
        &self,
        _binding: UiSessionBinding,
    ) -> AppResult<ShellEditingAvailability> {
        Ok(ShellEditingAvailability::Unavailable(
            ShellEditingUnavailableReason::Unsupported,
        ))
    }

    /// The request to edit the buffer through Shell; after canceling or changing the session version, the old snapshot cannot be returned.
    ///
    /// @author kongweiguang
    async fn request_shell_editing_snapshot(
        &self,
        _binding: UiSessionBinding,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellEditingSnapshot> {
        Err(AppError::unsupported("当前会话不支持 Shell 编辑快照"))
    }

    /// Only a suffix is added to the original binding and input version, and the actual read-back result of Shell is used for confirmation.
    ///
    /// When the partial writing, cancel, or read-back actions are not clear, automatic playback should not be allowed; even if it is successful, it does not mean that the command has been executed.
    ///
    /// @author kongweiguang
    async fn append_shell_editing_suffix(
        &self,
        _snapshot: ShellEditingSnapshot,
        _suffix: String,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellEditingSnapshot> {
        Err(AppError::unsupported(
            "当前会话不支持安全追加 Shell 编辑缓冲",
        ))
    }

    /// Read the transmission projection of the current split pane. By default, the adapter does not have the ability to transmit data on the desktop, so an empty projection is returned.
    ///
    /// @author kongweiguang
    async fn zmodem_status(&self, _binding: UiSessionBinding) -> AppResult<Option<ZmodemStatus>> {
        Ok(None)
    }

    /// The results of the selector and the cancel operation must be matched with the original split pane and handshake operations, to prevent old callbacks from being written to the new connection.
    ///
    /// @author kongweiguang
    async fn respond_zmodem(
        &self,
        _binding: UiSessionBinding,
        _transfer_id: u64,
        _decision: ZmodemDecision,
    ) -> AppResult<()> {
        Err(AppError::unsupported("当前终端不支持 ZMODEM 传输"))
    }

    /// Write protocol bytes to the explicit session; the caller should pass the input encoding to the terminal engine.
    ///
    /// @author kongweiguang
    async fn write(&self, session_id: SessionId, bytes: Vec<u8>) -> AppResult<()>;

    /// Write the raw bytes and return the admission credentials. By default, only the write acknowledgment is provided; the prompt state is not manipulated.
    ///
    /// @author kongweiguang
    async fn write_with_receipt(
        &self,
        session_id: SessionId,
        bytes: Vec<u8>,
    ) -> AppResult<TerminalWriteReceipt> {
        let acknowledged_bytes = bytes.len();
        self.write(session_id, bytes).await?;
        Ok(TerminalWriteReceipt {
            acknowledged_bytes,
            admission: None,
        })
    }

    /// Receive the loaded real-time preference values, allowing the cancellation of waiting retries immediately after disabling autoReconnect.
    ///
    /// By default, adapters that explicitly reject consuming this preference are not allowed to be used. This prevents the UI from mistakenly assuming that the settings have been applied.
    ///
    /// @author kongweiguang
    async fn set_auto_reconnect_enabled(&self, _enabled: bool) -> AppResult<()> {
        Err(AppError::unsupported(
            "当前会话服务不支持运行时更新 autoReconnect 偏好",
        ))
    }

    /// Encode any backend-generated or untraced inputs according to the current terminal mode, then write them down. Also, disable the current UI prompt display.
    ///
    /// @author kongweiguang
    async fn write_input(&self, session_id: SessionId, event: TerminalInputEvent) -> AppResult<()>;

    /// Data is written to the terminal using the visible UI/Agent owner and generation information; only the UI can carry valid ghost-text context.
    ///
    /// The inputs in the Agent View must render the suggested projections ineffective, and should not change their NonUiOwner status.
    ///
    /// @author kongweiguang
    async fn write_ui_input(
        &self,
        _request: UiTerminalInputRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported(
            "当前会话服务不支持受 owner 约束的终端 UI 输入",
        ))
    }

    /// Use a UI command that is protected by the writer's gate, and submit it using Enter, to avoid race conditions between checking and writing.
    ///
    /// This capability does not require the use of any shell prompt markers. The caller can only report success in sending the message after receiving a complete writer acknowledgment. Errors must not be replayed automatically.
    ///
    /// @author kongweiguang
    async fn submit_ui_command_line(
        &self,
        request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext>;

    /// Directly send the segment that has been selected by the user. It’s important to maintain accurate information about the UI owner and generation details. There is no need for prompts or shell markers.
    ///
    /// This narrow capability continues to use the Paste+Enter single-write transaction mechanism,
    /// and allows multiple lines of text to be pasted in normal paste mode. The old command entry
    /// still follows its security rules. Adapters that do not support this capability must not
    /// pretend that the segments have been sent.
    ///
    /// @author kongweiguang
    async fn submit_ui_snippet_command_line(
        &self,
        _request: UiSnippetCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported(
            "当前会话服务不支持直接发送 UI 命令片段",
        ))
    }

    /// Each submission for the visible UI requires the input of certain parameters. The text content can only be associated with the OSC C after it has been bound to the correct version and includes all necessary writer acknowledgments.
    ///
    /// If the text content cannot be properly tracked, appears to be sensitive, or its nature is unclear, please still send the event using the original UI interface. In such cases, any unknown information in the text will be retained in the command string.
    ///
    /// @author kongweiguang
    async fn write_ui_command_submission(
        &self,
        _request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported(
            "当前会话服务不支持带可信命令投影的 UI 输入",
        ))
    }

    /// Returns the proof of the text associated with the same writer transaction. Adapters that do not support this feature must implement a fail-close mechanism.
    ///
    /// @author kongweiguang
    async fn write_ui_command_submission_with_receipt(
        &self,
        request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<UiTerminalCommandSubmissionReceipt> {
        let context = self.write_ui_command_submission(request).await?;
        Ok(UiTerminalCommandSubmissionReceipt {
            context,
            command_associated: false,
        })
    }

    /// Use AgentId, SessionId, and runtime generation as the writer for admission to the CAS. Then, submit the request with a single paste+Enter operation.
    ///
    /// The adapter must verify the precise agent owner, running status, and generation before any
    /// bytes are written to the writer. If the writing process is canceled, partially completed, or
    /// flushed without clear results, only an unknown result can be returned. The caller should not
    /// attempt to replay the process automatically.
    ///
    /// @author kongweiguang
    async fn write_agent_submission(
        &self,
        _request: AgentTerminalSubmissionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<TerminalWriteReceipt> {
        Err(AppError::unsupported(
            "当前会话服务不支持代次受限的 Agent 终端提交",
        ))
    }

    /// Query the latest bounded OSC 133 command blocks for the explicit session; the subscription stream serves only as a warning when the session becomes invalid.
    ///
    /// @author kongweiguang
    async fn command_block_snapshot(
        &self,
        _session_id: SessionId,
        _cancellation: &CancellationToken,
    ) -> AppResult<CommandBlockSnapshot> {
        Err(AppError::unsupported(
            "当前会话服务不提供 OSC 133 命令块快照",
        ))
    }

    /// The query results derived from the capture associations established based on the actual OSC C/D format are limited. These results cannot be inferred from the current grid or scrollback data.
    ///
    /// @author kongweiguang
    async fn command_block_output(
        &self,
        _session_id: SessionId,
        _block_id: CommandBlockId,
        _max_bytes: usize,
        _cancellation: &CancellationToken,
    ) -> AppResult<CommandBlockOutputSnapshot> {
        Err(AppError::unsupported(
            "当前会话服务不提供按命令块关联的输出快照",
        ))
    }

    /// Adjust the dimensions of the terminal grid and transport components. Invalid zero rows and columns will be rejected by the domain layer.
    ///
    /// @author kongweiguang
    async fn resize(&self, session_id: SessionId, size: TerminalSize) -> AppResult<()>;

    /// Adjust the size based on the visible terminals. By default, this method is compatible with older adapters. During production, atomic verification of owner/generation should be performed.
    ///
    /// The ended/failed sessions can still be rearranged and retained in the historical grid. The adapter should not send resizing notifications for already ended transports.
    ///
    /// @author kongweiguang
    async fn resize_ui_view(&self, binding: UiSessionBinding, size: TerminalSize) -> AppResult<()> {
        self.resize(binding.session_id, size).await
    }

    /// Returns a snapshot of the UI rendering that contains only the requested viewport and grouped style runs.
    ///
    /// @author kongweiguang
    async fn render_snapshot(
        &self,
        session_id: SessionId,
        request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot>;

    /// Reads a terminal view snapshot under its captured owner and generation for delayed UI refreshes.
    ///
    /// Default adapters retain compatibility; production managers override this to enforce view lifecycle access.
    ///
    /// @author kongweiguang
    async fn render_snapshot_ui(
        &self,
        binding: UiSessionBinding,
        request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        self.render_snapshot(binding.session_id, request).await
    }

    /// Update both the existing snapshot drawing and the OSC color response using a single palette at the same time, to avoid the UI from manually modifying the terminal color semantics.
    ///
    /// @author kongweiguang
    async fn set_palette(&self, session_id: SessionId, palette: TerminalPalette) -> AppResult<()>;

    /// Apply the user’s scrollback preferences to the same engine, and return the actual number of rows after clipping due to grid capacity limits.
    ///
    /// @author kongweiguang
    async fn set_scrollback_limit(&self, session_id: SessionId, lines: usize) -> AppResult<usize>;

    /// Return a separate plain-text snapshot along with truncated metadata. It is prohibited for the MCP to reconstruct the text from the render row.
    ///
    /// @author kongweiguang
    async fn plaintext_snapshot(
        &self,
        session_id: SessionId,
        request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot>;

    /// Scroll in the scrollback viewport of the current session. The terminal process and connection remain unchanged.
    ///
    /// @author kongweiguang
    async fn scroll(&self, session_id: SessionId, request: ScrollRequest) -> AppResult<()>;

    /// Scroll through the list by category: visible UI elements, Agent owner, and runtime generation. For instances that have exited or failed, historical data can still be viewed.
    ///
    /// The viewport scrolls the read-only terminal engine, but no data is written to the process. Starting, Closing, and Closed sessions reject this operation.
    ///
    /// @author kongweiguang
    async fn scroll_ui(&self, binding: UiSessionBinding, request: ScrollRequest) -> AppResult<()>;

    /// Jump to the visible terminals based on the absolute historical offset. By default, adapters without the necessary atomic binding capabilities will be rejected.
    ///
    /// The snapshot only reads the engine viewport. Only explicit commands that have been verified
    /// by the owner/generation mechanism can modify it. Keeping the default implementation allows
    /// independent SessionService adapters that are not yet supported to continue compiling and
    /// fail safely.
    ///
    /// @author kongweiguang
    async fn scroll_ui_to_offset(
        &self,
        _binding: UiSessionBinding,
        _offset: usize,
    ) -> AppResult<()> {
        Err(AppError::unsupported(
            "当前会话服务不支持按可见终端绑定跳转视口",
        ))
    }

    /// Enable explicit grid selection. When the caller and the other party share the same session, they will see the same selection state.
    ///
    /// @author kongweiguang
    async fn set_selection(
        &self,
        session_id: SessionId,
        selection: Option<TerminalSelection>,
    ) -> AppResult<()>;

    /// Use the same UI gesture to update the gesture ID, thereby avoiding the need to reset the Alacritty anchors with each movement of the pointer.
    ///
    /// Default delegation is compatible with older adapters. Implementations that have access to
    /// the terminal engine should call `TerminalEngine::update_selection_gesture` after verifying
    /// the binding/generation process. Additionally, choices that have been discarded due to
    /// scrollbacks should be returned as invalid choices.
    ///
    /// @author kongweiguang
    async fn set_ui_selection(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
    ) -> AppResult<()> {
        let _ = gesture_id;
        self.set_selection(binding.session_id, selection).await
    }

    /// It is allowed for the caller to cancel the pending pointer movement. The adapter must check the cancellation status again after the binding lock is released.
    ///
    /// By default, canceled requests are rejected first, and then bindings compatible with the old
    /// selection adapter are used. If there is a mechanism for reconnection in concurrency, it
    /// should be overridden. During the period when the owner/generation lock is held, the token
    /// should be checked to prevent old selection events from overwriting new selections.
    ///
    /// @author kongweiguang
    async fn set_ui_selection_cancellable(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端选择更新已取消"));
        }
        self.set_ui_selection(binding, selection, gesture_id).await
    }

    /// Bind the revision of the read snapshot to the newly dragged starting point, to avoid anchoring at old coordinates after output is completed during asynchronous waiting periods.
    ///
    /// The default adapter retains the existing behavior. Directly holding the implementation of
    /// the terminal engine should execute the revision CAS within the same session lock, and mark
    /// the expired gesture token as a tombstone to prevent late Move operations from bypassing the
    /// rejection result. For Move operations involving the same active gesture, it should be set to
    /// None, ensuring that the updated endpoint continues to use the original anchor.
    ///
    /// @author kongweiguang
    async fn set_ui_selection_cancellable_with_revision(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        expected_revision: Option<OutputRevision>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端选择更新已取消"));
        }
        let _ = expected_revision;
        self.set_ui_selection_cancellable(binding, selection, gesture_id, cancellation)
            .await
    }

    /// Use the viewport that generates coordinates to interpret gestures for novice users, so that the snapshots during continuous output can be mapped to the current grid.
    ///
    /// The default adapter continues to use the old binding for the contract; runtimes with a
    /// terminal engine should use the viewport's scroll origin, grid epoch, and endpoint row
    /// witness to verify coordinates within the same state lock. Normal full-screen output can
    /// re-reference the original content, while clips or overrides will reject any guesses.
    ///
    /// @author kongweiguang
    async fn set_ui_selection_cancellable_in_viewport(
        &self,
        binding: UiSessionBinding,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        viewport: SelectionViewport,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端选择更新已取消"));
        }
        let _ = viewport;
        self.set_ui_selection_cancellable(binding, selection, gesture_id, cancellation)
            .await
    }

    /// Bind the currently active grid to the same visible terminal to avoid race conditions between the snapshot boundary and the write operations.
    ///
    /// The adapter must operate during the same session lock when verifying the owner/generation
    /// and updating the selection. Invalidated bindings cannot be reassigned to other sessions. By
    /// default, independent adapters that do not implement this atomic capability will be rejected.
    ///
    /// @author kongweiguang
    async fn select_all_ui(&self, _binding: UiSessionBinding) -> AppResult<()> {
        Err(AppError::unsupported(
            "当前会话服务不支持按可见终端绑定全选",
        ))
    }

    /// Extract the selected text according to the terminal wrapping and wide-character rules.
    ///
    /// @author kongweiguang
    async fn selected_text(&self, session_id: SessionId) -> AppResult<Option<String>>;

    /// Use visible view binding to read the selected items, thereby preventing late-generated UI copies from affecting the selection across sessions.
    ///
    /// By default, the adapter maintains compatibility with existing implementations. However, the production manager must override these fields, ensuring that they are validated properly for correctness.
    ///
    /// @author kongweiguang
    async fn selected_text_ui(&self, binding: UiSessionBinding) -> AppResult<Option<String>> {
        self.selected_text(binding.session_id).await
    }

    /// By using the visible view binding function, the current terminal screen and the scrollback text can be exported in a read-only mode. The user selection remains unchanged during this process.
    ///
    /// @author kongweiguang
    async fn export_terminal_text_ui(
        &self,
        _binding: UiSessionBinding,
        _max_bytes: usize,
    ) -> AppResult<String> {
        Err(AppError::unsupported(
            "当前会话服务不支持按可见终端绑定导出输出",
        ))
    }

    /// Perform explicit searches within the current screen, including those related to scrollbacks.
    ///
    /// @author kongweiguang
    async fn search(
        &self,
        session_id: SessionId,
        request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult>;

    /// Allow the caller to cancel all historical searches. By default, the adapter can only reliably reject canceled requests. However, in production implementations, canceling during scanning can be supported.
    ///
    /// Keep the old `search` port available for non-migrated callers, to avoid making cancel support a destructive requirement for all independent adapters.
    ///
    /// @author kongweiguang
    async fn search_cancellable(
        &self,
        session_id: SessionId,
        request: TerminalSearchRequest,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalSearchResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端搜索已取消"));
        }
        self.search(session_id, request).await
    }

    /// Bind to the currently visible terminal, perform a new search, and locate the target. Return the revision associated with the viewport scroll atom.
    ///
    /// The regular `search` adapter cannot ensure that operations such as validation, re-search,
    /// and scrolling occur within the same engine lock. Therefore, these operations are denied by
    /// default. Runtimes with this functionality should override this behavior to prevent the UI
    /// from displaying incorrect coordinates.
    ///
    /// @author kongweiguang
    async fn search_ui_cancellable(
        &self,
        _binding: UiSessionBinding,
        _request: UiTerminalSearchRequest,
        cancellation: CancellationToken,
    ) -> AppResult<UiTerminalSearchResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端搜索已取消"));
        }
        Err(AppError::unsupported(
            "当前会话服务不支持按可见终端绑定搜索",
        ))
    }

    /// Perform an explicit reconnection for existing remote sessions; invalid targets should return an error, and no other sessions should be used instead.
    ///
    /// @author kongweiguang
    async fn reconnect(&self, session_id: SessionId) -> AppResult<SessionInfo> {
        self.reconnect_cancellable(session_id, CancellationToken::new())
            .await
    }

    /// Allow the UI to cancel remote reconnection with MCP; the implementing party must clean up the transport/channels that were established before cancellation.
    ///
    /// @author kongweiguang
    async fn reconnect_cancellable(
        &self,
        session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo>;

    /// When explicitly restarting the current session, the user identity of the session remains intact. Adapters that do not implement this lifecycle mechanism will be denied access by default.
    ///
    /// Providing an individual entry point allows the UI to restart the currently running session, without expanding the state contract of MCP reconnect.
    ///
    /// @author kongweiguang
    async fn restart_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("终端服务不支持显式重启会话"))
    }

    /// Query the automatic reconnection status of the current session and the reason for the last disconnection; by default, the adapter returns the idle state.
    ///
    /// @author kongweiguang
    async fn reconnect_status(&self, _session_id: SessionId) -> AppResult<SessionReconnectStatus> {
        Ok(SessionReconnectStatus::default())
    }

    /// Explicitly cancels the background automatic reconnection that is being postponed or initiated; does not close the session or clear the historical content.
    ///
    /// @author kongweiguang
    async fn cancel_auto_reconnect(&self, _session_id: SessionId) -> AppResult<()> {
        Ok(())
    }

    /// Cancel or close the transport, and wait for the sub-process or remote channel to complete cleanup.
    ///
    /// @author kongweiguang
    async fn close(&self, session_id: SessionId) -> AppResult<()>;

    /// Close the session within the absolute deadline provided by the caller, to avoid discarding the ongoing resource cleanup tasks due to external timeouts.
    ///
    /// @author kongweiguang
    async fn close_until(&self, session_id: SessionId, deadline: SessionDeadline) -> AppResult<()>;

    /// All sessions that are still held by the runtime when the application is closed and exits.
    ///
    /// @author kongweiguang
    async fn close_all(&self) -> AppResult<()>;

    /// Subscribe to the latest updates from the merged data, so that repainting can be scheduled without caching excessive UI events.
    ///
    /// @author kongweiguang
    async fn subscribe(&self, session_id: SessionId) -> AppResult<SessionSubscription>;

    /// Serialize each shell command and associate the actual OSC 133 C/D with the request ID. If there is a UI binding, verify the generation again before injection.
    ///
    /// @author kongweiguang
    async fn execute_shell_command(
        &self,
        request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome>;
}

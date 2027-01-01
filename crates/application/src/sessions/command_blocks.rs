//! The OSC 133 command-block supports secure projection of applications. Only those UI updates that include context information are accepted as valid.
//!
//! @author kongweiguang

use std::fmt;
use std::sync::Arc;

use kerminal_domain::commands::NormalizedCommandHistory;
use kerminal_domain::identity::SessionId;
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyAlternates,
};

/// Each running session only retains the latest limited set of commands, preventing long sessions from growing indefinitely.
///
/// @author kongweiguang
pub const COMMAND_BLOCK_RETENTION_LIMIT: usize = 128;

/// The text remains intact, intended only for temporary use in connecting with the UI. The maximum byte limit also prevents any abnormal projections from occupying the session memory for an extended period.
///
/// @author kongweiguang
pub const MAX_COMMAND_BLOCK_TEXT_BYTES: usize = 32 * 1024;

/// The maximum number of queries that can be processed at once is aligned with the budget allocated to each terminal engine. This ensures that UI-related requests do not consume excessive memory resources.
///
/// @author kongweiguang
pub const MAX_COMMAND_BLOCK_OUTPUT_BYTES: usize = 256 * 1024;

/// A single command block maintains its stable identity within the same generation of reconnects.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CommandBlockId {
    pub session_generation: u64,
    pub prompt_epoch: u64,
    pub ordinal: u64,
}

/// The visibility status of the command text; remains unknown until confirmed by a trusted UI.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub enum CommandBlockText {
    Known(String),
    Unknown(CommandBlockTextUnknownReason),
}

impl fmt::Debug for CommandBlockText {
    /// The debug output does not copy the actual command text, thereby preventing the caller from accidentally writing it into the diagnostic logs.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(_) => formatter.write_str("Known(<redacted>)"),
            Self::Unknown(reason) => formatter.debug_tuple("Unknown").field(reason).finish(),
        }
    }
}

/// Stable reasons for when the main text cannot be displayed safely, or cannot be proven to be accurate.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandBlockTextUnknownReason {
    NotCaptured,
    SensitiveOrUnsafe,
    WriteNotAcknowledged,
}

/// The execution status of a command block is determined solely by the real OSC 133 C/D and the session lifecycle.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandBlockState {
    Running,
    Finished { exit_code: Option<i32> },
    Unknown(CommandBlockUnknownReason),
}

/// No stable states were observed when the command was executed, or during any interruptions to the corresponding D or session.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandBlockUnknownReason {
    Superseded,
    Disconnected,
    ReaderFailed,
    WriterFailed,
    Closed,
    Reconnected,
}

/// It only includes the actual command boundaries, optional security UI text, and exit code. Terminal output or prompts are not cached.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandBlock {
    pub id: CommandBlockId,
    pub command: CommandBlockText,
    pub state: CommandBlockState,
}

/// A authoritative bounded snapshot of a single SessionService; subscription events are only responsible for reminding the system to re-read this snapshot.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandBlockSnapshot {
    pub session_id: SessionId,
    pub session_generation: u64,
    pub revision: u64,
    pub blocks: Vec<CommandBlock>,
}

/// The Transcript query only allows retrieval of texts within the boundaries defined by a single command block. It does not utilize the current terminal buffer to attempt further processing.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandBlockOutputIncompleteReason {
    Superseded,
    Closed,
    Disconnected,
    Reconnected,
}

/// The snapshot status is aligned with the OSC 133 lifecycle; both uncaptured and capacity eviction scenarios have explicit consequences.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandBlockOutputState {
    NotCaptured,
    Capturing,
    Complete { exit_code: Option<i32> },
    Incomplete(CommandBlockOutputIncompleteReason),
    Evicted,
}

/// Short-term operation state transcript text; only available through explicit accessors for UI use. The text is always formatted in a masked manner.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct CommandBlockOutputText(Arc<str>);

impl CommandBlockOutputText {
    /// Only those transcription segments that are shorter than the allowed limit are packaged for use by the infrastructure adapter.
    ///
    /// @author kongweiguang
    pub fn from_capture(text: Arc<str>) -> Self {
        Self(text)
    }

    /// Texts that are subject to byte budget restrictions can be shared with parties who explicitly request them by copying the text directly, without any additional copies being created.
    ///
    /// @author kongweiguang
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CommandBlockOutputText {
    /// The transcript may contain credentials from command output. Debug only indicates the existence of these credentials along with their byte size.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandBlockOutputText")
            .field("bytes", &self.0.len())
            .field("text", &"<redacted>")
            .finish()
    }
}

/// The limited transcript queried by the command block identity; the content is not persisted to disk, and any exceeding the budget will result in truncation and expulsion.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct CommandBlockOutputSnapshot {
    pub session_id: SessionId,
    pub block_id: CommandBlockId,
    pub state: CommandBlockOutputState,
    pub capture_revision: Option<u64>,
    pub text: Option<CommandBlockOutputText>,
    pub captured_bytes: usize,
    pub returned_bytes: usize,
    pub truncated: bool,
}

impl fmt::Debug for CommandBlockOutputSnapshot {
    /// Identity and budget information can be used for diagnosis. The Transcript field is not included in the log records, nor is it formatted correctly.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandBlockOutputSnapshot")
            .field("session_id", &self.session_id)
            .field("block_id", &self.block_id)
            .field("state", &self.state)
            .field("capture_revision", &self.capture_revision)
            .field("text", &self.text.as_ref().map(|_| "<redacted>"))
            .field("captured_bytes", &self.captured_bytes)
            .field("returned_bytes", &self.returned_bytes)
            .field("truncated", &self.truncated)
            .finish()
    }
}

/// The visible UI should include the exact command line parameters that were used during the submission process, along with those parameters managed by the user.
///
/// This process only waits briefly in memory for the writer ACK to be associated with OSC 133 C. After confirmation, it enters a bounded runtime snapshot state, without persisting data or writing logs.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct UiTerminalCommandSubmissionRequest {
    pub input: super::UiTerminalInputRequest,
    pub command: String,
}

impl fmt::Debug for UiTerminalCommandSubmissionRequest {
    /// Both the input event text and command text may contain sensitive information. Debug only retains the type identifiers.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UiTerminalCommandSubmissionRequest")
            .field("input", &"<redacted>")
            .field("command", &"<redacted>")
            .finish()
    }
}

/// The UI allows the submission of text in a single line, with a limited length. Additionally, the existing credential filtering rules are still applied.
///
/// @author kongweiguang
pub fn classify_command_block_text(command: &str) -> CommandBlockText {
    if command.len() > MAX_COMMAND_BLOCK_TEXT_BYTES || command.chars().any(char::is_control) {
        return CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe);
    }
    let Ok(normalized) = NormalizedCommandHistory::new(command) else {
        return CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe);
    };
    if normalized.sensitive_skip_reason().is_some() {
        return CommandBlockText::Unknown(CommandBlockTextUnknownReason::SensitiveOrUnsafe);
    }
    CommandBlockText::Known(normalized.command)
}

/// Only those cases where there are no side effects from modifier keys will be recognized as potential text candidates for submission. No guesses are made based on pasted text or screen content.
///
/// @author kongweiguang
pub fn is_plain_command_enter(event: &TerminalInputEvent) -> bool {
    let plain_enter = |key: TerminalKey, phase: KeyPhase, modifiers: InputModifiers| {
        key == TerminalKey::Enter
            && phase == KeyPhase::Press
            && modifiers == InputModifiers::default()
    };
    match event {
        TerminalInputEvent::Key(event) => plain_enter(event.key, event.phase, event.modifiers),
        TerminalInputEvent::KeyWithText {
            event,
            text,
            alternates,
        } => {
            plain_enter(event.key, event.phase, event.modifiers)
                && matches!(text.as_str(), "" | "\r" | "\n")
                && *alternates == TerminalKeyAlternates::default()
        }
        TerminalInputEvent::Text(text) => matches!(text.as_str(), "\r" | "\n" | "\r\n"),
        TerminalInputEvent::Paste(_)
        | TerminalInputEvent::Mouse(_)
        | TerminalInputEvent::Wheel { .. }
        | TerminalInputEvent::Focus(_) => false,
    }
}

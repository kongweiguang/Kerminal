//! The current ability of Shell to edit buffers and create versioned snapshots does not affect the lifecycle of commands.
//!
//! @author kongweiguang

use std::fmt;

use super::{TerminalCommandContextVersion, UiSessionBinding};

/// Shares the same scalar limit as terminal protocol parsing so displayed candidates fit inside real shell snapshots.
pub const SHELL_EDITING_MAX_INPUT_CHARACTERS: usize =
    kerminal_terminal::shell_editing::MAX_SHELL_EDITING_INPUT_CHARACTERS;

/// The maximum number of UTF-8 bytes that can be added at one time. The limit on the number of characters is also determined by this upper limit. Multiple-byte suffixes are subject to this restriction as well.
pub const SHELL_EDITING_MAX_SUFFIX_BYTES: usize = 4_096;

/// The snapshot rejection applies only to currently overly long inputs. The caller will be prompted to shorten the input, and the connection will not be marked as unavailable.
pub const SHELL_EDITING_INPUT_TOO_LONG_CONTEXT: &str = "Shell 当前输入过长，缩短后可恢复命令建议";

/// Only those interactive adapters that are actually installed can provide accurate information about the shell environment. It’s not possible to assume that a POSIX dialect is actually Bash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellEditingShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

/// The read-only editing buffer operates independently from the original OSC command lifecycle. It cannot be considered available during the preparation phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellEditingAvailability {
    Pending,
    Available,
    Unavailable(ShellEditingUnavailableReason),
}

/// Unsupported methods, binding conflicts, and unresolved prompts need to be handled separately to prevent errors from causing unnecessary input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellEditingUnavailableReason {
    Unsupported,
    IntegrationNotObserved,
    KeyBindingConflict,
    PromptNotReady,
    ProbeTimedOut,
    SessionChanged,
}

/// It only indicates the state of the Shell editor after a read-back operation. Projection construction cannot be entered via the screen or UI interface.
///
/// `cursor` is a Unicode scalar offset; `context` and `binding` are used to isolate reconnections
/// and old prompts. The text and table of contents may contain credentials or private paths, so
/// `Debug` does not output them.
#[derive(Clone, Eq, PartialEq)]
pub struct ShellEditingSnapshot {
    pub binding: UiSessionBinding,
    pub context: TerminalCommandContextVersion,
    /// The snapshots successfully received during a particular session are incremented in number; even if the generation of the input snapshots is the same, the old snapshots cannot be reused.
    pub revision: u64,
    pub input: String,
    pub cursor: usize,
    pub cwd: Option<String>,
    pub shell: ShellEditingShell,
    pub shell_version: Option<String>,
    /// “None” means that the current adapter is unable to determine whether the native predictions have been rendered. Unknown results should not be considered as “false”.
    pub shell_prediction_visible: Option<bool>,
}

impl ShellEditingSnapshot {
    /// Only additions at the end of logical lines are allowed. This prevents the Shell cursor index from being interpreted as a byte position, thereby avoiding overwriting user-input.
    ///
    /// @author kongweiguang
    pub fn cursor_at_end(&self) -> bool {
        self.cursor == self.input.chars().count()
    }
}

impl fmt::Debug for ShellEditingSnapshot {
    /// By default, diagnostic tools do not reveal the commands or directories that are being used. The caller must explicitly retrieve these information in order to use the actual content of the command/ directory.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ShellEditingSnapshot")
            .field("binding", &self.binding)
            .field("context", &self.context)
            .field("revision", &self.revision)
            .field("input", &"[redacted]")
            .field("cursor", &self.cursor)
            .field("cwd", &self.cwd.as_ref().map(|_| "[redacted]"))
            .field("shell", &self.shell)
            .field("shell_version", &self.shell_version)
            .field("shell_prediction_visible", &self.shell_prediction_visible)
            .finish()
    }
}

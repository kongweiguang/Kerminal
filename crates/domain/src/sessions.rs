//! Domain types for terminal sessions.
//!
//! This describes only session identity, target, owner, and lifecycle; it holds no window, PTY, or SSH resources.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use crate::identity::{AgentSessionId, HostId, PaneId, SessionId, TabId};

pub use crate::files::ContainerRuntime;
pub mod lifecycle;
pub mod ssh_command;
pub use lifecycle::{SessionLifecycleEvent, SessionLifecycleTransitionError};
pub use ssh_command::SshInitialCommand;

/// Terminal cell and optional pixel dimensions.
///
/// @author kongweiguang
/// Keeps column/row dimensions non-zero, preventing the PTY and emulation grid from entering an invalid state when the window is minimized.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TerminalSize {
    columns: u16,
    rows: u16,
    pixel_width: u16,
    pixel_height: u16,
}

impl TerminalSize {
    /// Validates and creates terminal dimensions; pixel dimensions may be zero because some PTY transports do not support pixel metrics.
    ///
    /// @author kongweiguang
    pub fn new(
        columns: u16,
        rows: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> Result<Self, TerminalSizeError> {
        if columns == 0 || rows == 0 {
            return Err(TerminalSizeError);
        }
        Ok(Self {
            columns,
            rows,
            pixel_width,
            pixel_height,
        })
    }

    /// Provides the grid column count, so PTY resize and terminal rendering share the same dimension source.
    ///
    /// @author kongweiguang
    pub const fn columns(self) -> u16 {
        self.columns
    }

    /// Provides the grid row count, preventing callers from bypassing the non-zero dimension check.
    ///
    /// @author kongweiguang
    pub const fn rows(self) -> u16 {
        self.rows
    }

    /// Provides the pixel width; zero means the transport did not provide pixel precision.
    ///
    /// @author kongweiguang
    pub const fn pixel_width(self) -> u16 {
        self.pixel_width
    }

    /// Provides the pixel height; zero means the transport did not provide pixel precision.
    ///
    /// @author kongweiguang
    pub const fn pixel_height(self) -> u16 {
        self.pixel_height
    }
}

impl Default for TerminalSize {
    /// Generates an initial grid compatible with most command-line programs, avoiding dependence on the UI window size when the service is created.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

/// Lightweight domain error returned when dimensions are invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSizeError;

impl fmt::Display for TerminalSizeError {
    /// Uses a stable short message to express the domain constraint, avoiding leaking terminal implementation details to the caller layer.
    ///
    /// @author kongweiguang
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("terminal columns and rows must be non-zero")
    }
}

impl std::error::Error for TerminalSizeError {}

/// Who owns the session; the owner decides whether the UI creates a Tab but does not change the terminal connection target.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionOwner {
    Ui { tab_id: TabId, pane_id: PaneId },
    Agent { agent_session_id: AgentSessionId },
    Mcp,
    Service { name: String },
}

/// Full launch arguments for a local command, avoiding collapsing Agent, WSL, and mock CLI into an implicit shell choice.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct LocalSessionTarget {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub working_directory: Option<PathBuf>,
    pub environment: BTreeMap<OsString, OsString>,
}

impl fmt::Debug for LocalSessionTarget {
    /// The environment snapshot is decrypted at launch; diagnostics can only show the count, avoiding upper-layer derived Debug accidentally leaking credentials.
    ///
    /// @author kongweiguang
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalSessionTarget")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("working_directory", &self.working_directory)
            .field("environment_entries", &self.environment.len())
            .finish()
    }
}

/// An SSH connection target keeps only the host reference and optional command, not putting any credentials into the session request.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshSessionTarget {
    pub host_id: HostId,
    /// The request specifies a working directory on the remote; the SSH provider is responsible for rejecting paths that cannot be safely expressed.
    pub working_directory: Option<PathBuf>,
    /// Initial shell text or a structured program invocation; the single enum keeps the two interpretation semantics mutually exclusive.
    pub command: Option<SshInitialCommand>,
}

/// Reserved Telnet transport target; the concrete connection and authentication are implemented by a later infrastructure adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TelnetSessionTarget {
    pub host: String,
    pub port: u16,
}

/// Serial data bits; the values correspond one-to-one with the 5-8 bit fields of common serial drivers.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SerialDataBits {
    Five,
    Six,
    Seven,
    #[default]
    Eight,
}

/// Serial stop bits; does not use a float to express 1.5 bits, avoiding cross-platform driver rounding differences.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SerialStopBits {
    #[default]
    One,
    Two,
}

/// Serial parity mode.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SerialParity {
    #[default]
    None,
    Even,
    Odd,
}

/// Serial flow control mode; Software means XON/XOFF, Hardware means RTS/CTS.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SerialFlowControl {
    #[default]
    None,
    Software,
    Hardware,
}

/// Serial send newline mode is platform-independent, defaulting to a single LF.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SerialLineEnding {
    #[default]
    Lf,
    Cr,
    CrLf,
}

/// Debug display and send options express only user intent, holding no serial resources or triggering actual sending.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SerialDisplayOptions {
    pub hex_view: bool,
    pub hex_send: bool,
    pub show_timestamps: bool,
    pub local_echo: bool,
    pub line_ending: SerialLineEnding,
}

/// `None` means keep the original line state, avoiding accidentally resetting the other line when modifying only one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SerialLineControl {
    pub dtr: Option<bool>,
    pub rts: Option<bool>,
}

/// Serial target and line configuration; preserves existing field semantics and explicitly expresses frozen settings such as 8N1/no flow control.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialSessionTarget {
    pub device: PathBuf,
    pub baud_rate: u32,
    pub data_bits: SerialDataBits,
    pub stop_bits: SerialStopBits,
    pub parity: SerialParity,
    pub flow_control: SerialFlowControl,
}

impl SerialSessionTarget {
    /// Creates a serial target from the frozen configuration: 9600 baud, 8 data bits, 1 stop bit, no parity, and no flow control.
    ///
    /// @author kongweiguang
    pub fn new(device: PathBuf) -> Self {
        Self {
            device,
            baud_rate: 9600,
            data_bits: SerialDataBits::Eight,
            stop_bits: SerialStopBits::One,
            parity: SerialParity::None,
            flow_control: SerialFlowControl::None,
        }
    }
}

/// Reserved container exec target; does not implicitly create or select a local shell.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerSessionTarget {
    /// Optional remote host reference; when absent, it is executed by the local container runtime.
    pub host_id: Option<HostId>,
    /// The runtime type is made explicit, avoiding implicit mixing of Docker and Podman arguments.
    pub runtime: ContainerRuntime,
    pub container_id: String,
    pub command: Vec<OsString>,
}

/// The actual target of the terminal transport, decoupled from session ownership and whether the Tab is shown.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionTarget {
    Local(LocalSessionTarget),
    Ssh(SshSessionTarget),
    Telnet(TelnetSessionTarget),
    Serial(SerialSessionTarget),
    Container(ContainerSessionTarget),
}

/// Process exit result; signal is kept as readable text when it cannot be standardized across platforms.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionExitStatus {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub success: bool,
}

/// Observable lifecycle of the session runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionLifecycle {
    Starting,
    Running,
    Closing,
    Exited,
    Closed,
    Failed,
}

/// Stable session description; multiple views share the same ID and do not rebuild the connection when switching Tabs.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub target: SessionTarget,
    pub owner: SessionOwner,
    pub size: TerminalSize,
    pub lifecycle: SessionLifecycle,
    pub exit_status: Option<SessionExitStatus>,
}

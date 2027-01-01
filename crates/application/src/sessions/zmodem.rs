//! It can be seen that the transmission and user operations of the SSH split pane are displayed.
//!
//! @author kongweiguang

use std::path::PathBuf;

/// The same error context can be used for both session gate and UI purposes. Only automatic focus reports can be discarded silently.
pub const ZMODEM_INPUT_BUSY: &str = "当前终端正在进行 ZMODEM 传输";

/// The direction is determined based on the user’s local machine, which is opposite to the direction in which commands are received or sent from a remote location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZmodemDirection {
    Upload,
    Download,
}

/// Separate the cleanup from the need for reconnection. Only when the protocol confirms that the byte stream is released can the terminal input be restored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZmodemPhase {
    WaitingForSelection,
    Transferring,
    Cancelling,
    Finished,
    Cancelled,
    Failed,
    NeedsReconnect,
}

/// The UI only reads immutable projections, while confirmation and cancellation are still processed serially by the session runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ZmodemStatus {
    pub id: u64,
    pub direction: ZmodemDirection,
    pub phase: ZmodemPhase,
    pub file_name: Option<String>,
    pub bytes: u64,
    pub total: Option<u64>,
    pub completed: u32,
    pub error: Option<&'static str>,
    pub save_directory: Option<PathBuf>,
}

/// File permissions only come from the corresponding split pane selector. The protocol text itself cannot be used to grant access rights to local paths.
#[derive(Debug)]
pub enum ZmodemDecision {
    Upload(Vec<PathBuf>),
    Download(PathBuf),
    Cancel,
    Dismiss,
}

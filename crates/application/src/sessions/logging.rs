//! The use case port of the terminal's original output logs and its masking status.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, OnceLock},
    time::Instant,
};

use async_trait::async_trait;
use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{AppResult, sessions::SessionService};

/// Use a set of legacy-compatible rules to handle MCP snapshots and file logs, ensuring that there are no masking differences between the two output paths.
pub fn redact_terminal_text(input: &str) -> (Zeroizing<String>, bool) {
    let assigned = Zeroizing::new(
        secret_assignment_regex()
            .replace_all(input, |captures: &regex::Captures<'_>| {
                format!("{}=[已脱敏]", &captures[1])
            })
            .into_owned(),
    );
    let bearer = Zeroizing::new(
        bearer_regex()
            .replace_all(&assigned, "${1}[已脱敏]")
            .into_owned(),
    );
    let redacted = Zeroizing::new(
        api_key_regex()
            .replace_all(&bearer, |captures: &regex::Captures<'_>| {
                format!("{}[已脱敏:api-key]{}", &captures[1], &captures[3])
            })
            .into_owned(),
    );
    let changed = redacted.as_str() != input;
    (redacted, changed)
}

/// Uses a cached version of the credentials configuration, ensuring that the shared masked hot paths are not recompiled with the same regular expressions.
fn secret_assignment_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r#"(?i)\b(api[_-]?key|token|password|passwd|secret)\b\s*[:=]\s*["']?[^\s"']+"#)
            .expect("legacy terminal credential assignment pattern is valid")
    })
}

/// Cache the old version of the Bearer token mechanism, ensuring that its behavior is completely compatible with MCP and logging mechanisms.
fn bearer_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\b(bearer\s+)[a-z0-9._~+/\-=]{10,}")
            .expect("legacy terminal bearer pattern is valid")
    })
}

/// Cache the old version of the sk-key format, and retain the separators between characters. This helps prevent accidental modification of text on adjacent terminals.
fn api_key_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)(^|\\[rnt]|[^A-Za-z0-9_-])(sk-[A-Za-z0-9_-]{10,})([^A-Za-z0-9_-]|$)")
            .expect("legacy terminal API-key pattern is valid")
    })
}

/// The recording format defaults to plain text, to prevent existing callers from inadvertently changing the file and contract status.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionLogFormat {
    #[default]
    PlainText,
    AsciicastV2,
}

/// When creating logs, the session's own stable metadata is used, and old scrollbacks are not considered as new output for replay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLogStartRequest {
    pub session_id: SessionId,
    /// Optional readable terminal/host headers (e.g., `172.16.40.21 (root)` or `PowerShell 7`). These headers are used to add anonymization information for easier identification in lists.
    pub title: Option<String>,
    pub shell: String,
    pub cwd: Option<String>,
    pub format: SessionLogFormat,
    pub initial_size: Option<TerminalSize>,
}

/// The replay only exposes the metadata required for the v2 standard header, avoiding reliance on internal state at the writing side.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsciicastHeader {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The output frames retain their relative timing and text content, allowing for read-only playback.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AsciicastEvent {
    pub elapsed_seconds: f64,
    pub text: String,
}

/// The results of bounded reading explicitly indicate any truncations that may have occurred. Therefore, the caller cannot misinterpret some of the played content as being part of a complete recording.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AsciicastRecording {
    pub header: AsciicastHeader,
    pub events: Vec<AsciicastEvent>,
    pub truncated: bool,
}

/// Align the status fields in the legacy terminal.log file, and clearly indicate any truncations caused by write failures.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLogState {
    pub active: bool,
    pub path: Option<String>,
    pub started_at: Option<String>,
    pub bytes_written: u64,
    #[serde(default, skip_serializing_if = "is_plain_text")]
    pub format: SessionLogFormat,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_missing_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<SessionLogFailureReason>,
}

/// When recording the reasons for pipeline failures, only stable enum values are used. OS errors, file paths, and other relevant information are not included in the MCP report.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionLogFailureReason {
    QueueFull,
    SequenceGap,
    WriterIo,
    WriterStopped,
    Shutdown,
    RedactionSafetyLimit,
}

/// The PTY reader can determine whether a particular original output has been placed in the controlled queue, without waiting for disk operations to complete.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputRecordResult {
    Ignored,
    Queued,
    Failed {
        first_missing_sequence: u64,
        reason: SessionLogFailureReason,
    },
}

/// Persistent storage of terminal logs or recording metadata. The data is only accessed when the user explicitly selects to view it.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLogRecord {
    /// The unique file name within the directory (without the path separator, to prevent any potential path traversal issues).
    pub file_name: String,
    /// The readable terminal/host name read from the file header (e.g., `172.16.40.21 (root)` or `PowerShell 7`). In some cases, the old file may contain empty values.
    pub title: Option<String>,
    /// It represents the absolute file path that can be used by the built-in editor for copying paths.
    pub path: String,
    /// File format (`.log` or `.cast`).
    pub format: SessionLogFormat,
    /// “true” indicates that the snapshot is exported by the current terminal (`export-`), while “false” indicates real-time session recording (`session-`).
    pub exported: bool,
    /// `true` indicates an active writer is currently appending to this file.
    pub active: bool,
    /// The session ID of the active recording, used to directly stop the recording in the list.
    pub active_session_id: Option<SessionId>,
    /// The number of bytes of the file currently being processed.
    pub bytes: u64,
    /// The Unix timestamp has been recently updated to be in seconds, allowing for sorting and display in reverse order.
    pub modified_unix_secs: u64,
}

/// This command allows you to export the entire buffer content of the current terminal into a masked plain-text file.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLogExportRequest {
    pub session_id: SessionId,
    pub title: String,
    pub shell: String,
    pub cwd: Option<String>,
    pub content: String,
}

/// The file log is stored on this port. When making business calls, it’s essential to explicitly provide the SessionId.
#[async_trait]
pub trait SessionLogRepository: Send + Sync + 'static {
    /// Idempotent to start the current session's logs; repeated starts will return the existing state.
    async fn start(
        &self,
        cancellation: CancellationToken,
        request: SessionLogStartRequest,
    ) -> AppResult<SessionLogState>;

    /// Empty the ordered output queue, refresh the files, and terminate the recording.
    async fn stop(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState>;

    /// Only the status is queried; when logging is not enabled, it returns the same “inactive” status as in earlier versions.
    async fn state(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState>;

    /// List all `.log` / `.cast` files in the recording directory, and merge the current active recording status.
    ///
    /// @author kongweiguang
    async fn list_records(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<SessionLogRecord>> {
        Err(crate::AppError::unsupported(
            "当前构建未启用录制记录列表能力",
        ))
    }

    /// Delete a single completed recording or exported file. Recordings that are still in progress must be stopped before deletion can occur.
    ///
    /// @author kongweiguang
    async fn delete_record(
        &self,
        _cancellation: CancellationToken,
        _file_name: String,
    ) -> AppResult<()> {
        Err(crate::AppError::unsupported(
            "当前构建未启用删除录制记录能力",
        ))
    }

    /// Export the current terminal’s masked text snapshot to the same recording directory at once, for easier unified viewing and management.
    ///
    /// @author kongweiguang
    async fn export_snapshot(
        &self,
        _cancellation: CancellationToken,
        _request: SessionLogExportRequest,
    ) -> AppResult<SessionLogRecord> {
        Err(crate::AppError::unsupported(
            "当前构建未启用终端输出导出能力",
        ))
    }
}

/// It’s a lightweight synchronization interface for the original PTY reader. The implementation must be bounded and nonblocking in nature; no backpressure should be applied during terminal consumption.
#[async_trait]
pub trait SessionOutputRecorder: Send + Sync + 'static {
    /// Queues the original bytes just read based on the reader sequence. Data is not reconstructed from UI or terminal snapshots.
    fn try_record_output(
        &self,
        session_id: &SessionId,
        sequence: u64,
        bytes: &[u8],
    ) -> OutputRecordResult;

    /// Empty and join the writer before session close; the timeout value is provided by the caller as an absolute deadline.
    async fn finish_session(
        &self,
        session_id: &SessionId,
        deadline: Instant,
    ) -> AppResult<SessionLogState>;

    /// When the application closes, all writers should be stopped. Additionally, applications that fail to close within the specified deadline should not be allowed to exit the system.
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()>;
}

/// Provide use cases for logging start/stop/state that can be shared between MCP and UI, without exposing the infrastructure path concatenation.
#[derive(Clone)]
pub struct SessionLogService {
    repository: Arc<dyn SessionLogRepository>,
}

impl SessionLogState {
    /// Construct the unenabled state in the old contract to ensure that the stop/state does not falsely report active files.
    pub const fn inactive() -> Self {
        Self {
            active: false,
            path: None,
            started_at: None,
            bytes_written: 0,
            format: SessionLogFormat::PlainText,
            truncated: false,
            first_missing_sequence: None,
            failure_reason: None,
        }
    }
}

/// The default format is omitted in the old JSON format. The new recording format explicitly indicates the required format to the caller.
fn is_plain_text(format: &SessionLogFormat) -> bool {
    *format == SessionLogFormat::PlainText
}

/// The false value retains the four-field structure of the old MCP state object. These fields are only made available for diagnostic purposes during actual truncation events.
fn is_false(value: &bool) -> bool {
    !value
}

impl SessionLogService {
    /// Inject the actual session directory adapter to avoid creating files directly by use cases or speculating the user’s log root path.
    pub fn new(repository: Arc<dyn SessionLogRepository>) -> Self {
        Self { repository }
    }

    /// Start the session log; the calling layer must first confirm that this SessionId falls within the scope of the current operation.
    pub async fn start(
        &self,
        cancellation: CancellationToken,
        request: SessionLogStartRequest,
    ) -> AppResult<SessionLogState> {
        self.repository.start(cancellation, request).await
    }

    /// After stopping, it is required that the adapter flushes any queued raw outputs before returning to its final state.
    pub async fn stop(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState> {
        self.repository.stop(cancellation, session_id).await
    }

    /// The query operation itself does not create log files, nor does it read from or write to the rolling buffer.
    pub async fn state(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState> {
        self.repository.state(cancellation, session_id).await
    }

    /// The list shows historical recording and export records. Recordings are sorted in chronological order, with the most recent ones placed at the top.
    ///
    /// @author kongweiguang
    pub async fn list_records(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<SessionLogRecord>> {
        self.repository.list_records(cancellation).await
    }

    /// It allows safe deletion of individual historical recordings or exported files. Path traversal is prohibited, and files that are currently being recorded cannot be deleted.
    ///
    /// @author kongweiguang
    pub async fn delete_record(
        &self,
        cancellation: CancellationToken,
        file_name: String,
    ) -> AppResult<()> {
        self.repository.delete_record(cancellation, file_name).await
    }

    /// Export the content of the current terminal to the same recording directory. This will generate new file records that can be opened or accessed immediately.
    ///
    /// @author kongweiguang
    pub async fn export_snapshot(
        &self,
        cancellation: CancellationToken,
        request: SessionLogExportRequest,
    ) -> AppResult<SessionLogRecord> {
        self.repository.export_snapshot(cancellation, request).await
    }

    /// It can be seen that the log targets using the shared SessionService are still listed in the runtime registry.
    pub async fn ensure_session_exists(
        sessions: &dyn SessionService,
        session_id: &SessionId,
    ) -> AppResult<()> {
        sessions
            .list(Default::default())
            .await?
            .into_iter()
            .find(|session| &session.session_id == session_id)
            .map(|_| ())
            .ok_or_else(|| crate::AppError::not_found("终端会话不存在"))
    }
}

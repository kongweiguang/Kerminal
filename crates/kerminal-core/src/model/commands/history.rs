//! Recording rules and query conditions for command history.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::model::identity::{HostId, PaneId, SessionId, TabId};

const MAX_COMMAND_CHARS: usize = 4_000;
const MAX_ID_CHARS: usize = 160;
const MAX_PATH_CHARS: usize = 1_000;
const MAX_SHELL_CHARS: usize = 400;

/// Whether a command enters the execution chain from the terminal, a snippet, a workflow, or an internal tool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandHistorySource {
    #[default]
    User,
    Snippet,
    Workflow,
    Broadcast,
    Tool,
}

/// Target protocol for executing the command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandHistoryTarget {
    #[default]
    Local,
    Ssh,
    Telnet,
    Serial,
    #[serde(rename = "dockerContainer")]
    Container,
}

/// A single redacted command history record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHistoryEntry {
    pub id: String,
    pub command: String,
    pub source: CommandHistorySource,
    pub target: CommandHistoryTarget,
    pub session_id: Option<SessionId>,
    pub pane_id: Option<PaneId>,
    pub tab_id: Option<TabId>,
    pub profile_id: Option<String>,
    pub remote_host_id: Option<HostId>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
    pub created_at: String,
}

/// Filter conditions that can be combined when querying history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHistoryListRequest {
    pub query: Option<String>,
    pub source: Option<CommandHistorySource>,
    pub target: Option<CommandHistoryTarget>,
    pub pane_id: Option<PaneId>,
    pub remote_host_id: Option<HostId>,
    pub session_id: Option<SessionId>,
    pub limit: Option<usize>,
}

/// The record request keeps `record=false` because user and session preferences need to block persistence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHistoryRecordRequest {
    pub command: String,
    pub source: CommandHistorySource,
    pub target: CommandHistoryTarget,
    pub record: Option<bool>,
    pub session_id: Option<SessionId>,
    pub pane_id: Option<PaneId>,
    pub tab_id: Option<TabId>,
    pub profile_id: Option<String>,
    pub remote_host_id: Option<HostId>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
}

/// The record operation distinguishes written entries from policy-skipped ones; callers must not treat a skip as persistence success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHistoryRecordResult {
    pub recorded: bool,
    pub entry: Option<CommandHistoryEntry>,
    pub skip_reason: Option<String>,
}

/// A normalized history write value that complies with the recording policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedCommandHistory {
    pub command: String,
}

/// Rejects writes when history fields exceed limits or the command is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandHistoryValidationError {
    EmptyCommand,
    CommandTooLong,
    ContextTooLong,
}

impl NormalizedCommandHistory {
    /// Normalizes CRLF and CR to LF, so history search is unaffected by the terminal platform's newlines.
    pub fn new(command: &str) -> Result<Self, CommandHistoryValidationError> {
        let command = command.replace("\r\n", "\n").replace('\r', "\n");
        let command = command.trim().to_owned();
        if command.is_empty() {
            return Err(CommandHistoryValidationError::EmptyCommand);
        }
        if command.chars().count() > MAX_COMMAND_CHARS {
            return Err(CommandHistoryValidationError::CommandTooLong);
        }
        Ok(Self { command })
    }

    /// Skips sensitive credential commands before any storage call, preventing the database from becoming a copy of secrets.
    pub fn sensitive_skip_reason(&self) -> Option<&'static str> {
        let lower = self.command.to_ascii_lowercase();
        let markers = [
            "password",
            "passwd",
            "api_key",
            "apikey",
            "access_token",
            "auth_token",
            "secret",
            "private_key",
            "authorization:",
            "bearer ",
            "-----begin",
            "ssh-rsa ",
            "id_rsa",
            "id_ed25519",
        ];
        markers
            .iter()
            .any(|marker| lower.contains(marker))
            .then_some("命令包含疑似凭据内容，已跳过历史记录")
    }
}

/// Checks optional context field lengths, preventing corrupted or unusual requests from inflating stored records.
pub fn validate_history_context(
    cwd: Option<&str>,
    shell: Option<&str>,
    ids: &[Option<&str>],
) -> Result<(), CommandHistoryValidationError> {
    if cwd.is_some_and(|value| value.chars().count() > MAX_PATH_CHARS)
        || shell.is_some_and(|value| value.chars().count() > MAX_SHELL_CHARS)
        || ids
            .iter()
            .flatten()
            .any(|value| value.chars().count() > MAX_ID_CHARS)
    {
        return Err(CommandHistoryValidationError::ContextTooLong);
    }
    Ok(())
}

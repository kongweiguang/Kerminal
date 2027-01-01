//! Stable paths, revisions, and startup recovery state for file-based configuration documents.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Business documents supported by the current file-based configuration; the enum whitelist prevents the repository from writing arbitrary paths into the config root.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ConfigDocumentPath {
    Settings,
    Profile(String),
    HostGroups,
    Host(String),
    Snippet(String),
    Workflow(String),
}

/// File names are limited by the current disk layout; generic domain IDs stay opaque and are not rewritten in this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPathError {
    EmptyId,
    InvalidId,
    ReservedHostId,
}

/// The SHA-256 revision is passed as opaque text, preventing the UI from making its own guesses about the on-disk concurrency policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigRevision(String);

/// Read configuration snapshot; the revision is bound to the original bytes, not a re-serialized TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigDocument {
    pub path: ConfigDocumentPath,
    pub revision: ConfigRevision,
    pub source: String,
}

/// Process-level access mode when startup discovers a repairable configuration anomaly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfigurationMode {
    ReadWrite,
    ReadOnlyRecovery,
}

/// The corruption reason exposes only the category and location, not carrying the raw TOML, field values, or credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfigurationIssueKind {
    MalformedToml,
    UnsupportedSchema,
    Unreadable,
}

/// A safely displayable relative configuration diagnostic; the path is made of files already enumerated under the root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationIssue {
    pub relative_path: String,
    pub kind: ConfigurationIssueKind,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

/// The initialization state must be enforced by the repository in addition to the UI disabling writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationRecoveryState {
    pub mode: ConfigurationMode,
    pub issues: Vec<ConfigurationIssue>,
}

/// The local startup profile of the current schema 1; unknown fields are still preserved by the raw TOML text repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalProfile {
    pub id: String,
    pub name: String,
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub is_default: bool,
    pub sidebar_group_id: Option<String>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

impl ConfigDocumentPath {
    /// Allows only known directories and extensions of the current file-based configuration, avoiding relative-path escapes.
    pub fn relative_path(&self) -> Result<PathBuf, ConfigPathError> {
        match self {
            Self::Settings => Ok(PathBuf::from("settings.toml")),
            Self::Profile(id) => {
                Ok(PathBuf::from("profiles").join(format!("{}.toml", file_id(id, false)?)))
            }
            Self::HostGroups => Ok(PathBuf::from("hosts").join("groups.toml")),
            Self::Host(id) => {
                Ok(PathBuf::from("hosts").join(format!("{}.toml", file_id(id, true)?)))
            }
            Self::Snippet(id) => {
                Ok(PathBuf::from("snippets").join(format!("{}.toml", file_id(id, false)?)))
            }
            Self::Workflow(id) => {
                Ok(PathBuf::from("workflows").join(format!("{}.toml", file_id(id, false)?)))
            }
        }
    }
}

/// Preserves the file-name character set and rejects reserved names case-insensitively, avoiding overwriting a group document on Windows.
///
/// @author kongweiguang
fn file_id(value: &str, host_id: bool) -> Result<&str, ConfigPathError> {
    if value.is_empty() {
        return Err(ConfigPathError::EmptyId);
    }
    if value == "."
        || value == ".."
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(ConfigPathError::InvalidId);
    }
    if host_id && value.eq_ignore_ascii_case("groups") {
        return Err(ConfigPathError::ReservedHostId);
    }
    Ok(value)
}

impl ConfigRevision {
    /// Generates a revision from the configuration repository; the caller can only hold it and submit it as-is on the next write.
    pub fn from_sha256(hex_digest: String) -> Self {
        Self(hex_digest)
    }

    /// Returns the opaque revision text, used for compare-and-swap saving.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

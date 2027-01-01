//! Standalone terminal primitives (`DomainError`, `SessionId`, `TerminalSize`, `TerminalSizeError`)
//! so `kerminal-terminal` stays a pure leaf crate with zero workspace dependencies.
//!
//! @author kongweiguang

use std::fmt::{Display, Formatter};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Records only the error category, not the original ID that may contain sensitive information.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DomainError {
    /// The identifier is empty.
    EmptyIdentity,
    /// The identifier contains control characters; file-name restrictions are enforced separately by the concrete storage adapter.
    UnsafeIdentity,
}

impl Display for DomainError {
    /// Uses stable text that does not contain the original ID, avoiding leaking input content when validation fails.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::EmptyIdentity => "标识不能为空",
            Self::UnsafeIdentity => "标识不能包含控制字符",
        })
    }
}

impl std::error::Error for DomainError {}

/// An opaque stable identifier that is safe to use as one storage path component.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SessionId(String);

impl SessionId {
    /// New entities use UUID to generate stable identifiers; reading old identifiers is not bound to UUID format, preserving on-disk compatibility.
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// Parses a persisted opaque identifier, rejecting only empty values and control characters; path safety is handled by storage adapter encoding.
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        if value.is_empty() {
            return Err(DomainError::EmptyIdentity);
        }
        if value.chars().any(char::is_control) {
            return Err(DomainError::UnsafeIdentity);
        }
        Ok(Self(value.to_owned()))
    }

    /// Returns the persisted identifier as-is, avoiding repeated normalization at UI, MCP, and repository boundaries.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for SessionId {
    /// New entities create a new identifier by default; a fixed empty value cannot represent an unassigned ID.
    fn default() -> Self {
        Self::new()
    }
}

impl Display for SessionId {
    /// Only formats the raw identifier; callers should avoid splicing it directly into filesystem paths.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for SessionId {
    /// Continues to serialize as the historical plain string form, compatible with existing JSON data such as workspace v3.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SessionId {
    /// Re-runs lightweight invariant validation on deserialize, but does not guess the format or semantics of an old identifier.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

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

impl Display for TerminalSizeError {
    /// Uses a stable short message to express the domain constraint, avoiding leaking terminal implementation details to the caller layer.
    ///
    /// @author kongweiguang
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("terminal columns and rows must be non-zero")
    }
}

impl std::error::Error for TerminalSizeError {}

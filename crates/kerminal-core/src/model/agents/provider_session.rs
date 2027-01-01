//! Provider's own recovery info; it is compatibility metadata for AgentSession and does not create a separate lifecycle aggregate.
//!
//! @author kongweiguang

use std::{error::Error, fmt};

use serde::{Deserialize, Serialize};

use super::AgentProvider;

/// Domain constraint error for provider files, not misreported as an AgentSession schema error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentProviderSessionError {
    UnsupportedSchemaVersion(u32),
}

impl fmt::Display for AgentProviderSessionError {
    /// Provides stable error text that excludes the provider command or session identifier.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion(version) => {
                write!(formatter, "不支持 Agent provider schema 版本 {version}")
            }
        }
    }
}

impl Error for AgentProviderSessionError {}

/// Current value object for persisted Agent provider metadata.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentProviderSession {
    /// Current provider file schema, fixed at 1.
    pub schema_version: u32,
    /// Must be the same provider as the owning AgentSession.
    pub provider: AgentProvider,
    /// Provider's own session identifier; stays absent when missing rather than being inferred from other fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    /// Provider's own explicit resume command; the resume-capability policy is validated by the application layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
    /// Whether the current provider declares support for explicit resume.
    pub resume_supported: bool,
    /// Time of the most recent resume; historical files missing this value still keep None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_resume_at: Option<String>,
}

impl fmt::Debug for AgentProviderSession {
    /// Provider commands and session identifiers may contain user data; debug output exposes only presence and stable enums.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentProviderSession")
            .field("schema_version", &self.schema_version)
            .field("provider", &self.provider)
            .field(
                "provider_session_id",
                &self.provider_session_id.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "resume_command",
                &self.resume_command.as_ref().map(|_| "<redacted>"),
            )
            .field("resume_supported", &self.resume_supported)
            .field(
                "last_resume_at",
                &self.last_resume_at.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl AgentProviderSession {
    /// Accepts only the current persisted format, preventing new versions from silently rewriting an unrecognized provider schema.
    pub fn validate(&self) -> Result<(), AgentProviderSessionError> {
        if self.schema_version != 1 {
            return Err(AgentProviderSessionError::UnsupportedSchemaVersion(
                self.schema_version,
            ));
        }
        Ok(())
    }
}

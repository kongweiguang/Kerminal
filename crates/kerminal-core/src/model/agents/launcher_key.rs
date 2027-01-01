//! Stable identity value object for an Agent Launcher.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use super::{AgentDomainError, AgentProvider};

/// Identifies a built-in Agent or one saved Custom definition.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct AgentLauncherKey(String);

impl AgentLauncherKey {
    /// Validates that launcher identity matches provider, preventing multiple Custom sessions from sharing history just because their providers match.
    pub fn new(
        value: impl Into<String>,
        provider: AgentProvider,
    ) -> Result<Self, AgentDomainError> {
        let value = value.into();
        let valid = match provider {
            AgentProvider::Codex => value == "builtin:codex",
            AgentProvider::Claude => value == "builtin:claude",
            AgentProvider::Pi => value == "builtin:pi",
            AgentProvider::Custom => value.strip_prefix("custom:").is_some_and(is_canonical_uuid),
        };
        if valid {
            Ok(Self(value))
        } else {
            Err(AgentDomainError::InvalidLauncherKey)
        }
    }

    /// Builds the stable built-in launcher key corresponding to a provider.
    pub fn builtin(provider: AgentProvider) -> Result<Self, AgentDomainError> {
        let value = match provider {
            AgentProvider::Codex => "builtin:codex",
            AgentProvider::Claude => "builtin:claude",
            AgentProvider::Pi => "builtin:pi",
            AgentProvider::Custom => return Err(AgentDomainError::InvalidLauncherKey),
        };
        Ok(Self(value.to_owned()))
    }

    /// Returns the stable key used for storage and cross-process configuration.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Accepts only canonical UUID character forms, avoiding a second ID convention for Custom configuration.
fn is_canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

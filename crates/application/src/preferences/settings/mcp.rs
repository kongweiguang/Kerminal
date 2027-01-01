//! MCP listening settings and a non-secret, persistent contract.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{AppError, AppResult};

/// Controls the actual listening range; the local agent always accesses the same service via the loopback address.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum McpBindMode {
    #[default]
    Loopback,
    Lan,
}

/// Only the Vault references should be retained. The local network token information should not be included in the regular configuration files.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct McpSettings {
    pub bind_mode: McpBindMode,
    pub port: u16,
    pub token_ref: Option<String>,
    /// The next startup intention that is determined based on user manual activation/deactivation actions. Agents start up when needed, without modifying this intention.
    #[serde(default)]
    pub auto_start: bool,
}

impl Default for McpSettings {
    /// When old files are missing certain sections, the existing local entries remain intact. Tokens are not generated during the reading process.
    fn default() -> Self {
        Self {
            bind_mode: McpBindMode::Loopback,
            port: 37657,
            token_ref: None,
            auto_start: false,
        }
    }
}

impl McpSettings {
    /// The user-defined port must be a valid listening port. The value zero is only used for internal temporary testing purposes.
    pub fn validated(self) -> AppResult<Self> {
        if self.port == 0 {
            return Err(AppError::invalid("MCP 端口需要在 1 到 65535 之间"));
        }
        if self
            .token_ref
            .as_ref()
            .is_some_and(|reference| reference != crate::mcp_runtime::MCP_TOKEN_REFERENCE)
        {
            return Err(AppError::invalid("MCP 令牌引用无效"));
        }
        if self.bind_mode == McpBindMode::Lan && self.token_ref.is_none() {
            return Err(AppError::invalid("局域网 MCP 需要已保存的访问令牌"));
        }
        Ok(self)
    }
}

//! Domain model and state constraints for external Agent sessions.
//!
//! @author kongweiguang

mod launcher_key;
mod permission_mode;
mod provider_session;
mod session;
mod target_binding;
mod types;

pub use launcher_key::AgentLauncherKey;
pub use permission_mode::AgentLaunchPermissionMode;
pub use provider_session::{AgentProviderSession, AgentProviderSessionError};
pub use session::{AgentSession, AgentSessionLaunch, AgentSessionStatus};
pub use target_binding::{AgentTargetBinding, AgentTargetLiveStatus};
pub use types::{AgentDomainError, AgentProvider, AgentSessionScope};

use crate::model::identity::AgentSessionId;

/// Derives an Agent-specific entry from the validated global MCP base address.
///
/// Provider config, context files, and HTTP server routes must use the same format; centralizing it here
/// avoids each write site assembling its own string and connecting the CLI to the global endpoint, bypassing session target isolation.
///
/// @author kongweiguang
pub fn agent_mcp_endpoint(base: &str, agent_session_id: &AgentSessionId) -> String {
    format!(
        "{}/agents/{}",
        base.trim_end_matches('/'),
        agent_session_id.as_str()
    )
}

//! Permission modes for the Agent CLI and compatibility rules for reusing historical sessions.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use super::{AgentProvider, AgentSessionLaunch};

/// Permission mode used when an Agent session actually launches; new modes stay compatible with the main branch's argv flags.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentLaunchPermissionMode {
    /// No extra skip-approval argument was applied.
    #[default]
    Default,
    /// Codex or Claude launch arguments explicitly skip the corresponding permission approval.
    SkipPermissions,
}

impl AgentLaunchPermissionMode {
    /// main defaults to full-permission for Codex and Claude; other CLIs keep their command unchanged.
    pub const fn default_for(provider: AgentProvider) -> Self {
        match provider {
            AgentProvider::Codex | AgentProvider::Claude => Self::SkipPermissions,
            AgentProvider::Pi | AgentProvider::Custom => Self::Default,
        }
    }

    /// Infers the mode from the actual argv, consistent with main's restore filtering when an old session has no explicit field.
    pub fn from_launch(provider: AgentProvider, launch: &AgentSessionLaunch) -> Self {
        let flag = match provider {
            AgentProvider::Codex => "--dangerously-bypass-approvals-and-sandbox",
            AgentProvider::Claude => "--dangerously-skip-permissions",
            AgentProvider::Pi | AgentProvider::Custom => return Self::Default,
        };
        if launch.args.iter().any(|argument| argument == flag) {
            Self::SkipPermissions
        } else {
            Self::Default
        }
    }

    /// A full-permission entry may continue an old standard-permission session of the same launcher, but permission is never reused for a reverse upgrade.
    pub const fn can_reuse(self, stored: Self) -> bool {
        !matches!((self, stored), (Self::Default, Self::SkipPermissions))
    }
}

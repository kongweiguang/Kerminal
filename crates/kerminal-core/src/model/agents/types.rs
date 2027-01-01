//! Agent provider, access scope, and domain errors.
//!
//! @author kongweiguang

use std::{error::Error, fmt};

use crate::model::identity::TabId;
use serde::{Deserialize, Serialize};

/// Providers a managed Agent session can launch; Custom command snapshots are provided by the launch request.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum AgentProvider {
    /// OpenAI Codex CLI。
    Codex,
    /// Claude Code CLI。
    Claude,
    /// Pi coding agent CLI。
    Pi,
    /// Command-line Agent configured by the user.
    Custom,
}

impl AgentProvider {
    /// Returns a stable provider identifier so configuration and history can be reused across versions.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Pi => "pi",
            Self::Custom => "custom",
        }
    }

    /// Parses a provider from a stable identifier in config or history files; unknown values must fail explicitly.
    pub fn parse(value: &str) -> Result<Self, AgentDomainError> {
        match value {
            "codex" => Ok(Self::Codex),
            "claude" => Ok(Self::Claude),
            "pi" => Ok(Self::Pi),
            "custom" => Ok(Self::Custom),
            _ => Err(AgentDomainError::UnknownProvider(value.to_owned())),
        }
    }
}

/// Persisted ownership is used only to distinguish right-column Agent history; the Agent's run permission is always the whole workspace.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum AgentSessionScope {
    /// Tab where the right-column session was created, not a tool access restriction.
    Tab {
        /// Stable Tab identifier owning the session.
        #[serde(rename = "tabId")]
        tab_id: TabId,
    },
    /// Global ownership for sessions not bound to a Tab or external sessions.
    Global,
}

impl AgentSessionScope {
    /// Always keeps history ownership separate from global tool access, preventing a Tab record from accidentally narrowing MCP capabilities.
    pub const fn effective_access(&self) -> Self {
        Self::Global
    }

    /// Returns the Tab ownership id; global ownership has no Tab id.
    pub fn tab_id(&self) -> Option<&TabId> {
        match self {
            Self::Tab { tab_id } => Some(tab_id),
            Self::Global => None,
        }
    }
}

/// Recoverable domain errors in the Agent lifecycle, independent of the application layer or filesystem implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentDomainError {
    /// The provider identifier is not in the currently supported set.
    UnknownProvider(String),
    /// The launcher key does not match the provider or does not meet the stable format.
    InvalidLauncherKey,
    /// The launch snapshot is missing an executable command or working directory.
    InvalidLaunchSpec(&'static str),
    /// The historical session title is empty.
    EmptyTitle,
    /// The session path is empty, so a recoverable managed workspace cannot be established.
    EmptyWorkspacePath,
    /// An older target-binding update must not overwrite a newer live target.
    StaleBindingGeneration { current: u64, requested: u64 },
    /// The same binding generation cannot be re-pointed to a different target.
    BindingGenerationReused(u64),
    /// The effective preferred target is no longer valid; the caller must explicitly select or clear the binding.
    PreferredTargetUnavailable,
    /// Target invalidation transitions accept only the stale or closed state.
    InvalidTargetInvalidationStatus,
    /// Target invalidation requires that the session currently saves a target binding.
    TargetBindingMissing,
    /// The managed Agent file version exceeds the version supported by the current implementation.
    UnsupportedSchemaVersion(u32),
    /// The persisted session is missing a creation or update time.
    EmptyTimestamp,
}

impl fmt::Display for AgentDomainError {
    /// Provides stable error descriptions without runtime paths or credentials, for separate mapping by UI and MCP.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownProvider(provider) => write!(formatter, "未知 Agent provider：{provider}"),
            Self::InvalidLauncherKey => formatter.write_str("Agent launcherKey 不合法"),
            Self::InvalidLaunchSpec(field) => write!(formatter, "Agent 启动信息缺少 {field}"),
            Self::EmptyTitle => formatter.write_str("Agent 会话标题不能为空"),
            Self::EmptyWorkspacePath => formatter.write_str("Agent 工作区路径不能为空"),
            Self::StaleBindingGeneration { current, requested } => write!(
                formatter,
                "Agent 目标绑定已更新：当前 generation {current}，请求 generation {requested}"
            ),
            Self::BindingGenerationReused(generation) => write!(
                formatter,
                "Agent 目标绑定 generation {generation} 已用于其它目标"
            ),
            Self::PreferredTargetUnavailable => {
                formatter.write_str("Agent 首选终端不可用，需显式重新绑定目标")
            }
            Self::InvalidTargetInvalidationStatus => {
                formatter.write_str("Agent 目标失效状态只能是 stale 或 closed")
            }
            Self::TargetBindingMissing => formatter.write_str("Agent 会话没有可标记失效的目标绑定"),
            Self::UnsupportedSchemaVersion(version) => {
                write!(formatter, "不支持 Agent 会话 schema 版本 {version}")
            }
            Self::EmptyTimestamp => formatter.write_str("Agent 会话时间戳不能为空"),
        }
    }
}

impl Error for AgentDomainError {}

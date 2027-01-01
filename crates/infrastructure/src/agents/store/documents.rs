//! Agent 会话文档边界 DTO、固定相对路径表与 session/provider 成对语义校验。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use kerminal_application::{
    AppError, AppResult,
    agents::{AgentProviderSessionStatus, AgentWorkspaceDocumentKind},
};
use kerminal_domain::{
    agents::{
        AgentLaunchPermissionMode, AgentLauncherKey, AgentProvider, AgentProviderSession,
        AgentSession, AgentSessionLaunch, AgentSessionScope, AgentSessionStatus,
        AgentTargetBinding, AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, PaneId, SessionId, TabId},
};
use serde::{Deserialize, Serialize};

use super::{
    AgentWorkspaceFile, AgentWorkspaceFileKind, RESUME_CHECKPOINT_FILE,
    fs_helpers::read_optional_file,
};

/// session.toml 的显式边界 DTO；禁止未知根字段绕过 schema 版本校验。
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentSessionFile {
    schema_version: u32,
    agent_session_id: AgentSessionId,
    agent_id: AgentProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launcher_key: Option<AgentLauncherKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permission_mode: Option<AgentLaunchPermissionMode>,
    title: String,
    created_at: String,
    updated_at: String,
    status: AgentSessionStatus,
    workspace_root: String,
    session_root: String,
    launch: AgentSessionLaunch,
    scope: AgentSessionScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<AgentSessionTargetFile>,
}

impl AgentSessionFile {
    /// 反序列化后仍经领域恢复入口校验 schema、状态和 launch spec。
    pub(super) fn restore(self) -> AppResult<AgentSession> {
        let permission_mode = self.permission_mode;
        let session = AgentSession::restore(
            self.schema_version,
            self.agent_session_id,
            self.agent_id,
            self.launcher_key,
            self.title,
            self.created_at,
            self.updated_at,
            self.status,
            self.workspace_root,
            self.session_root,
            self.launch,
            Some(self.scope),
            self.target.map(AgentTargetBinding::from),
        )
        .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
        if permission_mode.is_some_and(|mode| mode != session.permission_mode) {
            return Err(AppError::configuration_corrupt(
                "Agent session permission mode does not match launch arguments",
            ));
        }
        Ok(session)
    }

    /// 当前格式必须保存归属；拒绝把合法的短暂未绑定领域对象写成不可恢复文件。
    pub(super) fn from_session(session: AgentSession) -> AppResult<Self> {
        let scope = session.scope.clone().ok_or_else(|| {
            AppError::invalid("Agent session scope is required before persistence")
        })?;
        Ok(Self {
            schema_version: session.schema_version,
            agent_session_id: session.agent_session_id,
            agent_id: session.agent_id,
            launcher_key: session.launcher_key,
            permission_mode: Some(session.permission_mode),
            title: session.title,
            created_at: session.created_at,
            updated_at: session.updated_at,
            status: session.status,
            workspace_root: session.workspace_root,
            session_root: session.session_root,
            launch: session.launch,
            scope,
            target: session.target.map(AgentSessionTargetFile::from),
        })
    }
}

/// 由唯一当前边界 DTO 编码 session 文件，保证 application 不复制持久化字段契约。
pub(in crate::agents) fn encode_agent_session_document(
    session: &AgentSession,
) -> AppResult<Vec<u8>> {
    let document = AgentSessionFile::from_session(session.clone())?;
    toml::to_string_pretty(&document)
        .map(String::into_bytes)
        .map_err(|error| {
            AppError::infrastructure_with_source("Agent session encoding failed", error)
        })
}

/// 在基础设施持久化边界校验并编码 provider.toml，避免业务层直接依赖 TOML 表层级。
pub(in crate::agents) fn encode_agent_provider_document(
    provider: &AgentProviderSession,
) -> AppResult<Vec<u8>> {
    provider.validate().map_err(|error| {
        AppError::invalid("Agent provider session schema is not supported").with_source(error)
    })?;
    toml::to_string_pretty(provider)
        .map(String::into_bytes)
        .map_err(|error| {
            AppError::infrastructure_with_source("Agent provider session encoding failed", error)
        })
}

/// 当前 session.toml target 的严格边界 DTO；旧字段别名只在一次性迁移中处理。
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AgentSessionTargetFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding_id: Option<String>,
    #[serde(default, rename = "binding_generation")]
    generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pane_id: Option<PaneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tab_id: Option<TabId>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "target_terminal_session_id"
    )]
    terminal_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    live_status: AgentTargetLiveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_seen_at: Option<String>,
}

impl From<AgentSessionTargetFile> for AgentTargetBinding {
    /// 将规范持久字段映射到领域绑定，完整保留 generation 与显式终端身份。
    ///
    /// @author kongweiguang
    fn from(target: AgentSessionTargetFile) -> Self {
        Self {
            binding_id: target.binding_id,
            generation: target.generation,
            pane_id: target.pane_id,
            tab_id: target.tab_id,
            terminal_session_id: target.terminal_session_id,
            target_ref: target.target_ref,
            target_kind: target.target_kind,
            cwd: target.cwd,
            shell: target.shell,
            live_status: target.live_status,
            last_seen_at: target.last_seen_at,
        }
    }
}

impl From<AgentTargetBinding> for AgentSessionTargetFile {
    /// 将领域目标映射到当前持久化字段，保留稳定绑定版本号。
    fn from(target: AgentTargetBinding) -> Self {
        Self {
            binding_id: target.binding_id,
            generation: target.generation,
            pane_id: target.pane_id,
            tab_id: target.tab_id,
            terminal_session_id: target.terminal_session_id,
            target_ref: target.target_ref,
            target_kind: target.target_kind,
            cwd: target.cwd,
            shell: target.shell,
            live_status: target.live_status,
            last_seen_at: target.last_seen_at,
        }
    }
}

/// 确认适配器提交目标严格等于该 document kind 的固定相对路径。
pub(super) fn validate_document_path(
    session_root: &Path,
    kind: AgentWorkspaceDocumentKind,
    path: &Path,
) -> AppResult<()> {
    if path != session_root.join(relative_document_path(kind).iter().collect::<PathBuf>()) {
        return Err(AppError::invalid(
            "Agent document path is not registered for its kind",
        ));
    }
    Ok(())
}

/// 验证内部文件种类映射到的唯一固定目标，防止 checkpoint 作为任意路径写入。
///
/// @author kongweiguang
pub(super) fn validate_workspace_file_path(
    session_root: &Path,
    kind: AgentWorkspaceFileKind,
    path: &Path,
) -> AppResult<()> {
    match kind {
        AgentWorkspaceFileKind::Document(kind) => validate_document_path(session_root, kind, path),
        AgentWorkspaceFileKind::ResumeCheckpoint
            if path == session_root.join(RESUME_CHECKPOINT_FILE) =>
        {
            Ok(())
        }
        AgentWorkspaceFileKind::ResumeCheckpoint => Err(AppError::invalid(
            "Agent resume checkpoint path is not registered",
        )),
    }
}

/// 先读最小 schema 字段，以便未来版本即使新增字段也保留为可诊断的未来格式。
pub(super) fn classify_provider_session(
    contents: &str,
    expected_provider: &AgentProvider,
) -> AgentProviderSessionStatus {
    let envelope = match toml::from_str::<toml::Value>(contents) {
        Ok(value) => value,
        Err(_) => return AgentProviderSessionStatus::Malformed,
    };
    let Some(schema_version) = envelope
        .get("schema_version")
        .and_then(toml::Value::as_integer)
        .and_then(|version| u32::try_from(version).ok())
    else {
        return AgentProviderSessionStatus::Malformed;
    };
    if schema_version != 1 {
        return AgentProviderSessionStatus::UnsupportedSchemaVersion(schema_version);
    }

    let provider = match toml::from_str::<AgentProviderSession>(contents) {
        Ok(provider) => provider,
        Err(_) => return AgentProviderSessionStatus::Malformed,
    };
    if provider.validate().is_err() {
        return AgentProviderSessionStatus::UnsupportedSchemaVersion(provider.schema_version);
    }
    if &provider.provider != expected_provider {
        return AgentProviderSessionStatus::ProviderMismatch;
    }
    AgentProviderSessionStatus::Available(provider)
}

/// 校验 provider/session 成对语义，并将 session 按当前持久字段重新编码。
/// 未提供 provider 更新时仍拒绝改变已有 provider 归属，且校验在 staging 前完成。
///
/// @author kongweiguang
pub(super) fn normalize_and_validate_agent_documents(
    root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
    files: &mut [AgentWorkspaceFile],
) -> AppResult<()> {
    let session_index = files.iter().position(|file| {
        file.kind == AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Session)
    });
    let provider_index = files.iter().position(|file| {
        file.kind == AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Provider)
    });
    if session_index.is_none() && provider_index.is_none() {
        return Ok(());
    }

    let existing_session_path = session_root.join("session.toml");
    let existing_session_bytes = read_optional_file(root, session_root, &existing_session_path)?;
    let existing_session = existing_session_bytes
        .as_deref()
        .map(parse_agent_session_file)
        .transpose()?
        .map(|session| ensure_session_id(session, id))
        .transpose()?;

    let proposed_session = if let Some(index) = session_index {
        let file = files
            .get_mut(index)
            .ok_or_else(|| AppError::infrastructure("Agent session document index changed"))?;
        let parsed = parse_agent_session_file(&file.contents)?;
        let session = ensure_session_id(parsed.clone(), id)?;
        file.contents = encode_agent_session_document(&session)?;
        Some(session)
    } else {
        None
    };

    let existing_provider_path = session_root.join("provider.toml");
    let existing_provider_bytes = read_optional_file(root, session_root, &existing_provider_path)?;
    let existing_provider = existing_provider_bytes
        .as_deref()
        .map(parse_provider_session_file)
        .transpose()?;
    if let Some(provider) = &existing_provider {
        let session = existing_session.as_ref().ok_or_else(|| {
            AppError::configuration_corrupt("Agent provider session relationship")
        })?;
        if provider.provider != session.agent_id {
            return Err(AppError::configuration_corrupt(
                "Agent provider session relationship",
            ));
        }
    }

    let proposed_provider = if let Some(index) = provider_index {
        let file = files
            .get(index)
            .ok_or_else(|| AppError::infrastructure("Agent provider document index changed"))?;
        Some(parse_provider_session_file(&file.contents)?)
    } else {
        None
    };
    let effective_session = proposed_session.as_ref().or(existing_session.as_ref());
    if let Some(provider) = &proposed_provider {
        let session = effective_session.ok_or_else(|| {
            AppError::configuration_corrupt("Agent provider session relationship")
        })?;
        if provider.provider != session.agent_id {
            return Err(AppError::invalid(
                "Agent provider metadata does not match its session",
            ));
        }
    }
    if let (Some(session), None, Some(provider)) = (
        proposed_session.as_ref(),
        proposed_provider.as_ref(),
        existing_provider.as_ref(),
    ) && provider.provider != session.agent_id
    {
        return Err(AppError::invalid(
            "Agent session provider cannot change without matching provider metadata",
        ));
    }
    Ok(())
}

/// 只从 session 边界 DTO 恢复领域聚合，拒绝损坏、未知字段和未来 schema。
pub(super) fn parse_agent_session_file(contents: &[u8]) -> AppResult<AgentSession> {
    let text = std::str::from_utf8(contents)
        .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
    let file = toml::from_str::<AgentSessionFile>(text)
        .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
    file.restore()
}

/// Provider 写入必须是完整的 schema 1 文档，未知或未来格式不能作为可替换默认值。
pub(super) fn parse_provider_session_file(contents: &[u8]) -> AppResult<AgentProviderSession> {
    let text = std::str::from_utf8(contents).map_err(|error| {
        AppError::configuration_corrupt("Agent provider session").with_source(error)
    })?;
    let provider = toml::from_str::<AgentProviderSession>(text).map_err(|error| {
        AppError::configuration_corrupt("Agent provider session").with_source(error)
    })?;
    provider.validate().map_err(|error| {
        AppError::configuration_corrupt("Agent provider session").with_source(error)
    })?;
    Ok(provider)
}

/// 持久 session 主键必须与受管目录一致，避免跨目录文档被复制后重绑定身份。
pub(super) fn ensure_session_id(
    session: AgentSession,
    id: &AgentSessionId,
) -> AppResult<AgentSession> {
    if session.agent_session_id != *id {
        return Err(AppError::configuration_corrupt("Agent session"));
    }
    Ok(session)
}

/// 固定 session 文档表是外部路径输入与受管 workspace 写入之间的唯一映射。
pub(in crate::agents) fn relative_document_path(
    kind: AgentWorkspaceDocumentKind,
) -> &'static [&'static str] {
    match kind {
        AgentWorkspaceDocumentKind::Session => &["session.toml"],
        AgentWorkspaceDocumentKind::Provider => &["provider.toml"],
        AgentWorkspaceDocumentKind::AgentInstructions => &["AGENTS.md"],
        AgentWorkspaceDocumentKind::ClaudeInstructions => &["CLAUDE.md"],
        AgentWorkspaceDocumentKind::CodexConfig => &[".codex", "config.toml"],
        AgentWorkspaceDocumentKind::ClaudeMcpConfig => &[".mcp.json"],
        AgentWorkspaceDocumentKind::PiMcpConfig => &[".pi", "mcp.json"],
        AgentWorkspaceDocumentKind::McpEndpointContext => &["context", "mcp-endpoint.json"],
        AgentWorkspaceDocumentKind::TargetBindingContext => &["context", "target-binding.json"],
        AgentWorkspaceDocumentKind::TerminalSnapshotContext => {
            &["context", "terminal-snapshot.json"]
        }
        AgentWorkspaceDocumentKind::WorkspaceSnapshotContext => {
            &["context", "workspace-snapshot.json"]
        }
    }
}

/// 生成 journal 中平台无关的相对路径写法，确保 Windows 与 Unix 读取同一契约。
pub(super) fn relative_document_path_string(kind: AgentWorkspaceDocumentKind) -> String {
    relative_document_path(kind).join("/")
}

/// 把 document kind 映射为稳定 journal 字符串，不依赖 Rust enum Debug 名称。
pub(super) fn document_kind_id(kind: AgentWorkspaceDocumentKind) -> &'static str {
    match kind {
        AgentWorkspaceDocumentKind::Session => "session",
        AgentWorkspaceDocumentKind::Provider => "provider",
        AgentWorkspaceDocumentKind::AgentInstructions => "agent_instructions",
        AgentWorkspaceDocumentKind::ClaudeInstructions => "claude_instructions",
        AgentWorkspaceDocumentKind::CodexConfig => "codex_config",
        AgentWorkspaceDocumentKind::ClaudeMcpConfig => "claude_mcp_config",
        AgentWorkspaceDocumentKind::PiMcpConfig => "pi_mcp_config",
        AgentWorkspaceDocumentKind::McpEndpointContext => "mcp_endpoint_context",
        AgentWorkspaceDocumentKind::TargetBindingContext => "target_binding_context",
        AgentWorkspaceDocumentKind::TerminalSnapshotContext => "terminal_snapshot_context",
        AgentWorkspaceDocumentKind::WorkspaceSnapshotContext => "workspace_snapshot_context",
    }
}

/// 为内部 checkpoint 提供不暴露给 workspace 文档 API 的固定 journal 身份。
///
/// @author kongweiguang
pub(super) fn workspace_file_kind_id(kind: AgentWorkspaceFileKind) -> &'static str {
    match kind {
        AgentWorkspaceFileKind::Document(kind) => document_kind_id(kind),
        AgentWorkspaceFileKind::ResumeCheckpoint => "resume_checkpoint",
    }
}

/// 将 journal 类型映射到固定受管相对路径，checkpoint 不会复用用户可编辑文档名。
///
/// @author kongweiguang
pub(super) fn relative_workspace_file_path_string(kind: AgentWorkspaceFileKind) -> String {
    match kind {
        AgentWorkspaceFileKind::Document(kind) => relative_document_path_string(kind),
        AgentWorkspaceFileKind::ResumeCheckpoint => RESUME_CHECKPOINT_FILE.to_owned(),
    }
}

/// 只接受当前受管文档和专用 checkpoint 两组 journal 身份，拒绝解释未知类型为路径。
///
/// @author kongweiguang
pub(super) fn parse_workspace_file_kind(value: &str) -> Option<AgentWorkspaceFileKind> {
    if value == "resume_checkpoint" {
        Some(AgentWorkspaceFileKind::ResumeCheckpoint)
    } else {
        parse_document_kind(value).map(AgentWorkspaceFileKind::Document)
    }
}

/// 只接受上面明确列出的 kind，未知 journal 值不会被解释成文件路径。
fn parse_document_kind(value: &str) -> Option<AgentWorkspaceDocumentKind> {
    Some(match value {
        "session" => AgentWorkspaceDocumentKind::Session,
        "provider" => AgentWorkspaceDocumentKind::Provider,
        "agent_instructions" => AgentWorkspaceDocumentKind::AgentInstructions,
        "claude_instructions" => AgentWorkspaceDocumentKind::ClaudeInstructions,
        "codex_config" => AgentWorkspaceDocumentKind::CodexConfig,
        "claude_mcp_config" => AgentWorkspaceDocumentKind::ClaudeMcpConfig,
        "pi_mcp_config" => AgentWorkspaceDocumentKind::PiMcpConfig,
        "mcp_endpoint_context" => AgentWorkspaceDocumentKind::McpEndpointContext,
        "target_binding_context" => AgentWorkspaceDocumentKind::TargetBindingContext,
        "terminal_snapshot_context" => AgentWorkspaceDocumentKind::TerminalSnapshotContext,
        "workspace_snapshot_context" => AgentWorkspaceDocumentKind::WorkspaceSnapshotContext,
        _ => return None,
    })
}

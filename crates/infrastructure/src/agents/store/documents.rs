//! The Agent session document boundary DTO, fixed relative path table, and session/provider are subjected to semantic verification in pairs.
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

/// A explicit boundary DTO for session.toml; prevents unknown root fields from bypassing the schema version verification process.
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
    /// After deserialization, the system still verifies the schema, state, and launch specifications using the appropriate entry points for domain recovery.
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

    /// The current format must be saved in a valid manner; it is not allowed to convert legitimate, temporarily unbound domain objects into irreversible files.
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

/// The session file is encoded using the unique current boundary DTO, ensuring that the application does not copy the persistent field contract.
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

/// Perform persistent validation on the infrastructure components, and encode the provider.toml file to prevent direct reliance of the business layer on TOML table structures.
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

/// It represents the strict boundary DTO for the current session.toml target. Old field aliases are only handled during one-time migrations.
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
    /// Map the standardized persistent fields to the appropriate domain bindings. Keep both the “generation” attribute and explicit terminal identities intact.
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
    /// Map the domain targets to the current persistent fields, while retaining the stable version number for easy identification.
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

/// Confirm that the target path submitted by the adapter is exactly equal to the fixed relative path associated with that particular document type.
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

/// Verifies that the unique target referenced by the internal file types is indeed valid, thereby preventing checkpoints from being written as arbitrary paths.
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

/// Read the minimum set of fields first. This ensures that even if new fields are added in future versions, they can still be processed in a diagnostic format.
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

/// Verify the semantics of the provider/session pair, and reencode the session using the current
/// persistent field values. If the provider is not provided, changes to the ownership of existing
/// providers are not allowed. The verification must be completed before proceeding to staging
/// phase.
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

/// Only domain aggregates from the session boundary DTO are restored; damaged, unknown fields, and future schemas are ignored.
pub(super) fn parse_agent_session_file(contents: &[u8]) -> AppResult<AgentSession> {
    let text = std::str::from_utf8(contents)
        .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
    let file = toml::from_str::<AgentSessionFile>(text)
        .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
    file.restore()
}

/// The data provided by the provider must be a complete schema 1 document. Unknown or future formats cannot be used as alternative values.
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

/// The primary key of the persistent session must match that of the managed directory. This ensures that documents across different directories are not reattached to incorrect identities after copying.
pub(super) fn ensure_session_id(
    session: AgentSession,
    id: &AgentSessionId,
) -> AppResult<AgentSession> {
    if session.agent_session_id != *id {
        return Err(AppError::configuration_corrupt("Agent session"));
    }
    Ok(session)
}

/// The fixed session document table serves as the unique mapping between external path inputs and corresponding writes to the managed workspaces.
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

/// Generate a platform-independent relative path in the journal, ensuring that both Windows and Unix can read the same contract.
pub(super) fn relative_document_path_string(kind: AgentWorkspaceDocumentKind) -> String {
    relative_document_path(kind).join("/")
}

/// Map the `document kind` to a stable string representation, without relying on the Rust enum’s debugging names.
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

/// Provides a fixed journal identity for internal checkpoints, ensuring that it is not exposed to the workspace documentation API.
///
/// @author kongweiguang
pub(super) fn workspace_file_kind_id(kind: AgentWorkspaceFileKind) -> &'static str {
    match kind {
        AgentWorkspaceFileKind::Document(kind) => document_kind_id(kind),
        AgentWorkspaceFileKind::ResumeCheckpoint => "resume_checkpoint",
    }
}

/// The journal type is mapped to a fixed, managed relative path. Checkpoints do not reuse the user-editable document names.
///
/// @author kongweiguang
pub(super) fn relative_workspace_file_path_string(kind: AgentWorkspaceFileKind) -> String {
    match kind {
        AgentWorkspaceFileKind::Document(kind) => relative_document_path_string(kind),
        AgentWorkspaceFileKind::ResumeCheckpoint => RESUME_CHECKPOINT_FILE.to_owned(),
    }
}

/// It only accepts two types of journal identities: those related to the currently managed documents and dedicated checkpoints. Paths of unknown types will be rejected.
///
/// @author kongweiguang
pub(super) fn parse_workspace_file_kind(value: &str) -> Option<AgentWorkspaceFileKind> {
    if value == "resume_checkpoint" {
        Some(AgentWorkspaceFileKind::ResumeCheckpoint)
    } else {
        parse_document_kind(value).map(AgentWorkspaceFileKind::Document)
    }
}

/// Only the types listed above are accepted. Unknown journal values will not be interpreted as file paths.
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

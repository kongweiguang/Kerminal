//! The managed document generation policy for the Agent workspace; file access is still handled through `AgentWorkspaceRepository`.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::agents::{
    AgentProvider, AgentProviderSession, AgentSession, AgentTargetLiveStatus, agent_mcp_endpoint,
};
use kerminal_core::model::identity::SessionId;
use kerminal_core::model::sessions::{SessionInfo, SessionLifecycle};
use kerminal_core::{AppError, AppResult, plugins::PluginRegistry};
use serde::Serialize;
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::repository::{
    AgentWorkspaceDocument, AgentWorkspaceDocumentContent, AgentWorkspaceDocumentKind,
    AgentWorkspaceRepository, AgentWorkspaceRevision,
};

const SCHEMA_VERSION: u32 = 1;
const BLOCK_START: &str = "<!-- KERMINAL_EXTERNAL_AGENT_START -->";
const BLOCK_END: &str = "<!-- KERMINAL_EXTERNAL_AGENT_END -->";
const CODEX_SESSION_MCP_SERVER_KEY: &str = "kerminal_session";
const LEGACY_CODEX_MCP_SERVER_KEY: &str = "kerminal";

/// Bind the aggregation to the original CAS baseline; borrow the text, and do not reread the version or copy the entire aggregation when combining documents.
///
/// @author kongweiguang
pub(crate) struct SessionDocumentWrite<'a> {
    pub(crate) session: &'a AgentSession,
    pub(crate) expected_revision: AgentWorkspaceRevision,
}

/// The provider updates the independent version of the data to be read, and ensures that these versions are submitted within the same journal batch as the session data.
///
/// @author kongweiguang
pub(crate) struct ProviderDocumentWrite<'a> {
    pub(crate) provider: &'a AgentProviderSession,
    pub(crate) expected_revision: AgentWorkspaceRevision,
}

/// The snapshot source, body, and budget belong to the same capture; None retains the preferred binding rules, and explicit sources do not trigger re-binding.
///
/// @author kongweiguang
pub(crate) struct WorkspaceSnapshotInput<'a> {
    pub(crate) target_session_id: Option<&'a SessionId>,
    pub(crate) output: &'a str,
    pub(crate) max_bytes: usize,
    pub(crate) truncated: bool,
    pub(crate) redacted: bool,
}

/// Creates a complete set of managed files that can be committed within a single transaction. These files are used for creating agents, restoring data, and updating targets.
///
/// The provider file is read and merged with existing user content before being written; the
/// context is reconstructed from the running snapshot. The target of the snapshot can be specified
/// independently of the preferred binding. When recording output, the source session is retained
/// without implicitly changing the binding. When the plugin is enabled, only the currently
/// available tooltips are retained; None is used for offline assembly and pure template testing.
///
/// @author kongweiguang
// Aggregate writing, snapshot, and plugin-enabled views belong to the same transaction assembly.
// The flat parameters explicitly retain the call order. Additionally, a layer of grouping type will
// mask the journal submission order. Therefore, the existing signature is retained.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn compose_workspace_documents(
    repository: &dyn AgentWorkspaceRepository,
    session_write: SessionDocumentWrite<'_>,
    provider_update: Option<ProviderDocumentWrite<'_>>,
    endpoint: &str,
    agent_terminal: Option<&SessionInfo>,
    snapshot: WorkspaceSnapshotInput<'_>,
    plugins: Option<&PluginRegistry>,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<Vec<AgentWorkspaceDocument>> {
    let _ = plugins;
    let SessionDocumentWrite {
        session,
        expected_revision: session_revision,
    } = session_write;
    let WorkspaceSnapshotInput {
        target_session_id: snapshot_target,
        output,
        max_bytes,
        truncated,
        redacted,
    } = snapshot;
    let target_session_id = snapshot_target
        .or_else(|| {
            session
                .target
                .as_ref()
                .and_then(|binding| binding.terminal_session_id.as_ref())
        })
        .map(SessionId::as_str);
    let mut documents = vec![serialize_session_document(session, session_revision)];
    if let Some(ProviderDocumentWrite {
        provider: provider_session,
        expected_revision,
    }) = provider_update
    {
        documents.push(serialize_provider_document(
            provider_session,
            expected_revision,
        )?);
    }
    documents.extend(
        compose_agent_runtime_documents(
            repository,
            session,
            endpoint,
            plugins,
            cancellation.clone(),
        )
        .await?,
    );

    documents.extend([
        json_document(
            repository,
            session,
            AgentWorkspaceDocumentKind::TargetBindingContext,
            &TargetBindingContext::new(session, agent_terminal),
            cancellation.clone(),
        )
        .await?,
        json_document(
            repository,
            session,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext,
            &TerminalSnapshotContext::new(
                session,
                target_session_id,
                output,
                max_bytes,
                truncated,
                redacted,
            ),
            cancellation.clone(),
        )
        .await?,
        json_document(
            repository,
            session,
            AgentWorkspaceDocumentKind::WorkspaceSnapshotContext,
            &WorkspaceSnapshotContext::new(session),
            cancellation,
        )
        .await?,
    ]);
    Ok(documents)
}

/// Runtime documents that must be refreshed before starting the recovery CLI process are generated. These documents include instructions, provider MCP configuration details, and endpoint context information.
///
/// The creation and restoration processes use the same builder, to avoid discrepancies in endpoint
/// settings, plugin gate rules, or user content merging rules. It is deliberately not included any
/// Session/Provider documentation here, so refreshing before restoration will not change the CAS
/// baseline of the checkpoint. Custom user-defined sections and unknown configurations are still
/// managed by their respective patch logic.
///
/// @author kongweiguang
pub(crate) async fn compose_agent_runtime_documents(
    repository: &dyn AgentWorkspaceRepository,
    session: &AgentSession,
    endpoint: &str,
    plugins: Option<&PluginRegistry>,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<Vec<AgentWorkspaceDocument>> {
    let _ = plugins;
    // The caller only provides the verified global listener address. The scoped path is generated
    // before writing data to the disk, ensuring that the provider’s native configurations are used
    // together with the context metadata through a single entry point.
    let endpoint = agent_mcp_endpoint(endpoint, &session.agent_session_id);
    let instructions = managed_markdown(
        repository,
        session,
        AgentWorkspaceDocumentKind::AgentInstructions,
        &agent_instructions_with(session, &endpoint),
        cancellation.clone(),
    )
    .await?;
    let mut documents = vec![instructions];

    match session.agent_id {
        AgentProvider::Codex => documents
            .push(codex_config(repository, session, &endpoint, cancellation.clone()).await?),
        AgentProvider::Claude => {
            documents.push(
                managed_markdown(
                    repository,
                    session,
                    AgentWorkspaceDocumentKind::ClaudeInstructions,
                    &claude_instructions(&endpoint),
                    cancellation.clone(),
                )
                .await?,
            );
            documents.push(
                json_mcp_config(
                    repository,
                    session,
                    AgentWorkspaceDocumentKind::ClaudeMcpConfig,
                    &endpoint,
                    60_000,
                    cancellation.clone(),
                )
                .await?,
            );
        }
        AgentProvider::Pi => documents.push(
            json_mcp_config(
                repository,
                session,
                AgentWorkspaceDocumentKind::PiMcpConfig,
                &endpoint,
                60,
                cancellation.clone(),
            )
            .await?,
        ),
        AgentProvider::Custom => {}
    }

    documents.push(
        json_document(
            repository,
            session,
            AgentWorkspaceDocumentKind::McpEndpointContext,
            &McpEndpointContext::new(session, Some(&endpoint)),
            cancellation,
        )
        .await?,
    );
    Ok(documents)
}

/// The endpoint context is generated based on the revision at the time of reading. “None” indicates that the listener has stopped functioning.
pub(crate) fn serialize_mcp_endpoint_document(
    session: &AgentSession,
    endpoint: Option<&str>,
    expected_revision: AgentWorkspaceRevision,
) -> AppResult<AgentWorkspaceDocument> {
    let value = McpEndpointContext::new(session, endpoint);
    let contents = serde_json::to_string_pretty(&value).map_err(|error| {
        AppError::infrastructure_with_source(
            "Agent MCP endpoint context serialization failed",
            error,
        )
    })?;
    Ok(AgentWorkspaceDocument {
        kind: AgentWorkspaceDocumentKind::McpEndpointContext,
        content: AgentWorkspaceDocumentContent::Text(contents),
        expected_revision,
    })
}

/// Persist to disk the verified provider metadata together with other CAS documents, to avoid having sessions and recovery capabilities persisted to disk in separate batches.
fn serialize_provider_document(
    provider_session: &AgentProviderSession,
    expected_revision: AgentWorkspaceRevision,
) -> AppResult<AgentWorkspaceDocument> {
    provider_session.validate().map_err(|error| {
        AppError::configuration_corrupt("Agent provider metadata").with_source(error)
    })?;
    Ok(AgentWorkspaceDocument {
        kind: AgentWorkspaceDocumentKind::Provider,
        content: AgentWorkspaceDocumentContent::Provider(provider_session.clone()),
        expected_revision,
    })
}

/// The Session document exclusively uses aggregated copies; the heap layout does not alter the old TOML contract that is uniquely adapted to the infrastructure.
///
/// @author kongweiguang
pub(crate) fn serialize_session_document(
    session: &AgentSession,
    expected_revision: AgentWorkspaceRevision,
) -> AgentWorkspaceDocument {
    AgentWorkspaceDocument {
        kind: AgentWorkspaceDocumentKind::Session,
        content: AgentWorkspaceDocumentContent::Session(Box::new(session.clone())),
        expected_revision,
    }
}

/// Update the description file using the managed tags defined by the application, while retaining any user-defined sections.
async fn managed_markdown(
    repository: &dyn AgentWorkspaceRepository,
    session: &AgentSession,
    kind: AgentWorkspaceDocumentKind,
    managed: &str,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<AgentWorkspaceDocument> {
    let snapshot = repository
        .read_document(session.agent_session_id.clone(), kind, cancellation)
        .await?;
    let contents = patch_managed_block(snapshot.contents.as_deref().unwrap_or_default(), managed);
    Ok(AgentWorkspaceDocument {
        kind,
        content: AgentWorkspaceDocumentContent::Text(contents),
        expected_revision: snapshot.revision,
    })
}

/// Only the paired managed markers are replaced. When a closing marker is missing, a new block is added instead, without overwriting the original text.
fn patch_managed_block(current: &str, managed: &str) -> String {
    if let Some(start) = current.find(BLOCK_START)
        && let Some(end_relative) = current[start..].find(BLOCK_END)
    {
        let end = start + end_relative + BLOCK_END.len();
        return format!(
            "{}{}{}",
            &current[..start],
            managed.trim_end(),
            &current[end..]
        );
    }
    if current.trim().is_empty() {
        format!("{}\n", managed.trim_end())
    } else {
        format!("{}\n\n{}\n", current.trim_end(), managed.trim_end())
    }
}

/// Update the native MCP JSON format for the provider, while keeping other server-related fields, unknown configuration fields, and custom values unchanged.
async fn json_mcp_config(
    repository: &dyn AgentWorkspaceRepository,
    session: &AgentSession,
    kind: AgentWorkspaceDocumentKind,
    endpoint: &str,
    timeout: u64,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<AgentWorkspaceDocument> {
    let snapshot = repository
        .read_document(session.agent_session_id.clone(), kind, cancellation)
        .await?;
    let mut root = match snapshot.contents.as_deref() {
        Some(source) if !source.trim().is_empty() => serde_json::from_str::<Value>(source)
            .map_err(|error| {
                AppError::configuration_corrupt("Agent MCP JSON").with_source(error)
            })?,
        _ => json!({}),
    };
    let object = root
        .as_object_mut()
        .ok_or_else(|| AppError::configuration_corrupt("Agent MCP JSON"))?;
    let servers = ensure_json_object(object, "mcpServers")?;
    let server = ensure_json_object(servers, "kerminal")?;
    server.insert("type".to_owned(), Value::String("http".to_owned()));
    server.insert("url".to_owned(), Value::String(endpoint.to_owned()));
    server.insert("timeout".to_owned(), json!(timeout));
    let contents = serde_json::to_string_pretty(&root).map_err(|error| {
        AppError::infrastructure_with_source("Agent MCP JSON serialization failed", error)
    })?;
    Ok(AgentWorkspaceDocument {
        kind,
        content: AgentWorkspaceDocumentContent::Text(contents),
        expected_revision: snapshot.revision,
    })
}

/// Set the Kerminal session-level MCP endpoint for Codex, and use the TOML editor to retain annotations and other configurations.
///
/// Codex will deeply merge the key tables of project-level `.codex/config.toml` with global
/// `~/.codex/config.toml`; if the managed session continues to use `[mcp_servers.kerminal]`, and
/// the user has globally configured the stdio version of `kerminal-mcp`, then
/// `url is not supported for stdio` will be triggered. Therefore, the managed session will always
/// use the independent key `[mcp_servers.kerminal_session]`, and when refreshing historical
/// sessions, the old Kerminal loopback HTTP `[mcp_servers.kerminal]` tables will be migrated
/// accordingly.
///
/// @author kongweiguang
async fn codex_config(
    repository: &dyn AgentWorkspaceRepository,
    session: &AgentSession,
    endpoint: &str,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<AgentWorkspaceDocument> {
    let kind = AgentWorkspaceDocumentKind::CodexConfig;
    let snapshot = repository
        .read_document(session.agent_session_id.clone(), kind, cancellation)
        .await?;
    let mut document = match snapshot.contents.as_deref() {
        Some(source) if !source.trim().is_empty() => {
            source.parse::<DocumentMut>().map_err(|error| {
                AppError::configuration_corrupt("Codex config.toml").with_source(error)
            })?
        }
        _ => DocumentMut::new(),
    };
    let servers = ensure_toml_table(document.as_table_mut(), "mcp_servers")?;
    migrate_legacy_kerminal_codex_server(servers);
    let server = ensure_toml_table(servers, CODEX_SESSION_MCP_SERVER_KEY)?;
    server.insert("url", value(endpoint));
    server.insert("default_tools_approval_mode", value("prompt"));
    server.insert("tool_timeout_sec", value(60));
    server.insert("enabled", value(true));
    Ok(AgentWorkspaceDocument {
        kind,
        content: AgentWorkspaceDocumentContent::Text(document.to_string()),
        expected_revision: snapshot.revision,
    })
}

/// The `[mcp_servers.kerminal]` HTTP tables stored in the old version of Kerminal have been moved to `kerminal_session`.
///
/// It will only be removed/migrated if the old table does not contain `command`, and `url` points
/// to the local loopback address `/mcp` or `/mcp/agents/...`. All original comments and extended
/// fields will remain intact. Values entered manually by users via stdio or other non-Kerminal
/// services will also be retained as is.
///
/// @author kongweiguang
fn migrate_legacy_kerminal_codex_server(servers: &mut Table) {
    let should_migrate = servers
        .get(LEGACY_CODEX_MCP_SERVER_KEY)
        .and_then(Item::as_table)
        .is_some_and(is_kerminal_managed_http_table);
    if !should_migrate {
        return;
    }
    let Some(Item::Table(legacy)) = servers.remove(LEGACY_CODEX_MCP_SERVER_KEY) else {
        return;
    };
    if !servers.contains_key(CODEX_SESSION_MCP_SERVER_KEY) {
        servers.insert(CODEX_SESSION_MCP_SERVER_KEY, Item::Table(legacy));
    } else if let Some(prefix) = legacy
        .decor()
        .prefix()
        .and_then(|raw| raw.as_str())
        .filter(|text| !text.trim().is_empty())
        && let Some(target) = servers
            .get_mut(CODEX_SESSION_MCP_SERVER_KEY)
            .and_then(Item::as_table_mut)
    {
        let existing = target
            .decor()
            .prefix()
            .and_then(|raw| raw.as_str())
            .unwrap_or_default();
        let combined = format!("{prefix}{existing}");
        target.decor_mut().set_prefix(combined);
    }
}

/// Determines whether the configuration file is generated by the older version of Kerminal, and thus avoids potentially damaging users’ own custom services.
///
/// @author kongweiguang
fn is_kerminal_managed_http_table(table: &Table) -> bool {
    if table.get("command").is_some() {
        return false;
    }
    let Some(url) = table.get("url").and_then(Item::as_str) else {
        return false;
    };
    let Some(rest) = url
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| url.strip_prefix("http://localhost:"))
        .or_else(|| url.strip_prefix("http://[::1]:"))
    else {
        return false;
    };
    let Some((port, path)) = rest.split_once('/') else {
        return false;
    };
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && (path == "mcp" || path.starts_with("mcp/agents/"))
}

/// Ensure that the existing hierarchy of the MCP JSON file remains as an object structure. The error message should not be overwritten by any default values.
fn ensure_json_object<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> AppResult<&'a mut Map<String, Value>> {
    parent
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| AppError::configuration_corrupt("Agent MCP JSON"))
}

/// Ensure that the Codex MCP configuration is stored as a TOML table. Avoid using text replacement to alter any comments or related fields.
fn ensure_toml_table<'a>(parent: &'a mut Table, key: &str) -> AppResult<&'a mut Table> {
    parent
        .entry(key)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| AppError::configuration_corrupt("Codex config.toml"))
}

/// All providers use a unique live context entry point and reserved tools for operation; approval decisions are still made by the host itself.
///
/// First, let’s describe the rules for binding terminals. Next, we will discuss the independent backend tools used for communication. SSH, SFTP, and agents are essential capabilities that are always available.
///
/// @author kongweiguang
fn agent_instructions_with(session: &AgentSession, endpoint: &str) -> String {
    let id = session.agent_session_id.as_str();
    let endpoint_bullet = if session.agent_id == AgentProvider::Codex {
        format!(
            "- The session endpoint is `{endpoint}` (configured as MCP server `{CODEX_SESSION_MCP_SERVER_KEY}` in `.codex/config.toml`). Use `{CODEX_SESSION_MCP_SERVER_KEY}` MCP tools directly rather than any global headless `kerminal` server; the MCP host owns approval and audit policy."
        )
    } else {
        format!(
            "- The session endpoint is `{endpoint}`. Use its MCP tools directly; the MCP host owns approval and audit policy."
        )
    };
    let bullets = [
        "- This session has global Kerminal runtime access. Its preferred terminal is context only, not an authorization boundary.".to_owned(),
        "- Before using Kerminal, read `session.toml` and `context/mcp-endpoint.json`, `context/target-binding.json`, `context/terminal-snapshot.json`, and `context/workspace-snapshot.json`.".to_owned(),
        format!(
            "- Refresh live state with `kerminal_agent_target_context`, passing `agentSessionId = \"{id}\"`."
        ),
        "- Use `kerminal_help` for tool discovery; `topic = \"config\"` returns configuration rules.".to_owned(),
        endpoint_bullet,
        "- Read `nextHints` from the live target context before running commands. In visible mode, use `terminal_write` for commands on the bound terminal, ending `data` with a carriage return (`\\r`). Omit `sessionId` and pass `targetBinding.generation` as `bindingGeneration`. Check completion with `terminal_snapshot` on the same `targetTerminalSessionId`. If the binding is stale or missing, ask the user to confirm the target. Switching Tabs preserves the binding.".to_owned(),
        "- Use `ssh_command` for one-shot server commands in background mode or on an explicitly requested different host. Apply the same routing to shell commands for containers and tmux.".to_owned(),
        "- For local/remote file transfers use `sftp_transfer_enqueue`, then query `sftp_transfer_list` until completion.".to_owned(),
        "- For an independent background shell, call `terminal_create`, use its explicit `sessionId` for reads and writes, and close it after the task.".to_owned(),
        "- Keep custom text outside the managed block below; Kerminal updates only this marked block.".to_owned(),
    ];
    format!(
        "{BLOCK_START}\n# Kerminal Agent session\n\n{}\n{BLOCK_END}\n",
        bullets.join("\n")
    )
}

/// Claude reuses the same target context rules to maintain consistency in the provider's contract.
///
/// @author kongweiguang
fn claude_instructions(endpoint: &str) -> String {
    let section = [
        "- Follow `AGENTS.md` and refresh the live target with `kerminal_agent_target_context` before using a preferred terminal.".to_owned(),
        "- Read the live `nextHints` before terminal commands: with visible routing use `terminal_write` and `terminal_snapshot`; in background routing do not write to the preferred visible terminal and use `terminal_create` with an explicit `sessionId` instead.".to_owned(),
        "- Use `ssh_command` for one-shot server commands in background mode or on an explicitly requested different host.".to_owned(),
        "- Do not intercept or replace the user's own Agent CLI shell; these rules apply only to Kerminal terminal tools.".to_owned(),
        "- MCP host policy owns confirmation, approval, permissions, hooks, and audit. Kerminal adds no second prompt.".to_owned(),
        format!(
            "- Use the session scoped Kerminal endpoint `{endpoint}`. A stale preferred target never falls back to another Tab."
        ),
    ];
    format!(
        "{BLOCK_START}\n@AGENTS.md\n\n## Claude Code\n\n{}\n{BLOCK_END}\n",
        section.join("\n")
    )
}

/// Serialize the JSON context file with a fixed path, to prevent the caller from providing the exact path or exposing the absolute directory.
async fn json_document<T: Serialize>(
    repository: &dyn AgentWorkspaceRepository,
    session: &AgentSession,
    kind: AgentWorkspaceDocumentKind,
    value: &T,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<AgentWorkspaceDocument> {
    let contents = serde_json::to_string_pretty(value).map_err(|error| {
        AppError::infrastructure_with_source("Agent context serialization failed", error)
    })?;
    let snapshot = repository
        .read_document(session.agent_session_id.clone(), kind, cancellation)
        .await?;
    Ok(AgentWorkspaceDocument {
        kind,
        content: AgentWorkspaceDocumentContent::Text(contents),
        expected_revision: snapshot.revision,
    })
}

/// Generates a UTC epoch timestamp string, compatible with the second-level format used in existing Agent session schemas.
fn current_timestamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpEndpointContext<'a> {
    schema_version: u32,
    agent_session_id: &'a str,
    endpoint: Option<&'a str>,
    transport: &'static str,
    tools_only: bool,
    generated_at: String,
}

impl<'a> McpEndpointContext<'a> {
    /// It defines the fixed Streamable HTTP context schema, which helps the Agent to identify its own MCP endpoint during initialization.
    fn new(session: &'a AgentSession, endpoint: Option<&'a str>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            agent_session_id: session.agent_session_id.as_str(),
            endpoint,
            transport: "streamable-http",
            tools_only: true,
            generated_at: current_timestamp(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetBindingContext<'a> {
    schema_version: u32,
    agent_session_id: &'a str,
    scope: AgentScopeContext,
    binding: TargetBindingSnapshot<'a>,
    agent_terminal: AgentTerminalSnapshot,
    generated_at: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum AgentScopeContext {
    Global,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetBindingSnapshot<'a> {
    binding_id: Option<String>,
    generation: u64,
    status: &'static str,
    stale: bool,
    pane_id: Option<String>,
    tab_id: Option<String>,
    target_terminal_session_id: Option<String>,
    target_ref: Option<&'a str>,
    cwd: Option<&'a str>,
    shell: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentTerminalSnapshot {
    session_id: Option<String>,
    status: &'static str,
}

impl<'a> TargetBindingContext<'a> {
    /// It only persists the explicitly selected target state. The agent’s own CLI does not get added to the user’s target list.
    fn new(session: &'a AgentSession, terminal: Option<&'a SessionInfo>) -> Self {
        let binding = match session.target.as_ref() {
            Some(target) => TargetBindingSnapshot {
                binding_id: target.binding_id.clone(),
                generation: target.generation,
                status: target_status(target.live_status),
                stale: matches!(
                    target.live_status,
                    AgentTargetLiveStatus::Stale | AgentTargetLiveStatus::Closed
                ),
                pane_id: target.pane_id.as_ref().map(ToString::to_string),
                tab_id: target.tab_id.as_ref().map(ToString::to_string),
                target_terminal_session_id: target
                    .terminal_session_id
                    .as_ref()
                    .map(ToString::to_string),
                target_ref: target.target_ref.as_deref(),
                cwd: target.cwd.as_deref(),
                shell: target.shell.as_deref(),
            },
            None => TargetBindingSnapshot {
                binding_id: None,
                generation: 0,
                status: "unbound",
                stale: false,
                pane_id: None,
                tab_id: None,
                target_terminal_session_id: None,
                target_ref: None,
                cwd: None,
                shell: None,
            },
        };
        Self {
            schema_version: SCHEMA_VERSION,
            agent_session_id: session.agent_session_id.as_str(),
            scope: AgentScopeContext::Global,
            binding,
            agent_terminal: AgentTerminalSnapshot {
                session_id: terminal.map(|info| info.session_id.to_string()),
                status: terminal
                    .map(|info| lifecycle_status(info.lifecycle))
                    .unwrap_or("stopped"),
            },
            generated_at: current_timestamp(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TerminalSnapshotContext<'a> {
    schema_version: u32,
    agent_session_id: &'a str,
    target_terminal_session_id: Option<&'a str>,
    captured_bytes: usize,
    max_bytes: usize,
    truncated: bool,
    redacted: bool,
    output: &'a str,
    generated_at: String,
}

impl<'a> TerminalSnapshotContext<'a> {
    /// Save the output that is indeed bounded and has been masked appropriately. Include truncated and masked metadata to ensure that agents can understand the data correctly.
    fn new(
        session: &'a AgentSession,
        target_session_id: Option<&'a str>,
        output: &'a str,
        max_bytes: usize,
        truncated: bool,
        redacted: bool,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            agent_session_id: session.agent_session_id.as_str(),
            target_terminal_session_id: target_session_id,
            captured_bytes: output.len(),
            max_bytes,
            truncated,
            redacted,
            output,
            generated_at: current_timestamp(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceSnapshotContext<'a> {
    schema_version: u32,
    agent_session_id: &'a str,
    workspace_root: &'a str,
    session_root: &'a str,
    workspace_session_json: String,
    generated_at: String,
}

impl<'a> WorkspaceSnapshotContext<'a> {
    /// Set a fixed path for recording the snapshot of the workspace. This prevents the Agent from attempting to determine the location of persistent files based on absolute directory paths.
    fn new(session: &'a AgentSession) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            agent_session_id: session.agent_session_id.as_str(),
            workspace_root: &session.workspace_root,
            session_root: &session.session_root,
            workspace_session_json: PathBuf::from(&session.workspace_root)
                .join("workspace")
                .join("session.json")
                .to_string_lossy()
                .into_owned(),
            generated_at: current_timestamp(),
        }
    }
}

/// Encode the domain status as a smallercase enumeration that is compatible with context files.
fn target_status(status: AgentTargetLiveStatus) -> &'static str {
    match status {
        AgentTargetLiveStatus::Unbound => "unbound",
        AgentTargetLiveStatus::Ready => "ready",
        AgentTargetLiveStatus::Stale => "stale",
        AgentTargetLiveStatus::Closed => "closed",
    }
}

/// Project the actual lifecycle of the terminal onto the stable, lowercase state used by the Agent context.
fn lifecycle_status(status: SessionLifecycle) -> &'static str {
    match status {
        SessionLifecycle::Starting => "starting",
        SessionLifecycle::Running => "running",
        SessionLifecycle::Closing => "closing",
        SessionLifecycle::Exited => "exited",
        SessionLifecycle::Closed => "closed",
        SessionLifecycle::Failed => "failed",
    }
}

#[cfg(test)]
#[path = "../tests/unit/agent_workspace_documents.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/agent_template_plugin_gating.rs"]
mod plugin_gating_tests;

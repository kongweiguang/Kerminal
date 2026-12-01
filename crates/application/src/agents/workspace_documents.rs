//! Agent 工作区的受管文档生成策略；文件访问仍通过 `AgentWorkspaceRepository` 完成。
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_domain::agents::{
    AgentProvider, AgentProviderSession, AgentSession, AgentTargetLiveStatus, agent_mcp_endpoint,
};
use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::{SessionInfo, SessionLifecycle};
use serde::Serialize;
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::{AppError, AppResult, plugins::PluginRegistry};

use super::{
    AgentWorkspaceDocument, AgentWorkspaceDocumentContent, AgentWorkspaceDocumentKind,
    AgentWorkspaceRepository, AgentWorkspaceRevision,
};

const SCHEMA_VERSION: u32 = 1;
const BLOCK_START: &str = "<!-- KERMINAL_EXTERNAL_AGENT_START -->";
const BLOCK_END: &str = "<!-- KERMINAL_EXTERNAL_AGENT_END -->";
const CODEX_SESSION_MCP_SERVER_KEY: &str = "kerminal_session";
const LEGACY_CODEX_MCP_SERVER_KEY: &str = "kerminal";

/// 将聚合与原始 CAS 基线绑定；借用正文，不在组合文档时重读版本或复制整个聚合。
///
/// @author kongweiguang
pub(super) struct SessionDocumentWrite<'a> {
    pub(super) session: &'a AgentSession,
    pub(super) expected_revision: AgentWorkspaceRevision,
}

/// Provider 更新携带独立读取版本，与 session 保持在同一 journal 批次中提交。
///
/// @author kongweiguang
pub(super) struct ProviderDocumentWrite<'a> {
    pub(super) provider: &'a AgentProviderSession,
    pub(super) expected_revision: AgentWorkspaceRevision,
}

/// 快照来源、正文和预算属于同一次捕获；None 保留首选绑定规则，显式来源不触发重绑。
///
/// @author kongweiguang
pub(super) struct WorkspaceSnapshotInput<'a> {
    pub(super) target_session_id: Option<&'a SessionId>,
    pub(super) output: &'a str,
    pub(super) max_bytes: usize,
    pub(super) truncated: bool,
    pub(super) redacted: bool,
}

/// 为 Agent 新建、恢复和目标更新生成一个事务内提交的完整受管文件集。
///
/// provider 文件在写入前先读取并合并现有用户内容；context 则由运行态快照重建。
/// 快照目标可独立于首选绑定指定，记录输出时保留来源会话但不隐式改绑。
/// 传入插件启用视图时只保留当前可用的工具提示；None 用于离线装配和纯模板测试。
///
/// @author kongweiguang
// 聚合写入、快照与插件启用视图属于同一次事务装配，扁平参数显式保留调用顺序，
// 再包一层分组类型会掩盖 journal 提交顺序，故保留现有签名。
#[allow(clippy::too_many_arguments)]
pub(super) async fn compose_workspace_documents(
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

/// 生成恢复 CLI 启动前必须刷新的运行时文档：说明、provider MCP 配置和 endpoint context。
///
/// 创建与恢复共用同一 builder，避免两处 endpoint、插件门禁或用户内容合并规则漂移。
/// 这里刻意不包含 Session/Provider 文档，使恢复前刷新不会改变 checkpoint 的 CAS 基线；
/// 用户自定义段落和未知配置仍由各自的 patch 逻辑保留。
///
/// @author kongweiguang
pub(super) async fn compose_agent_runtime_documents(
    repository: &dyn AgentWorkspaceRepository,
    session: &AgentSession,
    endpoint: &str,
    plugins: Option<&PluginRegistry>,
    cancellation: tokio_util::sync::CancellationToken,
) -> AppResult<Vec<AgentWorkspaceDocument>> {
    let _ = plugins;
    // 调用方只提供已验证的全局 listener 基地址；写入磁盘前统一派生 scoped 路径，
    // 使 provider 原生配置与 context 元数据使用同一个入口。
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

/// 按读取时 revision 生成 endpoint context，None 明确表示 listener 已停止。
pub(super) fn serialize_mcp_endpoint_document(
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

/// 将受校验的 provider 元数据放进同一批 CAS 文档，避免 session 与恢复能力分批落盘。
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

/// Session 文档独占聚合副本；堆布局不改变基础设施唯一适配的旧版 TOML 契约。
///
/// @author kongweiguang
pub(super) fn serialize_session_document(
    session: &AgentSession,
    expected_revision: AgentWorkspaceRevision,
) -> AgentWorkspaceDocument {
    AgentWorkspaceDocument {
        kind: AgentWorkspaceDocumentKind::Session,
        content: AgentWorkspaceDocumentContent::Session(Box::new(session.clone())),
        expected_revision,
    }
}

/// 用 application 固定的受管标记更新说明文件，并保留用户自定义段落。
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

/// 只替换成对的受管标记，缺少闭合标记时追加新块且不吞掉原正文。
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

/// 更新 provider 原生 MCP JSON 但保留其它 server、未知配置字段和用户自定义值。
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

/// 为 Codex 设置 Kerminal 会话级 MCP endpoint，同时用 TOML 编辑器保留注释及其他配置。
///
/// Codex 会将项目级 `.codex/config.toml` 与全局 `~/.codex/config.toml` 的同键表做深合并；
/// 若受管会话继续使用 `[mcp_servers.kerminal]`，用户全局配置了 stdio 版 `kerminal-mcp` 时会触发
/// `url is not supported for stdio`。因此受管会话固定使用独立键 `[mcp_servers.kerminal_session]`，
/// 并在刷新历史会话时原地迁移旧的 Kerminal 回环 HTTP `[mcp_servers.kerminal]` 表。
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

/// 将旧版 Kerminal 写入的 `[mcp_servers.kerminal]` 回环 HTTP 表迁至 `kerminal_session`。
///
/// 仅当旧表不含 `command` 且 `url` 指向本机回环 `/mcp` 或 `/mcp/agents/...` 时才移除/迁移，
/// 保留原有前置注释与扩展字段；用户手工写入的 stdio 或非 Kerminal 服务原样保留。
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

/// 判定表是否为旧版 Kerminal 生成的本机回环 HTTP MCP 配置，避免误伤用户自建服务。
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

/// 确保 MCP JSON 的既有层级仍是 object；错误类型结构不能被默认值覆盖。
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

/// 确保 Codex MCP 配置层级为 TOML table，不通过文本替换破坏注释和相邻字段。
fn ensure_toml_table<'a>(parent: &'a mut Table, key: &str) -> AppResult<&'a mut Table> {
    parent
        .entry(key)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| AppError::configuration_corrupt("Codex config.toml"))
}

/// 所有 provider 使用唯一 live 上下文入口与保留的运行态工具；审批仍由 host 决定。
///
/// 先给出绑定终端的执行规则，再说明独立后台工具；SSH、SFTP 与 Agents 为核心固有能力，始终可用。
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
            "- Refresh live state with `kerminal.agent.target_context`, passing `agentSessionId = \"{id}\"`."
        ),
        "- Use `kerminal.help` for tool discovery; `topic = \"config\"` returns configuration rules.".to_owned(),
        endpoint_bullet,
        "- Read `nextHints` from the live target context before running commands. In visible mode, use `terminal.write` for commands on the bound terminal, ending `data` with a carriage return (`\\r`). Omit `sessionId` and pass `targetBinding.generation` as `bindingGeneration`. Check completion with `terminal.snapshot` on the same `targetTerminalSessionId`. If the binding is stale or missing, ask the user to confirm the target. Switching Tabs preserves the binding.".to_owned(),
        "- Use `ssh.command` for one-shot server commands in background mode or on an explicitly requested different host. Apply the same routing to shell commands for containers and tmux.".to_owned(),
        "- For local/remote file transfers use `sftp.transfer.enqueue`, then query `sftp.transfer.list` until completion.".to_owned(),
        "- For an independent background shell, call `terminal.create`, use its explicit `sessionId` for reads and writes, and close it after the task.".to_owned(),
        "- Keep custom text outside the managed block below; Kerminal updates only this marked block.".to_owned(),
    ];
    format!(
        "{BLOCK_START}\n# Kerminal Agent session\n\n{}\n{BLOCK_END}\n",
        bullets.join("\n")
    )
}

/// Claude 复用同一目标上下文规则，保持 provider 交接契约一致。
///
/// @author kongweiguang
fn claude_instructions(endpoint: &str) -> String {
    let section = [
        "- Follow `AGENTS.md` and refresh the live target with `kerminal.agent.target_context` before using a preferred terminal.".to_owned(),
        "- Read the live `nextHints` before terminal commands: with visible routing use `terminal.write` and `terminal.snapshot`; in background routing do not write to the preferred visible terminal and use `terminal.create` with an explicit `sessionId` instead.".to_owned(),
        "- Use `ssh.command` for one-shot server commands in background mode or on an explicitly requested different host.".to_owned(),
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

/// 序列化一个固定路径的 JSON context 文件，避免调用者传入路径或暴露绝对目录。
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

/// 生成 UTC epoch 时间戳字符串，兼容现有 Agent session schema 的秒级格式。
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
    /// 固定 Streamable HTTP context schema，供 Agent 初始化时发现自身 MCP endpoint。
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
    /// 仅持久化显式首选目标状态；Agent 自己的 CLI 不会进入用户目标列表。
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
    /// 保存实际有界并脱敏的输出，携带截断和脱敏元数据供 Agent 正确理解。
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
    /// 记录 workspace snapshot 固定路径，避免 Agent 根据绝对目录猜测持久状态文件。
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

/// 把领域状态编码成 context 文件兼容的小写枚举。
fn target_status(status: AgentTargetLiveStatus) -> &'static str {
    match status {
        AgentTargetLiveStatus::Unbound => "unbound",
        AgentTargetLiveStatus::Ready => "ready",
        AgentTargetLiveStatus::Stale => "stale",
        AgentTargetLiveStatus::Closed => "closed",
    }
}

/// 把终端实际 lifecycle 投影到 Agent context 使用的稳定小写状态。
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
#[path = "../../tests/unit/agent_workspace_documents.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/agent_template_plugin_gating.rs"]
mod plugin_gating_tests;

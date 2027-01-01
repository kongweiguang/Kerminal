//! Regression tests for Agent external document generation policy.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_domain::{
    agents::{AgentProvider, AgentProviderSession, AgentSession, AgentSessionLaunch},
    identity::AgentSessionId,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use toml_edit::DocumentMut;

use kerminal_application::{AppError, AppResult};

use crate::repository::{
    AgentProviderSessionSnapshot, AgentWorkspaceDocument, AgentWorkspaceDocumentContent,
    AgentWorkspaceDocumentKind, AgentWorkspaceDocumentSnapshot, AgentWorkspaceRepository,
    AgentWorkspaceRevision, AgentWorkspaceSessionSnapshot, AgentWorkspaceWriteReceipt,
};

use super::{
    SessionDocumentWrite, WorkspaceSnapshotInput, agent_instructions_with, codex_config,
    compose_workspace_documents,
};

/// Tests reuse the production template entry instead of exposing test-only wrappers in src.
///
/// @author kongweiguang
fn agent_instructions(session: &AgentSession, endpoint: &str) -> String {
    agent_instructions_with(session, endpoint)
}

struct CodexConfigRepository {
    session_id: AgentSessionId,
    snapshot: AgentWorkspaceDocumentSnapshot,
}

#[async_trait]
impl AgentWorkspaceRepository for CodexConfigRepository {
    /// The test repository only provides fixed read snapshots of Codex documents, without constructing filesystem state.
    fn workspace_root(&self) -> String {
        "C:/test/kerminal".to_owned()
    }

    /// Unused creation ports must fail explicitly, preventing the test fake from silently forging persistence success.
    async fn create_session_root(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<String> {
        Err(AppError::unsupported("测试仓储不支持创建会话目录"))
    }

    /// Unused rollback ports fail explicitly, keeping the fake capability boundary visible.
    async fn rollback_created_session_root(
        &self,
        _agent_session_id: AgentSessionId,
    ) -> AppResult<()> {
        Err(AppError::unsupported("测试仓储不支持回滚会话目录"))
    }

    /// Aggregated reads are not part of this test input, preventing the fake from providing fictitious session metadata.
    async fn read_session(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot> {
        Err(AppError::unsupported("测试仓储不支持读取会话聚合"))
    }

    /// List queries are not part of this test input, preventing the fake from misleading callers into depending on empty lists.
    async fn list_sessions(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceSessionSnapshot>> {
        Err(AppError::unsupported("测试仓储不支持列出会话"))
    }

    /// Codex configuration returns a fixed snapshot; other managed documents return missing snapshots as on first creation,
    /// so the assembly test can verify the actually written endpoint without a filesystem.
    async fn read_document(
        &self,
        agent_session_id: AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceDocumentSnapshot> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("测试读取已取消"));
        }
        if agent_session_id != self.session_id {
            return Err(AppError::invalid("测试读取目标与固定快照不匹配"));
        }
        if kind == AgentWorkspaceDocumentKind::CodexConfig {
            return Ok(self.snapshot.clone());
        }
        Ok(AgentWorkspaceDocumentSnapshot {
            contents: None,
            revision: AgentWorkspaceRevision::Missing,
        })
    }

    /// Provider state does not participate in the Codex patch regression; refuse to provide fictitious snapshots.
    async fn read_provider_session(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentProviderSessionSnapshot> {
        Err(AppError::unsupported("测试仓储不支持读取 Provider 元数据"))
    }

    /// Provider writes do not participate in this test, avoiding bypassing real revision validation.
    async fn write_provider_session(
        &self,
        _agent_session_id: AgentSessionId,
        _provider_session: AgentProviderSession,
        _expected_revision: AgentWorkspaceRevision,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceWriteReceipt> {
        Err(AppError::unsupported("测试仓储不支持写入 Provider 元数据"))
    }

    /// Batch commit is outside pure patch tests; CAS input is carried by the generated document and checked in assertions.
    async fn write_documents(
        &self,
        _agent_session_id: AgentSessionId,
        _documents: Vec<AgentWorkspaceDocument>,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        Err(AppError::unsupported("测试仓储不支持提交文档"))
    }
}

/// Drive the production helper with a valid domain session so the test does not rebuild Codex configuration patch logic.
fn codex_session() -> AgentSession {
    AgentSession::new(
        AgentSessionId::new(),
        AgentProvider::Codex,
        None,
        "Codex 回归会话".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "C:/test/kerminal".to_owned(),
        "C:/test/kerminal/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "C:/test/kerminal/agents/session".to_owned(),
        },
        None,
        None,
    )
    .expect("测试会话应满足领域不变量")
}

/// New external Agent sessions should discover the actually retained SSH, transfer, and explicit terminal entries, and must not be guided toward legacy container tools.
///
/// @author kongweiguang
#[test]
fn agent_instructions_reference_the_retained_runtime_tools() {
    let session = codex_session();
    let instructions = agent_instructions(&session, "http://127.0.0.1:37657/mcp/agents/test");
    assert!(instructions.contains("`ssh_command`"));
    assert!(instructions.contains("`sftp_transfer_enqueue`"));
    assert!(instructions.contains("`sftp_transfer_list`"));
    assert!(instructions.contains("`terminal_create`"));
    assert!(!instructions.contains("`container.files."));
    assert!(!instructions.contains("`tmux."));
}

/// Assembly must derive the verified global base into a session-scoped address and write it into both
/// the provider-native configuration and the endpoint context; otherwise the CLI connects to the global route and Agent target isolation fails.
///
/// @author kongweiguang
#[tokio::test]
async fn composed_provider_config_and_context_share_scoped_endpoint() {
    let session = codex_session();
    let repository = CodexConfigRepository {
        session_id: session.agent_session_id.clone(),
        snapshot: AgentWorkspaceDocumentSnapshot {
            contents: None,
            revision: AgentWorkspaceRevision::Missing,
        },
    };
    let documents = compose_workspace_documents(
        &repository,
        SessionDocumentWrite {
            session: &session,
            expected_revision: AgentWorkspaceRevision::Missing,
        },
        None,
        "http://127.0.0.1:40137/mcp",
        None,
        WorkspaceSnapshotInput {
            target_session_id: None,
            output: "",
            max_bytes: 1024,
            truncated: false,
            redacted: false,
        },
        None,
        CancellationToken::new(),
    )
    .await
    .expect("组合装配应生成任务会话文档");
    let expected = format!(
        "http://127.0.0.1:40137/mcp/agents/{}",
        session.agent_session_id.as_str()
    );

    let codex = documents
        .iter()
        .find(|document| document.kind == AgentWorkspaceDocumentKind::CodexConfig)
        .expect("Codex 会话必须生成 provider 配置");
    let AgentWorkspaceDocumentContent::Text(codex) = &codex.content else {
        panic!("Codex configuration must remain a text document");
    };
    let codex = codex
        .parse::<DocumentMut>()
        .expect("组合后的 Codex 配置仍是有效 TOML");
    assert_eq!(
        codex["mcp_servers"]["kerminal_session"]["url"].as_str(),
        Some(expected.as_str()),
        "provider 配置必须使用与 HTTP server 相同的 scoped 路径"
    );
    assert!(
        codex["mcp_servers"].get("kerminal").is_none(),
        "受管 Codex 配置不能占用全局 stdio 使用的 kerminal 键"
    );

    let context = documents
        .iter()
        .find(|document| document.kind == AgentWorkspaceDocumentKind::McpEndpointContext)
        .expect("组合装配必须生成 endpoint context");
    let AgentWorkspaceDocumentContent::Text(context) = &context.content else {
        panic!("endpoint context must remain a text document");
    };
    let context: Value = serde_json::from_str(context).expect("endpoint context 仍是有效 JSON");
    assert_eq!(context["endpoint"].as_str(), Some(expected.as_str()));
}

/// A real patch should only update Kerminal-managed fields, preserving comments, other servers, and unknown extension keys.
#[tokio::test]
async fn codex_config_patch_preserves_user_content_and_cas_revision() {
    let session = codex_session();
    let expected_revision = AgentWorkspaceRevision::Sha256("read-revision-41".to_owned());
    let source = r#"# user root comment
theme = "dark"
vendor_root = "keep-root"

# another MCP server remains user-owned
[mcp_servers.other]
command = "other-cli"
args = ["--keep"]
vendor_option = "keep-other"

# Kerminal section comment remains present
[mcp_servers.kerminal_session]
url = "http://127.0.0.1:3000/old"
default_tools_approval_mode = "manual"
tool_timeout_sec = 17
enabled = false
type = "stdio"
vendor_option = "keep-kerminal"
"#;
    let repository = CodexConfigRepository {
        session_id: session.agent_session_id.clone(),
        snapshot: AgentWorkspaceDocumentSnapshot {
            contents: Some(source.to_owned()),
            revision: expected_revision.clone(),
        },
    };

    let patched = codex_config(
        &repository,
        &session,
        "http://127.0.0.1:40137/mcp",
        CancellationToken::new(),
    )
    .await
    .expect("Codex patch 应保留合法用户配置并生成文档");

    assert_eq!(patched.kind, AgentWorkspaceDocumentKind::CodexConfig);
    assert_eq!(patched.expected_revision, expected_revision);
    let AgentWorkspaceDocumentContent::Text(patched_contents) = patched.content else {
        panic!("Codex configuration must remain a text document");
    };
    assert!(patched_contents.contains("# user root comment"));
    assert!(patched_contents.contains("# another MCP server remains user-owned"));
    assert!(patched_contents.contains("# Kerminal section comment remains present"));

    let document = patched_contents
        .parse::<DocumentMut>()
        .expect("patch 输出仍是有效 TOML");
    assert_eq!(document["theme"].as_str(), Some("dark"));
    assert_eq!(document["vendor_root"].as_str(), Some("keep-root"));
    assert_eq!(
        document["mcp_servers"]["other"]["command"].as_str(),
        Some("other-cli")
    );
    assert_eq!(
        document["mcp_servers"]["other"]["args"][0].as_str(),
        Some("--keep")
    );
    assert_eq!(
        document["mcp_servers"]["other"]["vendor_option"].as_str(),
        Some("keep-other")
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["url"].as_str(),
        Some("http://127.0.0.1:40137/mcp")
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["default_tools_approval_mode"].as_str(),
        Some("prompt")
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["tool_timeout_sec"].as_integer(),
        Some(60)
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["type"].as_str(),
        Some("stdio")
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["vendor_option"].as_str(),
        Some("keep-kerminal")
    );
}

/// The Kerminal loopback HTTP `[mcp_servers.kerminal]` in legacy sessions should migrate to `kerminal_session` with the old key removed,
/// avoiding conflicts with the stdio `[mcp_servers.kerminal]` of the user global `~/.codex/config.toml` when resuming.
///
/// @author kongweiguang
#[tokio::test]
async fn codex_config_migrates_legacy_kerminal_http_server_without_touching_user_stdio() {
    let session = codex_session();
    let legacy_source = format!(
        "# legacy comment stays\n[mcp_servers.kerminal]\nurl = \"http://127.0.0.1:37659/mcp/agents/{}\"\ndefault_tools_approval_mode = \"prompt\"\ntool_timeout_sec = 60\nenabled = true\n",
        session.agent_session_id.as_str()
    );
    let repository = CodexConfigRepository {
        session_id: session.agent_session_id.clone(),
        snapshot: AgentWorkspaceDocumentSnapshot {
            contents: Some(legacy_source),
            revision: AgentWorkspaceRevision::Sha256("legacy-rev".to_owned()),
        },
    };
    let endpoint = format!(
        "http://127.0.0.1:40137/mcp/agents/{}",
        session.agent_session_id.as_str()
    );

    let patched = codex_config(&repository, &session, &endpoint, CancellationToken::new())
        .await
        .expect("旧版 Kerminal HTTP 配置应平滑迁移");
    let AgentWorkspaceDocumentContent::Text(contents) = patched.content else {
        panic!("Codex configuration must remain a text document");
    };
    assert!(contents.contains("# legacy comment stays"));
    let document = contents
        .parse::<DocumentMut>()
        .expect("迁移后的 Codex 配置应为有效 TOML");
    assert!(
        document["mcp_servers"].get("kerminal").is_none(),
        "旧版回环 HTTP kerminal 表必须移除，防止与全局 stdio 配置深合并冲突"
    );
    assert_eq!(
        document["mcp_servers"]["kerminal_session"]["url"].as_str(),
        Some(endpoint.as_str())
    );

    let user_stdio_source = "[mcp_servers.kerminal]\ncommand = \"kerminal-mcp.exe\"\nargs = []\n";
    let user_repo = CodexConfigRepository {
        session_id: session.agent_session_id.clone(),
        snapshot: AgentWorkspaceDocumentSnapshot {
            contents: Some(user_stdio_source.to_owned()),
            revision: AgentWorkspaceRevision::Sha256("stdio-rev".to_owned()),
        },
    };
    let preserved = codex_config(&user_repo, &session, &endpoint, CancellationToken::new())
        .await
        .expect("用户手工配置的 stdio kerminal 应原样保留");
    let AgentWorkspaceDocumentContent::Text(preserved_contents) = preserved.content else {
        panic!("Codex configuration must remain a text document");
    };
    let preserved_doc = preserved_contents
        .parse::<DocumentMut>()
        .expect("保留用户 stdio 后仍是有效 TOML");
    assert_eq!(
        preserved_doc["mcp_servers"]["kerminal"]["command"].as_str(),
        Some("kerminal-mcp.exe")
    );
    assert!(
        preserved_doc["mcp_servers"]["kerminal"]
            .get("url")
            .is_none()
    );
    assert_eq!(
        preserved_doc["mcp_servers"]["kerminal_session"]["url"].as_str(),
        Some(endpoint.as_str())
    );
}

/// Debug output shows only the document kind; it must never expand user content or CAS revision material.
#[test]
fn workspace_document_debug_redacts_text_and_revision() {
    let document = AgentWorkspaceDocument {
        kind: AgentWorkspaceDocumentKind::AgentInstructions,
        content: AgentWorkspaceDocumentContent::Text("secret-token-value".to_owned()),
        expected_revision: AgentWorkspaceRevision::Sha256("private-revision".to_owned()),
    };

    let debug = format!("{document:?}");

    assert!(!debug.contains("secret-token-value"));
    assert!(!debug.contains("private-revision"));
    assert!(debug.contains("Text"));
}

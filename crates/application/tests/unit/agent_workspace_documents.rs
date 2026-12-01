//! Agent 外置文档生成策略的回归测试。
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

use crate::{
    AppError, AppResult,
    agents::{
        AgentProviderSessionSnapshot, AgentWorkspaceDocument, AgentWorkspaceDocumentContent,
        AgentWorkspaceDocumentKind, AgentWorkspaceDocumentSnapshot, AgentWorkspaceRepository,
        AgentWorkspaceRevision, AgentWorkspaceSessionSnapshot, AgentWorkspaceWriteReceipt,
    },
};

use super::{
    SessionDocumentWrite, WorkspaceSnapshotInput, agent_instructions_with, codex_config,
    compose_workspace_documents,
};

/// 测试复用生产模板入口，不在 src 暴露 test-only 包装。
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
    /// 测试仓储只提供 Codex 文档的固定读取快照，不构造文件系统状态。
    fn workspace_root(&self) -> String {
        "C:/test/kerminal".to_owned()
    }

    /// 未使用的创建端口必须显式失败，避免测试 fake 静默伪造持久化成功。
    async fn create_session_root(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<String> {
        Err(AppError::unsupported("测试仓储不支持创建会话目录"))
    }

    /// 未使用的回滚端口显式失败，保持 fake 的能力边界可见。
    async fn rollback_created_session_root(
        &self,
        _agent_session_id: AgentSessionId,
    ) -> AppResult<()> {
        Err(AppError::unsupported("测试仓储不支持回滚会话目录"))
    }

    /// 聚合读取不属于本测试输入，避免 fake 提供虚构会话元数据。
    async fn read_session(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot> {
        Err(AppError::unsupported("测试仓储不支持读取会话聚合"))
    }

    /// 列表查询不属于本测试输入，避免 fake 误导调用方依赖空列表。
    async fn list_sessions(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceSessionSnapshot>> {
        Err(AppError::unsupported("测试仓储不支持列出会话"))
    }

    /// Codex 配置返回固定快照；其他受管文档按首次创建返回缺失快照，
    /// 让组合装配测试不需要文件系统即可验证实际写入的 endpoint。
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

    /// Provider 状态不参与 Codex patch 回归，拒绝提供虚构快照。
    async fn read_provider_session(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentProviderSessionSnapshot> {
        Err(AppError::unsupported("测试仓储不支持读取 Provider 元数据"))
    }

    /// Provider 写入不参与本测试，避免绕过真实 revision 验证。
    async fn write_provider_session(
        &self,
        _agent_session_id: AgentSessionId,
        _provider_session: AgentProviderSession,
        _expected_revision: AgentWorkspaceRevision,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceWriteReceipt> {
        Err(AppError::unsupported("测试仓储不支持写入 Provider 元数据"))
    }

    /// 批量提交不属于纯 patch 测试；CAS 输入由生成文档携带并在断言中核对。
    async fn write_documents(
        &self,
        _agent_session_id: AgentSessionId,
        _documents: Vec<AgentWorkspaceDocument>,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        Err(AppError::unsupported("测试仓储不支持提交文档"))
    }
}

/// 用合法领域会话驱动生产 helper，避免测试另造 Codex 配置 patch 逻辑。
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

/// 外部 Agent 新会话应发现实际保留的 SSH、传输和显式终端入口，不能被引导调用旧容器工具。
///
/// @author kongweiguang
#[test]
fn agent_instructions_reference_the_retained_runtime_tools() {
    let session = codex_session();
    let instructions = agent_instructions(&session, "http://127.0.0.1:37657/mcp/agents/test");
    assert!(instructions.contains("`ssh.command`"));
    assert!(instructions.contains("`sftp.transfer.enqueue`"));
    assert!(instructions.contains("`sftp.transfer.list`"));
    assert!(instructions.contains("`terminal.create`"));
    assert!(!instructions.contains("`container.files."));
    assert!(!instructions.contains("`tmux."));
}

/// 组合装配必须把已验证的全局 base 派生为 session-scoped 地址，并同时写进
/// provider 原生配置和 endpoint context；否则 CLI 会连到全局路由，Agent 目标隔离失效。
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

/// 真实 patch 应只更新 Kerminal 管理字段，保留注释、其他 server 和未知扩展键。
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

/// 历史会话里的 Kerminal 回环 HTTP `[mcp_servers.kerminal]` 应迁至 `kerminal_session` 并移除旧键，
/// 避免继续恢复时与用户全局 `~/.codex/config.toml` 的 stdio `[mcp_servers.kerminal]` 冲突。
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

/// Debug 只显示文档种类，不得展开用户正文或 CAS revision 内容。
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

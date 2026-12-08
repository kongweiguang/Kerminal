//! Agent 工作区模板完整指令输出回归测试。
//!
//! 模板是外部 Agent 的首要提示来源，确保核心运行态工具与绑定路由说明结构完整。
//!
//! @author kongweiguang

use kerminal_domain::{
    agents::{AgentProvider, AgentSession, AgentSessionLaunch},
    identity::AgentSessionId,
};

use super::{agent_instructions_with, claude_instructions};

/// 复用合法领域会话，避免模板测试自行构造不满足不变量的输入。
///
/// @author kongweiguang
fn codex_session() -> AgentSession {
    AgentSession::new(
        AgentSessionId::new(),
        AgentProvider::Codex,
        None,
        "模板过滤会话".to_owned(),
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

/// 模板应先解释绑定终端的路由，再推荐独立的后台 SSH，避免模型把后台当成通用入口。
///
/// @author kongweiguang
#[test]
fn instructions_preserve_bound_routing_and_core_runtime_tools() {
    let session = codex_session();
    let endpoint = "http://127.0.0.1:37657/mcp/agents/test";

    let instructions = agent_instructions_with(&session, endpoint);
    for needle in [
        "`ssh_command`",
        "`sftp_transfer_enqueue`",
        "`sftp_transfer_list`",
        "`kerminal_agent_target_context`",
        "`terminal_create`",
    ] {
        assert!(instructions.contains(needle), "template keeps {needle}");
    }

    let bound_pos = instructions
        .find("use `terminal_write` for commands on the bound terminal")
        .expect("bound terminal routing is present");
    let server_pos = instructions
        .find("Use `ssh_command` for one-shot server commands in background mode or on an explicitly requested different host")
        .expect("SSH advice respects bound terminal routing");
    assert!(bound_pos < server_pos);
    assert!(instructions.contains("`bindingGeneration`"));
    assert!(instructions.contains("`kerminal_session`"));
    assert!(!instructions.contains("Run non-interactive server commands with `ssh_command`."));
    assert!(!instructions.contains("\n\n\n"));
    assert!(!instructions.contains("\n- \n"));

    let claude = claude_instructions(endpoint);
    assert!(claude.contains("@AGENTS.md"));
    assert!(claude.contains("`kerminal_agent_target_context`"));
    assert!(claude.contains("`ssh_command`"));
    assert!(claude.contains("MCP host policy"));
    assert!(!claude.contains("\n\n\n"));
}

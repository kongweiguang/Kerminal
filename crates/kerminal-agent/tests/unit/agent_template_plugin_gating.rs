//! Regression tests for the complete instruction output of the Agent workspace template.
//!
//! The template is the primary prompt source for external Agents, ensuring the core runtime tools and binding routing instructions are structurally complete.
//!
//! @author kongweiguang

use kerminal_core::model::{
    agents::{AgentProvider, AgentSession, AgentSessionLaunch},
    identity::AgentSessionId,
};

use super::{agent_instructions_with, claude_instructions};

/// Reuse a valid domain session so the template test does not construct inputs that violate invariants.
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

/// The template should first explain the routing of the bound terminal, then recommend the independent background SSH, so the model does not treat background execution as the generic entry point.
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

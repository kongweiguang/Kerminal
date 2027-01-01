//! Accept real local/SSH PTYs and Agent-scoped HTTP context bound to the real UI owner.
//!
//! @author kongweiguang

use std::{path::Path, time::Duration};

use kerminal_application::{
    agents::{AgentService, CreateAgentSessionRequest},
    preferences::settings::{AgentLauncherSettings, CustomAgentDefinition},
    sessions::CreateSessionRequest,
};
use kerminal_domain::{
    agents::{AgentSessionScope, AgentTargetBinding, AgentTargetLiveStatus},
    identity::{HostId, PaneId, TabId},
    sessions::{SessionOwner, SessionTarget, SshSessionTarget, TerminalSize},
};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ClientConfig},
    transport::StreamableHttpClientTransport,
};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{DesktopComposition, Harness, text};

/// Output markers must be produced by shell concatenation, avoiding judging execution success from terminal input echo alone.
pub(super) async fn run(h: &Harness, composition: &DesktopComposition, endpoint: &str) {
    let local = h
        .call(
            "terminal_create",
            json!({"cwd": h.root, "cols": 120, "rows": 30}),
        )
        .await;
    let local_id = text(&local, "sessionId");
    assert_eq!(local["headless"], true);
    assert_eq!(local["ui"]["tabCreated"], false);
    let list = h.call("terminal_list", json!({})).await;
    assert!(
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == local_id)
    );
    let write = h
        .call(
            "terminal_write",
            json!({"sessionId": local_id, "data": "Write-Output ('MCP_LOCAL_' + 'EXECUTED')\r"}),
        )
        .await;
    assert!(write["bytesWritten"].as_u64().unwrap() > 0);
    wait_output(h, &local_id, "MCP_LOCAL_EXECUTED").await;
    h.call(
        "terminal_resize",
        json!({"sessionId": local_id, "cols": 101, "rows": 37}),
    )
    .await;
    let snapshot = h
        .call("terminal_snapshot", json!({"sessionId": local_id}))
        .await;
    assert_eq!(snapshot["session"]["cols"], 101);
    assert_eq!(snapshot["session"]["rows"], 37);
    h.call("terminal_close", json!({"sessionId": local_id}))
        .await;
    assert!(
        !h.call("terminal_list", json!({})).await["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == local_id)
    );
    h.error(
        "terminal_write",
        json!({"sessionId": local_id, "data": "must not reach a different terminal"}),
    )
    .await;
    h.error("terminal_create", json!({"cols": 0})).await;

    let remote = h.call("terminal_create", json!({"target": "ssh", "hostId": "right-rail-fixture", "cwd": h.fixture["remoteSftpDirectory"]})).await;
    let remote_id = text(&remote, "sessionId");
    h.call(
        "terminal_write",
        json!({"sessionId": remote_id, "data": "printf 'MCP_REMOTE_%s\\n' 'EXECUTED'\r"}),
    )
    .await;
    wait_output(h, &remote_id, "MCP_REMOTE_EXECUTED").await;
    h.call("terminal_close", json!({"sessionId": remote_id}))
        .await;
    scoped_agent_target(h, composition, endpoint).await;
}

/// Poll bounded snapshots for execution effects, without fixed sleeps or waiting on user window state.
async fn wait_output(h: &Harness, id: &str, marker: &str) {
    timeout(Duration::from_secs(20), async {
        loop {
            let snapshot = h.call("terminal_snapshot", json!({"sessionId": id})).await;
            if text(&snapshot["snapshot"], "data").contains(marker) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("real PTY must execute and return the marker");
}

/// Cover the user terminal path with the same SSH fixture and explicit UI owner, avoiding background PTY mistaken as echo pass.
///
/// @author kongweiguang
async fn scoped_agent_target(h: &Harness, composition: &DesktopComposition, endpoint: &str) {
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let host_id = HostId::parse("right-rail-fixture").unwrap();
    let session = composition
        .sessions
        .create(CreateSessionRequest {
            target: SessionTarget::Ssh(SshSessionTarget {
                host_id: host_id.clone(),
                working_directory: Some(text(&h.fixture, "remoteSftpDirectory").into()),
                command: None,
            }),
            owner: SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            },
            size: TerminalSize::default(),
            initial_palette: None,
        })
        .await
        .unwrap();
    let mut binding = AgentTargetBinding::unbound(0);
    binding.terminal_session_id = Some(session.session_id);
    binding.tab_id = Some(tab_id);
    binding.pane_id = Some(pane_id);
    binding.target_kind = Some("ssh".into());
    binding.target_ref = Some(host_id.to_string());
    binding.live_status = AgentTargetLiveStatus::Ready;
    agent_context(h, composition, endpoint, binding).await;
}

/// Connect via the actually generated endpoint and verify in the same client that switches take effect live, command read-back, and target invalidation.
async fn agent_context(
    h: &Harness,
    composition: &DesktopComposition,
    endpoint: &str,
    binding: AgentTargetBinding,
) {
    let terminal_id = binding.terminal_session_id.as_ref().unwrap().to_string();
    let settings = composition.preferences.load_settings().await.unwrap();
    let mut updated = settings.settings;
    let definition = CustomAgentDefinition::new(
        "MCP acceptance local CLI",
        "Write-Output 'LOCAL_AGENT_READY'; Start-Sleep -Seconds 180",
    );
    let key = format!("custom:{}", definition.id);
    updated.agent_launcher = AgentLauncherSettings {
        selected_agent_key: key,
        custom_agents: vec![definition],
    };
    updated.terminal.agent_commands_in_terminal = true;
    composition
        .preferences
        .save_settings(updated, settings.revision)
        .await
        .unwrap();
    let agent = composition
        .agent_manager
        .create(
            CreateAgentSessionRequest {
                title: Some("MCP live acceptance".into()),
                scope: AgentSessionScope::Global,
                target: binding,
                launcher_key: None,
                initial_palette: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let id = agent.session.agent_session_id.as_str();
    let context_file = Path::new(&agent.session.session_root).join("context/mcp-endpoint.json");
    let generated: Value = serde_json::from_slice(&std::fs::read(context_file).unwrap()).unwrap();
    let scoped_endpoint = text(&generated, "endpoint");
    assert_eq!(generated["agentSessionId"], id);
    assert_eq!(scoped_endpoint, format!("{endpoint}/agents/{id}"));
    let client = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_uri(scoped_endpoint))
        .await
        .unwrap();
    assert_eq!(client.peer().list_all_tools().await.unwrap().len(), 23);
    let call = async |tool: &'static str, args: Value, expect_error: bool| {
        let result = timeout(
            Duration::from_secs(30),
            client.peer().call_tool(
                CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let value = result.structured_content.unwrap();
        assert_eq!(
            result.is_error.unwrap_or(false),
            expect_error,
            "{tool}: {value}"
        );
        value
    };
    let value = call(
        "kerminal_agent_target_context",
        json!({"agentSessionId": id}),
        false,
    )
    .await;
    assert_eq!(
        value["data"]["agentSession"]["session"]["agent_session_id"],
        id
    );
    assert_eq!(value["data"]["terminal"]["session"]["id"], terminal_id);
    let generation = value["data"]["targetBinding"]["generation"]
        .as_u64()
        .unwrap();
    let ssh_args = json!({"name": "Right rail fixture", "command": "printf MCP_AGENT_BACKGROUND"});
    let blocked = call("ssh_command", ssh_args.clone(), true).await;
    assert_eq!(blocked["data"]["route"], "visible");
    assert_eq!(blocked["data"]["hostId"], "right-rail-fixture");
    let visible_write =
        json!({"bindingGeneration": generation, "data": "printf 'MCP_AGENT_%s\\n' 'VISIBLE'\r"});
    let written = call("terminal_write", visible_write.clone(), false).await;
    assert_eq!(
        written["data"]["bytesWritten"],
        text(&visible_write, "data").len()
    );
    wait_output(h, &terminal_id, "MCP_AGENT_VISIBLE").await;
    let readback = call(
        "terminal_snapshot",
        json!({"sessionId": terminal_id}),
        false,
    )
    .await;
    assert!(text(&readback["data"]["snapshot"], "data").contains("MCP_AGENT_VISIBLE"));

    let settings = composition.preferences.load_settings().await.unwrap();
    let mut updated = settings.settings;
    updated.terminal.agent_commands_in_terminal = false;
    composition
        .preferences
        .save_settings(updated, settings.revision)
        .await
        .unwrap();
    call("terminal_write", visible_write.clone(), true).await;
    let background = call("ssh_command", ssh_args.clone(), false).await;
    assert_eq!(background["data"]["output"]["exitCode"], 0);
    assert_eq!(
        background["data"]["output"]["stdout"],
        "MCP_AGENT_BACKGROUND"
    );
    let readback = call(
        "terminal_snapshot",
        json!({"sessionId": terminal_id}),
        false,
    )
    .await;
    assert!(!text(&readback["data"]["snapshot"], "data").contains("MCP_AGENT_BACKGROUND"));

    let settings = composition.preferences.load_settings().await.unwrap();
    let mut updated = settings.settings;
    updated.terminal.agent_commands_in_terminal = true;
    composition
        .preferences
        .save_settings(updated, settings.revision)
        .await
        .unwrap();
    h.call("terminal_close", json!({"sessionId": terminal_id}))
        .await;
    call("terminal_write", visible_write, true).await;
    assert_eq!(
        call("ssh_command", ssh_args, true).await["data"]["route"],
        "visible"
    );
    h.verified
        .lock()
        .await
        .insert("kerminal_agent_target_context".into());
    println!("live MCP OK: generated Agent endpoint and bound SSH routing");
    client.cancel().await.unwrap();
    composition
        .agent_manager
        .archive(agent.session.agent_session_id, CancellationToken::new())
        .await
        .unwrap();
}

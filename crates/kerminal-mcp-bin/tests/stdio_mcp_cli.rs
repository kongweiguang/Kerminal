//! End-to-end integration tests for the windowless `kerminal-mcp` binary, all using isolated temp directories without touching the user's real config root.
//!
//! @author kongweiguang

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

use kerminal_core::model::plugins::PluginId;
use kerminal_storage::{plugin_store::store::PluginStore, storage::StorageCoordinator};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "support/stdio_mcp_log_recovery.rs"]
mod stdio_mcp_log_recovery;

const PROTOCOL_VERSION: &str = "2025-11-25";

struct StdioMcpProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl StdioMcpProcess {
    /// Launch a real `kerminal-mcp` child process and force-bind the isolated config root so tests cause zero pollution.
    fn spawn(config_root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
            .arg("--config-root")
            .arg(config_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn kerminal-mcp binary");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        let encoded = serde_json::to_string(message).expect("encode JSON-RPC message");
        writeln!(stdin, "{encoded}").expect("write JSON-RPC line");
        stdin.flush().expect("flush JSON-RPC line");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let mut line = String::new();
            let bytes = self
                .stdout
                .read_line(&mut line)
                .expect("read JSON-RPC response line");
            assert!(bytes > 0, "kerminal-mcp closed stdout unexpectedly");
            let parsed: Value = serde_json::from_str(line.trim()).unwrap_or_else(|error| {
                panic!("stdout contained non-JSON-RPC data: {error}; raw={line:?}")
            });
            if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                return parsed;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "kerminal-cli-test", "version": "0.1.0" }
            }),
        );
        assert!(
            response.get("result").is_some(),
            "initialize returned error: {response}"
        );
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        response
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        assert!(
            response.get("result").is_some(),
            "tools/call {name} returned JSON-RPC error: {response}"
        );
        response["result"].clone()
    }

    /// Closing stdin triggers EOF; confirm the child cleans up within a bounded time and returns exit code 0.
    fn close_and_wait(mut self) -> std::process::ExitStatus {
        self.stdin.take();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().expect("poll kerminal-mcp exit") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "kerminal-mcp did not exit within timeout after stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for StdioMcpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Verify exit codes and pure stdout boundaries for `--help`, `--version`, and invalid arguments.
///
/// @author kongweiguang
#[test]
fn cli_flags_and_invalid_arguments_keep_stdout_clean() {
    let help = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("kerminal-mcp"));

    let version = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(version.status.success());
    assert!(
        String::from_utf8_lossy(&version.stdout)
            .trim()
            .starts_with("kerminal-mcp ")
    );

    let invalid = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .arg("--unknown-flag")
        .output()
        .expect("run invalid flag");
    assert_eq!(invalid.status.code(), Some(2));
    assert!(
        invalid.stdout.is_empty(),
        "invalid CLI arguments must never pollute stdout"
    );
    assert!(!invalid.stderr.is_empty());
}

/// Launch real `kerminal-mcp` on a fresh isolated root, completing init, catalog, snapshot, config validation, background PTY lifecycle, and EOF exit.
///
/// @author kongweiguang
#[test]
fn stdio_binary_runs_end_to_end_terminal_lifecycle_and_exits_cleanly() {
    let root = TempDir::new().expect("create isolated root");
    let mut client = StdioMcpProcess::spawn(root.path());
    client.initialize();

    let tools_response = client.request("tools/list", json!({}));
    let tools = tools_response["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 22);
    assert!(tools.iter().any(|tool| tool["name"] == "host_list"));
    assert!(tools.iter().any(|tool| tool["name"] == "sftp_list"));
    assert!(
        !tools
            .iter()
            .any(|tool| tool["name"] == "kerminal_agent_target_context")
    );

    let snapshot = client.call_tool("kerminal_runtime_snapshot", json!({}));
    assert_eq!(
        snapshot["structuredContent"]["data"]["runtime"]["transport"],
        "stdio"
    );
    assert_eq!(
        snapshot["structuredContent"]["data"]["runtime"]["hostCount"],
        0
    );
    assert_eq!(
        snapshot["structuredContent"]["data"]["diagnostics"]
            .as_array()
            .expect("diagnostics array")
            .len(),
        0
    );

    let validation = client.call_tool("kerminal_config_validate", json!({}));
    assert_eq!(validation["isError"], Value::Bool(false));

    // Cover help (including exact errors for mixed cross-topic arguments), host discovery, private key save and passphrase-free update, local file transfer, and terminal waitMs loop.
    let help = client.call_tool("kerminal_help", json!({ "topic": "overview" }));
    assert_eq!(help["isError"], Value::Bool(false));
    assert_eq!(help["structuredContent"]["data"]["transport"], "stdio");
    let bad_help = client.call_tool(
        "kerminal_help",
        json!({ "topic": "overview", "includeSchemas": false }),
    );
    assert_eq!(bad_help["isError"], Value::Bool(true));
    assert!(
        bad_help["structuredContent"]["error"]
            .as_str()
            .is_some_and(|message| message.contains("includeSchemas") && message.contains("tools"))
    );

    let forwards = client.call_tool("port_forward_list", json!({}));
    assert_eq!(forwards["isError"], Value::Bool(false));

    let upserted = client.call_tool(
        "kerminal_host_upsert_with_credential",
        json!({
            "name": "stdio-lab",
            "host": "127.0.0.1",
            "port": 2222,
            "username": "tester",
            "password": "stdio-host-password",
            "tags": ["lab"]
        }),
    );
    assert_eq!(
        upserted["isError"],
        Value::Bool(false),
        "host upsert failed: {upserted}"
    );
    let host_id = upserted["structuredContent"]["data"]["hostId"]
        .as_str()
        .expect("upserted host id")
        .to_owned();

    // Do not re-upload password, note, or name on update; the original encrypted vault reference should be reused.
    let updated = client.call_tool(
        "kerminal_host_upsert_with_credential",
        json!({
            "id": host_id,
            "name": "stdio-lab-renamed",
            "host": "127.0.0.1",
            "port": 2222,
            "username": "tester",
            "note": "updated without password"
        }),
    );
    assert_eq!(
        updated["isError"],
        Value::Bool(false),
        "host metadata update without password failed: {updated}"
    );
    assert_eq!(updated["structuredContent"]["data"]["authType"], "password");
    assert!(
        updated["structuredContent"]["data"]["secretRef"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );

    // Create a private-key auth host, verifying privateKey enters vault and host_list discovers it without leaking any secret field.
    let key_host = client.call_tool(
        "kerminal_host_upsert_with_credential",
        json!({
            "name": "stdio-key-box",
            "host": "127.0.0.1",
            "port": 1,
            "username": "deploy",
            "authType": "privateKey",
            "privateKey": "-----BEGIN OPENSSH PRIVATE KEY-----\nTEST\n-----END OPENSSH PRIVATE KEY-----\n"
        }),
    );
    assert_eq!(
        key_host["isError"],
        Value::Bool(false),
        "privateKey host upsert failed: {key_host}"
    );
    assert_eq!(
        key_host["structuredContent"]["data"]["authType"],
        "privateKey"
    );

    // Switching the same existing host from password to privateKey then to agent must not report auth mode mismatch.
    let switched_to_key = client.call_tool(
        "kerminal_host_upsert_with_credential",
        json!({
            "id": host_id,
            "name": "stdio-lab-renamed",
            "host": "127.0.0.1",
            "port": 2222,
            "username": "tester",
            "authType": "privateKey",
            "privateKey": "-----BEGIN OPENSSH PRIVATE KEY-----\nSWITCH\n-----END OPENSSH PRIVATE KEY-----\n"
        }),
    );
    assert_eq!(
        switched_to_key["isError"],
        Value::Bool(false),
        "switching password host to privateKey failed: {switched_to_key}"
    );
    assert_eq!(
        switched_to_key["structuredContent"]["data"]["authType"],
        "privateKey"
    );
    let switched_to_agent = client.call_tool(
        "kerminal_host_upsert_with_credential",
        json!({
            "id": host_id,
            "name": "stdio-lab-renamed",
            "host": "127.0.0.1",
            "port": 2222,
            "username": "tester",
            "authType": "agent"
        }),
    );
    assert_eq!(
        switched_to_agent["isError"],
        Value::Bool(false),
        "switching privateKey host to agent failed: {switched_to_agent}"
    );
    assert_eq!(
        switched_to_agent["structuredContent"]["data"]["authType"],
        "agent"
    );

    let host_list = client.call_tool("host_list", json!({ "query": "stdio" }));
    assert_eq!(host_list["isError"], Value::Bool(false));
    assert_eq!(host_list["structuredContent"]["data"]["count"], 2);
    let host_list_text = host_list.to_string();
    assert!(!host_list_text.contains("stdio-host-password"));
    assert!(!host_list_text.contains("secretRef"));
    assert!(!host_list_text.contains("BEGIN OPENSSH PRIVATE KEY"));

    let encrypted = client.call_tool(
        "kerminal_vault_encrypt_secret",
        json!({
            "kind": "ssh-host",
            "hostId": host_id,
            "scope": "target",
            "material": "password",
            "plaintext": "stdio-test-secret"
        }),
    );
    assert_eq!(
        encrypted["isError"],
        Value::Bool(false),
        "vault encrypt failed: {encrypted}"
    );
    assert!(
        encrypted["structuredContent"]["data"]["secretRef"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );

    // Omit kind and conflictPolicy, verifying defaults file + overwrite and exact localCopy metadata.
    let source_file = root.path().join("stdio-transfer-src.txt");
    let destination_file = root.path().join("stdio-transfer-dst.txt");
    fs::write(&source_file, "kerminal-stdio-transfer-payload").expect("write transfer source");
    let enqueued = client.call_tool(
        "sftp_transfer_enqueue",
        json!({
            "source": { "type": "local", "path": source_file.to_string_lossy() },
            "destination": { "type": "local", "path": destination_file.to_string_lossy() }
        }),
    );
    assert_eq!(enqueued["isError"], Value::Bool(false));
    assert_eq!(
        enqueued["structuredContent"]["data"]["transfer"]["operation"],
        "localCopy"
    );
    assert_eq!(
        enqueued["structuredContent"]["data"]["transfer"]["transportMode"],
        "localCopy"
    );
    let transfer_id = enqueued["structuredContent"]["data"]["transfer"]["id"]
        .as_str()
        .expect("enqueued transfer id")
        .to_owned();
    let transfer_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listed = client.call_tool("sftp_transfer_list", json!({ "transferId": transfer_id }));
        assert_eq!(listed["isError"], Value::Bool(false));
        let status = listed["structuredContent"]["data"]["transfers"][0]["status"]
            .as_str()
            .unwrap_or_default();
        if status == "succeeded" {
            break;
        }
        assert!(
            std::time::Instant::now() < transfer_deadline,
            "local transfer did not reach succeeded state: {listed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(&destination_file).expect("read copied destination file"),
        "kerminal-stdio-transfer-payload"
    );

    let created = client.call_tool("terminal_create", json!({ "target": "local" }));
    assert_eq!(created["isError"], Value::Bool(false));
    let session_id = created["structuredContent"]["data"]["session"]["id"]
        .as_str()
        .expect("created session id")
        .to_owned();

    // Verify terminal_write waitMs returns a snapshot read-back after writing.
    let written = client.call_tool(
        "terminal_write",
        json!({
            "sessionId": session_id,
            "data": "echo KERMINAL_STDIO_OK\r",
            "waitMs": 300
        }),
    );
    assert_eq!(written["isError"], Value::Bool(false));
    assert!(
        written["structuredContent"]["data"]["snapshot"]["output"]
            .as_str()
            .is_some(),
        "waitMs > 0 should include inline terminal snapshot: {written}"
    );

    let snap = client.call_tool("terminal_snapshot", json!({ "sessionId": session_id }));
    assert_eq!(snap["isError"], Value::Bool(false));

    let closed = client.call_tool("terminal_close", json!({ "sessionId": session_id }));
    assert_eq!(closed["isError"], Value::Bool(false));

    // history_search should return a structured entries array and count field.
    let history = client.call_tool("history_search", json!({ "limit": 10 }));
    assert_eq!(history["isError"], Value::Bool(false));
    assert!(
        history["structuredContent"]["data"]["entries"]
            .as_array()
            .is_some(),
        "history_search must return structured entries array: {history}"
    );
    assert!(
        history["structuredContent"]["data"]["count"]
            .as_u64()
            .is_some()
    );

    let status = client.close_and_wait();
    assert!(status.success(), "kerminal-mcp exited with {status}");
    assert!(
        !root.path().join("transfers").join("recovery.json").exists(),
        "headless stdio process must not write desktop transfer recovery file"
    );
}

/// After initializing `plugins/state.toml`, launching headless `kerminal-mcp` again should read state read-only and never rewrite disk bytes.
///
/// @author kongweiguang
#[test]
fn stdio_binary_respects_persisted_plugin_state_without_writing_state() {
    let root = TempDir::new().expect("create isolated root");
    // First launch once to initialize a fresh directory format, then write an explicit v3 state.toml.
    {
        let mut bootstrap = StdioMcpProcess::spawn(root.path());
        bootstrap.initialize();
        assert!(bootstrap.close_and_wait().success());
    }

    let store = PluginStore::new(StorageCoordinator::new(root.path())).expect("open plugin store");
    let before = store.load().expect("load initial plugin state");
    let mut next = before.state.clone();
    next.enabled
        .insert(PluginId::parse("acme.demo").expect("demo id"), false);
    store
        .compare_and_swap(&before, next)
        .expect("persist v3 plugin state");

    let state_path = root.path().join("plugins").join("state.toml");
    let state_bytes_before = fs::read(&state_path).expect("read persisted plugin state bytes");

    let mut client = StdioMcpProcess::spawn(root.path());
    client.initialize();

    let tools_response = client.request("tools/list", json!({}));
    let tools = tools_response["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(tools.iter().any(|tool| tool["name"] == "ssh_command"));

    assert!(client.close_and_wait().success());
    let state_bytes_after = fs::read(&state_path).expect("re-read persisted plugin state bytes");
    assert_eq!(
        state_bytes_before, state_bytes_after,
        "headless stdio process must never mutate desktop plugin state or boot phase"
    );
}

/// Future external plugin schemas only trigger built-in mode, neither refusing headless startup nor rewriting plugin state.
///
/// @author kongweiguang
#[test]
fn stdio_binary_uses_builtins_for_future_plugin_schema_without_writes() {
    let root = TempDir::new().expect("create isolated plugin root");
    {
        let mut bootstrap = StdioMcpProcess::spawn(root.path());
        bootstrap.initialize();
        assert!(bootstrap.close_and_wait().success());
    }
    let state_path = root.path().join("plugins").join("state.toml");
    fs::create_dir_all(state_path.parent().expect("plugin directory"))
        .expect("create plugin directory");
    fs::write(
        &state_path,
        "schema = 99\nmarketplace_sources = []\n\n[enabled]\n\n[dev_links]\n",
    )
    .expect("write future plugin schema");
    let before = fs::read(&state_path).expect("read future plugin state");

    let mut client = StdioMcpProcess::spawn(root.path());
    client.initialize();
    let tools = client.request("tools/list", json!({}));
    assert!(
        tools["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .any(|tool| tool["name"] == "host_list")
    );
    assert!(client.close_and_wait().success());
    assert_eq!(fs::read(&state_path).expect("re-read plugin state"), before);
}

/// Truly protected config roots like future formats must be rejected read-only, never polluting stdout or overwriting original files.
///
/// @author kongweiguang
#[test]
fn stdio_binary_rejects_corrupt_or_unmigrated_root_without_modifying_files() {
    let root = TempDir::new().expect("create isolated root");
    let marker = root.path().join(".kerminal-format.toml");
    fs::write(
        &marker,
        "data_format = 99\nmigration_contract = 5\nfuture_field = true\n",
    )
    .expect("write future format marker");
    let sentinel = root.path().join("legacy-unknown.txt");
    fs::write(&sentinel, "do-not-touch").expect("write sentinel file");
    let marker_before = fs::read(&marker).expect("read marker before startup");

    let output = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .arg("--config-root")
        .arg(root.path())
        .stdin(Stdio::null())
        .output()
        .expect("run kerminal-mcp on protected root");

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "rejected startup must not write anything to stdout"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("恢复窗口") || stderr.contains("受保护"),
        "stderr should provide actionable recovery guidance: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&sentinel).expect("sentinel file preserved"),
        "do-not-touch"
    );
    assert_eq!(fs::read(&marker).expect("marker preserved"), marker_before);
}

/// Contract 3 is still handled by desktop or explicit migration commands; headless MCP cannot reintroduce old beta exemptions.
///
/// @author kongweiguang
#[test]
fn stdio_binary_rejects_legacy_contract_without_migrating() {
    let root = TempDir::new().expect("create isolated legacy root");
    let marker = root.path().join(".kerminal-format.toml");
    fs::write(&marker, "data_format = 4\nmigration_contract = 3\n")
        .expect("write contract three marker");
    let before = fs::read(&marker).expect("read legacy marker");
    let output = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .arg("--config-root")
        .arg(root.path())
        .stdin(Stdio::null())
        .output()
        .expect("run kerminal-mcp on legacy root");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("恢复窗口"));
    assert_eq!(fs::read(&marker).expect("legacy marker preserved"), before);
}

/// Non-empty unknown roots still reject headless writes, and foreign sentinels and directory state must be preserved as-is.
///
/// @author kongweiguang
#[test]
fn stdio_binary_rejects_foreign_non_empty_root_without_touching_sentinel() {
    let root = TempDir::new().expect("create isolated foreign root");
    let sentinel = root.path().join("notes.txt");
    fs::write(&sentinel, "foreign-data").expect("write foreign sentinel");
    let output = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .arg("--config-root")
        .arg(root.path())
        .stdin(Stdio::null())
        .output()
        .expect("run kerminal-mcp on unknown root");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        fs::read_to_string(&sentinel).expect("foreign sentinel preserved"),
        "foreign-data"
    );
    assert!(!root.path().join(".kerminal-format.toml").exists());
}

/// Two concurrent `kerminal-mcp` child processes on the same isolated config root keep sessions strictly isolated.
///
/// @author kongweiguang
#[test]
fn concurrent_stdio_processes_isolate_runtime_sessions() {
    let root = TempDir::new().expect("create isolated root");
    let mut first = StdioMcpProcess::spawn(root.path());
    first.initialize();
    let mut second = StdioMcpProcess::spawn(root.path());
    second.initialize();

    let created = first.call_tool("terminal_create", json!({ "target": "local" }));
    assert_eq!(created["isError"], Value::Bool(false));
    let first_session_id = created["structuredContent"]["data"]["session"]["id"]
        .as_str()
        .expect("first session id")
        .to_owned();

    // The second process must not see or take over active sessions created by the first.
    let cross_snapshot = second.call_tool(
        "terminal_snapshot",
        json!({ "sessionId": first_session_id }),
    );
    assert_eq!(cross_snapshot["isError"], Value::Bool(true));

    let closed = first.call_tool("terminal_close", json!({ "sessionId": first_session_id }));
    assert_eq!(closed["isError"], Value::Bool(false));

    assert!(first.close_and_wait().success());
    assert!(second.close_and_wait().success());
}

/// When `--config-root` is relative it must normalize to absolute at the entry, not failing startup because plugin storage rejects relative roots.
///
/// @author kongweiguang
#[test]
fn stdio_binary_accepts_relative_config_root_argument() {
    let parent = TempDir::new().expect("create temporary parent dir");
    let mut child = Command::new(env!("CARGO_BIN_EXE_kerminal-mcp"))
        .current_dir(parent.path())
        .arg("--config-root")
        .arg("relative-kerminal-root")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kerminal-mcp with relative config root");
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut process = StdioMcpProcess {
        child,
        stdin: Some(stdin),
        stdout,
        next_id: 1,
    };
    process.initialize();
    let validation = process.call_tool("kerminal_config_validate", json!({}));
    assert_eq!(validation["isError"], Value::Bool(false));
    assert!(process.close_and_wait().success());
    assert!(parent.path().join("relative-kerminal-root").is_dir());
}

/// When the direct parent is force-killed while the outer layer still holds the stdin write end (no EOF), `kerminal-mcp` must detect parent exit and clean up,
/// not becoming a background orphan locking the install directory.
///
/// @author kongweiguang
#[test]
fn stdio_binary_exits_when_parent_process_is_terminated_without_stdin_eof() {
    let root = TempDir::new().expect("create isolated root");
    let mcp_bin = env!("CARGO_BIN_EXE_kerminal-mcp");

    #[cfg(windows)]
    let mut wrapper = {
        let mut command = Command::new("powershell.exe");
        command
            .args([
                "-NoProfile",
                "-Command",
                "& $env:KERMINAL_TEST_MCP_BIN --config-root $env:KERMINAL_TEST_MCP_ROOT",
            ])
            .env("KERMINAL_TEST_MCP_BIN", mcp_bin)
            .env("KERMINAL_TEST_MCP_ROOT", root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
            .spawn()
            .expect("spawn powershell parent wrapper for kerminal-mcp")
    };

    #[cfg(unix)]
    let mut wrapper = {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "\"$KERMINAL_TEST_MCP_BIN\" --config-root \"$KERMINAL_TEST_MCP_ROOT\"; exit $?",
            ])
            .env("KERMINAL_TEST_MCP_BIN", mcp_bin)
            .env("KERMINAL_TEST_MCP_ROOT", root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
            .spawn()
            .expect("spawn sh parent wrapper for kerminal-mcp")
    };

    let stdin = wrapper.stdin.take().expect("wrapper piped stdin");
    let stdout = BufReader::new(wrapper.stdout.take().expect("wrapper piped stdout"));
    let mut process = StdioMcpProcess {
        child: wrapper,
        stdin: Some(stdin),
        stdout,
        next_id: 1,
    };

    // First complete a full MCP handshake, confirming kerminal-mcp started and is in the stdio blocking wait loop.
    process.initialize();

    // Deliberately keep stdin open to avoid closing the pipe and triggering EOF; force-kill only the direct parent wrapper.
    let _keep_stdin_open = process.stdin.take().expect("stdin still open");
    process.child.kill().expect("kill wrapper parent process");
    let _ = process.child.wait();

    // After kerminal-mcp exits it closes the inherited stdout write end; the outer layer receiving EOF within a bounded time proves it is not orphaned.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let bytes = process.stdout.read_line(&mut line);
        let _ = tx.send(bytes);
    });

    let read_result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("kerminal-mcp must exit promptly after its parent process is killed");
    assert_eq!(
        read_result.expect("read stdout EOF"),
        0,
        "kerminal-mcp should close stdout cleanly without stray output"
    );
}

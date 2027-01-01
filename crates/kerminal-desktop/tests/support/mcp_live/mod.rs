//! Verify all public MCP tools using the production composition root and one-off WSL fixtures, never reading user data roots.
//!
//! @author kongweiguang

mod core;
mod terminals;

use std::{
    collections::BTreeSet, io::Write, net::TcpListener, path::PathBuf, sync::Arc, time::Duration,
};

use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, ClientConfig, InitializeRequestParams},
    service::RunningService,
    transport::StreamableHttpClientTransport,
};
use serde_json::{Value, json};
use tokio::{
    runtime::Handle,
    sync::Mutex,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

use super::DesktopComposition;

pub(super) struct Harness {
    pub client: RunningService<RoleClient, InitializeRequestParams>,
    pub fixture: Value,
    pub root: PathBuf,
    verified: Mutex<BTreeSet<String>>,
}

/// Must explicitly opt in and verify isolated fixtures, avoiding ordinary cargo test connecting to real hosts or launching business CLIs.
/// Write receipts only after all fixed-catalog tools have real effects and the composition root shuts down successfully.
/// Use temporary loopback ports so acceptance can run in parallel with desktop instances using default ports.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KERMINAL_MCP_ACCEPTANCE_MANIFEST and an isolated fixture"]
async fn all_retained_tools_work_over_live_mcp() {
    let manifest = std::env::var_os("KERMINAL_MCP_ACCEPTANCE_MANIFEST")
        .expect("explicit one-time fixture manifest is required");
    let output = PathBuf::from(
        std::env::var_os("KERMINAL_MCP_ACCEPTANCE_RECEIPT")
            .expect("explicit evidence output is required"),
    );
    assert!(!output.exists(), "acceptance receipt must be a new file");
    let fixture: Value = serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    assert_eq!(fixture["state"], "ready");
    let run_id = text(&fixture, "runId");
    assert!(run_id.len() == 12 && run_id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(
        fixture["wslRoot"],
        format!("/run/kerminal-right-rail-{run_id}")
    );
    assert_eq!(
        fixture["remoteSftpDirectory"],
        format!("/run/kerminal-right-rail-{run_id}/home/sftp"),
        "remote test paths must stay within the validated fixture root"
    );

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().to_path_buf();
    // The isolated root also honors the vault master key ignore rule.
    std::fs::write(root.join(".gitignore"), "secrets/vault-key.toml\n").unwrap();
    std::fs::create_dir(root.join("hosts")).unwrap();
    let source = PathBuf::from(text(&fixture, "gpuiConfigRoot"));
    std::fs::copy(
        source.join("hosts/right-rail-fixture.toml"),
        root.join("hosts/right-rail-fixture.toml"),
    )
    .unwrap();
    std::fs::copy(source.join("known_hosts"), root.join("known_hosts")).unwrap();

    let reservation = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = reservation.local_addr().unwrap().port();
    std::fs::write(
        root.join("settings.toml"),
        format!("schema_version = 1\n\n[mcp]\nbindMode = \"loopback\"\nport = {port}\n"),
    )
    .unwrap();
    let composition = Arc::new(
        DesktopComposition::build(Handle::current(), &root)
            .await
            .expect("production composition initializes"),
    );
    drop(reservation);
    let endpoint = composition
        .mcp_runtime
        .start(CancellationToken::new())
        .await
        .expect("production MCP runtime starts")
        .endpoint
        .unwrap();
    let transport = StreamableHttpClientTransport::from_uri(endpoint.clone());
    let client = ClientConfig::default()
        .serve(transport)
        .await
        .expect("real RMCP HTTP initialization succeeds");
    let harness = Arc::new(Harness {
        client,
        fixture,
        root: root.clone(),
        verified: Mutex::new(BTreeSet::new()),
    });
    let shared = composition.clone();
    let scenario = harness.clone();
    // Independent tasks capture assertion panics; the parent still holds production resource owners and runs unified deadline cleanup.
    let outcome = tokio::spawn(async move {
        let harness = scenario;
        let tools = harness.client.peer().list_all_tools().await.unwrap();
        assert_eq!(tools.len(), 22);
        core::run(&harness, &shared).await;
        terminals::run(&harness, &shared, &endpoint).await;
        let mut expected: BTreeSet<String> = tools.into_iter().map(|t| t.name.into_owned()).collect();
        expected.insert("kerminal_agent_target_context".into());
        assert_eq!(expected.len(), 23, "advertised tool names must be distinct");
        assert_eq!(*harness.verified.lock().await, expected, "every advertised tool requires a successful real invocation and scenario assertions");
        json!({"schemaVersion": 1, "fixtureRunId": run_id,
            "transport": "RMCP Streamable HTTP", "services": "DesktopComposition production adapters",
            "environment": {"clientOs": std::env::consts::OS, "sshServer": "WSL Ubuntu-22.04", "containerRuntime": harness.fixture["containerRuntime"]},
            "tools": expected, "passed": true})
    }).await;
    let cleanup_harness = harness.clone();
    let fixture_cleanup = tokio::spawn(async move { core::cleanup(&cleanup_harness).await }).await;
    let harness = Arc::try_unwrap(harness)
        .ok()
        .expect("scenario releases HTTP client");
    let client_cleanup = harness.client.cancel().await;
    let mut composition = Arc::try_unwrap(composition)
        .ok()
        .expect("scenario releases shared composition");
    let cleanup = composition
        .shutdown_until(Instant::now() + Duration::from_secs(30))
        .await;
    assert!(
        cleanup.is_ok(),
        "production resources must finish shutdown: {cleanup:?}"
    );
    assert!(
        client_cleanup.is_ok(),
        "HTTP client must close: {client_cleanup:?}"
    );
    assert!(
        fixture_cleanup.is_ok(),
        "fixture resources must close: {fixture_cleanup:?}"
    );
    assert!(outcome.is_ok(), "live MCP scenario failed: {outcome:?}");
    let mut evidence = outcome.unwrap();
    evidence["shutdownVerified"] = json!(true);
    evidence["completedAtUnixSeconds"] = json!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    );
    drop(composition);
    temporary.close().unwrap();
    // create_new avoids concurrent execution or retries overwriting the previous round's success receipt.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .expect("acceptance receipt must be created without replacing existing evidence")
        .write_all(&serde_json::to_vec_pretty(&evidence).unwrap())
        .unwrap();
}

impl Harness {
    /// Record only real HTTP success receipts; scenarios must also assert business effects, with args and credentials kept out of logs and evidence.
    async fn envelope(&self, name: &'static str, args: Value) -> Value {
        let result = timeout(
            Duration::from_secs(65),
            self.client.peer().call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            ),
        )
        .await
        .expect("MCP request has a bounded deadline")
        .expect("MCP request reaches live server");
        let value = result
            .structured_content
            .expect("production structured envelope");
        assert_ne!(result.is_error, Some(true), "{name} failed: {value}");
        if self.verified.lock().await.insert(name.into()) {
            println!("live MCP OK: {name}");
        }
        value
    }

    /// Uniformly strip the success envelope so scenarios assert only business data for that tool.
    async fn call(&self, name: &'static str, args: Value) -> Value {
        self.envelope(name, args).await["data"].clone()
    }

    /// Error scenarios must receive explicit failures and verify the error family; error returns cannot count in the success coverage set.
    async fn error(&self, name: &'static str, args: Value) -> Value {
        let result = self
            .client
            .peer()
            .call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            result.is_error,
            Some(true),
            "{name} must reject invalid state"
        );
        result.structured_content.unwrap()
    }

    /// Execute fixture commands via the same MCP endpoint and check remote exit codes; acceptance success cannot replace command success.
    async fn ssh(&self, command: &str) -> String {
        let result = self
            .call(
                "ssh_command",
                json!({"hostId": "right-rail-fixture", "command": command, "timeoutSeconds": 30}),
            )
            .await;
        let output = &result["output"];
        assert_eq!(
            output["exitCode"], 0,
            "fixture command exit status: {result}"
        );
        text(output, "stdout")
    }

    /// Trust only authoritative queue terminal states and keep failed/cancelled tasks for their recovery scenarios.
    async fn wait_transfer(&self, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(50);
        loop {
            let result = self
                .call("sftp_transfer_list", json!({"transferId": id}))
                .await;
            let transfer = &result["transfers"][0];
            let status = text(transfer, "status");
            if [
                "succeeded",
                "unchanged",
                "failed",
                "canceled",
                "skipped",
                "outcomeUnknown",
            ]
            .contains(&status.as_str())
            {
                return transfer.clone();
            }
            assert!(
                Instant::now() < deadline,
                "transfer did not reach terminal state: {transfer}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Force required fields to have contract types, avoiding Null auto-converting to empty text masking response adapter defects.
fn text(value: &Value, key: &str) -> String {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing string {key}: {value}"))
        .to_owned()
}

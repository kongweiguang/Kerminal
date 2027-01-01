//! Regulatory limitations, backpressure, cancellation, and source identity regression in two-way RPC frames.
//! @author kongweiguang

// The process/supervisor only serves the reclaim of real processes in Windows. In Unix systems,
// unconditional imports will trigger `-D warnings` for unused_imports. Therefore, the scope is
// limited by platform, but rpc is still available for cross-platform use cases.
use kerminal_infrastructure::plugins::rpc;
#[cfg(windows)]
use kerminal_infrastructure::plugins::{process, supervisor};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_application::plugin_ports::{
    PluginHostError, PluginHostRouter, plugin_business_error,
};
use kerminal_domain::plugins::PluginId;
use kerminal_plugin_protocol::{MAX_PENDING_REQUESTS, MAX_RPC_BYTES, error_code};
use rpc::RpcConnection;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split},
    sync::{Notify, Semaphore},
};
use tokio_util::sync::CancellationToken;

struct Router {
    entered: AtomicUsize,
    release: Notify,
}

#[async_trait]
impl PluginHostRouter for Router {
    /// Block the callback to monitor the bidirectional request quota, and verify the identity provided by the host.
    async fn route(
        &self,
        plugin: &PluginId,
        generation: u64,
        _: &str,
        _: Value,
        token: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        assert_eq!(plugin.as_str(), "acme.notes");
        assert_eq!(generation, 7);
        self.entered.fetch_add(1, Ordering::SeqCst);
        tokio::select! {
            _ = self.release.notified() => Ok(json!({})),
            _ = token.cancelled() => Err(PluginHostError { code: error_code::CANCELLED, message: "cancelled".into() }),
        }
    }
}

/// Run real connections through the memory-dual pipe mechanism, avoiding reliance on local desktops or user configurations.
fn connection(
    router: Option<Arc<dyn PluginHostRouter>>,
) -> (
    RpcConnection,
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    let (host, plugin) = tokio::io::duplex(MAX_RPC_BYTES + 1024);
    let (host_reader, host_writer) = split(host);
    let (plugin_reader, plugin_writer) = split(plugin);
    let connection = RpcConnection::from_streams(
        PluginId::parse("acme.notes").expect("id"),
        7,
        host_reader,
        host_writer,
        router.as_ref().map(Arc::downgrade),
    );
    (connection, plugin_reader, plugin_writer)
}

/// If a complete protocol frame is received, the timeout will definitely cause the test to fail.
async fn next_frame(reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .expect("read timeout")
        .expect("frame read");
    serde_json::from_str(&line).expect("JSON frame")
}

#[tokio::test]
/// Excessive requests should not queue up and occupy unlimited memory. Canceled requests must be processed using the corresponding IDs.
async fn host_backpressure_and_cancellation_are_bounded() {
    let (connection, reader, _writer) = connection(None);
    let mut reader = BufReader::new(reader);
    let mut requests = Vec::new();
    for _ in 0..MAX_PENDING_REQUESTS {
        let connection = connection.clone();
        requests.push(tokio::spawn(async move {
            connection
                .request(
                    "view.action",
                    json!({}),
                    Instant::now() + Duration::from_secs(10),
                    CancellationToken::new(),
                )
                .await
        }));
    }
    let mut ids = Vec::new();
    for _ in 0..MAX_PENDING_REQUESTS {
        ids.push(
            next_frame(&mut reader).await["id"]
                .as_str()
                .expect("request id")
                .to_owned(),
        );
    }
    let overloaded = connection
        .request(
            "view.action",
            json!({}),
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new(),
        )
        .await;
    assert!(overloaded.is_err());
    requests.remove(0).abort();
    let cancel = next_frame(&mut reader).await;
    assert_eq!(cancel["method"], "$/cancel");
    assert!(
        ids.contains(
            &cancel["params"]["id"]
                .as_str()
                .expect("cancel id")
                .to_owned()
        )
    );
    connection.close();
    for request in requests {
        let _ = request.await;
    }
}

#[tokio::test]
/// On the plugin side, a maximum of 64 callbacks can be retained. Any excess requests will be treated as standard overloaded requests.
async fn plugin_backpressure_returns_protocol_error() {
    let router = Arc::new(Router {
        entered: AtomicUsize::new(0),
        release: Notify::new(),
    });
    let (connection, reader, mut writer) = connection(Some(router.clone()));
    let mut reader = BufReader::new(reader);
    for id in 0..=MAX_PENDING_REQUESTS {
        let mut frame = serde_json::to_vec(
            &json!({"jsonrpc":"2.0","id":format!("p:{id}"),"method":"settings.get","params":{}}),
        )
        .expect("encode");
        frame.push(b'\n');
        writer.write_all(&frame).await.expect("write");
    }
    let response = next_frame(&mut reader).await;
    assert_eq!(response["id"], "p:64");
    assert_eq!(response["error"]["code"], error_code::OVERLOADED);
    connection.close();
}

#[tokio::test]
/// If a frame exceeds the allowed limit without any line breaks, the connection will be terminated. No further messages will be allocated or received.
async fn oversized_unterminated_frame_closes_connection() {
    let (connection, _reader, mut writer) = connection(None);
    writer
        .write_all(&vec![b'x'; MAX_RPC_BYTES + 1])
        .await
        .expect("write oversized frame");
    tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .expect("connection closed");
}

#[tokio::test]
/// Receptions with incorrect prefixes will not match the host request. If there are three consecutive protocol errors, the connection will be terminated.
async fn invalid_response_identity_eventually_closes_connection() {
    let (connection, _reader, mut writer) = connection(None);
    for _ in 0..3 {
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"p:wrong\",\"result\":{}}\n")
            .await
            .expect("write invalid frame");
    }
    tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .expect("connection closed");
}

#[tokio::test]
/// Requests or notifications with side effects must not be placed in the sending queue after the absolute deadline has passed.
async fn expired_deadlines_never_send_frames() {
    let (connection, reader, _writer) = connection(None);
    let mut reader = BufReader::new(reader);
    let deadline = Instant::now() - Duration::from_millis(1);
    assert!(
        connection
            .request("view.action", json!({}), deadline, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        connection
            .notify("view.visibility", json!({}), deadline)
            .await
            .is_err()
    );
    let mut line = String::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reader.read_line(&mut line))
            .await
            .is_err()
    );
    connection.close();
}

#[tokio::test]
/// Canceled queued requests cannot be written out and executed unexpectedly after the priority cancel frame.
async fn cancelled_queued_request_is_never_sent_later() {
    let (host, plugin) = tokio::io::duplex(64);
    let (host_reader, host_writer) = split(host);
    let (plugin_reader, _plugin_writer) = split(plugin);
    let connection = RpcConnection::from_streams(
        PluginId::parse("acme.notes").expect("id"),
        7,
        host_reader,
        host_writer,
        None,
    );
    let mut reader = BufReader::new(plugin_reader);
    let first_connection = connection.clone();
    let first = tokio::spawn(async move {
        first_connection
            .request(
                "view.action",
                json!({"payload":"x".repeat(256 * 1024)}),
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let token = CancellationToken::new();
    let second_token = token.clone();
    let second_connection = connection.clone();
    let second = tokio::spawn(async move {
        second_connection
            .request(
                "view.action",
                json!({"side_effect":"must-not-run"}),
                Instant::now() + Duration::from_secs(10),
                second_token,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    token.cancel();
    assert!(second.await.expect("second task").is_err());
    let initial = next_frame(&mut reader).await;
    assert_eq!(initial["method"], "view.action");
    let cancel = next_frame(&mut reader).await;
    assert_eq!(cancel["method"], "$/cancel");
    assert_ne!(cancel["params"]["id"], initial["id"]);
    let mut extra = String::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reader.read_line(&mut extra))
            .await
            .is_err()
    );
    connection.close();
    let _ = first.await;
}

#[cfg(windows)]
mod windows_process {
    use super::*;
    use crate::{process::PluginProcessSpec, supervisor::ProcessSupervisor};
    use kerminal_application::{ApplicationTaskExecutor, plugin_ports::PluginProcessPort};
    use kerminal_domain::plugins::{PluginRuntimeState, PluginVersion};
    use std::{
        ffi::OsString,
        os::windows::{io::AsRawHandle, process::CommandExt},
        path::PathBuf,
        process::Command,
    };

    /// Use the PWSH installed on the test host as the real Sidecar to avoid falsifying the reclaim results.
    fn powershell() -> PathBuf {
        let output = Command::new("where.exe")
            .creation_flags(0x08000000)
            .arg("pwsh.exe")
            .output()
            .expect("locate pwsh");
        let path = String::from_utf8(output.stdout).expect("UTF-8 path");
        PathBuf::from(path.lines().next().expect("pwsh path"))
    }

    /// After a complete handshake is completed, sub-processes managed by the same job are created. Closing the request will cause these sub-processes to exit properly.
    fn fixture_script() -> &'static str {
        r#"
$ErrorActionPreference = 'Stop'
$env:SystemRoot = [Environment]::GetFolderPath('Windows')
$child = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep 60' -WindowStyle Hidden -PassThru
[IO.File]::WriteAllText((Join-Path $env:KERMINAL_PLUGIN_DATA 'child.pid'), $child.Id.ToString())
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $request = $line | ConvertFrom-Json
  if ($request.method -eq 'initialize') {
    [Console]::Out.WriteLine((@{jsonrpc='2.0';id=$request.id;result=@{protocol=1;plugin=@{id='acme.notes';version='1.0.0'}}} | ConvertTo-Json -Compress -Depth 8))
  } elseif ($request.method -eq 'view.action') {
    [Console]::Out.WriteLine((@{jsonrpc='2.0';id=$request.id;result=@{ok=$true}} | ConvertTo-Json -Compress -Depth 8))
  } elseif ($request.method -eq 'shutdown') {
    [Console]::Out.WriteLine((@{jsonrpc='2.0';id=$request.id;result=@{}} | ConvertTo-Json -Compress -Depth 8))
    exit 0
  }
}
"#
    }

    /// Provide a separate directory for storing data and logs, ensuring that these files are not read from or overwritten by the user’s own directories. This is important for maintaining the integrity of the monitoring system.
    fn spec(root: &std::path::Path) -> PluginProcessSpec {
        PluginProcessSpec {
            id: PluginId::parse("acme.notes").expect("id"),
            version: PluginVersion::parse("1.0.0").expect("version"),
            executable: powershell(),
            arguments: vec![
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from(fixture_script()),
            ],
            data_directory: root.join("data"),
            log_directory: root.join("logs"),
            locale: "zh-CN".into(),
            theme: "dark".into(),
            host_api: "1.0".into(),
        }
    }

    #[tokio::test]
    /// After a handshake, call, or close operation is completed through the actual Windows Job system, the child process must also be terminated.
    async fn shutdown_reaps_the_real_windows_process_tree() {
        let root = tempfile::tempdir().expect("temporary root");
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor =
            ProcessSupervisor::new(vec![spec(root.path())], executor).expect("supervisor");
        let id = PluginId::parse("acme.notes").expect("id");
        let generation = supervisor
            .activate(&id, Instant::now() + Duration::from_secs(10))
            .await
            .expect("handshake");
        let response = supervisor
            .call(
                &id,
                generation,
                "view.action",
                json!({}),
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await
            .expect("action");
        assert_eq!(response["ok"], true);
        let pid = std::fs::read_to_string(root.path().join("data/child.pid")).expect("child pid");
        // After disabling this feature, the identity of the persistent process will be lost. If you try to query the processes by PID after disabling this feature, the system may reuse the results from previous queries, leading to incorrect results.
        let watch = ProcessWatch::open(&pid).expect("open child process watch");
        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(6))
            .await
            .expect("shutdown and wait");
        assert_eq!(
            supervisor.state(&id).expect("state"),
            PluginRuntimeState::Idle
        );
        assert_reaped(watch);
    }

    #[tokio::test]
    /// When restarting development, it is necessary to reclaim old processes, allocate new generations, and reject late calls from old generations.
    async fn restart_reaps_old_generation_before_starting_new_process() {
        let root = tempfile::tempdir().expect("temporary root");
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor =
            ProcessSupervisor::new(vec![spec(root.path())], executor).expect("supervisor");
        let id = PluginId::parse("acme.notes").expect("id");
        let first = supervisor
            .activate(&id, Instant::now() + Duration::from_secs(10))
            .await
            .expect("first handshake");
        let next = supervisor
            .restart(&id, Instant::now() + Duration::from_secs(15))
            .await
            .expect("restart");
        assert!(next > first);
        assert!(
            supervisor
                .call(
                    &id,
                    first,
                    "view.action",
                    json!({}),
                    Instant::now() + Duration::from_secs(3),
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
        assert_eq!(
            supervisor
                .call(
                    &id,
                    next,
                    "view.action",
                    json!({}),
                    Instant::now() + Duration::from_secs(3),
                    CancellationToken::new()
                )
                .await
                .expect("new generation")["ok"],
            true
        );
        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(6))
            .await
            .expect("shutdown");
    }

    /// The script for replacing the isolated test process is still executed, and the handshake process continues to be carried out using the same supervisors and system pipelines.
    fn spec_with_script(root: &std::path::Path, script: &str) -> PluginProcessSpec {
        let mut spec = spec(root);
        spec.arguments[3] = OsString::from(script);
        spec
    }

    /// It simply waits for the fixture to actively write the PID file, thereby avoiding the need to use fixed delays to determine whether the handshake has begun.
    ///
    /// `WriteAllText` will first create an empty file before writing the actual data. When the load
    /// is high, the recipient may see only empty content. Only when the data is successfully parsed
    /// as a positive integer can the publishing process be considered complete; otherwise, the
    /// process will continue with further polling.
    async fn wait_for_pid(root: &std::path::Path) -> String {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Ok(pid) = tokio::fs::read_to_string(root.join("data/self.pid")).await {
                    let pid = pid.trim();
                    if !pid.is_empty() && pid.parse::<u32>().is_ok() {
                        return pid.to_owned();
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fixture pid")
    }

    /// Closing a target process with a fixed identity: After obtaining the synchronization handle,
    /// the process that waits after closing is the original process itself. This prevents the PID
    /// from being reused by the system for unrelated processes during the assertion period.
    ///
    /// Under parallel load of CI, once the fixture exits, the PID is immediately reclaimed by the
    /// new pwsh/conhost. Querying only by PID may lead to misidentifying unrelated processes as not
    /// being reclaimed. The handle waits for the process to exit immediately, without relaxing the
    /// requirement that processes must be truly reclaimed after shutdown. If the wait times out
    /// while the process is still alive, the test will still fail.
    struct ProcessWatch {
        pid: String,
        handle: std::os::windows::io::OwnedHandle,
    }

    impl ProcessWatch {
        /// When the process disappears prematurely, it returns None. The fixture will sleep for 60 seconds. Premature disappearance is likely due to the process being reclaimed.
        fn open(pid: &str) -> std::io::Result<Option<Self>> {
            use std::os::windows::io::{FromRawHandle, OwnedHandle};
            use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, GetLastError};
            use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

            let pid = pid.trim();
            let process_id = pid.parse::<u32>().map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("fixture PID is not numeric: {error}"),
                )
            })?;
            // SAFETY: OpenProcess only requests wait access for a PID published by this test.
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, process_id) };
            if raw.is_null() {
                // SAFETY: GetLastError reads the thread-local error from the preceding call.
                let error = unsafe { GetLastError() };
                if error == ERROR_INVALID_PARAMETER {
                    return Ok(None);
                }
                return Err(std::io::Error::from_raw_os_error(error as i32));
            }
            // SAFETY: successful OpenProcess returned one owned handle, adopted exactly once.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw as _) };
            Ok(Some(Self {
                pid: pid.to_owned(),
                handle,
            }))
        }

        /// The bounded waiting period is for the precise process to exit; once the process exits, it returns immediately. Only when the timeout occurs is it determined that it has not been reclaimed yet.
        fn wait_for_exit(&self, timeout: Duration) -> std::io::Result<bool> {
            use windows_sys::Win32::Foundation::{GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT};
            use windows_sys::Win32::System::Threading::WaitForSingleObject;

            // SAFETY: the handle is owned by this value and remains valid for the call.
            let result = unsafe {
                WaitForSingleObject(
                    self.handle.as_raw_handle() as _,
                    timeout.as_millis().min(u128::from(u32::MAX)) as u32,
                )
            };
            if result == WAIT_OBJECT_0 {
                Ok(true)
            } else if result == WAIT_TIMEOUT {
                Ok(false)
            } else {
                // SAFETY: GetLastError reports the unexpected wait result from this thread.
                Err(std::io::Error::from_raw_os_error(
                    unsafe { GetLastError() } as i32
                ))
            }
        }
    }

    /// After closing, it is necessary to ensure that the original process has truly terminated. Closing the receipt does not replace the actual reclaiming of resources.
    ///
    /// The handle remains held during this period, and the PID will not be reused. In this case, you need to check the process table again to confirm that the PID is no longer visible.
    fn assert_reaped(watch: Option<ProcessWatch>) {
        let Some(watch) = watch else {
            return;
        };
        assert!(
            watch
                .wait_for_exit(Duration::from_secs(5))
                .expect("wait for fixture process"),
            "fixture process remained after shutdown"
        );
        let check = format!(
            "if (Get-Process -Id {} -ErrorAction SilentlyContinue) {{ exit 1 }} else {{ exit 0 }}",
            watch.pid
        );
        let status = Command::new(powershell())
            .creation_flags(0x08000000)
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .status()
            .expect("check process");
        assert!(status.success(), "fixture process remained after shutdown");
    }

    #[tokio::test]
    /// The incorrect identity held in the hand cannot be considered a ready process. After failure, the owner must still be retained, and the resource must be reclaimed.
    async fn handshake_identity_mismatch_is_rejected_and_reaped() {
        let root = tempfile::tempdir().expect("temporary root");
        let script = r#"
$ErrorActionPreference = 'Stop'
[IO.File]::WriteAllText((Join-Path $env:KERMINAL_PLUGIN_DATA 'self.pid'), $PID.ToString())
$line = [Console]::In.ReadLine() | ConvertFrom-Json
[Console]::Out.WriteLine((@{jsonrpc='2.0';id=$line.id;result=@{protocol=1;plugin=@{id='wrong.plugin';version='1.0.0'}}} | ConvertTo-Json -Compress -Depth 8))
Start-Sleep -Seconds 60
"#;
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor =
            ProcessSupervisor::new(vec![spec_with_script(root.path(), script)], executor)
                .expect("supervisor");
        let id = PluginId::parse("acme.notes").expect("id");
        assert!(
            supervisor
                .activate(&id, Instant::now() + Duration::from_secs(10))
                .await
                .is_err()
        );
        let pid = wait_for_pid(root.path()).await;
        let watch = ProcessWatch::open(&pid).expect("open fixture process watch");
        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(6))
            .await
            .expect("reap failed handshake");
        assert_reaped(watch);
    }

    #[tokio::test]
    /// During the shutdown period, any unfinished handshakes can be interrupted. However, the ownership of the created child processes cannot be lost.
    async fn shutdown_interrupts_inflight_handshake_and_reaps_process() {
        let root = tempfile::tempdir().expect("temporary root");
        let script = r#"
$ErrorActionPreference = 'Stop'
[IO.File]::WriteAllText((Join-Path $env:KERMINAL_PLUGIN_DATA 'self.pid'), $PID.ToString())
$null = [Console]::In.ReadLine()
Start-Sleep -Seconds 60
"#;
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor = Arc::new(
            ProcessSupervisor::new(vec![spec_with_script(root.path(), script)], executor)
                .expect("supervisor"),
        );
        let id = PluginId::parse("acme.notes").expect("id");
        let pending_supervisor = supervisor.clone();
        let activation = tokio::spawn(async move {
            pending_supervisor
                .activate(&id, Instant::now() + Duration::from_secs(12))
                .await
        });
        let pid = wait_for_pid(root.path()).await;
        let watch = ProcessWatch::open(&pid).expect("open fixture process watch");
        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(6))
            .await
            .expect("shutdown during handshake");
        assert!(activation.await.expect("activation task").is_err());
        assert_reaped(watch);
    }

    #[tokio::test]
    /// The automatic recovery after the first crash must result in a new generation. Requests from the old generation cannot be reallocated to the new process.
    async fn crashed_process_restarts_with_a_new_generation() {
        let root = tempfile::tempdir().expect("temporary root");
        let script = r#"
$ErrorActionPreference = 'Stop'
$marker = Join-Path $env:KERMINAL_PLUGIN_DATA 'restarted'
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $request = $line | ConvertFrom-Json
  if ($request.method -eq 'initialize') {
    [Console]::Out.WriteLine((@{jsonrpc='2.0';id=$request.id;result=@{protocol=1;plugin=@{id='acme.notes';version='1.0.0'}}} | ConvertTo-Json -Compress -Depth 8))
  } elseif ($request.method -eq 'initialized' -and -not (Test-Path $marker)) {
    [IO.File]::WriteAllText($marker, 'first')
    exit 1
  } elseif ($request.method -eq 'shutdown') {
    [Console]::Out.WriteLine((@{jsonrpc='2.0';id=$request.id;result=@{}} | ConvertTo-Json -Compress -Depth 8))
    exit 0
  }
}
"#;
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor =
            ProcessSupervisor::new(vec![spec_with_script(root.path(), script)], executor)
                .expect("supervisor");
        let id = PluginId::parse("acme.notes").expect("id");
        let original = supervisor
            .activate(&id, Instant::now() + Duration::from_secs(10))
            .await
            .expect("first handshake");
        let recovered = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Ok(PluginRuntimeState::Ready { generation }) = supervisor.state(&id)
                    && generation > original
                {
                    break generation;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("automatic recovery");
        assert!(recovered > original);
        assert!(
            supervisor
                .call(
                    &id,
                    original,
                    "view.action",
                    json!({}),
                    Instant::now() + Duration::from_secs(2),
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(6))
            .await
            .expect("shutdown");
    }
}

struct OrderedRouter {
    entries: Arc<Mutex<Vec<String>>>,
    started: Semaphore,
    release: Semaphore,
    finished: Semaphore,
}

#[async_trait]
impl PluginHostRouter for OrderedRouter {
    /// Synchronous patching involves writing tags to the shared sequence, simulating the process of submitting requests at the application layer within the reader thread.
    fn ordered_view_update(
        &self,
        _: &PluginId,
        _: u64,
        params: Value,
    ) -> Result<Value, PluginHostError> {
        let mark = params["mark"].as_str().expect("mark");
        self.entries.lock().expect("entries").push(mark.into());
        Ok(json!({}))
    }

    /// The first ordinary notification is waiting to be released for testing. It should be verified that subsequent notifications cannot be processed before this one.
    async fn route(
        &self,
        _: &PluginId,
        _: u64,
        _: &str,
        params: Value,
        _: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        let mark = params["mark"].as_str().expect("mark");
        self.entries
            .lock()
            .expect("entries")
            .push(format!("{mark}-start"));
        if mark == "first" {
            self.started.add_permits(1);
            self.release.acquire().await.expect("release").forget();
        }
        self.entries
            .lock()
            .expect("entries")
            .push(format!("{mark}-end"));
        self.finished.add_permits(1);
        Ok(json!({}))
    }
}

/// Use independent synchronization signals to avoid relying on fixed scheduling sequences or constant sleep periods.
fn ordered_router() -> Arc<OrderedRouter> {
    Arc::new(OrderedRouter {
        entries: Arc::new(Mutex::new(Vec::new())),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        finished: Semaphore::new(0),
    })
}

/// Send plugin messages in frames based on actual line breaks. The test does not attempt to bypass the decoding process during transmission.
async fn send_frame(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, frame: Value) {
    let mut bytes = serde_json::to_vec(&frame).expect("frame");
    bytes.push(b'\n');
    writer.write_all(&bytes).await.expect("send frame");
}

#[tokio::test]
/// Plugin updates, request acknowledgments, and subsequent notifications are all submitted in the order they are received.
async fn view_updates_and_observed_reply_follow_frame_order() {
    let router = ordered_router();
    let (connection, reader, mut writer) = connection(Some(router.clone()));
    let mut reader = BufReader::new(reader);
    let waiting = connection.clone();
    let entries = router.entries.clone();
    let call = tokio::spawn(async move {
        waiting
            .request_observed(
                "view.open",
                json!({}),
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
                Box::new(move |_| {
                    entries.lock().expect("entries").push("reply".into());
                    Ok(())
                }),
            )
            .await
    });
    let id = next_frame(&mut reader).await["id"].clone();
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"view.update","params":{"mark":"before"}}),
    )
    .await;
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"p:1","method":"view.update","params":{"mark":"request"}}),
    )
    .await;
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":id,"result":{"data":{}}}),
    )
    .await;
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"p:2","method":"view.update","params":{"mark":"after"}}),
    )
    .await;
    assert_eq!(next_frame(&mut reader).await["id"], "p:1");
    assert_eq!(next_frame(&mut reader).await["id"], "p:2");
    call.await.expect("join").expect("reply");
    assert_eq!(
        *router.entries.lock().expect("entries"),
        ["before", "request", "reply", "after"]
    );
    connection.close();
}

#[tokio::test]
/// Even if the first notification takes some time to be processed, the second one still cannot override it; other synchronization frames can still be read.
async fn ordinary_notifications_are_serialized() {
    let router = ordered_router();
    let (connection, reader, mut writer) = connection(Some(router.clone()));
    let mut reader = BufReader::new(reader);
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"log","params":{"mark":"first"}}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), router.started.acquire())
        .await
        .expect("first started")
        .unwrap()
        .forget();
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"log","params":{"mark":"second"}}),
    )
    .await;
    send_frame(&mut writer, json!({"jsonrpc":"2.0","id":"p:barrier","method":"view.update","params":{"mark":"barrier"}})).await;
    assert_eq!(next_frame(&mut reader).await["id"], "p:barrier");
    assert_eq!(
        *router.entries.lock().expect("entries"),
        ["first-start", "barrier"]
    );
    router.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), router.finished.acquire_many(2))
        .await
        .expect("finished")
        .unwrap()
        .forget();
    assert_eq!(
        *router.entries.lock().expect("entries"),
        [
            "first-start",
            "barrier",
            "first-end",
            "second-start",
            "second-end"
        ]
    );
    connection.close();
}

#[tokio::test]
/// When the notification queue becomes full, connections will be closed to prevent unbounded accumulation or misrepresentation of processed messages.
async fn overflowing_notification_queue_closes_connection() {
    let router = ordered_router();
    let (connection, _reader, mut writer) = connection(Some(router.clone()));
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","method":"log","params":{"mark":"first"}}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), router.started.acquire())
        .await
        .expect("first started")
        .unwrap()
        .forget();
    for _ in 0..=MAX_PENDING_REQUESTS {
        send_frame(
            &mut writer,
            json!({"jsonrpc":"2.0","method":"log","params":{"mark":"queued"}}),
        )
        .await;
    }
    tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .expect("overflow closes");
}

#[tokio::test]
/// Only business codes allow explicit extraction of limit lengths for cleaning purposes. General error and diagnostic information remains masked.
async fn remote_business_errors_preserve_only_sanitized_explicit_text() {
    let (connection, reader, mut writer) = connection(None);
    let mut reader = BufReader::new(reader);
    let waiting = connection.clone();
    let call = tokio::spawn(async move {
        waiting
            .request(
                "view.action",
                json!({}),
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
    });
    let id = next_frame(&mut reader).await["id"].clone();
    let text = format!("提示\n\u{202e}\u{061c}\u{200f}{}", "字".repeat(250));
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32100,"message":text}}),
    )
    .await;
    let error = call.await.expect("join").expect_err("business error");
    let business = plugin_business_error(&error).expect("business source");
    assert_eq!(business.code(), -32100);
    assert!(business.message().starts_with("提示 "));
    assert_eq!(business.message().chars().count(), 200);
    assert!(
        !business
            .message()
            .contains(['\u{202e}', '\u{061c}', '\u{200f}'])
    );
    assert!(!business.message().chars().any(char::is_control));
    assert!(!format!("{error}").contains("提示"));
    assert!(!format!("{error:?}").contains("提示"));

    let waiting = connection.clone();
    let call = tokio::spawn(async move {
        waiting
            .request(
                "view.action",
                json!({}),
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
    });
    let id = next_frame(&mut reader).await["id"].clone();
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"sensitive detail"}}),
    )
    .await;
    let error = call.await.expect("join").expect_err("generic error");
    assert!(plugin_business_error(&error).is_none());
    assert!(!format!("{error:?}").contains("sensitive"));
    connection.close();
}

#[tokio::test]
/// The cancellation of the late receipt does not trigger any observers, even if the connection can still receive view updates later on.
async fn cancelled_reply_never_runs_observer() {
    let router = ordered_router();
    let (connection, reader, mut writer) = connection(Some(router.clone()));
    let mut reader = BufReader::new(reader);
    let token = CancellationToken::new();
    let observed = Arc::new(AtomicUsize::new(0));
    let count = observed.clone();
    let waiting = connection.clone();
    let call_token = token.clone();
    let call = tokio::spawn(async move {
        waiting
            .request_observed(
                "view.action",
                json!({}),
                Instant::now() + Duration::from_secs(3),
                call_token,
                Box::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            )
            .await
    });
    let id = next_frame(&mut reader).await["id"].clone();
    token.cancel();
    assert!(call.await.expect("join").is_err());
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":id,"result":{"patch":{}}}),
    )
    .await;
    send_frame(&mut writer, json!({"jsonrpc":"2.0","id":"p:barrier","method":"view.update","params":{"mark":"barrier"}})).await;
    loop {
        let frame = next_frame(&mut reader).await;
        if frame["id"] == "p:barrier" {
            assert_eq!(frame["result"], json!({}));
            break;
        }
    }
    assert_eq!(observed.load(Ordering::SeqCst), 0);
    connection.close();
}

#[tokio::test]
/// Any interruptions during the execution of each script will be counted as part of the same protocol error budget. After the third occurrence of such errors, the connection will be terminated.
async fn script_execution_interruptions_share_protocol_error_budget() {
    let (connection, _reader, mut writer) = connection(None);
    for _ in 0..2 {
        send_frame(
            &mut writer,
            json!({"jsonrpc":"2.0","method":"$/executionTimeout","params":{}}),
        )
        .await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), connection.closed())
            .await
            .is_err()
    );
    writer.write_all(b"not-json\n").await.expect("bad frame");
    tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .expect("third protocol error closes");
}

struct DelayedCleanupRouter {
    entered: Semaphore,
    cancelled: Semaphore,
    release: Semaphore,
}

#[async_trait]
impl PluginHostRouter for DelayedCleanupRouter {
    /// Simulate host calls that still need to be canceled asynchronously after cancellation, to ensure that closing acknowledgments do not occur before resources are released.
    async fn route(
        &self,
        _: &PluginId,
        _: u64,
        _: &str,
        _: Value,
        token: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        self.entered.add_permits(1);
        token.cancelled().await;
        self.cancelled.add_permits(1);
        self.release.acquire().await.expect("release open").forget();
        Err(PluginHostError {
            code: error_code::CANCELLED,
            message: "cancelled".into(),
        })
    }
}

#[tokio::test]
/// If a timeout occurs, do not claim that the host callback has been reclaimed. Instead, release the resources and try again with a new deadline.
async fn close_waits_for_cancelled_host_request_cleanup() {
    let router = Arc::new(DelayedCleanupRouter {
        entered: Semaphore::new(0),
        cancelled: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let (connection, _reader, mut writer) = connection(Some(router.clone()));
    send_frame(
        &mut writer,
        json!({"jsonrpc":"2.0","id":"p:cleanup","method":"settings.get","params":{}}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), router.entered.acquire())
        .await
        .expect("request entered")
        .expect("entered open")
        .forget();
    assert!(
        connection
            .close_until(Instant::now() + Duration::from_millis(50))
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(3), router.cancelled.acquire())
        .await
        .expect("cancellation delivered")
        .expect("cancelled open")
        .forget();
    router.release.add_permits(1);
    connection
        .close_until(Instant::now() + Duration::from_secs(3))
        .await
        .expect("cleanup completed");
}

#[test]
/// `SystemExternalBrowserAdapter` only accepts `https://` links that do not contain any embedded credentials. It also generates system startup parameters without the need for a shell environment.
///
/// @author kongweiguang
fn external_browser_url_validation_and_invocation_enforce_https_only() {
    use kerminal_infrastructure::plugins::browser::{
        browser_opener_invocation, validate_external_browser_url,
    };

    let valid = validate_external_browser_url("https://docs.kerminal.dev/plugins?tab=mcp#v1")
        .expect("https url allowed");
    let (program, args) = browser_opener_invocation(&valid).expect("platform invocation");
    assert!(!program.is_empty());
    assert!(args.iter().any(|arg| arg == valid.as_str()));

    for invalid in [
        "",
        "http://example.com",
        "file:///C:/Windows/System32/calc.exe",
        "javascript:alert(1)",
        "https://user:secret@example.com",
        "https://example.com/a\nb",
    ] {
        assert!(validate_external_browser_url(invalid).is_err(), "{invalid}");
    }
}

#[cfg(windows)]
mod windows_oneshot {
    use super::*;
    use crate::{
        process::{OneshotProcessSpec, PluginProcessSpec},
        supervisor::{
            ONESHOT_GLOBAL_CONCURRENCY, ONESHOT_PER_PLUGIN_CONCURRENCY, ProcessSupervisor,
        },
    };
    use kerminal_application::{
        ApplicationTaskExecutor,
        plugin_ports::{PluginHostError, PluginHostRouter, PluginProcessPort},
    };
    use kerminal_domain::plugins::{PluginRuntimeState, PluginVersion};
    use std::{
        ffi::OsString, os::windows::process::CommandExt, path::PathBuf, process::Command,
        sync::atomic::AtomicUsize,
    };

    /// Locate the pwsh on the host to avoid introducing fake process handles.
    fn powershell() -> PathBuf {
        let output = Command::new("where.exe")
            .creation_flags(0x08000000)
            .arg("pwsh.exe")
            .output()
            .expect("locate pwsh");
        let path = String::from_utf8(output.stdout).expect("UTF-8 path");
        PathBuf::from(path.lines().next().expect("pwsh path"))
    }

    /// Configured for One-Shot testing processes, with no persistent handshake mechanism enabled.
    fn oneshot_spec(
        root: &std::path::Path,
        plugin_id: &str,
        script: &str,
        timeout: Option<Duration>,
    ) -> OneshotProcessSpec {
        OneshotProcessSpec {
            process: PluginProcessSpec {
                id: PluginId::parse(plugin_id).expect("id"),
                version: PluginVersion::parse("1.0.0").expect("version"),
                executable: powershell(),
                arguments: vec![
                    OsString::from("-NoProfile"),
                    OsString::from("-NonInteractive"),
                    OsString::from("-Command"),
                    OsString::from(script),
                ],
                data_directory: root.join("data"),
                log_directory: root.join("logs"),
                locale: "zh-CN".into(),
                theme: "dark".into(),
                host_api: "1.0".into(),
            },
            timeout,
        }
    }

    struct OneshotBidirectionalRouter {
        host_calls: AtomicUsize,
    }

    #[async_trait]
    impl PluginHostRouter for OneshotBidirectionalRouter {
        /// During a one-shot request, the reverse callback to the host API is necessary. It is essential to include the plugin identity and zero generation.
        async fn route(
            &self,
            plugin: &PluginId,
            generation: u64,
            method: &str,
            params: Value,
            _: CancellationToken,
        ) -> Result<Value, PluginHostError> {
            assert_eq!(plugin.as_str(), "acme.oneshot");
            assert_eq!(generation, 0);
            assert_eq!(method, "settings.get");
            self.host_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"echo": params["key"], "host": "ok"}))
        }
    }

    struct OneshotProcessWatch(windows_sys::Win32::Foundation::HANDLE);
    unsafe impl Send for OneshotProcessWatch {}

    impl OneshotProcessWatch {
        /// Lock the child process before releasing the handle to avoid misjudgment caused by PID reuse.
        fn open(pid: &str) -> Option<Self> {
            let pid: u32 = pid.trim().parse().ok()?;
            let handle = unsafe {
                windows_sys::Win32::System::Threading::OpenProcess(
                    windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            (!handle.is_null()).then_some(Self(handle))
        }
    }

    impl Drop for OneshotProcessWatch {
        fn drop(&mut self) {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }

    #[tokio::test]
    /// One-shot round-trip support for bidirectional JSON-RPC Host APIs. The child process tree is completely reclaimed immediately after the operation ends.
    async fn oneshot_roundtrip_supports_bidirectional_host_api_and_reaps_children() {
        let root = tempfile::tempdir().expect("temp root");
        let script = r#"
$ErrorActionPreference = 'Stop'
$child = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep 60' -WindowStyle Hidden -PassThru
[IO.File]::WriteAllText((Join-Path $env:KERMINAL_PLUGIN_DATA 'oneshot_child.pid'), $child.Id.ToString())
$line = [Console]::In.ReadLine()
$req = $line | ConvertFrom-Json
[Console]::Out.WriteLine((@{jsonrpc='2.0';id='p:1';method='settings.get';params=@{key='endpoint'}} | ConvertTo-Json -Compress -Depth 8))
$hostResp = ([Console]::In.ReadLine()) | ConvertFrom-Json
[Console]::Out.WriteLine((@{jsonrpc='2.0';id=$req.id;result=@{tool=$req.params.tool;host=$hostResp.result.host;echo=$hostResp.result.echo}} | ConvertTo-Json -Compress -Depth 8))
"#;
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor = ProcessSupervisor::new_with_oneshot(
            Vec::new(),
            vec![oneshot_spec(root.path(), "acme.oneshot", script, None)],
            executor,
        )
        .expect("supervisor");
        let router: Arc<OneshotBidirectionalRouter> = Arc::new(OneshotBidirectionalRouter {
            host_calls: AtomicUsize::new(0),
        });
        let router_trait: Arc<dyn PluginHostRouter> = router.clone();
        supervisor
            .register_host_router(Arc::downgrade(&router_trait))
            .expect("register router");

        let id = PluginId::parse("acme.oneshot").expect("id");
        assert_eq!(
            supervisor.state(&id).expect("state"),
            PluginRuntimeState::Ready { generation: 0 }
        );
        assert_eq!(
            supervisor
                .activate(&id, Instant::now() + Duration::from_secs(5))
                .await
                .expect("activate"),
            0
        );
        let result = supervisor
            .call(
                &id,
                0,
                "mcp.call",
                json!({"tool": "check", "arguments": {}}),
                Instant::now() + Duration::from_secs(15),
                CancellationToken::new(),
            )
            .await
            .expect("oneshot mcp.call");
        assert_eq!(result["tool"], "check");
        assert_eq!(result["host"], "ok");
        assert_eq!(result["echo"], "endpoint");
        assert_eq!(router.host_calls.load(Ordering::SeqCst), 1);

        let pid =
            std::fs::read_to_string(root.path().join("data/oneshot_child.pid")).expect("child pid");
        if let Some(watch) = OneshotProcessWatch::open(&pid) {
            let wait = unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(watch.0, 2000)
            };
            assert_eq!(
                wait,
                windows_sys::Win32::Foundation::WAIT_OBJECT_0,
                "oneshot grandchild should already be reaped"
            );
        }
        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(5))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    /// When the one-shot execution times out or is canceled, the process tree will be terminated immediately without leaving any zombies. Similarly, locks are also subject to time limits.
    async fn oneshot_enforces_per_plugin_and_global_semaphores_with_deadline_reaping() {
        let root = tempfile::tempdir().expect("temp root");
        // After reading a single request, it will sleep and wait until the cancel or timeout occurs; then write the marker file to confirm that the process has actually started.
        let slow_script = r#"
$ErrorActionPreference = 'Stop'
$null = [Console]::In.ReadLine()
Start-Sleep 30
"#;
        let fast_script = r#"
$ErrorActionPreference = 'Stop'
$req = ([Console]::In.ReadLine()) | ConvertFrom-Json
[Console]::Out.WriteLine((@{jsonrpc='2.0';id=$req.id;result=@{ok=$true}} | ConvertTo-Json -Compress -Depth 8))
"#;
        let mut specs = Vec::new();
        specs.push(oneshot_spec(
            root.path(),
            "acme.slow-one",
            slow_script,
            Some(Duration::from_secs(10)),
        ));
        for index in 0..4 {
            specs.push(oneshot_spec(
                root.path(),
                &format!("acme.pool-{index}"),
                slow_script,
                Some(Duration::from_secs(10)),
            ));
        }
        specs.push(oneshot_spec(
            root.path(),
            "acme.fast-one",
            fast_script,
            None,
        ));
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor = Arc::new(
            ProcessSupervisor::new_with_oneshot(Vec::new(), specs, executor).expect("supervisor"),
        );

        // 1. The concurrent processing limit for the verification plugin is set to 4. First, 4 slots will be occupied. The 5th slot will fail due to a timeout within a short deadline.
        let slow_id = PluginId::parse("acme.slow-one").expect("id");
        let cancel_group = CancellationToken::new();
        let mut held = Vec::new();
        for _ in 0..ONESHOT_PER_PLUGIN_CONCURRENCY {
            let sup = supervisor.clone();
            let id = slow_id.clone();
            let token = cancel_group.clone();
            held.push(tokio::spawn(async move {
                sup.call(
                    &id,
                    0,
                    "mcp.call",
                    json!({"tool": "hold", "arguments": {}}),
                    Instant::now() + Duration::from_secs(10),
                    token,
                )
                .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let fifth = supervisor
            .call(
                &slow_id,
                0,
                "mcp.call",
                json!({"tool": "overflow", "arguments": {}}),
                Instant::now() + Duration::from_millis(120),
                CancellationToken::new(),
            )
            .await;
        assert!(
            fifth.is_err(),
            "5th concurrent call for same plugin should time out waiting"
        );
        cancel_group.cancel();
        for task in held {
            let result = task.await.expect("join");
            assert!(result.is_err());
        }

        // 2. The global concurrency limit is verified to be 16: 5 plugins occupy 16 slots in total (4 + 4*3). The 17th request times out due to lack of global slots.
        let global_cancel = CancellationToken::new();
        let mut global_held = Vec::new();
        let mut allocations = Vec::new();
        allocations.extend(std::iter::repeat_n("acme.slow-one", 4));
        for index in 0..3 {
            allocations.extend(std::iter::repeat_n(
                match index {
                    0 => "acme.pool-0",
                    1 => "acme.pool-1",
                    _ => "acme.pool-2",
                },
                4,
            ));
        }
        assert_eq!(allocations.len(), ONESHOT_GLOBAL_CONCURRENCY);
        for name in allocations {
            let sup = supervisor.clone();
            let id = PluginId::parse(name).expect("id");
            let token = global_cancel.clone();
            global_held.push(tokio::spawn(async move {
                sup.call(
                    &id,
                    0,
                    "mcp.call",
                    json!({"tool": "hold", "arguments": {}}),
                    Instant::now() + Duration::from_secs(10),
                    token,
                )
                .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let fast_id = PluginId::parse("acme.fast-one").expect("id");
        let seventeenth = supervisor
            .call(
                &fast_id,
                0,
                "mcp.call",
                json!({"tool": "blocked", "arguments": {}}),
                Instant::now() + Duration::from_millis(120),
                CancellationToken::new(),
            )
            .await;
        assert!(
            seventeenth.is_err(),
            "17th global oneshot call should be bounded by 16"
        );
        global_cancel.cancel();
        for task in global_held {
            let _ = task.await.expect("join");
        }

        // After all the semaphores are released, fast-one can now proceed normally.
        let ok = supervisor
            .call(
                &fast_id,
                0,
                "mcp.call",
                json!({"tool": "ok", "arguments": {}}),
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
            .expect("fast call after release");
        assert_eq!(ok["ok"], true);

        supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(5))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    /// When the OneShot service is suspended due to expiration, and `finish_oneshot` fails to reclaim tasks by the deadline, `shutdown_until` must report errors accurately instead of fabricating `Ok(())`.
    ///
    /// @author kongweiguang
    async fn oneshot_shutdown_reports_finish_oneshot_timeout_failure_instead_of_fake_ok() {
        struct SlowHostRouter {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl PluginHostRouter for SlowHostRouter {
            /// Block the in-transit host callback until the test is completed, thereby deterministically triggering the `close_until` timeout of `finish_oneshot`.
            async fn route(
                &self,
                _plugin: &PluginId,
                _generation: u64,
                _method: &str,
                _params: Value,
                _: CancellationToken,
            ) -> Result<Value, PluginHostError> {
                self.entered.notify_waiters();
                self.release.notified().await;
                Ok(json!({"host": "released"}))
            }
        }

        let root = tempfile::tempdir().expect("temp root");
        let script = r#"
$ErrorActionPreference = 'Stop'
[IO.File]::WriteAllText((Join-Path $env:KERMINAL_PLUGIN_DATA 'oneshot_self.pid'), $PID.ToString())
$null = [Console]::In.ReadLine()
[Console]::Out.WriteLine((@{jsonrpc='2.0';id='p:1';method='settings.get';params=@{key='slow'}} | ConvertTo-Json -Compress -Depth 8))
$null = [Console]::In.ReadLine()
"#;
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor = Arc::new(
            ProcessSupervisor::new_with_oneshot(
                Vec::new(),
                vec![oneshot_spec(
                    root.path(),
                    "acme.slow-reap",
                    script,
                    Some(Duration::from_secs(10)),
                )],
                executor,
            )
            .expect("supervisor"),
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router: Arc<SlowHostRouter> = Arc::new(SlowHostRouter {
            entered: entered.clone(),
            release: release.clone(),
        });
        let router_trait: Arc<dyn PluginHostRouter> = router.clone();
        supervisor
            .register_host_router(Arc::downgrade(&router_trait))
            .expect("register router");

        let id = PluginId::parse("acme.slow-reap").expect("id");
        let call_supervisor = supervisor.clone();
        let call_task = tokio::spawn(async move {
            call_supervisor
                .call(
                    &id,
                    0,
                    "mcp.call",
                    json!({"tool": "hold", "arguments": {}}),
                    Instant::now() + Duration::from_secs(10),
                    CancellationToken::new(),
                )
                .await
        });

        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("slow host callback entered");
        let pid_path = root.path().join("data/oneshot_self.pid");
        let pid = std::fs::read_to_string(&pid_path).expect("oneshot pid file");
        let watch = OneshotProcessWatch::open(&pid);

        // The passed in closure deadline is already expired. This causes the `close_until` method of `finish_oneshot` to fail due to a deterministic expiration issue.
        let first_shutdown = supervisor
            .shutdown_until(Instant::now() - Duration::from_millis(10))
            .await;
        assert!(
            first_shutdown.is_err(),
            "expired shutdown deadline must fail when oneshot task cannot be reaped in time"
        );
        let _ = call_task.await;

        // Wait for the child process to be terminated using force_stop, and ensure that the
        // FailedProcess is enqueued due to blocking caused by ongoing callback operations. Before
        // the callback is released, attempting to stop the service again with a short deadline
        // still requires an accurate error message to be reported, and the ownership must be
        // retained for reclaiming it later.
        if let Some(watch) = watch {
            let _ = unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(watch.0, 5000)
            };
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let blocked_retry = supervisor
            .shutdown_until(Instant::now() + Duration::from_millis(50))
            .await;
        assert!(
            blocked_retry.is_err(),
            "pending oneshot cleanup must keep failing while host callback is still blocked"
        );

        // After releasing the in-transit callback, the retry attempts for the new expiration time must be successful. The queue to be reclaimed should then be cleared, and an OK response should be returned.
        release.notify_waiters();
        let recovered_shutdown = supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(5))
            .await;
        assert!(
            recovered_shutdown.is_ok(),
            "retry shutdown after pending cleanup unblocks must succeed: {recovered_shutdown:?}"
        );
    }

    #[tokio::test]
    /// During operation, any unexpected cleanup actions due to expiration will result in the transfer of process ownership to `pending_oneshot_cleanups`. After that, the system will automatically recover, and no permanent damage will be caused to the service.
    ///
    /// @author kongweiguang
    async fn oneshot_runtime_reap_delay_recovers_without_poisoning_subsequent_shutdown() {
        struct DelayedHostRouter {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl PluginHostRouter for DelayedHostRouter {
            /// During the blocked operation period, the host callback is triggered to trigger `finish_oneshot`. By default, a cleanup is performed after 2 seconds if the budget expires, and then verification is carried out to self-heal the issue.
            async fn route(
                &self,
                _plugin: &PluginId,
                _generation: u64,
                _method: &str,
                _params: Value,
                _: CancellationToken,
            ) -> Result<Value, PluginHostError> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(json!({"host": "healed"}))
            }
        }

        let root = tempfile::tempdir().expect("temp root");
        let script = r#"
$ErrorActionPreference = 'Stop'
[IO.File]::WriteAllText((Join-Path $env:KERMINAL_PLUGIN_DATA 'oneshot_heal.pid'), $PID.ToString())
$null = [Console]::In.ReadLine()
[Console]::Out.WriteLine((@{jsonrpc='2.0';id='p:1';method='settings.get';params=@{key='delayed'}} | ConvertTo-Json -Compress -Depth 8))
$null = [Console]::In.ReadLine()
"#;
        let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
        let supervisor = Arc::new(
            ProcessSupervisor::new_with_oneshot(
                Vec::new(),
                vec![oneshot_spec(
                    root.path(),
                    "acme.heal-reap",
                    script,
                    Some(Duration::from_secs(15)),
                )],
                executor,
            )
            .expect("supervisor"),
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router: Arc<DelayedHostRouter> = Arc::new(DelayedHostRouter {
            entered: entered.clone(),
            release: release.clone(),
        });
        let router_trait: Arc<dyn PluginHostRouter> = router.clone();
        supervisor
            .register_host_router(Arc::downgrade(&router_trait))
            .expect("register router");

        let id = PluginId::parse("acme.heal-reap").expect("id");
        let cancel = CancellationToken::new();
        let call_cancel = cancel.clone();
        let call_supervisor = supervisor.clone();
        let call_task = tokio::spawn(async move {
            call_supervisor
                .call(
                    &id,
                    0,
                    "mcp.call",
                    json!({"tool": "delayed", "arguments": {}}),
                    Instant::now() + Duration::from_secs(15),
                    call_cancel,
                )
                .await
        });

        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .expect("delayed host callback entered");
        let pid_path = root.path().join("data/oneshot_heal.pid");
        let pid = std::fs::read_to_string(&pid_path).expect("oneshot pid file");
        let watch = OneshotProcessWatch::open(&pid);

        // Cancel during runtime: By default, callbacks within the budget are cleared every 2 seconds. If they remain blocked, the `finish_oneshot` function will be triggered, and the callbacks will be placed in the reclaim queue.
        cancel.cancel();
        let call_result = call_task.await.expect("join");
        assert!(call_result.is_err());

        // Wait for more than 2 seconds to ensure that the `finish_oneshot` period actually expires, and then mark `FailedProcess` as pending for cleanup.
        tokio::time::sleep(Duration::from_millis(2400)).await;
        // After releasing the in-transit callback, the normal service suspension must be successfully completed through reclaiming the resources. It should not be permanently damaged due to occasional overdue issues during previous operations.
        release.notify_waiters();

        let shutdown_result = supervisor
            .shutdown_until(Instant::now() + Duration::from_secs(5))
            .await;
        assert!(
            shutdown_result.is_ok(),
            "transient runtime reap timeout must heal on subsequent shutdown: {shutdown_result:?}"
        );
        if let Some(watch) = watch {
            let wait = unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(watch.0, 2000)
            };
            assert_eq!(
                wait,
                windows_sys::Win32::Foundation::WAIT_OBJECT_0,
                "healed oneshot child should be reaped"
            );
        }
    }
}

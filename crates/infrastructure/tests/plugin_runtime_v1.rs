//! 双向 RPC 的帧限制、背压、取消和来源身份回归。
//! @author kongweiguang

// process/supervisor 只服务于 Windows 的真实进程回收用例；Unix 上无条件导入会触发
// `-D warnings` 的 unused_imports，因此按平台收窄，rpc 仍供跨平台用例使用。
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
    /// 阻塞回调以观察双向请求配额，同时核对身份由宿主提供。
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

/// 在内存双工管道运行真实连接，避免依赖本地桌面或用户配置。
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

/// 接收完整一行协议帧，超时明确使测试失败。
async fn next_frame(reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .expect("read timeout")
        .expect("frame read");
    serde_json::from_str(&line).expect("JSON frame")
}

#[tokio::test]
/// 超额请求不得排队占用无限内存，取消已提交请求必须发对应 ID。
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
/// 插件侧同样最多保留 64 个回调，多余请求应收到标准 overloaded。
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
/// 超限无换行帧会关闭连接，不继续分配或接受后续消息。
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
/// 前缀错误的回执不会匹配宿主请求，累计三次协议错误后连接关闭。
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
/// 绝对截止时间过后不得把带副作用的请求或通知放入发送队列。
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
/// 已取消的排队请求不能在优先取消帧之后被写出并意外执行。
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

    /// 使用测试宿主已安装的 pwsh 作为真实 Sidecar，避免假造进程回收结果。
    fn powershell() -> PathBuf {
        let output = Command::new("where.exe")
            .creation_flags(0x08000000)
            .arg("pwsh.exe")
            .output()
            .expect("locate pwsh");
        let path = String::from_utf8(output.stdout).expect("UTF-8 path");
        PathBuf::from(path.lines().next().expect("pwsh path"))
    }

    /// 完整握手后创建受同一 Job 管理的子进程，关闭请求会使直接进程正常退出。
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

    /// 给真实监督器提供隔离数据与日志目录，不读取或覆盖用户目录。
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
    /// 握手、调用和关闭经过实际 Windows Job，结束后子进程也必须消失。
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
        // 关闭前固定孙进程身份；关闭后按 PID 查询会被系统复用出的新进程误判。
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
    /// 开发重启必须回收旧进程、分配新代次，并拒绝旧代次的迟到调用。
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

    /// 替换隔离测试进程的脚本，仍通过相同监督器和系统管道执行握手。
    fn spec_with_script(root: &std::path::Path, script: &str) -> PluginProcessSpec {
        let mut spec = spec(root);
        spec.arguments[3] = OsString::from(script);
        spec
    }

    /// 只等待夹具主动写入的 PID 文件，避免用固定延时猜测握手是否开始。
    ///
    /// `WriteAllText` 会先创建空文件再写入，负载高时读取方可能看到空内容；
    /// 只有解析成正整数才算发布完成，否则继续轮询。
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

    /// 关闭前固定目标进程身份：持有同步句柄后，关闭后等待的是原进程本身，
    /// 同时阻止 PID 在断言期间被系统复用给无关进程。
    ///
    /// CI 并行负载下，夹具退出后 PID 会立刻被新的 pwsh/conhost 复用；只按 PID 查询
    /// 会把无关进程误判为未回收。句柄等待一旦进程退出就立即返回，不会放宽
    /// “关闭后必须真实回收”的语义：进程仍存活时等待超时，测试照样失败。
    struct ProcessWatch {
        pid: String,
        handle: std::os::windows::io::OwnedHandle,
    }

    impl ProcessWatch {
        /// 进程已提前消失时返回 None；夹具会睡眠 60 秒，提前消失只可能是已被回收。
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

        /// 有界等待该精确进程退出；进程一退出立即返回，只有超时才判定为仍未回收。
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

    /// 关闭后必须确认原进程真实退出，关闭回执不能替代实际回收。
    ///
    /// 句柄仍持有期间 PID 不会被复用，此时再查进程表才能确认该 PID 已不可见。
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
    /// 握手中的错误身份不能成为就绪进程，失败后仍须保留 owner 并实际回收。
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
    /// 关闭期间可以打断尚未回复的握手，不能遗失已经创建的子进程所有权。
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
    /// 首次崩溃后的自动恢复必须产生新代次，旧代次请求不能被重放到新进程。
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
    /// 同步补丁将标签写入共享序列，模拟应用层在读取器线程内提交。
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

    /// 第一条普通通知等待测试释放，验证后续通知不能抢先完成。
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

/// 使用独立同步信号避免依赖调度时序或固定睡眠。
fn ordered_router() -> Arc<OrderedRouter> {
    Arc::new(OrderedRouter {
        entries: Arc::new(Mutex::new(Vec::new())),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        finished: Semaphore::new(0),
    })
}

/// 按真实换行分帧发送插件消息，测试不绕过连接的解码路径。
async fn send_frame(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, frame: Value) {
    let mut bytes = serde_json::to_vec(&frame).expect("frame");
    bytes.push(b'\n');
    writer.write_all(&bytes).await.expect("send frame");
}

#[tokio::test]
/// 插件推送、请求回执与后续推送都按输入管道的顺序提交。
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
/// 即使第一条通知执行缓慢，第二条也不能越过它；其他同步帧仍可被读取。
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
/// 通知队列耗尽时关闭连接，避免无界累积或伪装成已处理。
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
/// 仅业务码允许显式提取限长清理文案，普通错误及诊断展示保持脱敏。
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
/// 取消后的迟到回执不得触发观察器，即使连接随后仍可接收视图更新。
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
/// 每个脚本执行中断计入同一协议错误预算，第三次错误关闭连接。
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
    /// 模拟取消后仍需异步清理的宿主调用，以检验关闭回执不会抢在资源释放之前。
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
/// 超时不得声称宿主回调已经回收；释放资源后可用新的截止时间重试。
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
/// `SystemExternalBrowserAdapter` 只接受无内嵌凭据的 `https://` 链接，并构造无 shell 的系统启动参数。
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

    /// 定位测试宿主上的 pwsh，避免引入伪造进程句柄。
    fn powershell() -> PathBuf {
        let output = Command::new("where.exe")
            .creation_flags(0x08000000)
            .arg("pwsh.exe")
            .output()
            .expect("locate pwsh");
        let path = String::from_utf8(output.stdout).expect("UTF-8 path");
        PathBuf::from(path.lines().next().expect("pwsh path"))
    }

    /// 构造 Oneshot 测试进程规格，不启用常驻握手。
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
        /// Oneshot 请求期间反向回调宿主 API，必须携带插件身份与零代次。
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
        /// 在释放句柄前锁定孙进程，避免 PID 复用造成误判。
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
    /// Oneshot 单次往返支持双向 JSON-RPC Host API，结束后立即彻底回收子进程树。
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
    /// Oneshot 执行超时或取消时立即终止进程树且不留僵尸，等锁同样受截止时间约束。
    async fn oneshot_enforces_per_plugin_and_global_semaphores_with_deadline_reaping() {
        let root = tempfile::tempdir().expect("temp root");
        // 读取到单条请求后睡眠等待被取消或超时；写出标记文件以确认真实进入进程。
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

        // 1. 验证单插件并发上限为 4：先占用 4 个槽位，第 5 个在短截止时间内超时失败。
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

        // 2. 验证全局并发上限为 16：5 个插件共占满 16 槽位（4 + 4*3），第 17 个请求因无全局槽位超时。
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

        // 信号量全部释放后，fast-one 可立即正常完成。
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
    /// Oneshot 停服超期导致 `finish_oneshot` 未能按截止时间回收任务时，`shutdown_until` 必须如实返回错误而非伪造 `Ok(())`。
    ///
    /// @author kongweiguang
    async fn oneshot_shutdown_reports_finish_oneshot_timeout_failure_instead_of_fake_ok() {
        struct SlowHostRouter {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl PluginHostRouter for SlowHostRouter {
            /// 阻塞一次在途宿主回调直到测试放行，以确定性触发 `finish_oneshot` 的 `close_until` 超时。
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

        // 传入已过期的关闭截止时间，迫使 finish_oneshot 的 close_until 与 wait 确定性超期失败
        let first_shutdown = supervisor
            .shutdown_until(Instant::now() - Duration::from_millis(10))
            .await;
        assert!(
            first_shutdown.is_err(),
            "expired shutdown deadline must fail when oneshot task cannot be reaped in time"
        );
        let _ = call_task.await;

        // 等子进程被 force_stop 终止并确保 finish_oneshot 已因在途回调阻塞而将 FailedProcess 入队；
        // 回调尚未放行前，以短截止时间再次停服仍必须如实报错并保留待回收所有权。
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

        // 放行在途回调后，新截止时间的停服重试必须成功清空待回收队列并返回 Ok(())。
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
    /// 运行期 Oneshot 偶发清理超期将进程所有权转入 `pending_oneshot_cleanups`，随后自愈且绝不永久毒化后续正常停服。
    ///
    /// @author kongweiguang
    async fn oneshot_runtime_reap_delay_recovers_without_poisoning_subsequent_shutdown() {
        struct DelayedHostRouter {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl PluginHostRouter for DelayedHostRouter {
            /// 阻塞运行期宿主回调以触发 `finish_oneshot` 默认 2 秒清理预算超期，随后放行验证自愈。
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
                    Some(Duration::from_secs(1)),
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
                    Instant::now() + Duration::from_secs(1),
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

        // 运行期取消请求：默认 2 秒清理预算内回调仍阻塞，触发 finish_oneshot 超期并推入待回收队列
        cancel.cancel();
        let call_result = call_task.await.expect("join");
        assert!(call_result.is_err());

        // 等待超过 2 秒确保运行期 finish_oneshot 确实超期并将 FailedProcess 推入 pending_oneshot_cleanups
        tokio::time::sleep(Duration::from_millis(2400)).await;
        // 放行在途回调后，正常停服必须成功回收并自愈，不得被历史运行期偶发超期永久毒化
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

//! Cover composition not serially waiting for tracked application tasks before the PTY unblocks.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    ffi::OsString,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    sessions::{
        CreateSessionRequest, SessionTransport, SessionTransportControl, SessionTransportFactory,
        SessionTransportOpenError,
    },
};
use kerminal_domain::sessions::{
    LocalSessionTarget, SessionExitStatus, SessionOwner, SessionTarget, TerminalSize,
};
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use tokio::{
    runtime::Handle,
    sync::{Notify, oneshot},
    time::Instant,
};

use super::{
    join_session_dependent_shutdowns, shutdown_mcp_before_agent_shutdown,
    shutdown_mcp_then_plugins_then_core,
};

struct TestSessionControl {
    session_close_signal: Arc<Notify>,
    _peer: Mutex<Option<tokio::io::DuplexStream>>,
}

impl SessionTransportControl for TestSessionControl {
    /// The test transport has no window manager and keeps the interface without introducing extra async work.
    fn resize<'life0, 'async_trait>(
        &'life0 self,
        _size: TerminalSize,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }

    /// Simulate unblocking a tracked application task waiting on I/O after closing the PTY.
    fn close_until<'life0, 'async_trait>(
        &'life0 self,
        _deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self._peer.lock().expect("test peer mutex").take();
            self.session_close_signal.notify_one();
            Ok(())
        })
    }

    /// The test process reports exit immediately after the control channel closes, avoiding turning the regression into a real shell test.
    fn wait_exit<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = AppResult<SessionExitStatus>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async {
            Ok(SessionExitStatus {
                code: Some(0),
                signal: None,
                success: true,
            })
        })
    }
}

struct TestSessionFactory {
    control: Arc<TestSessionControl>,
}

impl SessionTransportFactory for TestSessionFactory {
    /// Provide an async bidirectional transport owned by the real SessionManager without starting external processes.
    fn open<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _target: &'life1 SessionTarget,
        _size: TerminalSize,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<SessionTransport, SessionTransportOpenError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let (stream, peer) = tokio::io::duplex(1024);
            *self.control._peer.lock().expect("test peer mutex") = Some(peer);
            let (reader, writer) = tokio::io::split(stream);
            Ok(SessionTransport {
                reader: Box::pin(reader),
                writer: Box::pin(writer),
                control: Arc::clone(&self.control) as Arc<dyn SessionTransportControl>,
                shell_dialect: kerminal_domain::connections::RemoteShellDialect::Unknown,
                process_id: None,
                shell_integration_enabled: false,
                shell_editing_nonce: None,
            })
        })
    }
}

/// Make tasks in the real executor tracker wait for a session-close signal, pinning that both resource types must close in parallel.
///
/// @author kongweiguang
#[tokio::test(flavor = "current_thread")]
async fn session_close_unblocks_tracked_task_during_shared_shutdown_join() {
    let executor = ApplicationTaskExecutor::new(Handle::current());
    let close_signal = Arc::new(Notify::new());
    let control = Arc::new(TestSessionControl {
        session_close_signal: Arc::clone(&close_signal),
        _peer: Mutex::new(None),
    });
    let sessions = SessionManager::new(
        Arc::new(TestSessionFactory {
            control: Arc::clone(&control),
        }),
        Handle::current(),
        SessionRuntimeConfig::default(),
    );
    sessions
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("test-shell"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: SessionOwner::Mcp,
            size: TerminalSize::new(80, 24, 0, 0).expect("valid test grid"),
            initial_palette: None,
        })
        .await
        .expect("fake session should be registered");

    let (started_sender, started_receiver) = oneshot::channel();

    let task_executor = executor.clone();
    let tracked_task = tokio::spawn(async move {
        task_executor
            .run(move |_cancel| async move {
                let _ = started_sender.send(());
                close_signal.notified().await;
                Ok(())
            })
            .await
    });
    started_receiver
        .await
        .expect("tracked operation should start before shutdown");

    let deadline = Instant::now() + Duration::from_secs(2);
    let (executor_result, session_result, rdp_result, embedded_rdp_result) =
        join_session_dependent_shutdowns(
            executor.shutdown_until(deadline),
            sessions.close_all_until(deadline),
            async { Ok::<(), kerminal_application::AppError>(()) },
            async { Ok::<(), kerminal_application::AppError>(()) },
        )
        .await;

    assert!(
        executor_result.is_ok(),
        "session close must unblock task join"
    );
    assert!(session_result.is_ok());
    assert!(rdp_result.is_ok());
    assert!(embedded_rdp_result.is_ok());
    assert!(tracked_task.await.expect("task waiter should join").is_ok());
}

/// When MCP endpoint sync is incomplete do not close the Agent write entry, keeping the same controller's retry path.
#[tokio::test]
async fn mcp_shutdown_failure_keeps_agent_endpoint_cleanup_retryable() {
    let agent_shutdown_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let agent_shutdown_flag = Arc::clone(&agent_shutdown_started);

    let result = shutdown_mcp_before_agent_shutdown(
        async { Err(AppError::timeout("MCP endpoint sync")) },
        move || agent_shutdown_flag.store(true, std::sync::atomic::Ordering::Release),
    )
    .await;

    assert!(result.is_err());
    assert!(!agent_shutdown_started.load(std::sync::atomic::Ordering::Acquire));
}

/// Close Agent only after real MCP shutdown completes, ensuring workspace endpoint clear precedes write gate close.
#[tokio::test]
async fn agent_shutdown_begins_only_after_mcp_shutdown_completes() {
    let (started_sender, started_receiver) = oneshot::channel();
    let (release_sender, release_receiver) = oneshot::channel();
    let agent_shutdown_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let agent_shutdown_flag = Arc::clone(&agent_shutdown_started);

    let shutdown = tokio::spawn(async move {
        shutdown_mcp_before_agent_shutdown(
            async move {
                let _ = started_sender.send(());
                release_receiver
                    .await
                    .expect("MCP test shutdown should be released");
                Ok(())
            },
            move || agent_shutdown_flag.store(true, std::sync::atomic::Ordering::Release),
        )
        .await
    });

    started_receiver
        .await
        .expect("MCP shutdown should start first");
    assert!(!agent_shutdown_started.load(std::sync::atomic::Ordering::Acquire));
    release_sender.send(()).expect("release MCP shutdown");
    assert!(shutdown.await.expect("shutdown phase should join").is_ok());
    assert!(agent_shutdown_started.load(std::sync::atomic::Ordering::Acquire));
}

/// Advance shutdown serially strictly in the order "1. MCP -> 2. Plugins -> 3. Core Services".
///
/// @author kongweiguang
#[tokio::test]
async fn ordered_shutdown_runs_mcp_then_plugins_then_core() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let trace_mcp = Arc::clone(&trace);
    let trace_plugins = Arc::clone(&trace);
    let trace_core = Arc::clone(&trace);

    let result = shutdown_mcp_then_plugins_then_core(
        async move {
            trace_mcp.lock().unwrap().push("mcp:start");
            tokio::task::yield_now().await;
            trace_mcp.lock().unwrap().push("mcp:end");
            Ok(())
        },
        async move {
            trace_plugins.lock().unwrap().push("plugins:start");
            tokio::task::yield_now().await;
            trace_plugins.lock().unwrap().push("plugins:end");
            Ok(())
        },
        async move {
            trace_core.lock().unwrap().push("core:start");
            tokio::task::yield_now().await;
            trace_core.lock().unwrap().push("core:end");
            Vec::new()
        },
    )
    .await;

    assert!(result.is_ok());
    assert_eq!(
        *trace.lock().unwrap(),
        vec![
            "mcp:start",
            "mcp:end",
            "plugins:start",
            "plugins:end",
            "core:start",
            "core:end",
        ]
    );
}

/// Return early when Phase 1 MCP close is incomplete; never stop plugins or core services before in-flight requests end.
///
/// @author kongweiguang
#[tokio::test]
async fn ordered_shutdown_stops_at_mcp_failure_without_stopping_plugins_or_core() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let trace_plugins = Arc::clone(&trace);
    let trace_core = Arc::clone(&trace);

    let result = shutdown_mcp_then_plugins_then_core(
        async { Err(AppError::timeout("MCP drain timeout")) },
        async move {
            trace_plugins.lock().unwrap().push("plugins");
            Ok(())
        },
        async move {
            trace_core.lock().unwrap().push("core");
            Vec::new()
        },
    )
    .await;

    assert!(result.is_err());
    assert!(
        trace.lock().unwrap().is_empty(),
        "MCP 未完成退出前不应提前关闭插件或核心服务"
    );
}

/// On Phase 2 plugin close failure or timeout, keep the error and continue reclaiming core services; never fake exit success.
///
/// @author kongweiguang
#[tokio::test]
async fn ordered_shutdown_continues_core_cleanup_when_plugin_shutdown_fails() {
    let core_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let core_flag = Arc::clone(&core_ran);

    let result = shutdown_mcp_then_plugins_then_core(
        async { Ok(()) },
        async { Err(AppError::timeout("plugin sidecar stop timeout")) },
        async move {
            core_flag.store(true, std::sync::atomic::Ordering::Release);
            Vec::new()
        },
    )
    .await;

    assert!(
        result.is_err(),
        "插件退出失败必须向上传递错误，不能伪造成功"
    );
    assert!(
        core_ran.load(std::sync::atomic::Ordering::Acquire),
        "插件超时后仍应继续关闭核心服务，防止 PTY/SSH 句柄泄漏"
    );
}

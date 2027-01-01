//! The remote container PTY and the exclusive SSH lease are shut down during the same period of time.
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CommandStreamHandle, ConnectionIntent, ExecRequest, OpenSftpRequest,
        RemoteConnectionHandle, RemoteConnectionLease, RemoteConnectionService,
        RemoteForwardHandle, RemoteForwardRequest, RemoteShellDialect, SftpChannelHandle,
        ShellScriptRequest, TerminalOpenRequest, TunnelChannelHandle, TunnelRequest,
    },
    sessions::{SessionTransport, SessionTransportControl, SessionTransportFactory},
};
use kerminal_domain::{
    connections::{ConnectionCapabilities, RemoteProtocol},
    files::ContainerRuntime,
    identity::HostId,
    sessions::{ContainerSessionTarget, SessionExitStatus, SessionTarget, TerminalSize},
};
use kerminal_infrastructure::operations::ContainerSessionTransportFactory;
use std::{
    ffi::OsString,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Gate {
    calls: AtomicUsize,
    released: AtomicBool,
    deadlines: Mutex<Vec<Instant>>,
    notify: Notify,
}

impl Gate {
    /// Use a controllable receipt to simulate resources that are still being cleaned up. Ensure that the original owner must retry after a timeout occurs.
    async fn close(&self, deadline: Instant) -> AppResult<()> {
        self.deadlines
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(deadline);
        self.calls.fetch_add(1, Ordering::SeqCst);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.released.load(Ordering::Acquire) {
                return Ok(());
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .map_err(|_| AppError::timeout("fixture close"))?;
        }
    }

    /// Wakes up all processes that are waiting for the same resource. No alternative owner is created.
    fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

struct ChannelControl(Arc<Gate>);
#[async_trait]
impl SessionTransportControl for ChannelControl {
    /// Disabling validation does not affect the terminal’s dimensions.
    async fn resize(&self, _: TerminalSize) -> AppResult<()> {
        Ok(())
    }
    /// Simulates the receipt message that indicates the completion of PTY process. No notification is sent in advance regarding the completion of the process.
    async fn close_until(&self, deadline: Instant) -> AppResult<()> {
        self.0.close(deadline).await
    }
    /// This test only verifies the situation where the container process exits normally, without attempting to manipulate its exit status.
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        Err(AppError::unsupported("fixture exit"))
    }
}

struct FakeHandle {
    host_id: HostId,
    channel: Arc<Gate>,
    lease: Arc<Gate>,
}
#[async_trait]
impl RemoteConnectionHandle for FakeHandle {
    /// Return to the fixed host identity to avoid targeting fallback during testing.
    fn host_id(&self) -> &HostId {
        &self.host_id
    }
    /// The real container factory must first pass the gate requirements through the SSH terminal capability.
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities::for_protocol(RemoteProtocol::Ssh)
    }
    /// Container commands use a clear and standardized POSIX syntax.
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Posix
    }
    /// Returns a PPTY with an independent confirmation message, used to verify whether the connection lease has been saved.
    async fn open_terminal(
        &self,
        request: TerminalOpenRequest,
        _: CancellationToken,
    ) -> AppResult<SessionTransport> {
        assert_eq!(request.program.as_deref(), Some("docker"));
        Ok(SessionTransport::new(
            tokio::io::empty(),
            tokio::io::sink(),
            ChannelControl(self.channel.clone()),
        ))
    }
    /// The testing process does not utilize separate command streams.
    async fn exec_stream(
        &self,
        _: ExecRequest,
        _: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("fixture exec"))
    }
    /// The testing process will not use the original script.
    async fn exec_shell(
        &self,
        _: ShellScriptRequest,
        _: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("fixture shell"))
    }
    /// Testing will not involve the use of SFTP.
    async fn open_sftp(
        &self,
        _: OpenSftpRequest,
        _: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        Err(AppError::unsupported("fixture sftp"))
    }
    /// The test will not use the tunnel.
    async fn open_tunnel(
        &self,
        _: TunnelRequest,
        _: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("fixture tunnel"))
    }
    /// The test will not use any remote listeners.
    async fn request_remote_forward(
        &self,
        _: RemoteForwardRequest,
        _: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("fixture forward"))
    }
    /// The exclusive lease remains unfulfilled until the company receives a confirmation message indicating that the service has been officially terminated.
    async fn close_until(&self, deadline: Instant, _: &str) -> AppResult<()> {
        self.lease.close(deadline).await
    }
}

struct FakeConnections(Arc<FakeHandle>);
#[async_trait]
impl RemoteConnectionService for FakeConnections {
    /// Each test allows only one explicit target to be specified, and only the leases owned by the tested factory are returned.
    async fn connect(
        &self,
        host_id: HostId,
        intent: ConnectionIntent,
        _: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        if host_id != self.0.host_id || intent != ConnectionIntent::Terminal {
            return Err(AppError::invalid("fixture target"));
        }
        Ok(RemoteConnectionLease::new(self.0.clone()))
    }
}

/// PTY and lease must be set to the same deadline simultaneously. After the timeout, the original controller can wait again.
#[tokio::test]
async fn remote_container_close_waits_for_both_owners_and_retries() {
    let channel = Arc::new(Gate::default());
    let lease = Arc::new(Gate::default());
    let host_id = HostId::new();
    let handle = Arc::new(FakeHandle {
        host_id: host_id.clone(),
        channel: channel.clone(),
        lease: lease.clone(),
    });
    let factory = ContainerSessionTransportFactory::new(Arc::new(FakeConnections(handle)));
    let target = SessionTarget::Container(ContainerSessionTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "fixture".into(),
        command: vec![OsString::from("sh")],
    });
    let transport = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("container transport");
    let control = transport.control.clone();
    let deadline = Instant::now() + Duration::from_millis(300);
    let close = tokio::spawn(async move { control.close_until(deadline).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while channel.calls.load(Ordering::Acquire) == 0 || lease.calls.load(Ordering::Acquire) == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both owners entered before either completes");
    channel.release();
    assert!(
        close.await.expect("close task").is_err(),
        "pending lease must prevent success"
    );
    lease.release();
    let retry_deadline = Instant::now() + Duration::from_secs(2);
    transport
        .control
        .close_until(retry_deadline)
        .await
        .expect("retry joins same owners");
    assert_eq!(
        *channel.deadlines.lock().expect("channel deadlines"),
        vec![deadline, retry_deadline]
    );
    assert_eq!(
        *lease.deadlines.lock().expect("lease deadlines"),
        vec![deadline, retry_deadline]
    );
}

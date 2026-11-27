//! 远程容器 PTY 与独占 SSH lease 的同期限关闭回归。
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
    /// 用可控回执模拟仍在清理的资源，确保超时后必须重试原 owner。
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

    /// 唤醒所有等待中的同一资源，不创建替代 owner。
    fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

struct ChannelControl(Arc<Gate>);
#[async_trait]
impl SessionTransportControl for ChannelControl {
    /// 关闭验证不改变终端尺寸。
    async fn resize(&self, _: TerminalSize) -> AppResult<()> {
        Ok(())
    }
    /// 模拟 PTY 真正结束的回执，不提前报告完成。
    async fn close_until(&self, deadline: Instant) -> AppResult<()> {
        self.0.close(deadline).await
    }
    /// 本测试只验证关闭，不伪造容器进程退出状态。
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
    /// 返回固定 host 身份，避免测试中的目标回退。
    fn host_id(&self) -> &HostId {
        &self.host_id
    }
    /// 真实容器工厂必须先通过 SSH 终端能力门禁。
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities::for_protocol(RemoteProtocol::Ssh)
    }
    /// 容器命令使用明确的 POSIX 方言。
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Posix
    }
    /// 返回有独立关闭回执的 PTY，用于检验连接租约是否被保存。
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
    /// 测试不会使用独立命令流。
    async fn exec_stream(
        &self,
        _: ExecRequest,
        _: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("fixture exec"))
    }
    /// 测试不会使用原始脚本。
    async fn exec_shell(
        &self,
        _: ShellScriptRequest,
        _: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("fixture shell"))
    }
    /// 测试不会使用 SFTP。
    async fn open_sftp(
        &self,
        _: OpenSftpRequest,
        _: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        Err(AppError::unsupported("fixture sftp"))
    }
    /// 测试不会使用 tunnel。
    async fn open_tunnel(
        &self,
        _: TunnelRequest,
        _: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("fixture tunnel"))
    }
    /// 测试不会使用远端监听器。
    async fn request_remote_forward(
        &self,
        _: RemoteForwardRequest,
        _: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("fixture forward"))
    }
    /// 独占 lease 在收到自己的真实关闭回执前保持未完成。
    async fn close_until(&self, deadline: Instant, _: &str) -> AppResult<()> {
        self.lease.close(deadline).await
    }
}

struct FakeConnections(Arc<FakeHandle>);
#[async_trait]
impl RemoteConnectionService for FakeConnections {
    /// 每次测试只允许显式目标，并返回被测试工厂拥有的 lease。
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

/// PTY 和 lease 必须并行接到同一 deadline，超时后原控制器可再次等待。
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

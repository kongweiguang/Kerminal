// @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, ExecRequest, OpenSftpRequest, RemoteConnectionHandle,
        RemoteConnectionLease, RemoteConnectionService, RemoteForwardHandle, RemoteForwardListener,
        RemoteForwardRequest, RemoteShellDialect, SftpChannelHandle, ShellScriptRequest,
        TerminalOpenRequest, TunnelChannelHandle, TunnelRequest,
    },
    operations::PortForwardRuntime,
    sessions::SessionTransport,
};
use kerminal_domain::{
    connections::{ConnectionCapabilities, RemoteProtocol},
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, PortForwardConfig, ProxyApplyScope, ProxyProtocol,
        RemoteAccessScope,
    },
};
use kerminal_infrastructure::operations::SshPortForwardRuntime;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::{Duration, Instant, timeout},
};
use tokio_socks::tcp::socks5::Socks5Stream;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum AcceptBehavior {
    CancelledEnd,
    UnexpectedEnd,
    Injected,
}

#[derive(Default)]
struct ListenerReceipts {
    accepted: AtomicUsize,
    closed: AtomicUsize,
    lease_closed: AtomicUsize,
    accept_started: Notify,
    incoming: Mutex<VecDeque<TunnelChannelHandle>>,
    incoming_ready: Notify,
    opened_tunnels: AtomicUsize,
    tunnel_targets: Mutex<Vec<(String, u16)>>,
}

struct FakeRemoteConnections {
    host_id: HostId,
    behavior: AcceptBehavior,
    receipts: Arc<ListenerReceipts>,
}

#[async_trait]
impl RemoteConnectionService for FakeRemoteConnections {
    /// The test only verifies the lifecycle of data forwarding operations. The connection to the fake environment does not involve any access to configurations, credentials, or networks.
    async fn connect(
        &self,
        host_id: HostId,
        intent: ConnectionIntent,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        if host_id != self.host_id || intent != ConnectionIntent::Tunnel {
            return Err(AppError::invalid("测试转发目标不匹配"));
        }
        Ok(RemoteConnectionLease::new(Arc::new(FakeRemoteHandle {
            host_id: self.host_id.clone(),
            behavior: self.behavior,
            receipts: self.receipts.clone(),
        })))
    }
}

struct FakeRemoteHandle {
    host_id: HostId,
    behavior: AcceptBehavior,
    receipts: Arc<ListenerReceipts>,
}

#[async_trait]
impl RemoteConnectionHandle for FakeRemoteHandle {
    /// Return to the stable target within the test environment, to prevent any fake leases from being assigned to other hosts.
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// Fake refers to simulating an SSH tunnel connection that has already passed the authentication process of the gate.
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities::for_protocol(RemoteProtocol::Ssh)
    }

    /// The transition of the lifecycle does not require any special handling related to shells. However, the `lease` API still requires a definite value to be returned.
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Posix
    }

    /// The forwarding test does not involve the creation of any interactive terminals.
    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported("测试不提供终端"))
    }

    /// The forwarding test does not execute any remote commands.
    async fn exec_stream(
        &self,
        _request: ExecRequest,
        _cancel: CancellationToken,
    ) -> AppResult<kerminal_application::connections::CommandStreamHandle> {
        Err(AppError::unsupported("测试不提供命令流"))
    }

    /// The forwarding test does not execute the original remote script.
    async fn exec_shell(
        &self,
        _request: ShellScriptRequest,
        _cancel: CancellationToken,
    ) -> AppResult<kerminal_application::connections::CommandStreamHandle> {
        Err(AppError::unsupported("测试不提供 shell 命令"))
    }

    /// The forwarding test does not involve the use of the SFTP channel.
    async fn open_sftp(
        &self,
        _request: OpenSftpRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        Err(AppError::unsupported("测试不提供 SFTP"))
    }

    /// To return a recognizable remote response for direct-tcpip, so that direction errors cannot be masked by the local network’s accidental connectivity.
    ///
    /// @author kongweiguang
    async fn open_tunnel(
        &self,
        request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        self.receipts.opened_tunnels.fetch_add(1, Ordering::AcqRel);
        self.receipts
            .tunnel_targets
            .lock()
            .expect("target lock")
            .push((request.destination.host, request.destination.port));
        let (channel, mut remote) = duplex(1024);
        tokio::spawn(async move {
            let _ = remote.write_all(b"ssh-egress").await;
            let _ = remote.read(&mut [0]).await;
        });
        Ok(TunnelChannelHandle::new(Box::new(channel)))
    }

    /// Create a listener that can wait for the cancel operation or end immediately based on the use case, covering the race condition between close and EOF operations.
    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Ok(RemoteForwardHandle::new(Box::new(
            FakeRemoteForwardListener {
                behavior: self.behavior,
                receipts: self.receipts.clone(),
            },
        )))
    }

    /// The shutdown of the fake peer is determined synchronously, and a resource release receipt is left for the assertion.
    async fn close_until(&self, _deadline: Instant, _reason: &str) -> AppResult<()> {
        self.receipts.lease_closed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

struct FakeRemoteForwardListener {
    behavior: AcceptBehavior,
    receipts: Arc<ListenerReceipts>,
}

#[async_trait]
impl RemoteForwardListener for FakeRemoteForwardListener {
    /// It is necessary to distinguish between normal cases triggered by `stop`, unexpected EOF situations, and SSH channels injected during testing.
    ///
    /// @author kongweiguang
    async fn accept(
        &mut self,
        cancel: CancellationToken,
    ) -> AppResult<Option<TunnelChannelHandle>> {
        self.receipts.accepted.fetch_add(1, Ordering::AcqRel);
        self.receipts.accept_started.notify_one();
        match self.behavior {
            AcceptBehavior::CancelledEnd => {
                cancel.cancelled().await;
                Ok(None)
            }
            AcceptBehavior::UnexpectedEnd => Ok(None),
            AcceptBehavior::Injected => loop {
                let notified = self.receipts.incoming_ready.notified();
                let channel = self
                    .receipts
                    .incoming
                    .lock()
                    .expect("incoming lock")
                    .pop_front();
                if let Some(channel) = channel {
                    break Ok(Some(channel));
                }
                tokio::select! {
                    _ = cancel.cancelled() => break Ok(None),
                    _ = notified => {},
                }
            },
        }
    }

    /// The listener disables the receipt mechanism, thereby ensuring that both stop and EOF failures result in the actual release of remote resources.
    async fn close(&mut self) -> AppResult<()> {
        self.receipts.closed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Returns a non-zero loopback endpoint, ensuring that the application layer’s verification of the server’s response is successful.
    fn bind_endpoint(&self) -> (&str, u16) {
        ("127.0.0.1", 39_921)
    }
}

/// Construct the RemoteDynamic configuration to enable the accept/close tasks in the actual runtime to simulate race conditions during testing.
fn remote_dynamic_config(host_id: HostId) -> PortForwardConfig {
    PortForwardConfig {
        host_id,
        name: "listener-lifecycle-test".to_owned(),
        kind: ForwardKind::RemoteDynamic,
        bind: ForwardEndpoint::new("127.0.0.1", 39_921).expect("valid bind endpoint"),
        destination: None,
        proxy_protocol: Some(ProxyProtocol::Socks5),
        remote_access_scope: Some(RemoteAccessScope::Loopback),
        proxy_apply_scope: ProxyApplyScope::None,
    }
}

/// When stop and accept cancel occur simultaneously, None is considered a normal cleanup, and the listener and lease are released.
#[tokio::test]
async fn cancelled_remote_listener_end_is_a_clean_stop() {
    let host_id = HostId::new();
    let receipts = Arc::new(ListenerReceipts::default());
    let connections: Arc<dyn RemoteConnectionService> = Arc::new(FakeRemoteConnections {
        host_id: host_id.clone(),
        behavior: AcceptBehavior::CancelledEnd,
        receipts: receipts.clone(),
    });
    let runtime = SshPortForwardRuntime::new(connections);
    let handle = runtime
        .start(
            "cancelled-listener".to_owned(),
            remote_dynamic_config(host_id),
            CancellationToken::new(),
        )
        .await
        .expect("remote listener starts");

    timeout(Duration::from_secs(3), receipts.accept_started.notified())
        .await
        .expect("accept loop entered before stop");

    handle
        .close_until(Instant::now() + Duration::from_secs(3))
        .await
        .expect("cancellation-driven None is a clean stop");

    assert_eq!(receipts.accepted.load(Ordering::Acquire), 1);
    assert_eq!(receipts.closed.load(Ordering::Acquire), 1);
    assert_eq!(receipts.lease_closed.load(Ordering::Acquire), 1);
    assert!(handle.subscribe_failure().borrow().is_none());
}

/// The None state when not canceled must maintain the fault semantics, and the listener and lease cleanup operations must still be executed.
#[tokio::test]
async fn unexpected_remote_listener_end_remains_failure() {
    let host_id = HostId::new();
    let receipts = Arc::new(ListenerReceipts::default());
    let connections: Arc<dyn RemoteConnectionService> = Arc::new(FakeRemoteConnections {
        host_id: host_id.clone(),
        behavior: AcceptBehavior::UnexpectedEnd,
        receipts: receipts.clone(),
    });
    let runtime = SshPortForwardRuntime::new(connections);
    let handle = runtime
        .start(
            "unexpected-listener".to_owned(),
            remote_dynamic_config(host_id),
            CancellationToken::new(),
        )
        .await
        .expect("remote listener starts");
    let mut failure = handle.subscribe_failure();
    timeout(Duration::from_secs(3), failure.changed())
        .await
        .expect("unexpected EOF is published")
        .expect("failure watcher remains open");

    assert_eq!(
        *failure.borrow_and_update(),
        Some(kerminal_application::PublicErrorCode::Infrastructure)
    );
    assert!(
        handle
            .close_until(Instant::now() + Duration::from_secs(3))
            .await
            .is_err(),
        "closing an already-failed listener must retain its failure result"
    );
    assert_eq!(receipts.accepted.load(Ordering::Acquire), 1);
    assert_eq!(receipts.closed.load(Ordering::Acquire), 1);
    assert_eq!(receipts.lease_closed.load(Ordering::Acquire), 1);
}

/// The domain name associated with this machine’s SOCKS proxy must be passed directly to the SSH server, and cannot be resolved locally on the client side.
///
/// @author kongweiguang
#[tokio::test]
async fn local_socks_uses_ssh_egress_and_releases_listener() {
    let host_id = HostId::new();
    let receipts = Arc::new(ListenerReceipts::default());
    let connections: Arc<dyn RemoteConnectionService> = Arc::new(FakeRemoteConnections {
        host_id: host_id.clone(),
        behavior: AcceptBehavior::Injected,
        receipts: receipts.clone(),
    });
    let reservation = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("reserve port");
    let port = reservation.local_addr().expect("reserved address").port();
    drop(reservation);
    let mut config = remote_dynamic_config(host_id);
    config.kind = ForwardKind::Dynamic;
    config.bind = ForwardEndpoint::new("127.0.0.1", port).expect("local bind");
    config.remote_access_scope = None;
    let handle = SshPortForwardRuntime::new(connections)
        .start(
            "local-socks-egress".to_owned(),
            config,
            CancellationToken::new(),
        )
        .await
        .expect("local SOCKS starts");

    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("local listener");
    let mut socks = timeout(
        Duration::from_secs(3),
        Socks5Stream::connect_with_socket(stream, ("ssh-only.invalid", 32123)),
    )
    .await
    .expect("SOCKS handshake completed")
    .expect("SSH target accepted");
    let mut response = [0; 10];
    timeout(Duration::from_secs(3), socks.read_exact(&mut response))
        .await
        .expect("SSH response completed")
        .expect("SSH response received");
    assert_eq!(&response, b"ssh-egress");
    assert_eq!(receipts.opened_tunnels.load(Ordering::Acquire), 1);
    assert_eq!(
        receipts
            .tunnel_targets
            .lock()
            .expect("target lock")
            .as_slice(),
        &[("ssh-only.invalid".to_owned(), 32123)]
    );

    handle
        .close_until(Instant::now() + Duration::from_secs(3))
        .await
        .expect("local SOCKS closes");
    let mut trailing = [0];
    assert_eq!(
        timeout(Duration::from_secs(3), socks.read(&mut trailing))
            .await
            .expect("stream closed")
            .expect("stream read"),
        0
    );
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    assert_eq!(receipts.lease_closed.load(Ordering::Acquire), 1);
}

/// Insert a forwarded-tcpip channel to ensure that the actual reception process processes protocols and cancels them in order.
///
/// @author kongweiguang
fn inject_remote_client(receipts: &ListenerReceipts) -> DuplexStream {
    let (client, server) = duplex(4096);
    receipts
        .incoming
        .lock()
        .expect("incoming lock")
        .push_back(TunnelChannelHandle::new(Box::new(server)));
    receipts.incoming_ready.notify_one();
    client
}

/// The remote SOCKS proxy must be able to access the client’s loopback address and resolve domain names on the client side. It cannot bypass the SSH exit point.
///
/// @author kongweiguang
#[tokio::test]
async fn remote_socks_uses_client_egress_and_releases_channels() {
    let host_id = HostId::new();
    let receipts = Arc::new(ListenerReceipts::default());
    let connections: Arc<dyn RemoteConnectionService> = Arc::new(FakeRemoteConnections {
        host_id: host_id.clone(),
        behavior: AcceptBehavior::Injected,
        receipts: receipts.clone(),
    });
    let local_listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("client fixture");
    let local_port = local_listener.local_addr().expect("fixture address").port();
    let local_server = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let (mut socket, _) = local_listener.accept().await.expect("accept client target");
            clients.spawn(async move {
                socket
                    .write_all(b"local-egress")
                    .await
                    .expect("write client marker");
                assert_eq!(socket.read(&mut [0]).await.expect("observe close"), 0);
            });
        }
        while let Some(result) = clients.join_next().await {
            result.expect("client target closed cleanly");
        }
    });
    let handle = SshPortForwardRuntime::new(connections)
        .start(
            "remote-socks-egress".to_owned(),
            remote_dynamic_config(host_id),
            CancellationToken::new(),
        )
        .await
        .expect("remote SOCKS starts");

    let closed_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("reserve closed target");
    let closed_port_number = closed_port.local_addr().expect("closed target").port();
    drop(closed_port);
    assert!(
        timeout(
            Duration::from_secs(3),
            Socks5Stream::connect_with_socket(
                inject_remote_client(&receipts),
                ("127.0.0.1", closed_port_number),
            ),
        )
        .await
        .expect("SOCKS failure is returned")
        .is_err()
    );

    for command in [2_u8, 3_u8] {
        let mut client = inject_remote_client(&receipts);
        client.write_all(&[5, 1, 0]).await.expect("SOCKS greeting");
        let mut greeting = [0; 2];
        client
            .read_exact(&mut greeting)
            .await
            .expect("greeting reply");
        assert_eq!(greeting, [5, 0]);
        client
            .write_all(&[5, command, 0, 1, 127, 0, 0, 1, 0, 80])
            .await
            .expect("unsupported request");
        let mut reply = [0; 10];
        timeout(Duration::from_secs(3), client.read_exact(&mut reply))
            .await
            .expect("unsupported reply completed")
            .expect("unsupported reply received");
        assert_eq!(reply[1], 7, "BIND and UDP must remain unsupported");
    }

    let mut streams = Vec::new();
    for target in ["127.0.0.1", "localhost"] {
        let client = inject_remote_client(&receipts);
        let mut socks = timeout(
            Duration::from_secs(3),
            Socks5Stream::connect_with_socket(client, (target, local_port)),
        )
        .await
        .expect("SOCKS handshake completed")
        .expect("client target accepted");
        let mut response = [0; 12];
        timeout(Duration::from_secs(3), socks.read_exact(&mut response))
            .await
            .expect("client response completed")
            .expect("client response received");
        assert_eq!(&response, b"local-egress");
        streams.push(socks);
    }
    assert_eq!(receipts.opened_tunnels.load(Ordering::Acquire), 0);

    handle
        .close_until(Instant::now() + Duration::from_secs(3))
        .await
        .expect("remote SOCKS closes");
    for mut socks in streams {
        let mut trailing = [0];
        assert_eq!(
            timeout(Duration::from_secs(3), socks.read(&mut trailing))
                .await
                .expect("stream closed")
                .expect("stream read"),
            0
        );
    }
    timeout(Duration::from_secs(3), local_server)
        .await
        .expect("client target tasks complete")
        .expect("client fixture task");
    assert_eq!(receipts.closed.load(Ordering::Acquire), 1);
    assert_eq!(receipts.lease_closed.load(Ordering::Acquire), 1);
}

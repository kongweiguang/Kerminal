//! The SSH Agent forwarding protocol tests the isolation of the gate and the PTY acknowledgment.
//! @author kongweiguang

mod support;

use kerminal_application::connections::{
    ConnectionIntent, RemoteConnectionService, TerminalOpenRequest,
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshRoute,
    },
    identity::HostId,
    sessions::TerminalSize,
};
use russh::server::{self, Auth};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::ssh_harness::{
    TestCredentialResolver, TestKnownHostsRepository, connection_service, test_client_private_key,
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum PtyReply {
    Accept,
    #[cfg(unix)]
    Reject,
    #[cfg(unix)]
    Pending,
}

struct TestHandler {
    handles: mpsc::Sender<(server::Handle, russh::ChannelId)>,
    requests: Arc<AtomicUsize>,
    pty_requests: Arc<AtomicUsize>,
    allow_agent: bool,
    pty_reply: PtyReply,
}

impl server::Handler for TestHandler {
    type Error = russh::Error;

    /// Fix the test credentials to avoid accessing the system’s credential database during testing.
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if user == "test" && password == "test" {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    /// Expose the server handle of this SSH session, in order to simulate unrequested malicious inbound channels.
    async fn channel_open_session(
        &mut self,
        channel: russh::Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.handles.try_send((session.handle(), channel.id()));
        reply.accept().await;
        Ok(())
    }

    /// If the real channel is exposed and closed, the failure to verify the parameters will not result in discarding only the local handle.
    async fn channel_close(
        &mut self,
        channel: russh::ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.handles.try_send((session.handle(), channel));
        Ok(())
    }

    /// Explicitly rewriting the channel receipt ensures that forwarded requests cannot accidentally consume the success messages from subsequent PTYs.
    async fn agent_request(
        &mut self,
        channel: russh::ChannelId,
        session: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.allow_agent {
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(true)
    }

    /// Allow confirmation, rejection, or temporary non-response to verify the cleanup of forwarding authorization at different stages of PTY.
    async fn pty_request(
        &mut self,
        channel: russh::ChannelId,
        _term: &str,
        _cols: u32,
        _rows: u32,
        _width: u32,
        _height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.pty_requests.fetch_add(1, Ordering::SeqCst);
        match self.pty_reply {
            PtyReply::Accept => session.channel_success(channel)?,
            #[cfg(unix)]
            PtyReply::Reject => session.channel_failure(channel)?,
            #[cfg(unix)]
            PtyReply::Pending => {}
        }
        Ok(())
    }

    /// After the detection command is confirmed, the process ends. The container exec remains in a PTY state, allowing for testing of shutdown operations involving both the lease mechanism and the Agent.
    async fn exec_request(
        &mut self,
        channel: russh::ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        if !command
            .windows(b"docker".len())
            .any(|window| window == b"docker")
        {
            session.exit_status_request(channel, 0)?;
            session.close(channel)?;
        }
        Ok(())
    }

    /// Keep the shell channel active, so that we can test the incoming agent requests sent by the server.
    async fn shell_request(
        &mut self,
        channel: russh::ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }
}

/// Individual real-russh server instances only listen on the loopback interface. They will join the network after the lease expires.
async fn server(
    allow_agent: bool,
) -> (
    std::net::SocketAddr,
    mpsc::Receiver<(server::Handle, russh::ChannelId)>,
    Arc<AtomicUsize>,
    JoinHandle<Result<(), russh::Error>>,
) {
    let (address, handles, requests, _, task) =
        server_with_pty(allow_agent, PtyReply::Accept).await;
    (address, handles, requests, task)
}

/// The controllable PTY receipt is used to cover failures and cancellations after authorization confirmation, without blocking the SSH server’s message loop.
async fn server_with_pty(
    allow_agent: bool,
    pty_reply: PtyReply,
) -> (
    std::net::SocketAddr,
    mpsc::Receiver<(server::Handle, russh::ChannelId)>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    JoinHandle<Result<(), russh::Error>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let private_key = test_client_private_key();
    let key = russh::keys::decode_secret_key(
        std::str::from_utf8(&private_key).expect("fixture UTF-8"),
        None,
    )
    .expect("fixture key");
    let mut config = server::Config::default();
    config.keys.push(key);
    let (tx, rx) = mpsc::channel(4);
    let requests = Arc::new(AtomicUsize::new(0));
    let pty_requests = Arc::new(AtomicUsize::new(0));
    let handler = TestHandler {
        handles: tx,
        requests: requests.clone(),
        pty_requests: pty_requests.clone(),
        allow_agent,
        pty_reply,
    };
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let running = server::run_stream(Arc::new(config), stream, handler).await?;
        // When Windows actively closes the underlying socket, the server can return the status “ConnectionAborted”. This applies only to those cases where the connection has been officially terminated.
        match running.await {
            Ok(()) | Err(russh::Error::Disconnect) => Ok(()),
            Err(russh::Error::IO(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    });
    (address, rx, requests, pty_requests, task)
}

/// The test involves explicitly checking the switches, without reading any real-user configurations or keys.
fn client(
    address: std::net::SocketAddr,
    forward_agent: bool,
) -> (HostConnectionProfile, Arc<TestCredentialResolver>) {
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password("agent:test", "test");
    (
        HostConnectionProfile {
            host_id: HostId::new(),
            protocol: RemoteProtocol::Ssh,
            endpoint: HostEndpoint {
                host: address.ip().to_string(),
                port: address.port(),
                username: "test".into(),
            },
            authentication: Some(SshAuthentication::Password {
                secret: CredentialRef::new("agent:test").expect("reference"),
            }),
            rdp_password: None,
            route: SshRoute::default(),
            shell_dialect: RemoteShellDialect::Posix,
            connect_timeout_ms: 3_000,
            keepalive_interval_ms: None,
            forward_agent,
            host_key_policy: Default::default(),
        },
        credentials,
    )
}

/// Using conventional shell paths to trigger PTY, without launching any external processes.
fn terminal_request() -> TerminalOpenRequest {
    TerminalOpenRequest {
        term: "xterm".into(),
        size: TerminalSize::default(),
        environment: BTreeMap::new(),
        command: None,
        program: None,
        args: Vec::new(),
        working_directory: None,
    }
}

/// When it is not enabled, there should be no forwarding of requests. Even if the agent channel is forced to open by the server, it must still be rejected.
#[tokio::test]
async fn disabled_forwarding_refuses_unsolicited_agent_channel() {
    let (address, mut handles, requests, server_task) = server(true).await;
    let (profile, credentials) = client(address, false);
    let service = connection_service(
        profile.clone(),
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let lease = service
        .connect(
            profile.host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    let terminal = lease
        .open_terminal(terminal_request(), CancellationToken::new())
        .await
        .expect("terminal");
    let (server_handle, _) = handles.recv().await.expect("server session");
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let result = tokio::time::timeout(Duration::from_secs(3), server_handle.channel_open_agent())
        .await
        .expect("agent reply");
    assert!(
        result.is_err(),
        "unsolicited agent channel must be rejected"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let (channel, connection) = tokio::join!(
        terminal.control.close_until(deadline),
        lease.close_until(deadline, "test complete")
    );
    channel.expect("channel closes");
    connection.expect("lease closes");
    service
        .shutdown_until(deadline)
        .await
        .expect("service drains");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

/// When enabled explicitly, only one forwarding request will be sent. Wait for the response from the recipient before proceeding with PTY.
#[tokio::test]
async fn enabled_forwarding_is_requested_and_confirmed_for_pty() {
    let (address, _handles, requests, server_task) = server(true).await;
    let (profile, credentials) = client(address, true);
    let service = connection_service(
        profile.clone(),
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let lease = service
        .connect(
            profile.host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    let terminal = lease
        .open_terminal(terminal_request(), CancellationToken::new())
        .await
        .expect("terminal");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let (channel, connection) = tokio::join!(
        terminal.control.close_until(deadline),
        lease.close_until(deadline, "test complete")
    );
    channel.expect("channel closes");
    connection.expect("lease closes");
    service
        .shutdown_until(deadline)
        .await
        .expect("service drains");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

/// Set SSH_AUTH_SOCK in the independent test sub-process to avoid modifying the host process or reading the real Agent.
#[cfg(unix)]
#[tokio::test]
async fn unix_agent_forwarding_socket_roundtrip() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    if std::env::var_os("KERMINAL_TEST_FAKE_AGENT").is_none() {
        let root = tempfile::tempdir().expect("isolated agent directory");
        let socket = root.path().join("agent.sock");
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"));
        child
            .kill_on_drop(true)
            .arg("--exact")
            .arg("unix_agent_forwarding_socket_roundtrip")
            .arg("--nocapture")
            .env("SSH_AUTH_SOCK", &socket)
            .env("KERMINAL_TEST_FAKE_AGENT", "1");
        let output = tokio::time::timeout(Duration::from_secs(20), child.output())
            .await
            .expect("child timeout")
            .expect("child process");
        assert!(
            output.status.success(),
            "fake agent child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let path = std::env::var_os("SSH_AUTH_SOCK").expect("isolated socket path");
    let listener = UnixListener::bind(path).expect("fake agent listener");
    let (address, mut handles, _, server_task) = server(true).await;
    let (profile, credentials) = client(address, true);
    let service = connection_service(
        profile.clone(),
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let lease = service
        .connect(
            profile.host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    let terminal = lease
        .open_terminal(terminal_request(), CancellationToken::new())
        .await
        .expect("terminal");
    let (server_handle, _) = handles.recv().await.expect("first PTY");
    let second = lease
        .open_terminal(terminal_request(), CancellationToken::new())
        .await
        .expect("second terminal");
    let (_, second_channel) = handles.recv().await.expect("second PTY");
    let channel = tokio::time::timeout(Duration::from_secs(3), server_handle.channel_open_agent())
        .await
        .expect("channel timeout")
        .expect("agent channel");
    let (mut fake_agent, _) = listener.accept().await.expect("fake agent connection");
    let mut remote = channel.into_stream();
    remote.write_all(b"request").await.expect("remote write");
    let mut request = [0; 7];
    fake_agent
        .read_exact(&mut request)
        .await
        .expect("agent read");
    assert_eq!(&request, b"request");
    fake_agent
        .write_all(b"response")
        .await
        .expect("agent write");
    let mut response = [0; 8];
    remote.read_exact(&mut response).await.expect("remote read");
    assert_eq!(&response, b"response");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    terminal
        .control
        .close_until(deadline)
        .await
        .expect("first PTY closes");
    let mut byte = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), fake_agent.read(&mut byte))
            .await
            .expect("fake agent close timeout")
            .expect("fake agent closes"),
        0
    );
    // The agent channel does not have a PTY identity. After the first terminal is closed, the original bridge connection is reclaimed. However, the second terminal can still request a new batch of connections.
    let next = tokio::time::timeout(Duration::from_secs(3), server_handle.channel_open_agent())
        .await
        .expect("new channel timeout")
        .expect("remaining PTY permits channel");
    let (mut next_agent, _) = listener
        .accept()
        .await
        .expect("second fake agent connection");
    server_handle
        .close(second_channel)
        .await
        .expect("server closes second PTY");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), next_agent.read(&mut byte))
            .await
            .expect("natural close timeout")
            .expect("second agent closes"),
        0
    );
    drop(next);
    let denied = tokio::time::timeout(Duration::from_secs(3), server_handle.channel_open_agent())
        .await
        .expect("last PTY refusal timeout");
    assert!(
        denied.is_err(),
        "last PTY closure must deny new agent channels"
    );
    second
        .control
        .close_until(deadline)
        .await
        .expect("second PTY joins");
    lease
        .close_until(deadline, "test complete")
        .await
        .expect("lease closes");
    service
        .shutdown_until(deadline)
        .await
        .expect("service drains");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

/// Isolate the Unix Agent from the actual SSH channel. Verify that the remote container is shut down simultaneously. Do not wait for the transport to drop before reclaiming the lease.
#[cfg(unix)]
#[tokio::test]
async fn remote_container_close_drains_active_agent_and_ssh_lease() {
    use kerminal_application::sessions::SessionTransportFactory;
    use kerminal_domain::{
        files::ContainerRuntime,
        sessions::{ContainerSessionTarget, SessionTarget},
    };
    use kerminal_infrastructure::operations::ContainerSessionTransportFactory;
    use std::ffi::OsString;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };

    if std::env::var_os("KERMINAL_TEST_CONTAINER_AGENT").is_none() {
        let root = tempfile::tempdir().expect("isolated agent directory");
        let socket = root.path().join("agent.sock");
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"));
        child
            .kill_on_drop(true)
            .arg("--exact")
            .arg("remote_container_close_drains_active_agent_and_ssh_lease")
            .arg("--nocapture")
            .env("SSH_AUTH_SOCK", &socket)
            .env("KERMINAL_TEST_CONTAINER_AGENT", "1");
        let output = tokio::time::timeout(Duration::from_secs(25), child.output())
            .await
            .expect("child timeout")
            .expect("child process");
        assert!(
            output.status.success(),
            "isolated child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let path = std::env::var_os("SSH_AUTH_SOCK").expect("isolated socket");
    let listener = UnixListener::bind(path).expect("fake agent listener");
    let (address, mut handles, _, server_task) = server(true).await;
    let (profile, credentials) = client(address, true);
    let host_id = profile.host_id.clone();
    let service = connection_service(
        profile,
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let factory = ContainerSessionTransportFactory::new(service.clone());
    let target = SessionTarget::Container(ContainerSessionTarget {
        host_id: Some(host_id),
        runtime: ContainerRuntime::Docker,
        container_id: "fixture".into(),
        command: vec![OsString::from("sh")],
    });
    let transport = factory
        .open(&target, TerminalSize::default(), CancellationToken::new())
        .await
        .expect("container terminal");
    let (server_handle, _) = handles.recv().await.expect("SSH server handle");
    let channel = tokio::time::timeout(Duration::from_secs(3), server_handle.channel_open_agent())
        .await
        .expect("agent channel timeout")
        .expect("agent channel accepted");
    let (mut fake_agent, _) = listener.accept().await.expect("fake agent connected");
    let mut remote = channel.into_stream();
    remote.write_all(b"request").await.expect("agent request");
    let mut request = [0; 7];
    fake_agent
        .read_exact(&mut request)
        .await
        .expect("agent receives request");
    assert_eq!(&request, b"request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    transport
        .control
        .close_until(deadline)
        .await
        .expect("container close joins channel, agent and lease");
    let mut byte = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), fake_agent.read(&mut byte))
            .await
            .expect("agent close timeout")
            .expect("agent EOF"),
        0
    );
    assert_eq!(
        service.cleanup_status().reserved_route_owners,
        0,
        "lease closed before transport is dropped"
    );
    service
        .shutdown_until(deadline)
        .await
        .expect("service drained");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

/// When the forwarding is confirmed but the PTY request is rejected, the admission cannot continue to remain in the active SSH lease.
#[cfg(unix)]
#[tokio::test]
async fn rejected_pty_revokes_confirmed_agent_grant() {
    check_failed_pty_grant(
        "rejected_pty_revokes_confirmed_agent_grant",
        PtyReply::Reject,
    )
    .await;
}

/// When canceling the PTY that is waiting, the established Agent bridge must be terminated before returning to the open state.
#[cfg(unix)]
#[tokio::test]
async fn cancelled_pty_joins_active_agent_bridge() {
    check_failed_pty_grant("cancelled_pty_joins_active_agent_bridge", PtyReply::Pending).await;
}

/// The child process permanently isolates the Agent socket. Both failed verification and cancel operations will revoke the admission and reclaim the actual bridging resources.
#[cfg(unix)]
async fn check_failed_pty_grant(test_name: &str, pty_reply: PtyReply) {
    use tokio::{io::AsyncReadExt, net::UnixListener};
    if std::env::var_os("KERMINAL_TEST_FAILED_PTY_AGENT").is_none() {
        let root = tempfile::tempdir().expect("isolated agent directory");
        let socket = root.path().join("agent.sock");
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"));
        child
            .kill_on_drop(true)
            .arg("--exact")
            .arg(test_name)
            .arg("--nocapture")
            .env("SSH_AUTH_SOCK", &socket)
            .env("KERMINAL_TEST_FAILED_PTY_AGENT", "1");
        let output = tokio::time::timeout(Duration::from_secs(25), child.output())
            .await
            .expect("child timeout")
            .expect("child process");
        assert!(
            output.status.success(),
            "isolated child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let listener = UnixListener::bind(std::env::var_os("SSH_AUTH_SOCK").expect("socket"))
        .expect("agent listener");
    let (address, mut handles, requests, pty_requests, server_task) =
        server_with_pty(true, pty_reply).await;
    let (profile, credentials) = client(address, true);
    let service = connection_service(
        profile.clone(),
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let lease = service
        .connect(
            profile.host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    let cancel = CancellationToken::new();
    let open_lease = lease.clone();
    let open_cancel = cancel.clone();
    let open = tokio::spawn(async move {
        open_lease
            .open_terminal(terminal_request(), open_cancel)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while pty_requests.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("PTY request received");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "agent forwarding was confirmed first"
    );
    let (server_handle, _) = handles.recv().await.expect("server session");
    let (mut active_agent, _remote) = if matches!(pty_reply, PtyReply::Pending) {
        let channel = server_handle
            .channel_open_agent()
            .await
            .expect("agent accepted during PTY setup");
        let (agent, _) = listener.accept().await.expect("isolated agent connected");
        cancel.cancel();
        (Some(agent), Some(channel.into_stream()))
    } else {
        (None, None)
    };
    assert!(
        tokio::time::timeout(Duration::from_secs(4), open)
            .await
            .expect("PTY setup timeout")
            .expect("task")
            .is_err()
    );
    if let Some(agent) = &mut active_agent {
        let mut byte = [0; 1];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), agent.read(&mut byte))
                .await
                .expect("bridge cleanup timeout")
                .expect("agent EOF"),
            0
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(3), server_handle.channel_open_agent())
            .await
            .expect("new agent open timeout")
            .is_err(),
        "failed PTY must revoke forwarding authorization"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    lease
        .close_until(deadline, "failed PTY test cleanup")
        .await
        .expect("lease closed");
    service
        .shutdown_until(deadline)
        .await
        .expect("service drained");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

/// When parameter validation fails, it is necessary to send a message to close the channel. This process does not depend on the lease being dropped.
#[tokio::test]
async fn invalid_pty_request_closes_its_channel() {
    let (address, mut handles, requests, server_task) = server(true).await;
    let (profile, credentials) = client(address, true);
    let service = connection_service(
        profile.clone(),
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let lease = service
        .connect(
            profile.host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    let mut request = terminal_request();
    request.command = Some("echo invalid".into());
    request.program = Some("sh".into());
    assert!(
        lease
            .open_terminal(request, CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "forwarding confirmed before invalid request"
    );
    let (_, opened) = handles.recv().await.expect("opened channel");
    let (_, closed) = tokio::time::timeout(Duration::from_secs(3), handles.recv())
        .await
        .expect("channel close timeout")
        .expect("channel close event");
    assert_eq!(
        closed, opened,
        "the same invalid PTY channel must be closed"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    lease
        .close_until(deadline, "invalid PTY test cleanup")
        .await
        .expect("lease closed");
    service
        .shutdown_until(deadline)
        .await
        .expect("service drained");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

/// When the server refuses to forward the request, it cannot be considered a successful connection. The connection can still be reclaimed according to the original deadline.
#[tokio::test]
async fn rejected_agent_request_does_not_start_terminal() {
    let (address, _handles, requests, server_task) = server(false).await;
    let (profile, credentials) = client(address, true);
    let service = connection_service(
        profile.clone(),
        credentials,
        Arc::new(TestKnownHostsRepository::default()),
    );
    let lease = service
        .connect(
            profile.host_id,
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    assert!(
        lease
            .open_terminal(terminal_request(), CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    lease
        .close_until(deadline, "test complete")
        .await
        .expect("lease closes");
    service
        .shutdown_until(deadline)
        .await
        .expect("service drains");
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("task")
        .expect("session");
}

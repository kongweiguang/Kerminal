//! Tests for bidirectional backpressure of forwarded bytes and connection-level cancellation recycling.
//! @author kongweiguang

use super::super::ssh_test_keys;
use super::{AgentConnectFuture, AgentForward, bridge};
use russh::{client, server};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

/// The test client only hands authorized Agent channels to production admission and tracking logic.
struct ForwardClient(Arc<AgentForward>);

impl client::Handler for ForwardClient {
    type Error = russh::Error;

    /// Accepts the throwaway server key only inside the isolated loopback test.
    async fn check_server_key(
        &mut self,
        _: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    /// The real russh callback reuses production Agent channel acceptance and task registration.
    async fn server_channel_open_agent_forward(
        &mut self,
        channel: russh::Channel<client::Msg>,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.0.accept(channel, reply);
        Ok(())
    }
}

/// Server authentication and messages stay confined to the current test process.
struct ForwardServer;

impl server::Handler for ForwardServer {
    type Error = russh::Error;

    /// Fixed credentials only complete the isolated connection and never rely on user credentials.
    async fn auth_password(&mut self, _: &str, _: &str) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }
}

/// Verifies bidirectional transfer and close recycling over a real SSH inbound channel with an injected isolated Agent.
#[tokio::test]
async fn real_agent_channel_forwards_both_directions_and_closes() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let address = listener.local_addr().expect("address");
    let key_bytes = ssh_test_keys::test_ed25519_private_key();
    let key = russh::keys::decode_secret_key(
        std::str::from_utf8(&key_bytes).expect("test key UTF-8"),
        None,
    )
    .expect("test server key");
    let mut config = server::Config::default();
    config.keys.push(key);
    let (server_sender, server_receiver) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let running = server::run_stream(Arc::new(config), socket, ForwardServer)
            .await
            .expect("server start");
        let _ = server_sender.send(running.handle());
        let _ = running.await;
    });
    let (agent, mut fake_agent) = tokio::io::duplex(64);
    let isolated = Arc::new(Mutex::new(Some(agent)));
    let connector = Arc::new(move || -> AgentConnectFuture {
        let stream = isolated
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        Box::pin(async move {
            stream
                .map(|stream| {
                    Box::new(stream) as Box<dyn kerminal_application::connections::AsyncDuplex>
                })
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "isolated agent consumed")
                })
        })
    });
    let owner = AgentForward::with_connector(true, connector);
    let socket = TcpStream::connect(address).await.expect("connect");
    let mut client = client::connect_stream(
        Arc::new(client::Config::default()),
        socket,
        ForwardClient(owner.clone()),
    )
    .await
    .expect("handshake");
    let result = client
        .authenticate_password("test", "test")
        .await
        .expect("authenticate");
    assert!(result.success());
    let server = server_receiver.await.expect("server handle");
    let abandoned = owner.arm().expect("pending grant");
    drop(abandoned);
    let refused = tokio::time::timeout(Duration::from_secs(3), server.channel_open_agent())
        .await
        .expect("refusal reply");
    assert!(
        refused.is_err(),
        "abandoned PTY setup must revoke forwarding"
    );
    let cancelled_parallel = owner.arm().expect("parallel pending grant");
    let grant = owner.arm().expect("confirmed grant");
    drop(cancelled_parallel);
    let channel = tokio::time::timeout(Duration::from_secs(3), server.channel_open_agent())
        .await
        .expect("channel reply")
        .expect("channel accepted");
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
    grant
        .close_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("PTY forwarding task drained");
    let denied = tokio::time::timeout(Duration::from_secs(3), server.channel_open_agent())
        .await
        .expect("post-close refusal reply");
    assert!(denied.is_err(), "last PTY closure must deny new channels");
    assert!(owner.tasks.is_empty());
    let mut byte = [0; 1];
    assert_eq!(fake_agent.read(&mut byte).await.expect("agent closed"), 0);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), remote.read(&mut byte))
            .await
            .expect("remote close timeout")
            .expect("remote closed"),
        0
    );
    let _ = client
        .disconnect(russh::Disconnect::ByApplication, "test complete", "")
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(3), client).await;
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server joins")
        .expect("server task");
}

/// Closing one PTY must cancel its batch and wait; timeout keeps the same batch while other PTYs enter a new batch.
#[tokio::test]
async fn pty_grant_close_cancels_batch_and_retries_same_owner() {
    let owner = AgentForward::new(true);
    let first = owner.arm().expect("first PTY");
    let second = owner.arm().expect("second PTY");
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let old_epoch = {
        let state = owner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let epoch = state.current.as_ref().expect("current batch").clone();
        owner.tasks.spawn(epoch.tasks.track_future(async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
        }));
        epoch
    };
    started_rx.await.expect("task started");
    assert!(
        first
            .close_until(tokio::time::Instant::now() + Duration::from_millis(30))
            .await
            .is_err()
    );
    assert!(old_epoch.cancel.is_cancelled());
    {
        let state = owner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert_eq!(state.grants, 1);
        assert!(!Arc::ptr_eq(
            state.current.as_ref().expect("remaining PTY batch"),
            &old_epoch
        ));
    }
    release_tx.send(()).expect("release old task");
    first
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("retry joins old batch");
    second
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("last PTY closes");
    assert!(
        owner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .current
            .is_none()
    );
    owner
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("connection drains");
}

/// Windows verifies the system connection adapter with an independent temporary named pipe, never squatting on the real OpenSSH Agent name.
#[cfg(windows)]
#[tokio::test]
async fn windows_agent_named_pipe_is_duplex() {
    use super::connect_named_agent;
    use tokio::net::windows::named_pipe::ServerOptions;

    let path = format!(r"\\.\pipe\kerminal-test-agent-{}", uuid::Uuid::new_v4());
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&path)
        .expect("isolated pipe");
    let mut client = connect_named_agent(&path).await.expect("pipe client");
    server.connect().await.expect("pipe server connection");
    client.write_all(b"request").await.expect("client write");
    let mut request = [0; 7];
    server.read_exact(&mut request).await.expect("server read");
    assert_eq!(&request, b"request");
    server.write_all(b"response").await.expect("server write");
    let mut response = [0; 8];
    client.read_exact(&mut response).await.expect("client read");
    assert_eq!(&response, b"response");
}

/// Verifies both directions and closing with isolated in-memory duplex streams; never connects to the machine's real SSH Agent.
#[tokio::test]
async fn agent_bridge_is_bidirectional_and_drained_on_close() {
    let owner = AgentForward::new(true);
    let _grant = owner.arm().expect("confirmed grant");
    let (mut remote, mut remote_peer) = tokio::io::duplex(64);
    let (mut agent, mut agent_peer) = tokio::io::duplex(64);
    let cancel = owner.cancel.clone();
    owner
        .tasks
        .spawn(async move { bridge(&mut remote, &mut agent, &cancel).await });
    remote_peer
        .write_all(b"request")
        .await
        .expect("remote write");
    let mut request = [0; 7];
    agent_peer
        .read_exact(&mut request)
        .await
        .expect("agent read");
    assert_eq!(&request, b"request");
    agent_peer
        .write_all(b"response")
        .await
        .expect("agent write");
    let mut response = [0; 8];
    remote_peer
        .read_exact(&mut response)
        .await
        .expect("remote read");
    assert_eq!(&response, b"response");
    owner
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("tracked task drained");
    assert!(owner.tasks.is_empty());
    let mut byte = [0; 1];
    assert_eq!(remote_peer.read(&mut byte).await.expect("remote closed"), 0);
    assert_eq!(agent_peer.read(&mut byte).await.expect("agent closed"), 0);
}

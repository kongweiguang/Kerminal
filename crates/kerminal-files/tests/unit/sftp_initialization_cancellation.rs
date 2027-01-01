//! SFTP INIT cancellation must release the locked client's background reader and accurately report lease cleanup.
//!
//! @author kongweiguang

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        ChannelLane, CommandStreamHandle, ExecRequest, OpenSftpRequest, RemoteConnectionHandle,
        RemoteConnectionLease, RemoteForwardHandle, RemoteForwardRequest, SftpChannelHandle,
        ShellScriptRequest, TerminalOpenRequest, TunnelChannelHandle, TunnelRequest,
    },
    sessions::SessionTransport,
};
use kerminal_domain::{
    connections::{ConnectionCapabilities, RemoteProtocol, RemoteShellDialect},
    identity::HostId,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf},
    sync::oneshot,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{
    RawSftpInitializationError, SftpClientInitializationError, initialize_raw_sftp_session,
    initialize_sftp_client, initialize_sftp_session_on_lease,
};

struct ProbeStream {
    inner: DuplexStream,
    request_written: Option<oneshot::Sender<()>>,
    reply_waiting: Option<oneshot::Sender<()>>,
    dropped: Option<oneshot::Sender<()>>,
}

impl AsyncRead for ProbeStream {
    /// Records that the real SFTP reader has started waiting for a server reply before forwarding reads to the hanging channel.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(sender) = self.reply_waiting.take() {
            let _ = sender.send(());
        }
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl AsyncWrite for ProbeStream {
    /// Records that INIT bytes actually passed through the client writer before forwarding, so the test never cancels a task that has not started.
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        if matches!(&result, Poll::Ready(Ok(written)) if *written > 0)
            && let Some(sender) = self.request_written.take()
        {
            let _ = sender.send(());
        }
        result
    }

    /// Forwards flush to the duplex channel used by the test.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// Forwards half-close, simulating the SFTP subsystem closing the channel after INIT cancellation.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Drop for ProbeStream {
    /// Emits the release receipt only when the background reader truly drops the duplex stream, instead of just checking the UI cancellation token.
    fn drop(&mut self) {
        if let Some(sender) = self.dropped.take() {
            let _ = sender.send(());
        }
    }
}

struct HangingSftpLease {
    host_id: HostId,
    channel: Mutex<Option<SftpChannelHandle>>,
    server: Mutex<Option<DuplexStream>>,
    close_calls: AtomicUsize,
    close_fails: bool,
}

#[async_trait]
impl RemoteConnectionHandle for HangingSftpLease {
    /// Returns the connection identity fixed by the fixture.
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// This fixture only allows SFTP so the test cannot accidentally borrow shell or terminal capabilities.
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities::for_protocol(RemoteProtocol::Sftp)
    }

    /// The SFTP-only fixture provides no shell dialect.
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Unknown
    }

    /// The initialization cancellation test never opens a terminal.
    async fn open_terminal(
        &self,
        _request: TerminalOpenRequest,
        _cancel: CancellationToken,
    ) -> AppResult<SessionTransport> {
        Err(AppError::unsupported("test terminal unavailable"))
    }

    /// The initialization cancellation test never opens an exec stream.
    async fn exec_stream(
        &self,
        _request: ExecRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("test exec unavailable"))
    }

    /// The initialization cancellation test never executes a shell script.
    async fn exec_shell(
        &self,
        _request: ShellScriptRequest,
        _cancel: CancellationToken,
    ) -> AppResult<CommandStreamHandle> {
        Err(AppError::unsupported("test shell unavailable"))
    }

    /// Provides one real duplex SFTP channel whose server never answers VERSION, hanging the actual INIT handshake.
    async fn open_sftp(
        &self,
        _request: OpenSftpRequest,
        cancel: CancellationToken,
    ) -> AppResult<SftpChannelHandle> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("test SFTP open cancelled"));
        }
        self.channel
            .lock()
            .map_err(|_| AppError::infrastructure("test channel lock poisoned"))?
            .take()
            .ok_or_else(|| AppError::conflict("test SFTP channel already consumed"))
    }

    /// The initialization cancellation test never opens a tunnel.
    async fn open_tunnel(
        &self,
        _request: TunnelRequest,
        _cancel: CancellationToken,
    ) -> AppResult<TunnelChannelHandle> {
        Err(AppError::unsupported("test tunnel unavailable"))
    }

    /// The initialization cancellation test never creates a remote listener.
    async fn request_remote_forward(
        &self,
        _request: RemoteForwardRequest,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteForwardHandle> {
        Err(AppError::unsupported("test forwarding unavailable"))
    }

    /// Closing the lease ends the still-unresponsive server half; it can simulate a transport owner that never confirms close.
    async fn close_until(&self, _deadline: tokio::time::Instant, _reason: &str) -> AppResult<()> {
        self.close_calls.fetch_add(1, Ordering::AcqRel);
        drop(
            self.server
                .lock()
                .map_err(|_| AppError::infrastructure("test server lock poisoned"))?
                .take(),
        );
        if self.close_fails {
            Err(AppError::infrastructure("test close receipt unavailable"))
        } else {
            Ok(())
        }
    }
}

/// Builds a channel where a real SFTP client can write INIT but must wait for an external VERSION, plus two lifecycle receipts.
///
/// @author kongweiguang
fn hanging_channel() -> (
    SftpChannelHandle,
    DuplexStream,
    oneshot::Receiver<()>,
    oneshot::Receiver<()>,
    oneshot::Receiver<()>,
) {
    let (client, server) = tokio::io::duplex(4096);
    let (request_written, request_written_rx) = oneshot::channel();
    let (reply_waiting, reply_waiting_rx) = oneshot::channel();
    let (dropped, dropped_rx) = oneshot::channel();
    let stream = ProbeStream {
        inner: client,
        request_written: Some(request_written),
        reply_waiting: Some(reply_waiting),
        dropped: Some(dropped),
    };
    (
        SftpChannelHandle::new(Box::new(stream)),
        server,
        request_written_rx,
        reply_waiting_rx,
        dropped_rx,
    )
}

/// Waits until INIT is written and the reader is waiting for VERSION, pinning the real protocol timing of the cancellation test.
///
/// @author kongweiguang
async fn wait_for_hanging_init(
    request_written: oneshot::Receiver<()>,
    reply_waiting: oneshot::Receiver<()>,
) {
    timeout(Duration::from_secs(2), request_written)
        .await
        .expect("SFTP INIT request should be written")
        .expect("SFTP INIT writer should remain alive");
    timeout(Duration::from_secs(2), reply_waiting)
        .await
        .expect("SFTP INIT should wait for VERSION")
        .expect("SFTP INIT reader should remain alive");
}

/// Reads one complete SFTP frame so the test server can confirm the locked client's INIT/EXTENDED request order.
///
/// @author kongweiguang
async fn read_sftp_packet(server: &mut DuplexStream) -> std::io::Result<Vec<u8>> {
    let mut length = [0; 4];
    server.read_exact(&mut length).await?;
    let mut packet = vec![0; u32::from_be_bytes(length) as usize];
    server.read_exact(&mut packet).await?;
    Ok(packet)
}

/// Sends a VERSION advertising the limits extension so the real client keeps waiting for the limits reply after INIT.
///
/// @author kongweiguang
async fn send_version_with_limits(server: &mut DuplexStream) -> std::io::Result<()> {
    let name = b"limits@openssh.com";
    let version = b"1";
    let payload_len = 1 + 4 + 4 + name.len() + 4 + version.len();
    let mut packet = Vec::with_capacity(4 + payload_len);
    packet.extend_from_slice(&(payload_len as u32).to_be_bytes());
    packet.push(2);
    packet.extend_from_slice(&3_u32.to_be_bytes());
    packet.extend_from_slice(&(name.len() as u32).to_be_bytes());
    packet.extend_from_slice(name);
    packet.extend_from_slice(&(version.len() as u32).to_be_bytes());
    packet.extend_from_slice(version);
    server.write_all(&packet).await
}

/// Hangs the real initialization and cancels it, asserting the old reader sees the lease close and cleanup errors are not disguised as cancellation success.
///
/// @author kongweiguang
async fn cancel_provider_initialization(close_fails: bool) -> (AppError, usize) {
    let host_id = HostId::new();
    let (channel, server, request_written, reply_waiting, dropped) = hanging_channel();
    let handle = Arc::new(HangingSftpLease {
        host_id,
        channel: Mutex::new(Some(channel)),
        server: Mutex::new(Some(server)),
        close_calls: AtomicUsize::new(0),
        close_fails,
    });
    let lease = RemoteConnectionLease::new(handle.clone());
    let cancellation = CancellationToken::new();
    let task = tokio::spawn(initialize_sftp_session_on_lease(
        lease,
        ChannelLane::Bulk,
        cancellation.clone(),
        russh_sftp::client::Config::default(),
    ));

    wait_for_hanging_init(request_written, reply_waiting).await;
    cancellation.cancel();
    let result = timeout(Duration::from_secs(2), task)
        .await
        .expect("canceled SFTP initialization should finish")
        .expect("SFTP initialization worker should remain joinable");
    let error = match result {
        Ok(_) => panic!("canceled SFTP initialization must not return a session"),
        Err(error) => error,
    };
    timeout(Duration::from_secs(2), dropped)
        .await
        .expect("lease close should release the SFTP reader")
        .expect("SFTP reader drop should be observed");

    (error, handle.close_calls.load(Ordering::Acquire))
}

/// Cancelling while INIT waits for VERSION must close this lease and wait until the background reader is truly released.
///
/// @author kongweiguang
#[tokio::test]
async fn canceled_sftp_init_closes_lease_and_releases_reader() {
    let (error, close_calls) = cancel_provider_initialization(false).await;

    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(close_calls, 1);
}

/// When lease close cannot be confirmed, the infrastructure resource failure is preserved instead of returning a seemingly successful cancellation error.
///
/// @author kongweiguang
#[tokio::test]
async fn canceled_sftp_init_reports_unconfirmed_lease_close() {
    let (error, close_calls) = cancel_provider_initialization(true).await;

    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(close_calls, 1);
}

/// Cancelling raw INIT closes only its own channel and waits for both read/write tasks to exit via half-close.
///
/// @author kongweiguang
#[tokio::test]
async fn canceled_raw_init_closes_only_its_channel() {
    let (channel, mut server, request_written, reply_waiting, dropped) = hanging_channel();
    let server_task = tokio::spawn(async move {
        let mut bytes = [0; 128];
        while server
            .read(&mut bytes)
            .await
            .expect("server read should succeed")
            > 0
        {}
    });
    let session = russh_sftp::client::RawSftpSession::new(channel);
    let cancellation = CancellationToken::new();
    let task = tokio::spawn({
        let cancellation = cancellation.clone();
        async move { initialize_raw_sftp_session(&session, &cancellation).await }
    });

    wait_for_hanging_init(request_written, reply_waiting).await;
    cancellation.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(2), task)
            .await
            .expect("raw SFTP INIT cancellation should finish")
            .expect("raw SFTP INIT worker should remain joinable"),
        Err(RawSftpInitializationError::Cancelled)
    ));
    timeout(Duration::from_secs(2), server_task)
        .await
        .expect("raw channel close should end the server half")
        .expect("test server should close after client half-close");
    timeout(Duration::from_secs(2), dropped)
        .await
        .expect("raw channel close should release the client reader")
        .expect("raw reader drop should be observed");
}

/// Cancelling after the post-VERSION limits request is sent but unanswered must still release the client reader and channel.
///
/// @author kongweiguang
#[tokio::test]
async fn canceled_limits_negotiation_releases_client_reader() {
    let (channel, mut server, _request_written, _reply_waiting, dropped) = hanging_channel();
    let (limits_requested, limits_requested_rx) = oneshot::channel();
    let server_task = tokio::spawn(async move {
        let init = read_sftp_packet(&mut server)
            .await
            .expect("server should receive INIT");
        assert_eq!(init.first(), Some(&1));
        send_version_with_limits(&mut server)
            .await
            .expect("server should send VERSION");
        let limits = read_sftp_packet(&mut server)
            .await
            .expect("server should receive limits request");
        assert_eq!(limits.first(), Some(&200));
        let _ = limits_requested.send(());
        let mut bytes = [0; 128];
        while server
            .read(&mut bytes)
            .await
            .expect("server read should succeed")
            > 0
        {}
    });
    let cancellation = CancellationToken::new();
    let worker = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            initialize_sftp_client(
                channel,
                &cancellation,
                russh_sftp::client::Config::default(),
            )
            .await
        }
    });

    timeout(Duration::from_secs(2), limits_requested_rx)
        .await
        .expect("limits request should be sent after VERSION")
        .expect("limits request sender should remain alive");
    cancellation.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(2), worker)
            .await
            .expect("limits cancellation should return")
            .expect("limits worker should remain joinable"),
        Err(SftpClientInitializationError::Cancelled)
    ));
    timeout(Duration::from_secs(2), server_task)
        .await
        .expect("client channel close should end the server half")
        .expect("test server should close after client half-close");
    timeout(Duration::from_secs(2), dropped)
        .await
        .expect("limits cancellation should release the reader")
        .expect("client reader drop should be observed");
}

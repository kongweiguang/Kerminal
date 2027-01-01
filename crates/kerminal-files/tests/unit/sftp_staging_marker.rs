//! Uses the real pinned SFTP protocol to verify staging-marker stream-cut cancellation and confirmation boundaries.
//!
//! @author kongweiguang

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::task::{Context, Poll};
use std::time::Duration;

use kerminal_application::PublicErrorCode;
use kerminal_domain::identity::HostId;
use russh_sftp::{
    client::SftpSession,
    protocol::{
        Data, ExtendedReply, FileAttributes, Handle, Name, OpenFlags, Packet, Status, StatusCode,
        Version,
    },
    server::{Handler, StatusReply},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf},
    sync::Notify,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{
    RemotePath, read_remote_directory_for_cleanup, read_remote_staging_marker,
    write_remote_staging_marker,
};

#[derive(Default)]
struct MarkerState {
    received: Mutex<Vec<u8>>,
    written: Notify,
    release: CancellationToken,
    closed: Notify,
}

struct MarkerServer {
    state: Arc<MarkerState>,
    stall_write: bool,
    fail_write: bool,
}

impl Handler for MarkerServer {
    type Error = StatusReply;

    /// Uncovered protocol operations are explicitly rejected; fsync is not advertised, deliberately covering the path where WRITE ACK has no request timeout.
    ///
    /// @author kongweiguang
    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    /// Exclusive creation is part of the marker ownership contract, so the test must not pass by overwriting the file.
    ///
    /// @author kongweiguang
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        _attributes: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        assert_eq!(filename, "/marker");
        assert_eq!(
            flags.bits(),
            (OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE).bits()
        );
        Ok(Handle {
            id,
            handle: "marker".into(),
        })
    }

    /// Confirms the client actually sent data first, then simulates connection silence or a protocol failure carrying sensitive text.
    ///
    /// @author kongweiguang
    async fn write(
        &mut self,
        id: u32,
        _handle: String,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        assert_eq!(offset, 0);
        self.state
            .received
            .lock()
            .expect("marker bytes")
            .extend(bytes);
        self.state.written.notify_one();
        if self.stall_write {
            self.state.release.cancelled().await;
        }
        if self.fail_write {
            return Ok(Status {
                id,
                status_code: StatusCode::PermissionDenied,
                error_message: "sensitive remote path".into(),
                language_tag: String::new(),
            });
        }
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }

    /// Success must receive CLOSE; merely filling buffers or sending WRITE cannot masquerade as a completed marker.
    ///
    /// @author kongweiguang
    async fn close(&mut self, id: u32, _handle: String) -> Result<Status, Self::Error> {
        self.state.closed.notify_one();
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}

/// Connects only an in-memory duplex; never touches user hosts, config roots, or credentials.
///
/// @author kongweiguang
async fn marker_session(stall_write: bool, fail_write: bool) -> (SftpSession, Arc<MarkerState>) {
    let state = Arc::new(MarkerState::default());
    let (client, server) = tokio::io::duplex(4096);
    russh_sftp::server::run(
        server,
        MarkerServer {
            state: state.clone(),
            stall_write,
            fail_write,
        },
    )
    .await;
    let session = SftpSession::new(client).await.expect("SFTP handshake");
    (session, state)
}

/// When a server without fsync silently swallows the WRITE ACK, cancellation must still return promptly instead of relying on a nonexistent request timeout.
///
/// @author kongweiguang
#[tokio::test]
async fn stalled_marker_write_ack_observes_cancellation() {
    let (session, state) = marker_session(true, false).await;
    let cancellation = CancellationToken::new();
    let worker_cancel = cancellation.clone();
    let worker = tokio::spawn(async move {
        let result = write_remote_staging_marker(
            &session,
            &RemotePath::parse("/marker").expect("path"),
            b"owner",
            &worker_cancel,
        )
        .await;
        session.close().await.expect("close cancelled SFTP channel");
        result
    });
    timeout(Duration::from_secs(2), state.written.notified())
        .await
        .expect("WRITE arrived");
    cancellation.cancel();
    let result = timeout(Duration::from_secs(1), worker).await;
    state.release.cancel();
    let error = result
        .expect("marker cancellation must not hang")
        .expect("marker task")
        .expect_err("cancelled marker cannot succeed");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(*state.received.lock().expect("marker bytes"), b"owner");
}

/// Normal creation must confirm all bytes and CLOSE; the cancellation gate does not weaken the success-path protocol guarantee.
///
/// @author kongweiguang
#[tokio::test]
async fn marker_success_confirms_bytes_and_close() {
    let (session, state) = marker_session(false, false).await;
    timeout(
        Duration::from_secs(2),
        write_remote_staging_marker(
            &session,
            &RemotePath::parse("/marker").expect("path"),
            b"owner",
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("marker completed")
    .expect("marker success");
    timeout(Duration::from_secs(1), state.closed.notified())
        .await
        .expect("CLOSE confirmed");
    assert_eq!(*state.received.lock().expect("marker bytes"), b"owner");
    session
        .close()
        .await
        .expect("close successful SFTP channel");
}

/// Protocol WRITE errors may only expose remote stream failure; server-returned path text stays in the internal error chain.
///
/// @author kongweiguang
#[tokio::test]
async fn marker_write_failure_identifies_remote_stream_and_redacts_server_text() {
    let (session, _) = marker_session(false, true).await;
    let error = timeout(
        Duration::from_secs(2),
        write_remote_staging_marker(
            &session,
            &RemotePath::parse("/marker").expect("path"),
            b"owner",
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("marker write returned")
    .expect_err("server rejected marker WRITE");
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(error.public_message(), "远端 SFTP 数据流失败");
    assert_eq!(
        std::error::Error::source(&error)
            .expect("underlying I/O error")
            .to_string(),
        "sensitive remote path"
    );
    session.close().await.expect("close failed SFTP channel");
}

struct ReadMarkerServer {
    bytes: Vec<u8>,
    fail_read: bool,
    fail_close: bool,
    closed: Arc<AtomicUsize>,
}

impl Handler for ReadMarkerServer {
    type Error = StatusReply;

    /// Unimplemented protocol operations are rejected so the quota test only uses the declared SFTP requests.
    ///
    /// @author kongweiguang
    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    /// Negotiates the real client's single-handle limit so unreturned quota is directly exposed on the second read.
    ///
    /// @author kongweiguang
    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        let mut version = Version::new();
        version
            .extensions
            .insert("limits@openssh.com".into(), "1".into());
        Ok(version)
    }

    /// Four unsigned 64-bit fields correspond to OpenSSH limits; the last one caps simultaneously open handles.
    ///
    /// @author kongweiguang
    async fn extended(
        &mut self,
        id: u32,
        request: String,
        _data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        assert_eq!(request, "limits@openssh.com");
        let data = [0_u64, 0, 0, 1]
            .into_iter()
            .flat_map(u64::to_be_bytes)
            .collect();
        Ok(Packet::ExtendedReply(ExtendedReply { id, data }))
    }

    /// Simulates a read-only marker separately so the write test's exclusive-create semantics stay out of this scenario.
    ///
    /// @author kongweiguang
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        _attributes: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        assert_eq!(filename, "/marker");
        assert_eq!(flags.bits(), OpenFlags::READ.bits());
        Ok(Handle {
            id,
            handle: "read-marker".into(),
        })
    }

    /// Simulates normal content, protocol read failure, and EOF, covering the ordering of the read itself versus the close request.
    ///
    /// @author kongweiguang
    async fn read(
        &mut self,
        id: u32,
        _handle: String,
        offset: u64,
        length: u32,
    ) -> Result<Data, Self::Error> {
        if self.fail_read {
            return Err(StatusCode::PermissionDenied.into());
        }
        let start = usize::try_from(offset).expect("bounded test offset");
        if start >= self.bytes.len() {
            return Err(StatusCode::Eof.into());
        }
        let end = (start + length as usize).min(self.bytes.len());
        Ok(Data {
            id,
            data: self.bytes[start..end].to_vec(),
        })
    }

    /// Records every close request and can inject close failure to verify the first read error is never overwritten.
    ///
    /// @author kongweiguang
    async fn close(&mut self, id: u32, _handle: String) -> Result<Status, Self::Error> {
        self.closed.fetch_add(1, Ordering::SeqCst);
        if self.fail_close {
            return Err(StatusCode::Failure.into());
        }
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}

/// Uses in-memory protocol connections with real quota negotiation, independent of user SSH config or external servers.
///
/// @author kongweiguang
async fn read_marker_session(
    bytes: Vec<u8>,
    fail_read: bool,
    fail_close: bool,
) -> (SftpSession, Arc<AtomicUsize>) {
    let closed = Arc::new(AtomicUsize::new(0));
    let (client, server) = tokio::io::duplex(4096);
    russh_sftp::server::run(
        server,
        ReadMarkerServer {
            bytes,
            fail_read,
            fail_close,
            closed: Arc::clone(&closed),
        },
    )
    .await;
    (
        SftpSession::new(client).await.expect("SFTP handshake"),
        closed,
    )
}

/// Repeated bounded reads must keep returning the client's single-handle quota; a single CLOSE packet is not proof of quota recycling.
///
/// @author kongweiguang
#[tokio::test]
async fn marker_reads_reuse_single_client_handle() {
    let (session, closed) = read_marker_session(b"owner".to_vec(), false, false).await;
    let path = RemotePath::parse("/marker").expect("path");
    for _ in 0..8 {
        assert_eq!(
            read_remote_staging_marker(&session, &path)
                .await
                .expect("read"),
            Some(b"owner".to_vec())
        );
    }
    assert_eq!(closed.load(Ordering::SeqCst), 8);
    session.close().await.expect("close SFTP channel");
}

/// Read failures and oversized markers must both confirm close before the same limited connection can be reused.
///
/// @author kongweiguang
#[tokio::test]
async fn marker_read_failures_and_oversize_release_handle() {
    let path = RemotePath::parse("/marker").expect("path");
    for (bytes, fail_read, expected_code) in [
        (b"owner".to_vec(), true, PublicErrorCode::Infrastructure),
        (vec![b'x'; 1025], false, PublicErrorCode::Conflict),
    ] {
        let (session, closed) = read_marker_session(bytes, fail_read, false).await;
        for _ in 0..4 {
            let error = read_remote_staging_marker(&session, &path)
                .await
                .expect_err("read must fail");
            assert_eq!(error.public_code(), expected_code);
        }
        assert_eq!(closed.load(Ordering::SeqCst), 4);
        session.close().await.expect("close SFTP channel");
    }
}

/// When a size error and close failure coexist, the original size error is preserved; unconfirmable close is left to the endpoint owner.
///
/// @author kongweiguang
#[tokio::test]
async fn oversized_marker_preserves_error_when_close_fails() {
    let (session, closed) = read_marker_session(vec![b'x'; 1025], false, true).await;
    let error = read_remote_staging_marker(&session, &RemotePath::parse("/marker").expect("path"))
        .await
        .expect_err("oversized marker must fail");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(error.public_message(), "传输暂存 marker 大小无效");
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    session.close().await.expect("close SFTP channel");
}

/// Even when content reads succeed, CLOSE failure must not report the marker as safely read and released.
///
/// @author kongweiguang
#[tokio::test]
async fn marker_read_requires_close_acknowledgment() {
    let (session, closed) = read_marker_session(b"owner".to_vec(), false, true).await;
    let error = read_remote_staging_marker(&session, &RemotePath::parse("/marker").expect("path"))
        .await
        .expect_err("close failure must be reported");
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    session.close().await.expect("close SFTP channel");
}

#[derive(Default)]
struct CleanupDirectoryState {
    read_started: Notify,
    eof: Notify,
    release_read: CancellationToken,
    closed_handles: AtomicUsize,
}

struct CleanupDirectoryServer {
    state: Arc<CleanupDirectoryState>,
    stall: bool,
    fail: bool,
}

impl Handler for CleanupDirectoryServer {
    type Error = StatusReply;

    /// The test implements only the protocol requests needed for directory reads; everything else must fail explicitly.
    ///
    /// @author kongweiguang
    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    /// Returns a fixed directory handle so the test covers cleanup boundaries after a successful OPENDIR.
    ///
    /// @author kongweiguang
    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        assert_eq!(path, "/tree");
        Ok(Handle {
            id,
            handle: "directory".into(),
        })
    }

    /// Injects failure or silence only after READDIR has arrived, so the test is not limited to pre-open cancellation.
    ///
    /// @author kongweiguang
    async fn readdir(&mut self, _id: u32, handle: String) -> Result<Name, Self::Error> {
        assert_eq!(handle, "directory");
        self.state.read_started.notify_one();
        if self.stall {
            self.state.release_read.cancelled().await;
        }
        if self.fail || self.stall {
            Err(StatusCode::Failure.into())
        } else {
            Err(StatusCode::Eof.into())
        }
    }

    /// Normal traversal closes the directory handle first; failure and timeout rely on independent subchannel exit to recycle the handle.
    ///
    /// @author kongweiguang
    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        assert_eq!(handle, "directory");
        self.state.closed_handles.fetch_add(1, Ordering::SeqCst);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}

struct EofObservedStream {
    inner: DuplexStream,
    state: Arc<CleanupDirectoryState>,
}

impl AsyncRead for EofObservedStream {
    /// Only the server observing EOF proves the client really closed this subchannel's write direction.
    ///
    /// @author kongweiguang
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buffer);
        if matches!(&result, Poll::Ready(Ok(()))) && buffer.filled().len() == before {
            self.state.eof.notify_one();
        }
        result
    }
}

impl AsyncWrite for EofObservedStream {
    /// Passes server responses through unchanged so the probe does not alter SFTP protocol behavior.
    ///
    /// @author kongweiguang
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }

    /// Preserves normal duplex flush semantics so responses are delivered before EOF waiting.
    ///
    /// @author kongweiguang
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// Only closes the fixture's server write direction; the client subchannel lifetime stays under the tested helper's control.
    ///
    /// @author kongweiguang
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Builds an independent in-memory subchannel each time; verification neither depends on nor closes a real SSH lease.
///
/// @author kongweiguang
async fn cleanup_directory_session(
    stall: bool,
    fail: bool,
) -> (SftpSession, Arc<CleanupDirectoryState>) {
    let state = Arc::new(CleanupDirectoryState::default());
    let (client, server) = tokio::io::duplex(4096);
    russh_sftp::server::run(
        EofObservedStream {
            inner: server,
            state: Arc::clone(&state),
        },
        CleanupDirectoryServer {
            state: Arc::clone(&state),
            stall,
            fail,
        },
    )
    .await;
    let session = SftpSession::new(client).await.expect("SFTP handshake");
    (session, state)
}

/// Both success and READDIR failure must end the independent channel; normal traversal additionally confirms the directory handle CLOSE.
///
/// @author kongweiguang
#[tokio::test]
async fn cleanup_directory_success_and_failure_close_their_channels() {
    for fail in [false, true] {
        let (session, state) = cleanup_directory_session(false, fail).await;
        let result = read_remote_directory_for_cleanup(
            session,
            &HostId::new(),
            &RemotePath::parse("/tree").expect("path"),
        )
        .await;
        assert_eq!(result.is_err(), fail);
        assert_eq!(
            state.closed_handles.load(Ordering::SeqCst),
            if fail { 0 } else { 1 }
        );
        timeout(Duration::from_secs(2), state.eof.notified())
            .await
            .expect("server received channel EOF");
    }
}

/// Timing out with READDIR already pending must release the exclusive session, and the server eventually observes the channel EOF.
///
/// @author kongweiguang
#[tokio::test]
async fn cleanup_directory_timeout_closes_its_channel() {
    let (session, state) = cleanup_directory_session(true, false).await;
    let worker = tokio::spawn(async move {
        timeout(
            Duration::from_secs(1),
            read_remote_directory_for_cleanup(
                session,
                &HostId::new(),
                &RemotePath::parse("/tree").expect("path"),
            ),
        )
        .await
    });
    timeout(Duration::from_secs(1), state.read_started.notified())
        .await
        .expect("READDIR arrived");
    let result = timeout(Duration::from_secs(2), worker)
        .await
        .expect("directory timeout returned")
        .expect("directory task");
    assert!(result.is_err(), "stalled READDIR must time out");
    state.release_read.cancel();
    timeout(Duration::from_secs(2), state.eof.notified())
        .await
        .expect("server received channel EOF after timeout");
    assert_eq!(state.closed_handles.load(Ordering::SeqCst), 0);
}

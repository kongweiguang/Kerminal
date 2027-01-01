//! SSH transport and channel stream adapters: uniformly handles local cancellation signals, parent connection keep-alive, and subsystem prefix replay.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use kerminal_application::connections::AsyncDuplex;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

use super::RusshPeer;

/// Identifies only the completion reason of a socket cancelled by this application; similar OS network errors must not be classified as a successful close.
#[derive(Debug)]
pub(super) struct LocalSshTransportCancelled;

impl std::fmt::Display for LocalSshTransportCancelled {
    /// Keeps stable underlying diagnostic text free of connection addresses or commands.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SSH transport was cancelled locally")
    }
}

impl std::error::Error for LocalSshTransportCancelled {}

/// Preserves a private type in the IO source to distinguish local cancellation from real transport failures after join.
///
/// @author kongweiguang
pub(super) fn local_ssh_transport_cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, LocalSshTransportCancelled)
}

/// Merges the connection-close signal into the underlying socket so a cancelled Russh task can exit rather than merely having its Handle dropped.
pub(super) struct CancellablePeerStream {
    inner: Box<dyn AsyncDuplex>,
    cancel: CancellationToken,
    cancel_wait: Pin<Box<dyn Future<Output = ()> + Send>>,
    cancelled: bool,
}

impl CancellablePeerStream {
    /// Pre-registers the cancellation waker so a Russh task currently blocked in network I/O can be woken by close.
    pub(super) fn new(inner: Box<dyn AsyncDuplex>, cancel: CancellationToken) -> Self {
        Self {
            inner,
            cancel_wait: Box::pin(cancel.clone().cancelled_owned()),
            cancel,
            cancelled: false,
        }
    }

    /// Checks the persistent cancellation future once before polling I/O, never re-polling a completed future after cancellation.
    fn poll_cancelled(&mut self, context: &mut Context<'_>) -> bool {
        if self.cancelled || self.cancel.is_cancelled() {
            self.cancelled = true;
            return true;
        }
        if self.cancel_wait.as_mut().poll(context).is_ready() {
            self.cancelled = true;
            return true;
        }
        false
    }
}

impl AsyncRead for CancellablePeerStream {
    /// close/cancel takes precedence over network read completion, while preserving the application-private cancellation source for classification after a real join.
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.poll_cancelled(context) {
            return Poll::Ready(Err(local_ssh_transport_cancelled_error()));
        }
        Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

impl AsyncWrite for CancellablePeerStream {
    /// Writes and reads share the identifiable cancellation source; arbitrary ConnectionAborted errors must not be treated as application cancellation.
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.poll_cancelled(context) {
            return Poll::Ready(Err(local_ssh_transport_cancelled_error()));
        }
        Pin::new(&mut self.inner).poll_write(context, buffer)
    }

    /// flush and data IO use the same cancellation evidence, delegating directly to the underlying socket when not cancelled.
    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.poll_cancelled(context) {
            return Poll::Ready(Err(local_ssh_transport_cancelled_error()));
        }
        Pin::new(&mut self.inner).poll_flush(context)
    }

    /// shutdown is bound to the same typed cancellation signal too, keeping forced teardown bounded and traceable.
    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.poll_cancelled(context) {
            return Poll::Ready(Err(local_ssh_transport_cancelled_error()));
        }
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

/// Keeps the peer owner alive in the stream adapter, so dropping a channel ends only that channel without losing its jump chain.
pub(super) struct OwnedPeerStream {
    inner: Box<dyn AsyncDuplex>,
    _peer: Arc<RusshPeer>,
}

impl OwnedPeerStream {
    /// Creates the stream owner to extend the lifetime of the SSH lease's parent session.
    pub(super) fn new(inner: Box<dyn AsyncDuplex>, peer: Arc<RusshPeer>) -> Self {
        Self { inner, _peer: peer }
    }
}

impl AsyncRead for OwnedPeerStream {
    /// Reads channel bytes verbatim; backpressure propagates naturally through the Russh channel window.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for OwnedPeerStream {
    /// Writes data to the direct-tcpip channel without merging or reordering the caller's buffers.
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    /// Flushes the current channel writer.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// Half-closes this TCP forwarding direction without closing the shared SSH parent connection.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Replays data read before subsystem confirmation, then passes through the remaining channel stream directly, avoiding loss of the SFTP initialization packet.
pub(super) struct PrefixedPeerStream {
    prefix: VecDeque<u8>,
    inner: Box<dyn AsyncDuplex>,
    _peer: Arc<RusshPeer>,
}

impl PrefixedPeerStream {
    /// The initial prefix holds only the bounded protocol data already read from the SSH channel; later bytes are not buffered a second time.
    pub(super) fn new(
        inner: Box<dyn AsyncDuplex>,
        initial_data: Vec<u8>,
        peer: Arc<RusshPeer>,
    ) -> Self {
        Self {
            prefix: initial_data.into(),
            inner,
            _peer: peer,
        }
    }
}

impl AsyncRead for PrefixedPeerStream {
    /// Delivers the buffered prefix first, then reads directly from the channel stream once the queue is drained.
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() > 0 && !this.prefix.is_empty() {
            let count = {
                let prefix = this.prefix.make_contiguous();
                let count = buf.remaining().min(prefix.len());
                buf.put_slice(&prefix[..count]);
                count
            };
            this.prefix.drain(..count);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedPeerStream {
    /// SFTP uploads write directly to the current channel, avoiding copying the whole file into an intermediate buffer.
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    /// Waits for data already queued in the current SFTP channel writer to be sent.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// Ends this SFTP channel direction without affecting other channels on the connection lease.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

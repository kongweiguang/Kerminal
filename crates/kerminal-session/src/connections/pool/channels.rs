//! The SFTP and command stream channel wrapped in the reuse connection pool: The channel quota is
//! reclaimed through RAII protection, and underlying disconnections are detected. When the pool is
//! full, it reverts to using the independent `Unpooled` lease. The channel will try its best to
//! reclaim the exclusive connections when they are terminated or dropped.
//!
//! @author kongweiguang

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use async_trait::async_trait;
use kerminal_application::{
    AppResult,
    connections::{
        CommandEvent, CommandInputHandle, CommandStreamHandle, RemoteCommandStream,
        RemoteConnectionLease, SftpChannelHandle,
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::Instant,
};

use super::{
    POOL_EVICT_CLOSE_TIMEOUT,
    lease::{ActiveChannelGuard, should_evict_entry},
};

/// An SFTP stream wrapper that holds a channel RAII guard; `inner` is declared before `guard` to ensure that the underlying channel is released first before the quota is returned.
///
/// @author kongweiguang
pub(super) struct PooledSftpChannel {
    pub(super) inner: SftpChannelHandle,
    pub(super) guard: ActiveChannelGuard,
}

impl PooledSftpChannel {
    /// Identify underlying socket/channel-related I/O errors, and promptly remove faulty connections from the pool.
    ///
    /// @author kongweiguang
    fn observe_io_error(&self, error: &io::Error) {
        if matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof
        ) {
            self.guard.entry().mark_broken();
        }
    }
}

impl AsyncRead for PooledSftpChannel {
    /// Pass through the SFTP read stream and mark the reuse connection as invalid when there is a failure in the underlying transmission.
    ///
    /// @author kongweiguang
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }
}

impl AsyncWrite for PooledSftpChannel {
    /// Pass through SFTP write streams and mark the reuse connection as invalid when underlying transmission breaks.
    ///
    /// @author kongweiguang
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }

    /// Pass through the device and observe any transmission failures that occur.
    ///
    /// @author kongweiguang
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }

    /// Pass through the SFTP sub-channel partially, without affecting other channels connected to the same underlying SSH connection.
    ///
    /// @author kongweiguang
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The exec command stream wrapper that holds a channel RAII guard; `inner` is declared before
/// `guard` to ensure strict release order. After the explicit `close_until` is successful, `guard`
/// is immediately released, and the concurrency slot is returned without waiting for the outer
/// variables to exit the scope.
///
/// @author kongweiguang
pub(super) struct PooledCommandStream {
    pub(super) inner: CommandStreamHandle,
    pub(super) guard: Option<ActiveChannelGuard>,
}

#[async_trait]
impl RemoteCommandStream for PooledCommandStream {
    /// Read command events; when underlying transmission fails, mark the connection as damaged so that it can be re-established automatically during subsequent requests.
    ///
    /// @author kongweiguang
    async fn next_event(&mut self) -> AppResult<Option<CommandEvent>> {
        let result = self.inner.next_event().await;
        if let Err(ref error) = result
            && let Some(guard) = self.guard.as_ref()
            && should_evict_entry(guard.entry(), error)
        {
            guard.entry().mark_broken();
        }
        result
    }

    /// Returns the stdin handle of the underlying command stream.
    ///
    /// @author kongweiguang
    fn input_handle(&self) -> CommandInputHandle {
        self.inner.input_handle()
    }

    /// Only the current exec channel is closed, not the shared underlying SSH connection. After the closure, the channel slot will be released immediately.
    ///
    /// @author kongweiguang
    async fn close_until(&mut self, deadline: Instant) -> AppResult<()> {
        let result = self.inner.close_until(deadline).await;
        if let Err(ref error) = result
            && let Some(guard) = self.guard.as_ref()
            && should_evict_entry(guard.entry(), error)
        {
            guard.entry().mark_broken();
        }
        if result.is_ok() {
            self.guard.take();
        }
        result
    }
}

/// During the transparent recovery phase, if the pool is full, the connection will fall back to the independent `Unpooled` connection. In this case, the SFTP channel will take over the connection, and the cleanup will be performed asynchronously at the time of dropping.
///
/// @author kongweiguang
pub(super) struct UnpooledSftpChannel {
    inner: SftpChannelHandle,
    lease: Option<Arc<RemoteConnectionLease>>,
}

impl UnpooledSftpChannel {
    /// Bind a separate SFTP channel to an exclusive underlying lease, so as to avoid wasting the newly established healthy connection.
    ///
    /// @author kongweiguang
    pub(super) fn new(inner: SftpChannelHandle, lease: RemoteConnectionLease) -> Self {
        Self {
            inner,
            lease: Some(Arc::new(lease)),
        }
    }
}

impl Drop for UnpooledSftpChannel {
    /// When the Tokio runtime context is available, the exclusive lease is terminated after a short timeout. When the runtime is not available, it is handled by `RemoteConnectionLease` Drop as a fallback.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let deadline = Instant::now() + POOL_EVICT_CLOSE_TIMEOUT;
                let _ = lease
                    .close_until(deadline, "SSH unpooled fallback SFTP channel dropped")
                    .await;
            });
        }
    }
}

impl AsyncRead for UnpooledSftpChannel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnpooledSftpChannel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// During the transparent recovery phase, if the pool is full, it will fall back to using independent `Unpooled` connections. The command stream will take over this process, and the exclusive leases will be reclaimed when the connection is closed/Dropped.
///
/// @author kongweiguang
pub(super) struct UnpooledCommandStream {
    inner: CommandStreamHandle,
    lease: Option<Arc<RemoteConnectionLease>>,
}

impl UnpooledCommandStream {
    /// Bind the independent command stream to a exclusive underlying lease.
    ///
    /// @author kongweiguang
    pub(super) fn new(inner: CommandStreamHandle, lease: RemoteConnectionLease) -> Self {
        Self {
            inner,
            lease: Some(Arc::new(lease)),
        }
    }
}

impl Drop for UnpooledCommandStream {
    /// If the caller does not explicitly set `close_until`, the exclusive lease will be reclaimed asynchronously within the Tokio context.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let deadline = Instant::now() + POOL_EVICT_CLOSE_TIMEOUT;
                let _ = lease
                    .close_until(deadline, "SSH unpooled fallback command stream dropped")
                    .await;
            });
        }
    }
}

#[async_trait]
impl RemoteCommandStream for UnpooledCommandStream {
    async fn next_event(&mut self) -> AppResult<Option<CommandEvent>> {
        self.inner.next_event().await
    }

    fn input_handle(&self) -> CommandInputHandle {
        self.inner.input_handle()
    }

    async fn close_until(&mut self, deadline: Instant) -> AppResult<()> {
        let stream_result = self.inner.close_until(deadline).await;
        if let Some(lease) = self.lease.take() {
            let lease_result = lease
                .close_until(deadline, "SSH unpooled fallback command stream closed")
                .await;
            return stream_result.and(lease_result);
        }
        stream_result
    }
}

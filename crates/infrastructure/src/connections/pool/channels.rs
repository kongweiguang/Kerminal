//! 复用连接池包装的 SFTP 与命令流通道：通过 RAII 守卫归还通道配额并感知底层断线；
//! 池满回退到独立 `Unpooled` 租约时，由通道在结束或 Drop 时尽力回收独占连接。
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

/// 持有通道 RAII 守卫的 SFTP 流包装器；`inner` 声明在 `guard` 之前以确保先释放底层通道再归还配额。
///
/// @author kongweiguang
pub(super) struct PooledSftpChannel {
    pub(super) inner: SftpChannelHandle,
    pub(super) guard: ActiveChannelGuard,
}

impl PooledSftpChannel {
    /// 识别底层 socket/channel 断裂类 I/O 错误，及时把坏连接从池中摘除。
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
    /// 透传 SFTP 读流并在遇到底层传输断裂时标记复用连接失效。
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
    /// 透传 SFTP 写流并在遇到底层传输断裂时标记复用连接失效。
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

    /// 透传 flush 并观测传输断裂。
    ///
    /// @author kongweiguang
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        if let Poll::Ready(Err(ref error)) = result {
            self.observe_io_error(error);
        }
        result
    }

    /// 透传 SFTP 子通道半关闭，不影响同一底层 SSH 连接上的其他通道。
    ///
    /// @author kongweiguang
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 持有通道 RAII 守卫的 exec 命令流包装器；`inner` 声明在 `guard` 之前以确保释放顺序严格，
/// 显式 `close_until` 成功后立即释放 `guard` 归还并发槽位，无需等外层变量离开作用域。
///
/// @author kongweiguang
pub(super) struct PooledCommandStream {
    pub(super) inner: CommandStreamHandle,
    pub(super) guard: Option<ActiveChannelGuard>,
}

#[async_trait]
impl RemoteCommandStream for PooledCommandStream {
    /// 读取命令事件；遇到底层传输断裂时标记复用连接损坏以便后续请求自动重建。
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

    /// 返回底层命令流的 stdin 句柄。
    ///
    /// @author kongweiguang
    fn input_handle(&self) -> CommandInputHandle {
        self.inner.input_handle()
    }

    /// 仅关闭当前 exec 通道，不关闭共享的底层 SSH 连接；关闭成功后立即释放通道槽位。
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

/// 透明恢复阶段因池满回退到独立 `Unpooled` 连接时，由 SFTP 通道承接该连接并在 Drop 时异步收尾。
///
/// @author kongweiguang
pub(super) struct UnpooledSftpChannel {
    inner: SftpChannelHandle,
    lease: Option<Arc<RemoteConnectionLease>>,
}

impl UnpooledSftpChannel {
    /// 绑定独立 SFTP 通道与独占底层租约，避免白白丢弃刚刚建立的健康连接。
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
    /// 在有 Tokio 运行时上下文时异步短超时关闭独占租约；无运行时则交由 `RemoteConnectionLease` Drop 兜底。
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

/// 透明恢复阶段因池满回退到独立 `Unpooled` 连接时，由命令流承接并在关闭/Drop 时回收独占租约。
///
/// @author kongweiguang
pub(super) struct UnpooledCommandStream {
    inner: CommandStreamHandle,
    lease: Option<Arc<RemoteConnectionLease>>,
}

impl UnpooledCommandStream {
    /// 绑定独立命令流与独占底层租约。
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
    /// 若调用方未显式 `close_until`，在 Tokio 上下文中异步回收独占租约。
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

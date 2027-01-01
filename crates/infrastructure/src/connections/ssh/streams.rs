//! SSH 传输与通道流适配器：统一处理本地主动取消信号、父连接保活与 subsystem 前缀重放。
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

/// 只标识本应用主动取消 socket 的完成原因，不能把同类 OS 网络错误归为成功关闭。
#[derive(Debug)]
pub(super) struct LocalSshTransportCancelled;

impl std::fmt::Display for LocalSshTransportCancelled {
    /// 保持稳定且不含连接地址或命令的底层诊断文字。
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SSH transport was cancelled locally")
    }
}

impl std::error::Error for LocalSshTransportCancelled {}

/// 在 IO source 中保留私有类型，供 join 后精确区分本地取消与真正的 transport 故障。
///
/// @author kongweiguang
pub(super) fn local_ssh_transport_cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, LocalSshTransportCancelled)
}

/// 在底层 socket 上合并连接关闭信号，使被取消的 Russh task 能退出而不是只丢弃 Handle。
pub(super) struct CancellablePeerStream {
    inner: Box<dyn AsyncDuplex>,
    cancel: CancellationToken,
    cancel_wait: Pin<Box<dyn Future<Output = ()> + Send>>,
    cancelled: bool,
}

impl CancellablePeerStream {
    /// 预先注册 cancellation waker，保证当前被网络 I/O 挂起的 Russh task 可被 close 唤醒。
    pub(super) fn new(inner: Box<dyn AsyncDuplex>, cancel: CancellationToken) -> Self {
        Self {
            inner,
            cancel_wait: Box::pin(cancel.clone().cancelled_owned()),
            cancel,
            cancelled: false,
        }
    }

    /// 在 I/O 被 poll 前检查一次持久 cancellation future，已取消后不重复 poll 完成 future。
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
    /// close/cancel 优先于网络读取完成，并保留应用私有取消 source 供真实 join 后分类。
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
    /// 写入与读取共用可识别的取消 source，不能把任意 ConnectionAborted 当成应用取消。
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

    /// flush 与数据 IO 使用同一取消证据，未取消时仍直接交给底层 socket。
    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.poll_cancelled(context) {
            return Poll::Ready(Err(local_ssh_transport_cancelled_error()));
        }
        Pin::new(&mut self.inner).poll_flush(context)
    }

    /// shutdown 也绑定到相同 typed 取消信号，保持强制收尾有界且可追溯。
    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.poll_cancelled(context) {
            return Poll::Ready(Err(local_ssh_transport_cancelled_error()));
        }
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

/// 保存 peer owner 的 stream adapter，使 channel drop 只结束该通道而不丢失其 jump chain。
pub(super) struct OwnedPeerStream {
    inner: Box<dyn AsyncDuplex>,
    _peer: Arc<RusshPeer>,
}

impl OwnedPeerStream {
    /// 创建 stream owner 以延长 SSH lease 的父会话寿命。
    pub(super) fn new(inner: Box<dyn AsyncDuplex>, peer: Arc<RusshPeer>) -> Self {
        Self { inner, _peer: peer }
    }
}

impl AsyncRead for OwnedPeerStream {
    /// 将 channel 字节原样读取，背压由 Russh channel window 自然传递。
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for OwnedPeerStream {
    /// 向 direct-tcpip channel 写入数据，不合并或重排调用方的 buffer。
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    /// 刷新当前 channel writer。
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// 半关闭该 TCP 转发方向，不关闭共享 SSH parent connection。
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 重放 subsystem 确认前的数据，再直接透传后续 channel stream，避免 SFTP 初始化包丢失。
pub(super) struct PrefixedPeerStream {
    prefix: VecDeque<u8>,
    inner: Box<dyn AsyncDuplex>,
    _peer: Arc<RusshPeer>,
}

impl PrefixedPeerStream {
    /// 初始前缀仅包含 SSH channel 中已经读取的有限协议数据；后续字节不做二次缓存。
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
    /// 先交付已读前缀，队列耗尽后直接从 channel stream 读取。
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
    /// SFTP 上传直接写入当前 channel，避免把整文件复制进中间缓冲。
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    /// 等待当前 SFTP channel writer 中已排队的数据发出。
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// 结束当前 SFTP 通道方向，不影响连接 lease 的其它通道。
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

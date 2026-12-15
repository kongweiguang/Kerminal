//! 验证滚轮首字节背压丢弃与部分协议帧继续写入。
//!
//! @author kongweiguang

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::{poll_wheel_first_write, write_input_bytes_locked};

struct FlushFailureWriter;

impl AsyncWrite for FlushFailureWriter {
    /// 模拟首写背压，确保取消路径真正尝试 flush。
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        _bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }

    /// 即时错误必须向调用方传播，不能伪装为安全丢弃。
    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::other("flush failed")))
    }

    /// 测试 writer 不持有实际资源，关闭可立即完成。
    fn poll_shutdown(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// 首次写入未接受字节时仍须上报 flush 的即时失败。
///
/// @author kongweiguang
#[tokio::test]
async fn wheel_first_write_propagates_immediate_flush_error() {
    let mut writer: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(FlushFailureWriter);
    assert_eq!(
        poll_wheel_first_write(&mut writer, b"x")
            .await
            .unwrap_err()
            .to_string(),
        "flush failed"
    );
}

/// 满缓冲时不等待、不产生字节；已有首字节时继续发送整个协议帧，避免半帧。
///
/// @author kongweiguang
#[tokio::test]
async fn wheel_first_write_drops_pending_and_completes_partial_frame() {
    let (stream, mut peer) = tokio::io::duplex(4);
    let mut writer: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(stream);
    writer.write_all(b"fill").await.unwrap();
    assert_eq!(
        poll_wheel_first_write(&mut writer, b"ignored")
            .await
            .unwrap(),
        None
    );
    let mut fill = [0; 4];
    peer.read_exact(&mut fill).await.unwrap();
    assert_eq!(&fill, b"fill");

    let payload = b"12345678";
    let first = poll_wheel_first_write(&mut writer, payload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, 4);
    let mut prefix = [0; 4];
    peer.read_exact(&mut prefix).await.unwrap();
    assert_eq!(&prefix, b"1234");
    let written = AtomicUsize::new(first);
    write_input_bytes_locked(&mut writer, payload, &CancellationToken::new(), &written)
        .await
        .unwrap();
    let mut suffix = [0; 4];
    peer.read_exact(&mut suffix).await.unwrap();
    assert_eq!(&suffix, b"5678");
    assert_eq!(written.load(Ordering::Acquire), payload.len());
}

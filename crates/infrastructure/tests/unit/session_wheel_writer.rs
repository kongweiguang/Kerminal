//! 验证滚轮首字节背压丢弃与部分协议帧继续写入。
//!
//! @author kongweiguang

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::{poll_wheel_first_write, write_input_bytes_locked};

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

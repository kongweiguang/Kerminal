//! Verifies backpressured first-byte dropping and continuation of partial protocol frames.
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
    /// Simulates first-write backpressure so the cancellation path must actually attempt flush.
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        _bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }

    /// Immediate errors must propagate to the caller instead of being disguised as a safe drop.
    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::other("flush failed")))
    }

    /// The test writer holds no real resources, so shutdown can complete immediately.
    fn poll_shutdown(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The immediate flush failure must be reported even when the first write accepted no bytes.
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

/// A full buffer neither waits nor produces bytes; with a first byte already sent, the whole protocol frame continues to avoid half-frames.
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

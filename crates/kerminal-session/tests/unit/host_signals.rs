//! Regression tests for terminal host signals and bell coalescing.
//!
//! @author kongweiguang

use super::*;

/// Validates boundaries in UTF-8 bytes, rejects sequences that could hide control sequences, and preserves ordinary multi-line text.
///
/// @author kongweiguang
#[test]
fn clipboard_rejects_oversize_and_controls() {
    assert!(valid_clipboard(&"a".repeat(MAX_CLIPBOARD_BYTES)));
    assert!(!valid_clipboard(&"a".repeat(MAX_CLIPBOARD_BYTES + 1)));
    assert!(!valid_clipboard(&"中".repeat(MAX_CLIPBOARD_BYTES / 3 + 1)));
    assert!(!valid_clipboard("x\0y"));
    assert!(!valid_clipboard("x\u{1b}[31m"));
    assert!(!valid_clipboard("x\u{85}y"));
    assert!(valid_clipboard("中文\t行\r\n"));
}

/// A coalesced trailing bell must still be delivered during shutdown; cancelling the worker cannot substitute for completing the batch.
///
/// @author kongweiguang
#[tokio::test]
async fn shutdown_drains_pending_bell_after_cooldown() {
    let (sender, mut receiver) = broadcast::channel(256);
    let publisher = HostSignalPublisher::new(sender);
    let session_id = SessionId::new();
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let publisher = publisher.clone();
        let session_id = session_id.clone();
        let stop = stop.clone();
        async move { publisher.run_bells(session_id, 0, stop).await }
    });
    publisher.publish_output(&session_id, 0, Vec::new(), 1);
    assert!(matches!(
        receiver.try_recv(),
        Ok(TerminalHostSignal::Bell { count: 1, .. })
    ));
    publisher.publish_output(&session_id, 0, Vec::new(), 2);
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("worker deadline")
        .expect("worker joined");
    assert_eq!(
        receiver.try_recv().expect("drained bell"),
        TerminalHostSignal::Bell {
            session_id,
            session_generation: 0,
            count: 2
        }
    );
}

/// Adjacent bells may coalesce, delivery still happens when silent, and cancellation ends the task.
///
/// @author kongweiguang
#[tokio::test]
async fn bells_are_coalesced_and_worker_stops() {
    let (sender, mut receiver) = broadcast::channel(256);
    let publisher = HostSignalPublisher::new(sender);
    let session_id = SessionId::new();
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let publisher = publisher.clone();
        let session_id = session_id.clone();
        let stop = stop.clone();
        async move { publisher.run_bells(session_id, 0, stop).await }
    });
    let first_started = tokio::time::Instant::now();
    publisher.publish_output(&session_id, 0, Vec::new(), 1);
    let signal = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("bell deadline")
        .expect("signal");
    assert_eq!(
        signal,
        TerminalHostSignal::Bell {
            session_id: session_id.clone(),
            session_generation: 0,
            count: 1
        }
    );
    publisher.publish_output(&session_id, 0, Vec::new(), 1);
    publisher.publish_output(&session_id, 0, Vec::new(), 2);
    let next = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("coalesced bell deadline")
        .expect("signal");
    assert_eq!(
        next,
        TerminalHostSignal::Bell {
            session_id,
            session_generation: 0,
            count: 3
        }
    );
    assert!(first_started.elapsed() >= Duration::from_millis(240));
    stop.cancel();
    worker.await.expect("worker joined");
}

/// Pending bells from a stale generation must not leak into a new generation after reconnect; closing the old worker must not consume new-generation counts.
///
/// @author kongweiguang
#[tokio::test]
async fn bell_generation_isolated_across_reconnect() {
    let (sender, mut receiver) = broadcast::channel(256);
    let publisher = HostSignalPublisher::new(sender);
    let session_id = SessionId::new();
    let stop_old = CancellationToken::new();
    let worker = tokio::spawn({
        let publisher = publisher.clone();
        let session_id = session_id.clone();
        let stop = stop_old.clone();
        async move { publisher.run_bells(session_id, 1, stop).await }
    });
    publisher.publish_output(&session_id, 1, Vec::new(), 1);
    publisher.publish_output(&session_id, 1, Vec::new(), 9);
    publisher.publish_output(&session_id, 2, Vec::new(), 2);
    assert_eq!(
        receiver.try_recv().expect("old bell"),
        TerminalHostSignal::Bell {
            session_id: session_id.clone(),
            session_generation: 1,
            count: 1
        }
    );
    assert_eq!(
        receiver.try_recv().expect("new bell"),
        TerminalHostSignal::Bell {
            session_id: session_id.clone(),
            session_generation: 2,
            count: 2
        }
    );
    stop_old.cancel();
    worker.await.expect("old worker joined");
    assert!(matches!(
        receiver.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

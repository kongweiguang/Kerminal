//! Conducted regression testing on the semantics of cancelation, lag, and channel closure in relation to queue wake-up subscriptions.
//!
//! @author kongweiguang

use kerminal_application::transfers::TransferQueueEvent;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

mod transfers {
    pub use kerminal_application::transfers::TransferQueueEvent;
}

#[path = "../src/transfers/subscription.rs"]
mod subscription;

/// A single change event will only trigger one activation.
#[tokio::test]
async fn event_wakes_subscription() {
    let (sender, mut receiver) = broadcast::channel(2);
    for event in [TransferQueueEvent::Changed, TransferQueueEvent::Cleared] {
        sender.send(event).expect("receiver exists");

        assert_eq!(
            subscription::receive_transfer_event(&mut receiver, &CancellationToken::new())
                .await
                .map(|_| ()),
            Some(()),
        );
    }
}

/// The broadcast lag still wakes up readers, prompting them to re-question the authoritative task snapshot.
#[tokio::test]
async fn lagged_receiver_is_prompted_to_reload_snapshot() {
    let (sender, mut receiver) = broadcast::channel(1);
    sender
        .send(TransferQueueEvent::Changed)
        .expect("receiver exists");
    sender
        .send(TransferQueueEvent::Changed)
        .expect("receiver exists");

    assert_eq!(
        subscription::receive_transfer_event(&mut receiver, &CancellationToken::new())
            .await
            .map(|_| ()),
        Some(()),
    );
}

/// Cleanup and frame loss must be distinguished from normal wake-ups, so that the UI can compensate for items that have been removed from the queue.
#[tokio::test]
async fn event_subscription_preserves_clear_and_reports_lag() {
    let (sender, mut receiver) = broadcast::channel(1);
    sender
        .send(TransferQueueEvent::Cleared)
        .expect("receiver exists");
    assert_eq!(
        subscription::receive_transfer_event(&mut receiver, &CancellationToken::new()).await,
        Some(TransferQueueEvent::Cleared),
    );
    sender
        .send(TransferQueueEvent::Changed)
        .expect("receiver exists");
    sender
        .send(TransferQueueEvent::Changed)
        .expect("receiver exists");
    assert_eq!(
        subscription::receive_transfer_event(&mut receiver, &CancellationToken::new()).await,
        Some(TransferQueueEvent::Resync),
    );
    assert_eq!(
        subscription::receive_transfer_event(&mut receiver, &CancellationToken::new()).await,
        Some(TransferQueueEvent::Changed),
    );
}

/// When the receiver is closed, it returns None. This differentiates it from situations where there are events or delays that cause the receiver to remain active.
#[tokio::test]
async fn closed_sender_ends_subscription() {
    let (sender, mut receiver) = broadcast::channel(1);
    drop(sender);

    assert_eq!(
        subscription::receive_transfer_event(&mut receiver, &CancellationToken::new())
            .await
            .map(|_| ()),
        None,
    );
}

/// Cancel should take precedence over queued events, ensuring that the panel does not continue consuming old wake-ups when it exits.
#[tokio::test]
async fn cancellation_wins_over_queued_event() {
    let (sender, mut receiver) = broadcast::channel(1);
    sender
        .send(TransferQueueEvent::Cleared)
        .expect("receiver exists");
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    assert_eq!(
        subscription::receive_transfer_event(&mut receiver, &cancellation)
            .await
            .map(|_| ()),
        None,
    );
}

/// The waiter only holds the cloned token. The original token on the test side remains intact until a cancel signal is sent after the startup process is completed.
#[tokio::test]
async fn cancellation_interrupts_idle_subscription() {
    let (_sender, mut receiver) = broadcast::channel::<TransferQueueEvent>(1);
    let cancellation = CancellationToken::new();
    let waiter_cancellation = cancellation.clone();
    let waiter = tokio::spawn(async move {
        subscription::receive_transfer_event(&mut receiver, &waiter_cancellation)
            .await
            .map(|_| ())
    });
    tokio::task::yield_now().await;
    cancellation.cancel();

    assert_eq!(waiter.await.expect("subscription does not panic"), None);
}

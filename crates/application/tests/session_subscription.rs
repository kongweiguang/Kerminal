//! The subscription to terminal changes can be canceled, and the sender can be observed. It will not be delivered repeatedly.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_application::AppError;
use kerminal_application::sessions::{SessionChange, SessionChangeKind, SessionSubscription};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The new changes are delivered as a one-time event, and it is confirmed that they will not be awakened again after being consumed.
///
/// @author kongweiguang
#[tokio::test]
async fn subscription_consumes_each_revision_once() {
    let (sender, receiver) = watch::channel(SessionChange {
        revision: 0,
        kind: SessionChangeKind::Lifecycle,
    });
    let mut subscription = SessionSubscription::from_receiver(receiver);
    let cancellation = CancellationToken::new();
    sender.send_replace(SessionChange {
        revision: 1,
        kind: SessionChangeKind::Output,
    });

    assert_eq!(
        subscription
            .recv(&cancellation)
            .await
            .expect("revision delivery"),
        Some(SessionChange {
            revision: 1,
            kind: SessionChangeKind::Output,
        }),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), subscription.recv(&cancellation),)
            .await
            .is_err(),
        "an already consumed revision must not be delivered twice",
    );
}

/// The subscriptions that are currently waiting to be canceled must be terminated immediately, without the need to send any new watch changes.
///
/// @author kongweiguang
#[tokio::test]
async fn cancellation_interrupts_idle_subscription() {
    let (_sender, receiver) = watch::channel(SessionChange {
        revision: 0,
        kind: SessionChangeKind::Lifecycle,
    });
    let mut subscription = SessionSubscription::from_receiver(receiver);
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    assert!(matches!(
        subscription.recv(&cancellation).await,
        Err(AppError::Cancelled { .. }),
    ));
}

/// After the sender exits, it will be indicated as `None` to indicate the end of the subscription, which is different from the case where the caller actively cancels it.
///
/// @author kongweiguang
#[tokio::test]
async fn closed_sender_ends_subscription() {
    let (sender, receiver) = watch::channel(SessionChange {
        revision: 0,
        kind: SessionChangeKind::Lifecycle,
    });
    let mut subscription = SessionSubscription::from_receiver(receiver);
    drop(sender);

    assert_eq!(
        subscription
            .recv(&CancellationToken::new())
            .await
            .expect("closed channel is not an infrastructure error"),
        None,
    );
}

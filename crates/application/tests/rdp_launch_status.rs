//! RDP startup status subscription contract testing.
//!
//! @author kongweiguang

use kerminal_application::{
    AppError,
    connections::rdp_launch_status::{
        RdpLaunchId, RdpLaunchStatus, RdpLaunchStatusMessage, RdpLaunchStatusSubscription,
    },
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The default identity used for startup cannot be a nil UUID. Instead, a unique V4 identity must be assigned for each instance.
/// @author kongweiguang
#[test]
fn default_launch_ids_are_fresh_v4_values() {
    let first = RdpLaunchId::default();
    let second = RdpLaunchId::default();

    assert_ne!(first, second);
    assert_eq!(first.as_uuid().get_version_num(), 4);
    assert_eq!(second.as_uuid().get_version_num(), 4);
}

/// The first read must be immediately applied to the current snapshot, to avoid missing results when the UI subscription lags behind the change in startup status.
#[tokio::test]
async fn first_receive_returns_current_status_without_waiting_for_change() {
    let launch_id = RdpLaunchId::new();
    let initial = RdpLaunchStatusMessage {
        launch_id,
        revision: 0,
        status: RdpLaunchStatus::Requested,
    };
    let (_sender, receiver) = watch::channel(initial);
    let subscription = RdpLaunchStatusSubscription::from_receiver(receiver);

    let received = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        subscription.recv(CancellationToken::new()),
    )
    .await
    .expect("首条状态应为当前值")
    .expect("状态通道应保持可读");

    assert_eq!(received, initial);
}

/// The watch only retains the latest state. Subscribers who arrive later should not be able to consume any outdated data or lose information related to the final state.
#[tokio::test]
async fn receive_returns_latest_terminal_status() {
    let launch_id = RdpLaunchId::new();
    let initial = RdpLaunchStatusMessage {
        launch_id,
        revision: 0,
        status: RdpLaunchStatus::Requested,
    };
    let (sender, receiver) = watch::channel(initial);
    let subscription = RdpLaunchStatusSubscription::from_receiver(receiver);
    let _ = subscription.recv(CancellationToken::new()).await.unwrap();

    let terminal = RdpLaunchStatusMessage {
        launch_id,
        revision: 1,
        status: RdpLaunchStatus::DelegatedToSystem,
    };
    sender.send_replace(terminal);

    assert_eq!(
        subscription.recv(CancellationToken::new()).await.unwrap(),
        terminal
    );
    assert_eq!(
        subscription.recv(CancellationToken::new()).await.unwrap(),
        terminal,
        "终态应保持可查询且不会变成客户端已关闭的推断"
    );
}

/// Canceling a UI watcher only ends the observation, but cannot quietly convert it to a successful or modified status.
#[tokio::test]
async fn cancellation_ends_waiting_subscription_with_cancelled_code() {
    let initial = RdpLaunchStatusMessage {
        launch_id: RdpLaunchId::new(),
        revision: 0,
        status: RdpLaunchStatus::Requested,
    };
    let (_sender, receiver) = watch::channel(initial);
    let subscription = RdpLaunchStatusSubscription::from_receiver(receiver);
    let _ = subscription.recv(CancellationToken::new()).await.unwrap();
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let error = subscription.recv(cancellation).await.unwrap_err();
    assert!(matches!(error, AppError::Cancelled { .. }));
}

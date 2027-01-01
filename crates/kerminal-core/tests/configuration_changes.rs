//! Test the cancellation of subscribed services, the recovery of lag, and the querying of read-only gate settings related to contracts.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_core::configuration_changes::{
    ConfigurationChangeEvent, ConfigurationChangeMessage, ConfigurationChangeRepository,
    ConfigurationChangeService,
};
use kerminal_core::model::preferences::{
    ConfigurationIssue, ConfigurationMode, ConfigurationRecoveryState,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct TestChangeRepository {
    sender: broadcast::Sender<ConfigurationChangeEvent>,
    recovery: ConfigurationRecoveryState,
}

impl ConfigurationChangeRepository for TestChangeRepository {
    /// Each subscriber obtains their own broadcast cursor, allowing for independent simulation of delays during testing.
    fn subscribe_changes(&self) -> broadcast::Receiver<ConfigurationChangeEvent> {
        self.sender.subscribe()
    }

    /// Return to the current test recovery state, without performing any file I/O operations.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        self.recovery.clone()
    }
}

/// Create a channel with a capacity of one, ensuring that continuous updates will trigger an observable lag state.
fn test_service() -> (
    ConfigurationChangeService,
    broadcast::Sender<ConfigurationChangeEvent>,
) {
    let (sender, _) = broadcast::channel(1);
    let repository = Arc::new(TestChangeRepository {
        sender: sender.clone(),
        recovery: ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadOnlyRecovery,
            issues: vec![ConfigurationIssue {
                relative_path: "settings.toml".to_owned(),
                kind: kerminal_core::model::preferences::ConfigurationIssueKind::MalformedToml,
                line: Some(2),
                column: Some(1),
            }],
        },
    });
    (ConfigurationChangeService::new(repository), sender)
}

/// Created a security configuration change event without any files involved in the update.
fn test_event() -> ConfigurationChangeEvent {
    ConfigurationChangeEvent {
        relative_paths: vec!["settings.toml".to_owned()],
        recovery_state: ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        },
        full_rescan_required: false,
    }
}

#[tokio::test]
/// After the page lifecycle token is canceled, the pending events' futures will be returned immediately, without relying on the global watcher to close them.
async fn cancellation_stops_a_pending_configuration_receive() {
    let (service, _) = test_service();
    let mut subscription = service.subscribe();
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    assert_eq!(
        subscription.recv(cancellation).await,
        ConfigurationChangeMessage::Cancelled
    );
}

#[tokio::test]
/// The broadcast queue has a significant latency issue, requiring an explicit full read operation. The recovered state can be retrieved from the shared service.
async fn lag_requests_rescan_and_exposes_current_recovery_state() {
    let (service, sender) = test_service();
    let mut subscription = service.subscribe();
    sender.send(test_event()).expect("发布首个配置事件");
    sender.send(test_event()).expect("发布第二个配置事件");

    assert_eq!(
        subscription.recv(CancellationToken::new()).await,
        ConfigurationChangeMessage::RescanRequired
    );
    assert_eq!(
        service.recovery_state().mode,
        ConfigurationMode::ReadOnlyRecovery
    );
}

//! Independent integration test auxiliary use cases for the RDP status directory.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{
    AppError, PublicErrorCode,
    connections::{
        RdpClientLifecycle,
        rdp_launch_status::{RdpLaunchStatus, RdpLaunchStatusService},
    },
};
use kerminal_infrastructure::connections::rdp::RdpLaunchStatusHub;

/// The delegating endpoint can only report whether the delegation is successful or failed. It is not allowed to manipulate the closed status of external clients.
#[tokio::test]
async fn delegated_client_cannot_publish_managed_closed_state() {
    let hub = Arc::new(RdpLaunchStatusHub::new(4, 4).unwrap());
    let (launch_id, reporter) = hub.register(RdpClientLifecycle::DelegatedToSystem).unwrap();

    let error = reporter.publish(RdpLaunchStatus::Closed).unwrap_err();
    assert!(matches!(error, AppError::Conflict { .. }));
    assert_eq!(
        hub.query(launch_id).unwrap().status,
        RdpLaunchStatus::Requested
    );
}

/// Registered UI watchers must receive notifications that the broker failed to respond promptly. Additionally, only stable error codes should be reported for these messages.
#[tokio::test]
async fn subscriber_observes_late_broker_failure_without_sensitive_details() {
    let hub = Arc::new(RdpLaunchStatusHub::new(4, 4).unwrap());
    let (launch_id, reporter) = hub.register(RdpClientLifecycle::DelegatedToSystem).unwrap();
    let subscription = hub.subscribe(launch_id).unwrap();

    assert_eq!(
        subscription
            .recv(tokio_util::sync::CancellationToken::new())
            .await
            .unwrap()
            .status,
        RdpLaunchStatus::Requested
    );
    reporter
        .publish(RdpLaunchStatus::Failed {
            code: PublicErrorCode::Infrastructure,
        })
        .unwrap();

    let message = subscription
        .recv(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(message.launch_id, launch_id);
    assert_eq!(
        message.status,
        RdpLaunchStatus::Failed {
            code: PublicErrorCode::Infrastructure,
        }
    );
}

/// The number of retained final states is limited. Requests that remain active will not be eliminated due to capacity constraints.
#[tokio::test]
async fn registry_evicts_oldest_terminal_and_preserves_active_launches() {
    let hub = Arc::new(RdpLaunchStatusHub::new(2, 1).unwrap());
    let (old_id, old_reporter) = hub.register(RdpClientLifecycle::ManagedProcess).unwrap();
    old_reporter.publish(RdpLaunchStatus::Closed).unwrap();
    let (active_id, _active_reporter) = hub.register(RdpClientLifecycle::ManagedProcess).unwrap();
    let (new_id, _new_reporter) = hub.register(RdpClientLifecycle::ManagedProcess).unwrap();

    assert!(matches!(hub.query(old_id), Err(AppError::NotFound { .. })));
    assert_eq!(
        hub.query(active_id).unwrap().status,
        RdpLaunchStatus::Requested
    );
    assert_eq!(
        hub.query(new_id).unwrap().status,
        RdpLaunchStatus::Requested
    );
}

/// When the number of directories reaches the maximum limit, new clients will be rejected to prevent situations where a directory has no owner, and related processes become invisible from observation.
#[test]
fn registry_rejects_new_launch_when_only_active_entries_remain() {
    let hub = Arc::new(RdpLaunchStatusHub::new(1, 1).unwrap());
    let _ = hub.register(RdpClientLifecycle::ManagedProcess).unwrap();

    assert!(matches!(
        hub.register(RdpClientLifecycle::ManagedProcess),
        Err(AppError::Conflict { .. })
    ));
}

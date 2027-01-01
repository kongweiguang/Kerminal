//! Testing the isolation of cancelation results for SSH connection pre-check requests that are delayed.
//!
//! @author kongweiguang

use tokio_util::sync::CancellationToken;

use super::ConnectionRequestEpoch;

/// The new request will cancel the old remote token, and the old generation can no longer issue challenges or initiate connections.
#[test]
fn starting_new_request_cancels_old_preflight_and_rejects_its_result() {
    let mut epoch = ConnectionRequestEpoch::new();
    let executor_token = CancellationToken::new();
    let (old_generation, old_request) = epoch.begin();
    let old_operation = old_request.bind_to(&executor_token);
    assert!(epoch.is_current(old_generation, &old_request));
    assert!(!old_operation.is_cancelled());

    let (new_generation, new_request) = epoch.begin();

    assert!(old_operation.is_cancelled());
    assert!(!epoch.is_current(old_generation, &old_request));
    assert!(epoch.is_current(new_generation, &new_request));
}

/// Canceling will also be reflected before a task starts; closing the application’s executor will also cancel any bound operation tokens.
#[test]
fn cancellation_before_bind_and_executor_shutdown_reach_operation() {
    let mut epoch = ConnectionRequestEpoch::new();
    let (cancelled_generation, cancelled_request) = epoch.begin();
    epoch.cancel();

    let executor_token = CancellationToken::new();
    let cancelled_operation = cancelled_request.bind_to(&executor_token);
    assert!(cancelled_operation.is_cancelled());
    assert!(!epoch.is_current(cancelled_generation, &cancelled_request));

    let (active_generation, active_request) = epoch.begin();
    let executor_token = CancellationToken::new();
    let active_operation = active_request.bind_to(&executor_token);
    executor_token.cancel();

    assert!(active_operation.is_cancelled());
    assert!(!epoch.is_current(active_generation, &active_request));
}

//! The asynchronous notifications of the lifecycle watcher are sorted by request ID and service generation.
//!
//! @author kongweiguang

use std::collections::HashMap;

use kerminal_core::model::{
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionLifecycle, SessionOwner},
};

use crate::root::terminal_open::{
    lifecycle_context_generation_is_current, lifecycle_context_request_is_current,
    lifecycle_retains_terminal_history, register_lifecycle_context_request,
};

/// Test whether the asynchronous notification system still maintains the same interface for the actual UI session owner.
///
/// @author kongweiguang
fn test_owner() -> SessionOwner {
    SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    }
}

/// After the restart is completed, neither of the previous “Running” or “Starting” entries will be able to preempt the new “Running” requests or cancel any newly established bindings.
///
/// @author kongweiguang
#[test]
fn delayed_lifecycle_results_are_fenced_by_restart_and_running_ticket() {
    let session_id = SessionId::new();
    let owner = test_owner();
    let mut request_generation = 0;
    let mut requests = HashMap::new();

    let old_running_ticket = register_lifecycle_context_request(
        &mut request_generation,
        &mut requests,
        session_id.clone(),
        owner.clone(),
    );
    let old_context_generation = 7;

    // When restarting, all previously running queries will be terminated. Note that some queries may still be executing asynchronously.
    requests.remove(&session_id);
    let starting_ticket = register_lifecycle_context_request(
        &mut request_generation,
        &mut requests,
        session_id.clone(),
        owner.clone(),
    );

    // Wait until the restart is complete, then disable the ongoing processes. Next, initiate new queries, and handle any newly detected running processes accordingly.
    requests.remove(&session_id);
    let current_service_generation = 8;
    let running_ticket = register_lifecycle_context_request(
        &mut request_generation,
        &mut requests,
        session_id.clone(),
        owner.clone(),
    );

    // Whether it’s Ok(Some), Ok(None), or Err, all of them pass through the same ticket gate before reaching the result branch. The old receipts don’t have the right to modify the handler/status settings.
    for _result_kind in ["context", "empty", "error"] {
        assert!(!lifecycle_context_request_is_current(
            requests.get(&session_id),
            old_running_ticket,
            &owner,
        ));
    }
    assert!(!lifecycle_context_request_is_current(
        requests.get(&session_id),
        starting_ticket,
        &owner,
    ));
    assert!(lifecycle_context_request_is_current(
        requests.get(&session_id),
        running_ticket,
        &owner,
    ));

    // The input bindings from the previous generation cannot be overwritten after a restart. If the system is just created and there are no existing observations yet, then the bindings can still be installed.
    assert!(!lifecycle_context_generation_is_current(
        old_context_generation,
        Some(current_service_generation),
    ));
    assert!(lifecycle_context_generation_is_current(
        current_service_generation,
        Some(current_service_generation),
    ));
    assert!(lifecycle_context_generation_is_current(1, None));
}

/// The output processing is only carried out for the current ticket. After the replacement, both the old acknowledgment and the old output markers will no longer be able to handle new requests.
///
/// @author kongweiguang
#[test]
fn newer_lifecycle_request_fences_the_initial_ready_ticket() {
    let session_id = SessionId::new();
    let owner = test_owner();
    let mut request_generation = 0;
    let mut requests = HashMap::new();

    let ready_ticket = register_lifecycle_context_request(
        &mut request_generation,
        &mut requests,
        session_id.clone(),
        owner.clone(),
    );
    assert!(lifecycle_context_request_is_current(
        requests.get(&session_id),
        ready_ticket,
        &owner,
    ));
    requests.get_mut(&session_id).unwrap().output_during_lookup = Some(true);

    let lifecycle_ticket = register_lifecycle_context_request(
        &mut request_generation,
        &mut requests,
        session_id.clone(),
        owner.clone(),
    );
    assert!(!lifecycle_context_request_is_current(
        requests.get(&session_id),
        ready_ticket,
        &owner,
    ));
    assert!(lifecycle_context_request_is_current(
        requests.get(&session_id),
        lifecycle_ticket,
        &owner,
    ));
    assert_eq!(requests[&session_id].output_during_lookup, Some(false));
}

/// The “Exited” and “Failed” states retain a read-only status. After entering the cleanup or final state, it is necessary to release any operational viewport bindings.
///
/// @author kongweiguang
#[test]
fn only_recoverable_ended_lifecycles_retain_terminal_history_binding() {
    assert!(lifecycle_retains_terminal_history(SessionLifecycle::Exited));
    assert!(lifecycle_retains_terminal_history(SessionLifecycle::Failed));
    for lifecycle in [
        SessionLifecycle::Starting,
        SessionLifecycle::Running,
        SessionLifecycle::Closing,
        SessionLifecycle::Closed,
    ] {
        assert!(!lifecycle_retains_terminal_history(lifecycle));
    }
}

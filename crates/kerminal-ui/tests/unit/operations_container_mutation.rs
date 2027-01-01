//! The status of checking the container operation receipt against the host list has returned.
//!
//! @author kongweiguang

use super::{ContainerMutationTracker, ContainerOperation, ContainerOperationOutcome};
use kerminal_core::model::{
    identity::HostId,
    operations::{
        ComposeAction, ComposeProjectTarget, ContainerAction, ContainerRuntime, ContainerTarget,
    },
};

/// Fix the identity of the host and container. Tests cannot rely on the actual container during operation.
///
/// @author kongweiguang
fn container_operation(host: &HostId) -> ContainerOperation {
    ContainerOperation::Container {
        target: ContainerTarget {
            host_id: Some(host.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: "fixture-container".to_owned(),
        },
        action: ContainerAction::Stop,
    }
}

/// Manual refreshes without a receipt cannot release the ongoing write operations in advance.
///
/// @author kongweiguang
#[test]
fn refresh_before_command_receipt_does_not_unlock_operation() {
    let host = HostId::new();
    let operation = container_operation(&host);
    let mut tracker = ContainerMutationTracker::default();
    assert!(tracker.begin(operation.clone()));
    let pre_receipt_read_verifies =
        tracker.needs_refresh(&Some(host.clone()), ContainerRuntime::Docker);
    assert!(!pre_receipt_read_verifies);
    assert!(
        tracker
            .finish_refresh(&Some(host.clone()), ContainerRuntime::Docker, true)
            .is_none()
    );
    assert!(tracker.blocks_scope(&Some(host.clone()), ContainerRuntime::Docker));
    assert!(!tracker.begin(operation));
}

/// Reads performed before the receipt is issued cannot be used as a verification snapshot for subsequent write operations, even if they are returned after the receipt has been issued.
///
/// @author kongweiguang
#[test]
fn read_started_before_receipt_cannot_verify_later_outcome() {
    let host = HostId::new();
    let operation = container_operation(&host);
    let mut tracker = ContainerMutationTracker::default();
    assert!(tracker.begin(operation.clone()));
    let old_read_verifies = tracker.needs_refresh(&Some(host.clone()), ContainerRuntime::Docker);
    tracker.complete(&operation, ContainerOperationOutcome::Applied);
    if old_read_verifies {
        tracker.finish_refresh(&Some(host.clone()), ContainerRuntime::Docker, true);
    }
    assert!(tracker.blocks_scope(&Some(host.clone()), ContainerRuntime::Docker));
    assert!(tracker.needs_refresh(&Some(host.clone()), ContainerRuntime::Docker));
    assert_eq!(
        tracker.finish_refresh(&Some(host.clone()), ContainerRuntime::Docker, true),
        Some((ContainerOperationOutcome::Applied, true))
    );
    assert!(!tracker.blocks_scope(&Some(host), ContainerRuntime::Docker));
}

/// For unknown results and failed refresh operations, the retry gate must be retained. Only after a successful read-back can the user decide what to do next.
///
/// @author kongweiguang
#[test]
fn unknown_outcome_stays_blocked_until_matching_refresh_succeeds() {
    let host = HostId::new();
    let other_host = HostId::new();
    let operation = container_operation(&host);
    let outcome = ContainerOperationOutcome::Unknown("unknown result".to_owned());
    let mut tracker = ContainerMutationTracker::default();
    assert!(tracker.begin(operation.clone()));
    tracker.complete(&operation, outcome.clone());
    assert!(
        tracker
            .finish_refresh(&Some(other_host), ContainerRuntime::Docker, true)
            .is_none()
    );
    assert_eq!(
        tracker.finish_refresh(&Some(host.clone()), ContainerRuntime::Docker, false),
        Some((outcome.clone(), false))
    );
    assert!(tracker.blocks_scope(&Some(host.clone()), ContainerRuntime::Docker));
    assert!(!tracker.begin(operation));
    assert_eq!(
        tracker.finish_refresh(&Some(host.clone()), ContainerRuntime::Docker, true),
        Some((outcome, true))
    );
    assert!(!tracker.blocks_scope(&Some(host), ContainerRuntime::Docker));
}

/// Projects with the same name use complete directories and configuration to display animations. Other hosts can independently retain the operations that need to be verified.
///
/// @author kongweiguang
#[test]
fn compose_feedback_and_busy_scope_keep_full_target_identity() {
    let host = HostId::new();
    let other_host = HostId::new();
    let target = ComposeProjectTarget {
        host_id: Some(host.clone()),
        runtime: ContainerRuntime::Docker,
        project: "demo".to_owned(),
        working_dir: "/srv/one".to_owned(),
        config_files: vec!["compose.yaml".to_owned()],
    };
    let mut other_project = target.clone();
    other_project.working_dir = "/srv/two".to_owned();
    let operation = ContainerOperation::Compose {
        target: target.clone(),
        action: ComposeAction::Down,
    };
    let mut tracker = ContainerMutationTracker::default();
    assert!(tracker.begin(operation.clone()));
    assert!(tracker.compose_loading(&target));
    assert!(tracker.compose_executing(&target));
    assert!(!tracker.compose_loading(&other_project));
    assert!(tracker.begin(container_operation(&other_host)));
    assert!(!tracker.begin(ContainerOperation::Compose {
        target: other_project,
        action: ComposeAction::Up
    }));
    tracker.complete(&operation, ContainerOperationOutcome::Applied);
    assert!(tracker.compose_loading(&target));
    assert!(!tracker.compose_executing(&target));
    assert_eq!(
        tracker.finish_refresh(&Some(host), ContainerRuntime::Docker, true),
        Some((ContainerOperationOutcome::Applied, true))
    );
    assert!(tracker.blocks_scope(&Some(other_host), ContainerRuntime::Docker));
}

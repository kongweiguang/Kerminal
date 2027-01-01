//! The agent confirms the ownership of the gate, as well as the attribution of busy gate operations and asynchronous notifications.
//!
//! @author kongweiguang

use super::{
    AgentArchiveConfirmationOwner, archive_confirmation_can_submit,
    archive_confirmation_should_close,
};
use kerminal_application::agents::AgentHistoryMode;
use kerminal_domain::{agents::AgentSessionScope, identity::AgentSessionId};

/// Fix the other context of the same session, and distinguish the confirmed boxes that were opened in sequence only through generation.
///
/// @author kongweiguang
fn owner(generation: u64) -> AgentArchiveConfirmationOwner {
    AgentArchiveConfirmationOwner {
        id: AgentSessionId::new(),
        expected_title: "Archive fixture".to_owned(),
        mode: AgentHistoryMode::All,
        scope: AgentSessionScope::Global,
        candidate: None,
        generation,
    }
}

/// Normal failures involving the same owner can still be explicitly retried. Duplicate clicks during submission will be rejected due to the shared busy state status.
///
/// @author kongweiguang
#[test]
fn archive_confirmation_retries_failures_but_blocks_while_busy() {
    let owner = owner(1);
    let mut current = Some(owner.clone());

    let close_after_failure = archive_confirmation_should_close(current.as_ref(), &owner, None);
    if close_after_failure {
        current = None;
    }

    assert!(!close_after_failure);
    assert_eq!(current.as_ref(), Some(&owner));
    assert!(!archive_confirmation_can_submit(
        current.as_ref(),
        &owner,
        true
    ));
    assert!(archive_confirmation_can_submit(
        current.as_ref(),
        &owner,
        false
    ));
}

/// The confirmation box can be closed only when the current generation receives Archived receipts for the same session.
///
/// @author kongweiguang
#[test]
fn archive_confirmation_closes_only_for_matching_archived_receipt() {
    let owner = owner(4);
    let other_id = AgentSessionId::new();

    assert!(archive_confirmation_should_close(
        Some(&owner),
        &owner,
        Some((&owner.id, true)),
    ));
    assert!(!archive_confirmation_should_close(
        Some(&owner),
        &owner,
        None
    ));
    assert!(!archive_confirmation_should_close(
        Some(&owner),
        &owner,
        Some((&owner.id, false)),
    ));
    assert!(!archive_confirmation_should_close(
        Some(&owner),
        &owner,
        Some((&other_id, true)),
    ));
}

/// The confirmation box for the late-old-generation session cannot be closed when the same session is opened later.
///
/// @author kongweiguang
#[test]
fn stale_confirmation_generation_cannot_close_a_new_dialog() {
    let submitted = owner(7);
    let mut current = submitted.clone();
    current.generation = 8;

    assert!(!archive_confirmation_can_submit(
        Some(&current),
        &submitted,
        false,
    ));
    assert!(!archive_confirmation_should_close(
        Some(&current),
        &submitted,
        Some((&submitted.id, true)),
    ));
}

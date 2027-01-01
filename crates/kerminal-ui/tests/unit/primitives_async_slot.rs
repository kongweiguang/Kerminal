//! Verify the generation of `RequestGate` and `AsyncSlot<T>`; cancel propagation and refresh without losing old values in the contract.
//!
//! @author kongweiguang

use super::{AsyncSlot, RequestGate};

/// To continuously send requests, it is necessary to cancel the old tokens and increment the generation number. Additionally, the success/failure callbacks for the old tickets must be rejected.
#[test]
fn request_gate_cancels_previous_and_rejects_stale_tickets() {
    let mut gate = RequestGate::new();
    let first = gate.begin();
    assert_eq!(first.generation(), 1);
    assert!(first.is_current(&gate));
    assert!(!first.is_cancelled());
    assert!(gate.has_active());

    let second = gate.begin();
    assert_eq!(second.generation(), 2);
    assert!(first.is_cancelled());
    assert!(!first.is_current(&gate));
    assert!(!gate.accepts(&first));
    assert!(second.is_current(&gate));

    gate.cancel();
    assert!(second.is_cancelled());
    assert!(!gate.has_active());
    assert!(!gate.matches(0));
    assert!(!gate.matches(second.generation()));
}

/// The previous readable results must be retained during the refresh process. `is_initial_loading()` is only true when there is no data available for the first time.
#[test]
fn async_slot_preserves_readable_value_while_refreshing_or_failing() {
    let mut slot = AsyncSlot::<Vec<u32>>::new();
    assert!(!slot.is_busy());
    assert!(!slot.is_initial_loading());

    let first = slot.begin();
    assert!(slot.is_initial_loading());
    assert!(!slot.is_refreshing());
    assert!(slot.finish_ok(&first, vec![1, 2, 3]));
    assert!(!slot.is_busy());
    assert!(slot.has_succeeded());
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));
    // The same bill has already been released. Any duplicate submission requests, whether successful or failed, must be rejected.
    assert!(!slot.finish_ok(&first, vec![4, 5, 6]));
    assert!(!slot.finish_err(&first, "duplicate"));
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));
    assert_eq!(slot.error(), None);

    let refresh = slot.begin();
    assert!(!slot.is_initial_loading());
    assert!(slot.is_refreshing());
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    let stale_result = slot.finish_ok(&first, vec![99]);
    assert!(!stale_result);
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    assert!(slot.finish_err(&refresh, "timeout"));
    assert!(!slot.is_busy());
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));
    assert_eq!(slot.error().map(|s| s.as_ref()), Some("timeout"));

    let cancelled = slot.begin();
    assert!(slot.finish_cancelled(&cancelled));
    assert!(!slot.finish_cancelled(&cancelled));
    assert!(!slot.is_busy());
    assert_eq!(slot.error(), None);
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    // Once the cloned tokens are directly canceled, the “finish_cancelled” status of the same generation still needs to be cleared from the “busy” state to prevent the interface from looping permanently.
    let externally_cancelled = slot.begin();
    externally_cancelled.clone_token().cancel();
    assert!(slot.finish_cancelled(&externally_cancelled));
    assert!(!slot.is_busy());
    assert_eq!(slot.error(), None);
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    // The busy status of the new request cannot be resolved until the old generation is canceled.
    let next = slot.begin();
    assert!(!slot.finish_cancelled(&externally_cancelled));
    assert!(slot.is_busy());
    assert!(slot.finish_cancelled(&next));
    assert!(!slot.is_busy());

    slot.clear();
    assert_eq!(slot.value(), None);
    assert!(!slot.has_succeeded());
}

/// When the host releases `RequestGate`, the in-transit tokens should be canceled immediately to prevent background tasks from continuing to remain pending.
#[test]
fn dropping_request_gate_cancels_active_token() {
    let token = {
        let mut gate = RequestGate::new();
        gate.begin().clone_token()
    };
    assert!(token.is_cancelled());
}

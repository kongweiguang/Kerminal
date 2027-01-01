//! CommandsView recommends a cancellation boundary for collaborative queries (based on the shared primitive `AsyncSlot<()>`).
//!
//! @author kongweiguang

use super::AsyncSlot;

/// When releasing all requests for a particular generation, it is necessary to notify the provider and clear the slots to prevent older generations from continuing to occupy resources.
#[test]
fn cancelling_owned_request_notifies_provider_and_releases_slot() {
    let mut slot: AsyncSlot<()> = AsyncSlot::new();
    let ticket = slot.begin();
    let provider = ticket.clone_token();

    slot.cancel();

    assert!(provider.is_cancelled());
    assert!(!slot.is_busy());
    assert!(!slot.finish_ok(&ticket, ()));
}

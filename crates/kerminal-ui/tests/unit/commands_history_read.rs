//! The lifecycle of waiting for historical searches, refreshing, and switching targets is returning to normal (based on the shared primitive `AsyncSlot<()>`).
//!
//! @author kongweiguang

use super::history_query::HistoryReadState;

/// Wait until the real task has received a confirmation before proceeding. Both successful and failed tasks will follow the same completion path, and retrying is allowed after that.
#[test]
fn history_read_completion_releases_busy_and_allows_retry() {
    let mut state = HistoryReadState::default();
    assert!(!state.is_busy());
    let first = state.begin();
    assert!(state.is_busy());
    assert!(state.finish_ok(&first, ()));
    assert!(!state.is_busy());
    assert!(!state.finish_ok(&first, ()));
    let retry = state.begin();
    assert_ne!(first.generation(), retry.generation());
    assert!(state.finish_ok(&retry, ()));
}

/// After the deletion, a refresh operation will replace the old search results. The old receipts will no longer prevent new requests from being processed or from being written to the old list.
#[test]
fn history_read_stale_completion_does_not_unlock_replacement() {
    let mut state = HistoryReadState::default();
    let old = state.begin();
    let new = state.begin();
    assert!(old.is_cancelled());
    assert!(!state.finish_ok(&old, ()));
    assert!(state.is_busy());
    assert!(!new.is_cancelled());
    assert!(state.finish_ok(&new, ()));
}

/// Canceling the deletion of old tasks and terminating notifications will clear the busy state, but the receipts for the old tasks cannot be restored.
#[test]
fn history_read_target_change_invalidates_and_cancels_old_request() {
    let mut state = HistoryReadState::default();
    let old = state.begin();
    state.cancel();
    assert!(old.is_cancelled());
    assert!(!state.is_busy());
    assert!(!state.finish_ok(&old, ()));
    let new = state.begin();
    assert!(!state.finish_ok(&old, ()));
    assert!(state.finish_ok(&new, ()));
}

/// All previously loaded historical versions should be removed from subsequent searches, to prevent old results from overwriting new ones.
#[test]
fn history_read_new_search_invalidates_full_panel_history_snapshot() {
    let mut state = HistoryReadState::default();
    state.cancel();
    let panel_generation = state.generation();
    let search = state.begin();
    assert_ne!(panel_generation, state.generation());
    assert!(state.finish_ok(&search, ()));
    assert_ne!(panel_generation, state.generation());
}

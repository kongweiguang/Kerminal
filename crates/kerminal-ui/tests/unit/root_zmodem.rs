//! The session identity for ZMODEM split pane interaction, as well as the cancel and regression of the gate, are processed.
//!
//! @author kongweiguang

use kerminal_application::sessions::{
    UiSessionBinding, ZmodemDirection, ZmodemPhase, ZmodemStatus,
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

use super::ZmodemUiState;

/// The real domain ID and generation together determine the ownership of the selector’s results.
fn binding() -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 1,
    }
}

/// Simplify the projection by retaining only those fields that affect cancelation and selection permissions, thereby avoiding testing dependencies on file I/O.
fn transfer(id: u64, phase: ZmodemPhase) -> ZmodemStatus {
    ZmodemStatus {
        id,
        direction: ZmodemDirection::Upload,
        phase,
        file_name: None,
        bytes: 0,
        total: None,
        completed: 0,
        error: None,
        save_directory: None,
    }
}

/// When the dialog box returns, it will re-check the generation, transmit the identity, and stage. The old results cannot be applied to the new connection.
#[test]
fn picker_result_requires_original_binding_transfer_and_phase() {
    let mut state = ZmodemUiState::default();
    let current = binding();
    let _ = state.update(
        current.clone(),
        Some(transfer(7, ZmodemPhase::WaitingForSelection)),
    );
    assert!(state.accepts_selection(&current, 7));
    assert!(!state.accepts_selection(&current, 8));
    let mut reconnected = current.clone();
    reconnected.session_generation += 1;
    assert!(!state.accepts_selection(&reconnected, 7));
    let _ = state.update(
        current.clone(),
        Some(transfer(7, ZmodemPhase::Transferring)),
    );
    assert!(!state.accepts_selection(&current, 7));
    let _ = state.update(
        reconnected.clone(),
        Some(transfer(8, ZmodemPhase::WaitingForSelection)),
    );
    let _ = state.update(current.clone(), None);
    assert!(state.accepts_selection(&reconnected, 8));
    assert!(!state.accepts_selection(&current, 7));
}

/// The “Enter” option is only available during the initial binding phase where a choice needs to be made. In subsequent stages, the terminal will continue to behave as it did in the initial phase.
#[test]
fn selection_shortcut_requires_waiting_original_binding() {
    let mut state = ZmodemUiState::default();
    let current = binding();
    assert_eq!(state.selection(&current), None);
    let _ = state.update(
        current.clone(),
        Some(transfer(7, ZmodemPhase::WaitingForSelection)),
    );
    assert_eq!(
        state.selection(&current),
        Some((7, ZmodemDirection::Upload))
    );
    let mut stale = current.clone();
    stale.session_generation += 1;
    assert_eq!(state.selection(&stale), None);
    let _ = state.update(
        current.clone(),
        Some(transfer(7, ZmodemPhase::Transferring)),
    );
    assert_eq!(state.selection(&current), None);
}

/// The dialog box can only be opened after it is released. Holding down the button, switching between split panes, or losing the release will not transfer the previous actions to the new target.
#[test]
fn enter_claim_survives_focus_change_and_fresh_press_clears_it() {
    let mut state = ZmodemUiState::default();
    let original = binding();
    let other = binding();
    let _ = state.update(
        original.clone(),
        Some(transfer(9, ZmodemPhase::WaitingForSelection)),
    );
    assert!(state.claim_enter(&original));
    assert!(state.enter_is_pending());
    assert_eq!(
        state.take_enter(),
        Some((original.clone(), 9, ZmodemDirection::Upload))
    );
    assert!(!state.enter_is_pending());
    assert!(state.claim_enter(&original));
    let _ = state.take_enter();
    assert!(!state.claim_enter(&other));
    assert!(!state.enter_is_pending());
    let _ = state.update(original.clone(), Some(transfer(9, ZmodemPhase::Cancelled)));
    assert!(!state.claim_enter(&original));
}

/// Windows can dismiss native dialog boxes; other platforms retain ongoing tasks until the system dialog box ends.
#[test]
fn stale_picker_lifetime_matches_platform_cancellation() {
    let mut state = ZmodemUiState::default();
    let current = binding();
    let key = (current.session_id.clone(), current.session_generation, 7);
    let _ = state.update(
        current.clone(),
        Some(transfer(7, ZmodemPhase::WaitingForSelection)),
    );
    state.pickers.insert(key.clone(), gpui_kit::Task::ready(()));
    let _ = state.update(current, Some(transfer(7, ZmodemPhase::Cancelled)));
    assert_eq!(
        state.pickers.contains_key(&key),
        !cfg!(target_os = "windows")
    );
}

/// The cancel button only takes effect during the selection or transmission phase. The success, failure, and reconnection states remain as they are with regular keyboard operations.
#[test]
fn cancellation_keyboard_gate_only_claims_active_transfer() {
    let mut state = ZmodemUiState::default();
    let current = binding();
    assert_eq!(state.cancellable_id(&current), None);
    for phase in [ZmodemPhase::WaitingForSelection, ZmodemPhase::Transferring] {
        let _ = state.update(current.clone(), Some(transfer(7, phase)));
        assert_eq!(state.cancellable_id(&current), Some(7));
    }
    for phase in [
        ZmodemPhase::Cancelling,
        ZmodemPhase::Finished,
        ZmodemPhase::Cancelled,
        ZmodemPhase::Failed,
        ZmodemPhase::NeedsReconnect,
    ] {
        let _ = state.update(current.clone(), Some(transfer(7, phase)));
        assert_eq!(state.cancellable_id(&current), None);
    }
}

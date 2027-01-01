//! The last key pressed during the quick selection process must be confirmed by both the engine and the current interface.
//!
//! @author kongweiguang

use super::*;
use crate::root::copy_test_frames::frame;
use kerminal_application::AppError;
use kerminal_domain::{identity::SessionId, sessions::SessionOwner};

/// Even if the UI still displays the old frame, the copy operation cannot be performed if the engine fails to recheck it. Similarly, changes to the viewport or reconnection during the callback process also prevent the copy operation from happening.
#[test]
fn delayed_engine_or_projection_change_rejects_quick_copy() {
    let captured = frame(SessionId::new(), Default::default());
    let binding = UiSessionBinding {
        session_id: captured.session_id.clone(),
        session_generation: 3,
        owner: SessionOwner::Mcp,
    };
    let state = QuickSelectState {
        binding: binding.clone(),
        captured: captured.clone(),
        verification: None,
        matches: Arc::from([]),
        prefix: String::new(),
    };
    assert!(state.can_commit(Some(&binding), Some(&captured), Ok(())));
    assert!(!state.can_commit(
        Some(&binding),
        Some(&captured),
        Err(AppError::conflict("引擎已更新"))
    ));
    let mut advanced = captured.clone();
    advanced.revision += 1;
    assert!(!state.can_commit(Some(&binding), Some(&advanced), Ok(())));
    let mut scrolled = captured.clone();
    scrolled.scrollback_offset += 1;
    assert!(!state.can_commit(Some(&binding), Some(&scrolled), Ok(())));
    let reconnected = UiSessionBinding {
        session_generation: 4,
        ..binding
    };
    assert!(!state.can_commit(Some(&reconnected), Some(&captured), Ok(())));
}

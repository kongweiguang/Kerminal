//! Contract tests for window close policy and platform state.
//!
//! @author kongweiguang

use kerminal_application::platform::window_state::{ClosePolicy, close_policy};

/// A normal window close only degrades to hiding when the system tray was actually installed.
#[test]
fn ordinary_close_hides_only_with_an_installed_tray_owner() {
    assert_eq!(close_policy(true), ClosePolicy::HideToTray);
    assert_eq!(close_policy(false), ClosePolicy::RequestQuit);
}

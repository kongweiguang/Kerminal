//! The clipboard of the host signal, gate, visual alert, and generation have regressed.
//!
//! @author kongweiguang

use std::collections::HashMap;

use kerminal_application::preferences::SettingsSnapshot;
use kerminal_domain::identity::SessionId;

use super::{allows_clipboard_write, expire_visual_bell};

/// It should be noted that when the setting is disabled, users are not assumed to have given consent. Even after the setting is explicitly disabled, OSC 52 still cannot be processed.
///
/// @author kongweiguang
#[test]
fn clipboard_write_requires_loaded_enabled_settings() {
    assert!(!allows_clipboard_write(None));
    let mut settings = SettingsSnapshot::default();
    settings.terminal.osc52_clipboard_write = false;
    assert!(!allows_clipboard_write(Some(&settings)));
    settings.terminal.osc52_clipboard_write = true;
    assert!(allows_clipboard_write(Some(&settings)));
}

/// The new generation covers the same session as the old generation. The old timer cannot delete it, and it does not affect other sessions.
///
/// @author kongweiguang
#[test]
fn old_bell_timer_cannot_clear_newer_bell() {
    let first = SessionId::new();
    let second = SessionId::new();
    let mut bells = HashMap::from([(first.clone(), 2), (second.clone(), 1)]);
    assert!(!expire_visual_bell(&mut bells, &first, 1));
    assert_eq!(bells.get(&first), Some(&2));
    assert!(expire_visual_bell(&mut bells, &first, 2));
    assert_eq!(bells.get(&second), Some(&1));
}

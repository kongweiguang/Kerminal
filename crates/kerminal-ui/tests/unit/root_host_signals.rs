//! 宿主信号的剪贴板门禁和视觉响铃代次回归。
//!
//! @author kongweiguang

use std::collections::HashMap;

use kerminal_application::preferences::SettingsSnapshot;
use kerminal_domain::identity::SessionId;

use super::{allows_clipboard_write, expire_visual_bell};

/// 设置未加载时不能假定用户同意，显式关闭后也不得处理 OSC 52。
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

/// 新响铃覆盖同一会话的旧代次，旧计时器不能删除它，也不影响其他会话。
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

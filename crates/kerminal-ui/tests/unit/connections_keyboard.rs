//! Quick save operations should not interrupt ongoing text editing or nested editing tasks.
//!
//! @author kongweiguang

use super::shortcut_may_save;

/// Saving must be triggered by a single clear button press; text editing takes precedence over input in the top popover layer.
/// @author kongweiguang
#[test]
fn save_shortcut_respects_text_and_nested_owners() {
    assert!(shortcut_may_save(false, false, false, false));
    assert!(!shortcut_may_save(true, false, false, false));
    assert!(!shortcut_may_save(false, true, false, false));
    assert!(!shortcut_may_save(false, false, true, false));
    assert!(!shortcut_may_save(false, false, false, true));
}

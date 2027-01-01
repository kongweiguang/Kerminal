//! RDP keyboard capture must only apply to real focus paths and respect modals and input fields.
//!
//! @author kongweiguang

use super::{KeybindingFocusScope, classify_focus_scope};
use gpui_kit::KeyContext;

/// The capture path takes precedence over the workspace; when not captured, normal workspace shortcuts apply.
#[test]
fn rdp_captured_focus_scope_follows_canvas_context() {
    let context = |text| KeyContext::parse(text).expect("context");
    let captured = vec![context("KerminalWorkspace"), context("KerminalRdpCaptured")];
    assert_eq!(
        classify_focus_scope(&captured, false),
        KeybindingFocusScope::RdpCaptured
    );
    assert_eq!(
        classify_focus_scope(&captured, true),
        KeybindingFocusScope::Modal
    );
    assert_eq!(
        classify_focus_scope(&[context("KerminalWorkspace")], false),
        KeybindingFocusScope::Workspace
    );
    assert_eq!(
        classify_focus_scope(&[context("KerminalRdpCaptured"), context("Input")], false),
        KeybindingFocusScope::Editor
    );
}

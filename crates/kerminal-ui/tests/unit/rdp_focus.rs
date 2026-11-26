//! RDP 键盘捕获必须只作用于真实焦点路径，并尊重模态与输入框。
//!
//! @author kongweiguang

use super::{KeybindingFocusScope, classify_focus_scope};
use gpui_kit::KeyContext;

/// 捕获路径优先于工作区；未捕获时沿用普通工作区快捷键。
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

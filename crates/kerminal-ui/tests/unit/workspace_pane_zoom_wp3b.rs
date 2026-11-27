//! 临时分屏放大必须跟随真实布局并在目标失效时自动解除。
//!
//! @author kongweiguang

use super::{PaneId, SplitDirection, TerminalLayoutNode, zoom_for_projection};

/// 关闭被放大叶子、仅剩一个分屏或进入候选测量时不能保留过期放大状态。
///
/// @author kongweiguang
#[test]
fn zoom_tracks_focus_and_exits_for_removed_or_single_pane() {
    let a = PaneId::new();
    let b = PaneId::new();
    let c = PaneId::new();
    let layout = TerminalLayoutNode::pane(a.clone())
        .split_pane(&a, b.clone(), SplitDirection::Horizontal, "first", false)
        .expect("有效的双分屏")
        .split_pane(&b, c.clone(), SplitDirection::Vertical, "second", false)
        .expect("有效的嵌套分屏");
    assert_eq!(
        zoom_for_projection(Some(&a), &layout, &b, false),
        Some(b.clone())
    );
    assert_eq!(zoom_for_projection(Some(&a), &layout, &a, true), None);
    let without_a = TerminalLayoutNode::pane(b.clone())
        .split_pane(&b, c.clone(), SplitDirection::Vertical, "second", false)
        .expect("有效的剩余分屏");
    assert_eq!(zoom_for_projection(Some(&a), &without_a, &b, false), None);
    assert_eq!(
        zoom_for_projection(Some(&b), &TerminalLayoutNode::pane(b.clone()), &b, false),
        None
    );
    assert_eq!(zoom_for_projection(None, &layout, &a, false), None);
}

//! The temporary split pane zoom must follow the real layout and automatically disables itself when the target becomes invalid.
//!
//! @author kongweiguang

use super::{PaneId, SplitDirection, TerminalLayoutNode, zoom_for_projection};

/// The enlarged state cannot be retained when the enlarged leaf is closed, only one split pane remains, or when entering a candidate measurement.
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

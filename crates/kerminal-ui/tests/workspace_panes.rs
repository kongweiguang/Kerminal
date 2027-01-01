//! The external contract test with the split pane view ratio mapping does not launch any windows or engage terminal sessions.
//!
//! @author kongweiguang

use gpui_kit::px;
use kerminal_ui::features::workspace_panes::normalize_child_sizes;

/// The dragged dimensions must be normalized based on the stable child ID. The layout ratio cannot depend on the sorting of the mapping container.
#[test]
fn resize_sizes_keep_stable_child_identity_and_normalize_to_one() {
    let child_ids = vec![
        "pane-a".to_owned(),
        "split-b".to_owned(),
        "pane-c".to_owned(),
    ];
    let sizes = normalize_child_sizes(&child_ids, &[px(100.), px(300.), px(600.)])
        .expect("三项正尺寸应生成可持久化比例");

    assert!((sizes["pane-a"] - 0.1).abs() < 1e-9);
    assert!((sizes["split-b"] - 0.3).abs() < 1e-9);
    assert!((sizes["pane-c"] - 0.6).abs() < 1e-9);
    assert!((sizes.values().sum::<f64>() - 1.0).abs() < 1e-9);
}

/// Unlayouted keys, duplicate keys, or keys with infinite dimensions cannot be placed within the persistent layout, to avoid creating irrecoverable splits.
#[test]
fn resize_sizes_reject_invalid_snapshots() {
    let ids = vec!["pane-a".to_owned(), "pane-b".to_owned()];
    assert!(normalize_child_sizes(&ids, &[px(100.)]).is_none());
    assert!(normalize_child_sizes(&ids, &[px(0.), px(200.)]).is_none());
    assert!(normalize_child_sizes(&ids, &[px(f32::INFINITY), px(200.)]).is_none());

    let duplicate_ids = vec!["same".to_owned(), "same".to_owned()];
    assert!(normalize_child_sizes(&duplicate_ids, &[px(100.), px(200.)]).is_none());
}

//! 验证 `VirtualCollectionModel` 万级数据过滤、稳定主键选择、键盘导航与无抖动刷新契约。
//!
//! @author kongweiguang

use gpui_kit::SharedString;

use super::VirtualCollectionModel;

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestRow {
    id: SharedString,
    name: String,
}

fn make_model() -> VirtualCollectionModel<TestRow> {
    VirtualCollectionModel::new(
        |row: &TestRow| row.id.clone(),
        |row: &TestRow, query: &str| row.name.to_lowercase().contains(query),
    )
}

/// 10,000 行增量收窄过滤、清除筛选与刷新均须保持稳定 `selected_key`。
#[test]
fn virtual_collection_filters_10k_rows_and_preserves_selection() {
    let mut model = make_model();
    let rows: Vec<TestRow> = (0..10_000)
        .map(|ix| TestRow {
            id: SharedString::from(format!("row-{ix}")),
            name: if ix % 10 == 0 {
                format!("prod-node-{ix:04}")
            } else {
                format!("dev-box-{ix:04}")
            },
        })
        .collect();
    model.set_rows(rows.clone());
    assert_eq!(model.total_len(), 10_000);
    assert_eq!(model.visible_len(), 10_000);

    // 选中第 500 条（prod-node-0500）
    assert!(model.select_key(Some(SharedString::from("row-500"))));
    assert_eq!(model.selected_visible_index(), Some(500));

    // 收窄过滤：只剩 prod-node-*（1,000 条），row-500 仍在其中且索引应重定位到 50
    model.set_query("prod");
    assert_eq!(model.visible_len(), 1_000);
    assert_eq!(model.selected_key().map(|s| s.as_ref()), Some("row-500"));
    assert_eq!(model.selected_visible_index(), Some(50));

    // 再次增量收窄：匹配 "prod-node-050"
    model.set_query("prod-node-050");
    assert_eq!(model.visible_len(), 1);
    assert_eq!(model.selected_visible_index(), Some(0));

    // 无匹配态识别
    model.set_query("no-such-host-xyz");
    assert_eq!(model.visible_len(), 0);
    assert!(model.is_no_match());
    assert_eq!(model.selected_visible_index(), None);

    // 清除查询恢复全量且主键选中仍在
    model.clear_query();
    assert!(!model.is_no_match());
    assert_eq!(model.visible_len(), 10_000);
    assert_eq!(model.selected_visible_index(), Some(500));

    // 刷新期间保持已有数据，`is_initial_loading()` 必须为 false
    model.set_busy(true);
    assert!(!model.is_initial_loading());
    assert!(model.is_refreshing());
    model.set_rows(rows);
    model.set_busy(false);
    assert_eq!(model.selected_visible_index(), Some(500));
}

/// 键盘移动、首尾跳转与边界夹紧行为正确。
#[test]
fn virtual_collection_keyboard_navigation_clamps_bounds() {
    let mut model = make_model();
    model.set_rows(
        (0..5)
            .map(|ix| TestRow {
                id: SharedString::from(format!("k-{ix}")),
                name: format!("item-{ix}"),
            })
            .collect(),
    );

    assert!(model.move_selection(1));
    assert_eq!(model.selected_visible_index(), Some(0));
    assert!(model.move_selection(100));
    assert_eq!(model.selected_visible_index(), Some(4));
    assert!(!model.move_selection(1));
    assert!(model.select_first());
    assert_eq!(model.selected_visible_index(), Some(0));
    assert!(model.select_last());
    assert_eq!(model.selected_visible_index(), Some(4));
    assert!(model.move_selection(-2));
    assert_eq!(model.selected_visible_index(), Some(2));
}

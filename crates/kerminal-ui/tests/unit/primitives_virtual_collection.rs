//! Verify the contract regarding ten-thousand-level data filtering, stable primary key selection, keyboard navigation, and jitter-free refreshing.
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

/// For 10,000 rows, the filtering and sorting processes must remain stable during incremental updates, as well as during the removal of filtered records and refreshes `selected_key`.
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

    // Selected item number 500 (prod-node-0500).
    assert!(model.select_key(Some(SharedString::from("row-500"))));
    assert_eq!(model.selected_visible_index(), Some(500));

    // Narrowed filter results: Only entries starting with prod-node-* are displayed (1,000 items). Entries starting with row-500 are still included in the results, and their indexes should be re-indexed to position 50.
    model.set_query("prod");
    assert_eq!(model.visible_len(), 1_000);
    assert_eq!(model.selected_key().map(|s| s.as_ref()), Some("row-500"));
    assert_eq!(model.selected_visible_index(), Some(50));

    // Further narrowing down the list: Only those with the name “prod-node-050” will be included.
    model.set_query("prod-node-050");
    assert_eq!(model.visible_len(), 1);
    assert_eq!(model.selected_visible_index(), Some(0));

    // Unmatched state identification
    model.set_query("no-such-host-xyz");
    assert_eq!(model.visible_len(), 0);
    assert!(model.is_no_match());
    assert_eq!(model.selected_visible_index(), None);

    // Query has been cleared, all data has been restored, and the selected primary key is still valid.
    model.clear_query();
    assert!(!model.is_no_match());
    assert_eq!(model.visible_len(), 10_000);
    assert_eq!(model.selected_visible_index(), Some(500));

    // The existing data should be retained during the refresh process. `is_initial_loading()` must be set to false.
    model.set_busy(true);
    assert!(!model.is_initial_loading());
    assert!(model.is_refreshing());
    model.set_rows(rows);
    model.set_busy(false);
    assert_eq!(model.selected_visible_index(), Some(500));
}

/// The keyboard movement, forward/backward navigation, and boundary clamping behaviors are functioning correctly.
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

//! The native collections are selected based on stable business keys, and serve as the source for pagination queries in RPC requests.
//!
//! @author kongweiguang

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use gpui_kit::{AppContext as _, TestAppContext};
use kerminal_plugin_protocol::native::parse_native_view;
use serde_json::{Value, json};

use super::{NativeCollection, activation_action, inline_rows, resolve_binding, row_key};
use crate::plugins::external::{renderer::NativeCollectionConfig, state::ViewState};

/// A collection node is created using the real protocol parser. The test data will not bypass the validation checks related to view fields.
fn node_from(source: &str) -> kerminal_plugin_protocol::native::NativeNode {
    parse_native_view(source.as_bytes())
        .expect("test native view must validate")
        .root
}

/// Collection data is retrieved using the parent key path. Objects that are missing or not arrays at all will not be considered for processing by the plugin.
#[test]
fn resolves_inline_rows_from_declared_binding() {
    let node = node_from(
        r#"{"schema":1,"data":{"panel":{"rows":[{"id":"a"}]}},"root":{"type":"list","key":"id","title":"name","items":"$panel.rows"}}"#,
    );
    let data = json!({"panel":{"rows":[{"id":"a"}]}});
    assert_eq!(inline_rows(&data, &node), vec![json!({"id":"a"})]);
    assert!(resolve_binding(&json!({"panel": 4}), "$panel.rows").is_none());
}

/// The menu and the activated identity are derived from real node types. Any changes in the order of the items on the menu will not affect the selected key.
#[test]
fn uses_stable_item_keys_and_declared_activation_action() {
    let node = node_from(
        r#"{"schema":1,"root":{"type":"table","items":"$rows","key":"record_id","columns":[{"key":"name","title":"Name"}],"on_activate":"open"}}"#,
    );
    let first = json!({"record_id":"record-b","name":"Second"});
    let second = json!({"record_id":"record-a","name":"First"});
    assert_eq!(row_key(&first, &node).as_deref(), Some("record-b"));
    assert_eq!(row_key(&second, &node).as_deref(), Some("record-a"));
    assert_eq!(activation_action(&node), Some("open"));
}

/// RPC projects and reuses the PageRow coordinates of ViewState. It’s a reliable choice for situations where regular data patches do not need to clear the pagination rows.
#[gpui_kit::test]
fn applies_rpc_pages_and_preserves_selection_on_data_sync(app: &mut TestAppContext) {
    let node = node_from(
        r#"{"schema":1,"root":{"id":"records","type":"list","key":"id","title":"name","source":"rpc"}}"#,
    );
    let config = NativeCollectionConfig {
        node_key: "records".to_owned(),
        node,
        data: json!({}),
        translations: BTreeMap::new(),
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let collection = cx.new(|cx| NativeCollection::new(config, window, cx));
        *mounted.borrow_mut() = Some(collection.clone());
        gpui_kit::base::Root::new(collection, window, cx)
    });
    let entity = slot.borrow_mut().take().expect("collection mounted");
    let mut state = ViewState::new(json!({}), 1);
    state.queue_page("records", 30..32).expect("page range");
    let ticket = state
        .take_page_requests("records")
        .expect("request tickets")
        .pop()
        .expect("one ticket");
    state
        .finish_page(
            &ticket,
            80,
            vec![
                json!({"id":"r30","name":"Row 30"}),
                json!({"id":"r31","name":"Row 31"}),
            ],
        )
        .expect("valid page");
    let rows = state.page_rows("records").to_vec();
    visual.update(|_, cx| {
        let active_query = entity.read(cx).query();
        entity.update(cx, |collection, cx| {
            collection.apply_page(&active_query, &rows, 80, cx);
            collection.selected.insert("r30".to_owned());
            collection.apply_data(json!({"patch": true}), cx);
        });
        let collection = entity.read(cx);
        let (_, page) = collection
            .pages
            .iter()
            .find(|(query, _)| query == &active_query)
            .expect("active page applied");
        assert_eq!(page.total, 80);
        assert_eq!(
            page.rows.get(&30),
            Some(&json!({"id":"r30","name":"Row 30"}))
        );
        assert!(collection.selected.contains("r30"));
    });
}

/// The translation mappings are stored in a localized manner. Undeclared tags remain in their original form, making it easy to locate missing resources.
#[test]
fn localizes_declared_collection_labels() {
    let node = node_from(
        r#"{"schema":1,"root":{"type":"table","items":"$rows","key":"id","columns":[{"key":"name","title":"%title%"}]}}"#,
    );
    let collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "rows".to_owned(),
        node,
        data: Value::Null,
        translations: BTreeMap::from([("title".to_owned(), "记录".to_owned())]),
    });
    let kerminal_plugin_protocol::native::NativeNodeKind::Table { columns, .. } =
        &collection.config.node.kind
    else {
        panic!("expected table");
    };
    assert_eq!(collection.localized(&columns[0].title), "记录");
    assert_eq!(collection.localized("%missing%"), "%missing%");
}

/// Long-distance travel does not allow permanent accumulation of viewed rows. This limitation only affects the data cache, while the business selection and source coordinates remain stable.
#[test]
fn rpc_cache_budget_preserves_viewport_new_page_and_stable_selection() {
    use std::rc::Rc;
    let node = node_from(
        r#"{"schema":1,"root":{"id":"rows","type":"list","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "rows".into(),
        node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    let query = collection.query();
    collection.visible = 10..30;
    collection.selected.insert("r4000".into());
    for start in (0..20_000).step_by(100) {
        if collection.pages.is_empty() {
            collection.pages.push((
                query.clone(),
                super::CachedPage {
                    total: 100_000,
                    rows: Rc::new(BTreeMap::new()),
                },
            ));
        }
        let page = &mut collection.pages[0].1;
        for index in start..start + 100 {
            Rc::make_mut(&mut page.rows).insert(
                index,
                json!({"id":format!("r{index}"),"name":format!("Row {index}")}),
            );
        }
        collection.trim_cached_rows(&query, start..start + 100);
        assert!(
            collection
                .pages
                .iter()
                .map(|(_, page)| page.rows.len())
                .sum::<usize>()
                <= super::MAX_CACHED_ROWS
        );
        assert!((start..start + 100).all(|index| collection.pages[0].1.rows.contains_key(&index)));
    }
    let (total, rows) = collection.rows_for(&query);
    assert_eq!(total, 100_000);
    assert!((10..30).all(|index| rows.contains_key(&index)));
    assert!(!rows.contains_key(&4000));
    assert!(collection.selected.contains("r4000"));
    assert_eq!(
        row_key(rows.get(&19_999).unwrap(), &collection.config.node).as_deref(),
        Some("r19999")
    );
}

/// The JSON data of the parent row can be discarded, but the lightweight structure metadata must
/// still retain the subtree slots and the stable rolling length. The RPC node ID should match the
/// query target to prevent invalid samples from being rejected by the protocol before the cache
/// assertion is completed.
#[test]
fn cache_budget_is_shared_across_queries_and_protects_expanded_ancestors() {
    use std::rc::Rc;
    let node = node_from(
        r#"{"schema":1,"root":{"id":"tree","type":"tree","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "tree".into(),
        node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    let root = collection.query();
    let child = super::CollectionQuery {
        parent_key: Some("expanded".into()),
        sort: None,
    };
    collection.expanded.insert("expanded".into());
    collection.pages = vec![
        (root.clone(), super::CachedPage { total:5000, rows:Rc::new((0..5000).map(|index| (index, json!({"id": if index == 4999 { "expanded".into() } else { format!("root-{index}") }, "has_children":true}))).collect()) }),
        (child.clone(), super::CachedPage { total:5000, rows:Rc::new((0..5000).map(|index| (index, json!({"id":format!("child-{index}")}))).collect()) }),
    ];
    collection.trim_cached_rows(&child, 4900..5000);
    assert!(
        collection
            .pages
            .iter()
            .map(|(_, page)| page.rows.len())
            .sum::<usize>()
            <= super::MAX_CACHED_ROWS
    );
    assert_eq!(collection.pages[0].1.total, 5000);
    assert!(!collection.pages[0].1.rows.contains_key(&4999));
    assert_eq!(
        collection.tree_positions[&root]
            .get(&4999)
            .map(String::as_str),
        Some("expanded")
    );
    assert_eq!(collection.flatten_tree().len(), 10_000);
    assert!((4900..5000).all(|index| collection.pages[1].1.rows.contains_key(&index)));
}

/// The frames are drawn with the same RPC JSON snapshot. Any subsequent page updates cannot reverse the changes made to the captured data.
#[test]
fn rpc_render_snapshots_share_storage_until_page_mutation() {
    let node = node_from(
        r#"{"schema":1,"root":{"id":"rows","type":"list","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "rows".into(),
        node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    let query = collection.query();
    collection.pages.push((
        query.clone(),
        super::CachedPage {
            total: 100_000,
            rows: Rc::new(BTreeMap::from([(42, json!({"id":"stable","name":"old"}))])),
        },
    ));
    let (_, first) = collection.rows_for(&query);
    let (_, second) = collection.rows_for(&query);
    assert!(Rc::ptr_eq(&first, &second));
    Rc::make_mut(&mut collection.pages[0].1.rows).insert(42, json!({"id":"stable","name":"new"}));
    let (_, latest) = collection.rows_for(&query);
    assert!(!Rc::ptr_eq(&first, &latest));
    assert_eq!(first[&42]["name"], json!("old"));
    assert_eq!(latest[&42]["name"], json!("new"));
    assert_eq!(
        row_key(&latest[&42], &collection.config.node).as_deref(),
        Some("stable")
    );
}

/// The 100,000 lines of fixed size are only recreated when the number of lines or the actual line height changes. For ordinary frames, the same allocation is reused.
#[test]
fn fixed_row_geometry_reuses_allocation_until_count_or_height_changes() {
    let node = node_from(
        r#"{"schema":1,"root":{"id":"rows","type":"list","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "rows".into(),
        node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    let first = collection.row_sizes(100_000, gpui_kit::px(40.));
    for _ in 0..10 {
        assert!(Rc::ptr_eq(
            &first,
            &collection.row_sizes(100_000, gpui_kit::px(40.))
        ));
    }
    let scaled = collection.row_sizes(100_000, gpui_kit::px(50.));
    assert!(!Rc::ptr_eq(&first, &scaled));
    assert_eq!(scaled[99_999].height, gpui_kit::px(50.));
    assert_eq!(first[99_999].height, gpui_kit::px(40.));
    let shrunk = collection.row_sizes(100, gpui_kit::px(50.));
    assert_eq!(shrunk.len(), 100);
    assert!(!Rc::ptr_eq(&scaled, &shrunk));
}

/// When both leaf rows of the two parent queries are visible at the same time, the pagination
/// feedback message should not only protect the results of the last query and discard the rows from
/// the other subtree. The RPC node ID must match the target of the pagination operation, to ensure
/// that tests actually cover real-world pagination scenarios, rather than triggering protocol
/// failures prematurely.
#[gpui_kit::test]
fn tree_cache_eviction_preserves_all_visible_parent_query_ranges(app: &mut TestAppContext) {
    use gpui_kit::component::ActiveTheme as _;
    let node = node_from(
        r#"{"schema":1,"root":{"id":"tree","type":"tree","source":"rpc","key":"id","title":"name"}}"#,
    );
    let config = NativeCollectionConfig {
        node_key: "tree".into(),
        node: node.clone(),
        data: Value::Null,
        translations: BTreeMap::new(),
    };
    app.update(crate::init);
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let collection = cx.new(|cx| NativeCollection::new(config, window, cx));
        *mounted.borrow_mut() = Some(collection.clone());
        gpui_kit::base::Root::new(collection, window, cx)
    });
    let entity = slot.borrow_mut().take().unwrap();
    let a = super::CollectionQuery {
        parent_key: Some("a".into()),
        sort: None,
    };
    let b = super::CollectionQuery {
        parent_key: Some("b".into()),
        sort: None,
    };
    let mut state = ViewState::new(json!({}), 1);
    state.queue_page("tree", 2050..2150).unwrap();
    let ticket = state.take_page_requests("tree").unwrap().pop().unwrap();
    state
        .finish_page(
            &ticket,
            5000,
            (2050..2150)
                .map(|index| json!({"id":format!("b-{index}"),"name":"incoming"}))
                .collect(),
        )
        .unwrap();
    let incoming = state.page_rows("tree").to_vec();
    visual.update(|window,cx| {
        entity.update(cx,|collection,cx| {
            collection.expanded.extend(["a".into(),"b".into()]);
            collection.pages = [&a,&b].into_iter().map(|query| (query.clone(),super::CachedPage {
                total:5000,rows:Rc::new((0..2050).map(|index|(index,json!({"id":format!("{}-{index}",query.parent_key.as_deref().unwrap()),"name":"leaf"}))).collect())
            })).collect();
            let slots = vec![
                super::TreeSlot { query:a.clone(),index:2047,depth:1,row:collection.pages[0].1.rows.get(&2047).cloned() },
                super::TreeSlot { query:b.clone(),index:0,depth:1,row:collection.pages[1].1.rows.get(&0).cloned() },
            ];
            collection.visible_queries.clear();
            let muted = cx.theme().muted_foreground;
            let elements = super::render_tree_range(collection,&slots,0..2,&node,true,muted,window,cx);
            assert_eq!(elements.len(),2);
            assert_eq!(collection.visible_queries.get(&a),Some(&(2047..2048)));
            assert_eq!(collection.visible_queries.get(&b),Some(&(0..1)));
            assert_eq!(collection.last_query,b);
            collection.apply_page(&b,&incoming,5000,cx);
            assert!(collection.pages.iter().map(|(_,page)|page.rows.len()).sum::<usize>() <= super::MAX_CACHED_ROWS);
            assert!(collection.pages[0].1.rows.contains_key(&2047));
            assert!(collection.pages[1].1.rows.contains_key(&0));
            assert!(!collection.pages[0].1.rows.contains_key(&2049));
            assert!((2050..2150).all(|index|collection.pages[1].1.rows.contains_key(&index)));
            #[cfg(feature = "right-rail-acceptance")]
            {
                // The new page receipt has not yet been processed, so the incoming data cannot be considered as having been rendered as a valid transaction row.
                assert_eq!(collection.rendered_visible_rows, vec![(0,"a-2047".into()),(1,"b-0".into())]);
                let before = collection.external_plugin_acceptance_snapshot();
                assert!(!before["visible_rows"].as_array().unwrap().iter().any(|row|row["key"] == json!("b-2050")));
                collection.rendered_visible_rows.clear();
                let (_,rows) = collection.rows_for(&b);
                let _ = super::render_flat_range(collection,&node,&rows,2050..2051,muted,cx);
                assert_eq!(collection.rendered_visible_rows,vec![(2050,"b-2050".into())]);
            }
        });
    });
}

/// For deployments that exceed the budget limit, only the lightweight structure will be retained. The complete JSON data will not be altered beyond the limits set by the expansion markers, and the user’s expansion intentions will also be preserved.
#[test]
fn many_expanded_branches_keep_structure_without_pinning_json() {
    let node = node_from(
        r#"{"schema":1,"root":{"id":"tree","type":"tree","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "tree".into(),
        node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    let root = collection.query();
    collection
        .expanded
        .extend((0..6000).map(|index| format!("branch-{index}")));
    collection.pages.push((root.clone(),super::CachedPage { total:6000,rows:Rc::new((0..6000).map(|index|(index,json!({"id":format!("branch-{index}"),"has_children":true,"payload":"full row"}))).collect()) }));
    collection.trim_cached_rows(&root, 5900..6000);
    assert_eq!(collection.pages[0].1.rows.len(), super::MAX_CACHED_ROWS);
    assert_eq!(collection.expanded.len(), 6000);
    assert_eq!(collection.tree_positions[&root].len(), 6000);
    assert_eq!(collection.flatten_tree().len(), 6000);
}

/// Hide the ancestry information while retaining the intention to generate descendants. However, the structure of the descendants will no longer be in a complete JSON format. When re-expanding, the slots will still be restored based on the metadata.
#[test]
fn collapsed_ancestor_does_not_pin_expanded_descendant_payloads() {
    let node = node_from(
        r#"{"schema":1,"root":{"id":"tree","type":"tree","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut collection = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "tree".into(),
        node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    let root = collection.query();
    let child = super::CollectionQuery {
        parent_key: Some("ancestor".into()),
        sort: None,
    };
    collection.expanded.insert("ancestor".into());
    collection
        .expanded
        .extend((0..5000).map(|index| format!("descendant-{index}")));
    collection.pages = vec![
        (
            root.clone(),
            super::CachedPage {
                total: 6000,
                rows: Rc::new(BTreeMap::from([(
                    0,
                    json!({"id":"ancestor","has_children":true}),
                )])),
            },
        ),
        (
            child.clone(),
            super::CachedPage {
                total: 5000,
                rows: Rc::new(
                    (0..5000)
                        .map(|index| {
                            (
                                index,
                                json!({"id":format!("descendant-{index}"),"has_children":true}),
                            )
                        })
                        .collect(),
                ),
            },
        ),
    ];
    collection.trim_cached_rows(&child, 4900..5000);
    assert_eq!(collection.flatten_tree().len(), 11_000);
    collection.expanded.remove("ancestor");
    collection.visible_queries.clear();
    collection.visible_queries.insert(root.clone(), 0..1);
    collection.last_query = root.clone();
    collection.visible = 0..1;
    for index in 1..5000 {
        Rc::make_mut(&mut collection.pages[0].1.rows)
            .insert(index, json!({"id":format!("new-{index}")}));
    }
    collection.trim_cached_rows(&root, 4900..5000);
    assert_eq!(
        collection
            .pages
            .iter()
            .map(|(_, page)| page.rows.len())
            .sum::<usize>(),
        super::MAX_CACHED_ROWS
    );
    assert!(collection.pages[1].1.rows.is_empty());
    assert_eq!(collection.expanded.len(), 5000);
    assert_eq!(collection.tree_positions[&child].len(), 5000);
    assert_eq!(collection.flatten_tree().len(), 6000);
    collection.expanded.insert("ancestor".into());
    assert_eq!(collection.flatten_tree().len(), 11_000);
}

/// RPC collections must suppress the empty-list placeholder during initial fetch loading or first-page failure,
/// showing the empty state only after at least one confirmed page (including total 0) arrives with no error.
///
/// @author kongweiguang
#[test]
fn rpc_collection_suppresses_empty_state_during_initial_fetch_and_initial_failure() {
    let rpc_node = node_from(
        r#"{"schema":1,"root":{"id":"rows","type":"list","source":"rpc","key":"id","title":"name"}}"#,
    );
    let mut rpc = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "rows".into(),
        node: rpc_node,
        data: Value::Null,
        translations: BTreeMap::new(),
    });
    assert!(rpc.bootstrap_pending);
    assert!(!rpc.should_show_empty_state(0));
    rpc.bootstrap_pending = false;
    assert!(!rpc.should_show_empty_state(0));
    rpc.error = Some("fetch failed".into());
    assert!(!rpc.should_show_empty_state(0));
    rpc.error = None;
    let query = rpc.query();
    rpc.pages.push((
        query,
        super::CachedPage {
            total: 0,
            rows: Rc::new(BTreeMap::new()),
        },
    ));
    assert!(rpc.should_show_empty_state(0));
    assert!(!rpc.should_show_empty_state(1));

    let inline_node = node_from(
        r#"{"schema":1,"data":{"rows":[]},"root":{"type":"list","items":"$rows","key":"id","title":"name"}}"#,
    );
    let inline = NativeCollection::from_config(NativeCollectionConfig {
        node_key: "inline".into(),
        node: inline_node,
        data: json!({"rows": []}),
        translations: BTreeMap::new(),
    });
    assert!(inline.should_show_empty_state(0));
    assert!(!inline.should_show_empty_state(2));
}

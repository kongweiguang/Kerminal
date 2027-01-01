//! The native list/table/tree shares a common virtual row layout; plugins only provide data and do not control the host's styling.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    rc::Rc,
};

use gpui_kit::{
    AnyElement, App, ClickEvent, Context, EventEmitter, IntoElement, KeyDownEvent, Render,
    SharedString, Styled, Window,
    assets::IconName,
    base::{StyledExt as _, v_virtual_list},
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::ButtonVariants as _,
        menu::{ContextMenuExt as _, PopupMenuItem},
        spinner::Spinner,
    },
    div,
    prelude::*,
    px, size,
};
use kerminal_plugin_protocol::{
    native::{CollectionSource, EmptyState, MenuItem, NativeNode, NativeNodeKind, TableColumn},
    runtime::{ViewFetchSort, ViewSortDirection},
};
use serde_json::Value;

use super::{
    renderer::{CollectionEvent, CollectionQuery, NativeCollectionConfig},
    state::PageRow,
    view::display_value,
};

const INITIAL_FETCH_ROWS: usize = 40;
const MAX_CACHED_ROWS: usize = 4096;

#[derive(Clone)]
struct CachedPage {
    total: usize,
    rows: Rc<BTreeMap<usize, Value>>,
}

#[derive(Clone)]
struct TreeSlot {
    query: CollectionQuery,
    index: usize,
    depth: usize,
    row: Option<Value>,
}

/// Each collection retains its own state regarding scrolling, selection, and expansion capabilities. The authoritative status of each page is still stored in the ViewState.
pub struct NativeCollection {
    config: NativeCollectionConfig,
    scroll: gpui_kit::base::VirtualListScrollHandle,
    selected: BTreeSet<String>,
    expanded: BTreeSet<String>,
    sort: Option<ViewFetchSort>,
    pages: Vec<(CollectionQuery, CachedPage)>,
    visible: Range<usize>,
    visible_queries: BTreeMap<CollectionQuery, Range<usize>>,
    tree_positions: BTreeMap<CollectionQuery, BTreeMap<usize, String>>,
    #[cfg(feature = "right-rail-acceptance")]
    rendered_visible_rows: Vec<(usize, String)>,
    /// The acceptance count is only accumulated throughout the lifecycle of a particular
    /// collection. The error messages on the success page will be cleared, but the count remains
    /// intact, allowing us to keep track of all requests, both successful and failed. This ensures
    /// that old errors aren’t obscured by successful results.
    #[cfg(feature = "right-rail-acceptance")]
    acceptance_fetch_requests: u64,
    #[cfg(feature = "right-rail-acceptance")]
    acceptance_fetch_successes: u64,
    #[cfg(feature = "right-rail-acceptance")]
    acceptance_fetch_errors: u64,
    #[cfg(feature = "right-rail-acceptance")]
    acceptance_last_fetch: Option<(Range<usize>, CollectionQuery)>,
    last_query: CollectionQuery,
    bootstrap_pending: bool,
    error: Option<String>,
    row_sizes: Rc<Vec<gpui_kit::Size<gpui_kit::Pixels>>>,
}

impl EventEmitter<CollectionEvent> for NativeCollection {}

impl NativeCollection {
    /// The acceptance process only drives the same native scroll handle, and does not directly modify the visible range or manipulate pagination events.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn external_plugin_acceptance_scroll_to(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if index >= self.rows_for(&self.query()).0 {
            return false;
        }
        self.scroll
            .scroll_to_item(index, gpui_kit::ScrollStrategy::Top);
        cx.notify();
        true
    }

    /// The sampling process only returns those drawing callback records that have actually been generated for the business rows. Caches that have just been updated but not yet drawn to the screen cannot be used as visible content.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn external_plugin_acceptance_snapshot(&self) -> Value {
        let (total, _) = self.rows_for(&self.last_query);
        let visible_rows: Vec<_> = self
            .rendered_visible_rows
            .iter()
            .map(|(index, key)| serde_json::json!({"index":index,"key":key}))
            .collect();
        serde_json::json!({"total":total,"visible_start":self.visible.start,"visible_end":self.visible.end,
            "visible_rows":visible_rows,"cached_rows":self.pages.iter().map(|(_,page)|page.rows.len()).sum::<usize>(),
            "cached_queries":self.pages.len(),"error":self.error,
            "fetch_requests":self.acceptance_fetch_requests,"fetch_successes":self.acceptance_fetch_successes,"fetch_errors":self.acceptance_fetch_errors})
    }

    /// During construction, only static nodes and initial data are frozen. RPC requests for the first page of the interface are delayed until after the first frame is rendered.
    pub fn new(
        config: NativeCollectionConfig,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self::from_config(config)
    }

    /// The pure construction method allows for independent verification of its initial state. The window adaptation mechanism is merely responsible for integrating entities into the GPUI lifecycle.
    fn from_config(config: NativeCollectionConfig) -> Self {
        let is_rpc = collection_source(&config.node) == Some(CollectionSource::Rpc);
        Self {
            config,
            scroll: gpui_kit::base::VirtualListScrollHandle::new(),
            selected: BTreeSet::new(),
            expanded: BTreeSet::new(),
            sort: None,
            pages: Vec::new(),
            visible: 0..INITIAL_FETCH_ROWS,
            visible_queries: BTreeMap::new(),
            tree_positions: BTreeMap::new(),
            #[cfg(feature = "right-rail-acceptance")]
            rendered_visible_rows: Vec::new(),
            #[cfg(feature = "right-rail-acceptance")]
            acceptance_fetch_requests: 0,
            #[cfg(feature = "right-rail-acceptance")]
            acceptance_fetch_successes: 0,
            #[cfg(feature = "right-rail-acceptance")]
            acceptance_fetch_errors: 0,
            #[cfg(feature = "right-rail-acceptance")]
            acceptance_last_fetch: None,
            last_query: CollectionQuery::default(),
            bootstrap_pending: is_rpc,
            error: None,
            row_sizes: Rc::new(Vec::new()),
        }
    }

    /// The page receipt only copies the necessary data once; the render shared immutable snapshot ensures that cache eviction does not affect the selection of business keys and scrolling coordinates.
    pub fn apply_page(
        &mut self,
        query: &CollectionQuery,
        rows: &[PageRow],
        total: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_query(query) {
            return;
        }
        #[cfg(feature = "right-rail-acceptance")]
        {
            self.acceptance_fetch_successes = self.acceptance_fetch_successes.saturating_add(1);
        }
        if let Some(positions) = self.tree_positions.get_mut(query) {
            positions.retain(|index, _| *index < total);
            for row in rows {
                if positions.get(&row.index()).is_some_and(|old| {
                    row_key(row.value(), &self.config.node).as_ref() != Some(old)
                        || row.value().get("has_children").and_then(Value::as_bool) != Some(true)
                }) {
                    positions.remove(&row.index());
                }
            }
        }
        let page = if let Some((_, page)) = self.pages.iter_mut().find(|(key, _)| key == query) {
            page
        } else {
            self.pages.push((
                query.clone(),
                CachedPage {
                    total,
                    rows: Rc::new(BTreeMap::new()),
                },
            ));
            &mut self.pages.last_mut().expect("page was inserted").1
        };
        page.total = total;
        let cached = Rc::make_mut(&mut page.rows);
        cached.retain(|index, _| *index < total);
        for row in rows {
            if row.index() < total {
                cached.insert(row.index(), row.value().clone());
            }
        }
        let incoming = rows.first().map_or(0..0, |first| {
            first.index()
                ..rows
                    .last()
                    .map_or(first.index(), PageRow::index)
                    .saturating_add(1)
        });
        self.trim_cached_rows(query, incoming);
        self.error = None;
        cx.notify();
    }

    /// The expanded structure only includes coordinates and business-related keys. The complete JSON format ensures that only those queries that are visible during the current frame, as well as information from the just-reached page, are preserved.
    fn trim_cached_rows(&mut self, incoming_query: &CollectionQuery, incoming: Range<usize>) {
        let count = self
            .pages
            .iter()
            .map(|(_, page)| page.rows.len())
            .sum::<usize>();
        if count <= MAX_CACHED_ROWS {
            return;
        }
        for (query, page) in &self.pages {
            let positions = self.tree_positions.entry(query.clone()).or_default();
            positions.retain(|_, key| self.expanded.contains(key));
            for (index, row) in page.rows.iter() {
                if row.get("has_children").and_then(Value::as_bool) == Some(true)
                    && let Some(key) = row_key(row, &self.config.node)
                    && self.expanded.contains(&key)
                {
                    positions.insert(*index, key);
                }
            }
        }
        let mut candidates = Vec::new();
        for (page_index, (query, page)) in self.pages.iter().enumerate() {
            for index in page.rows.keys() {
                if (query == incoming_query && incoming.contains(index))
                    || (query == &self.last_query && self.visible.contains(index))
                    || self
                        .visible_queries
                        .get(query)
                        .is_some_and(|range| range.contains(index))
                {
                    continue;
                }
                let anchor = if query == incoming_query {
                    &incoming
                } else {
                    &self.visible
                };
                let distance = if *index < anchor.start {
                    anchor.start - *index
                } else {
                    index.saturating_sub(anchor.end.saturating_sub(1))
                };
                candidates.push((query != incoming_query, distance, page_index, *index));
            }
        }
        candidates.sort_unstable_by(|left, right| right.cmp(left));
        let mut removed = BTreeMap::<usize, BTreeSet<usize>>::new();
        for (_, _, page, index) in candidates.into_iter().take(count - MAX_CACHED_ROWS) {
            removed.entry(page).or_default().insert(index);
        }
        for (page, indices) in removed {
            Rc::make_mut(&mut self.pages[page].1.rows).retain(|index, _| !indices.contains(index));
        }
    }

    /// The fixed row height is only reallocated when the number or font size changes. The same snapshot with a size of one hundred thousand rows is reused for regular frames.
    fn row_sizes(
        &mut self,
        count: usize,
        row_height: gpui_kit::Pixels,
    ) -> Rc<Vec<gpui_kit::Size<gpui_kit::Pixels>>> {
        if self.row_sizes.len() != count
            || self
                .row_sizes
                .first()
                .is_some_and(|size| size.height != row_height)
        {
            self.row_sizes = Rc::new(vec![size(px(1.), row_height); count]);
        }
        Rc::clone(&self.row_sizes)
    }

    /// The inline list comes from the merged snapshot of ViewState; the data is replaced directly without modifying the pagination cache.
    pub fn apply_data(&mut self, data: Value, cx: &mut Context<Self>) {
        self.config.data = data;
        if collection_source(&self.config.node) != Some(CollectionSource::Rpc) {
            let valid_keys = inline_rows(&self.config.data, &self.config.node)
                .iter()
                .filter_map(|row| row_key(row, &self.config.node))
                .collect::<BTreeSet<_>>();
            self.selected.retain(|key| valid_keys.contains(key));
        }
        cx.notify();
    }

    /// Page splitting failed. Retaining the previous state is necessary. The error has been reported by the host, and localized error messages have been provided for retry at the original location.
    pub fn apply_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        #[cfg(feature = "right-rail-acceptance")]
        {
            self.acceptance_fetch_errors = self.acceptance_fetch_errors.saturating_add(1);
        }
        self.error = Some(message.into());
        cx.notify();
    }

    /// The current query is constructed based on the protocol nodes and the merged data. The tree parent keys and table sorting mechanisms are used to distinguish between different page caches.
    pub fn query(&self) -> CollectionQuery {
        CollectionQuery {
            parent_key: None,
            sort: self.sort.clone(),
        }
    }

    /// The tree only accepts results of expanded parent items; all other collections must be exactly consistent with the current sorted query.
    fn accepts_query(&self, query: &CollectionQuery) -> bool {
        if query.sort != self.sort {
            return false;
        }
        match &self.config.node.kind {
            NativeNodeKind::Tree { .. } => query
                .parent_key
                .as_ref()
                .is_none_or(|parent| self.expanded.contains(parent)),
            _ => query.parent_key.is_none(),
        }
    }

    /// Choose to save the index using the stable business key. Sorting, inserting pages, and collapsing trees will not cause the index to be misused as part of the identity.
    pub fn selected_keys(&self) -> &BTreeSet<String> {
        &self.selected
    }

    /// Query the actual visible area of the current frame based on previous queries. “last_query” is only used for the original retry mechanism and no longer represents the entire viewport.
    fn schedule_visible(
        &mut self,
        range: Range<usize>,
        query: CollectionQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.visible = range.clone();
        self.last_query = query.clone();
        // Continuous redraws within the same range/query should not inflate the request count. Only
        // when the range or query actually changes should a record be created. This ensures that
        // the paging rate of requests is consistent with that of the layout layer, which is
        // determined by ViewState.
        #[cfg(feature = "right-rail-acceptance")]
        {
            let request = (range.clone(), query.clone());
            if self.acceptance_last_fetch.as_ref() != Some(&request) {
                self.acceptance_fetch_requests = self.acceptance_fetch_requests.saturating_add(1);
                self.acceptance_last_fetch = Some(request);
            }
        }
        self.visible_queries.insert(query.clone(), range.clone());
        let node = self.config.node_key.clone();
        cx.on_next_frame(window, move |_, _, cx| {
            cx.emit(CollectionEvent::Visible { node, range, query });
        });
    }

    /// When a user clicks on a row, the stable key is updated accordingly; only by double-clicking can the opening action be triggered.
    fn activate_or_select(&mut self, item_key: String, event: &ClickEvent, cx: &mut Context<Self>) {
        self.selected.clear();
        self.selected.insert(item_key.clone());
        if event.click_count() > 1
            && let Some(action) = activation_action(&self.config.node)
        {
            cx.emit(CollectionEvent::Activate {
                node: self.config.node_key.clone(),
                action: action.to_owned(),
                item_key,
            });
        }
        cx.notify();
    }

    /// The keyboard-based interface allows for the combination of selection and activation actions using the same key. This means that the main operation can be performed without the need for double-clicking the mouse.
    fn activate_or_select_key(&mut self, item_key: String, activate: bool, cx: &mut Context<Self>) {
        self.selected.clear();
        self.selected.insert(item_key.clone());
        if activate && let Some(action) = activation_action(&self.config.node) {
            cx.emit(CollectionEvent::Activate {
                node: self.config.node_key.clone(),
                action: action.to_owned(),
                item_key,
            });
        }
        cx.notify();
    }

    /// The expanded state is retained locally by the host, and the sub-nodes are retrieved through an independent parent_key query and handed over to the host.
    fn toggle_tree_parent(
        &mut self,
        parent_key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let expanded = if self.expanded.remove(&parent_key) {
            false
        } else {
            self.expanded.insert(parent_key.clone());
            true
        };
        cx.emit(CollectionEvent::Toggle {
            node: self.config.node_key.clone(),
            parent_key: parent_key.clone(),
            expanded,
        });
        if expanded && collection_source(&self.config.node) == Some(CollectionSource::Rpc) {
            let query = CollectionQuery {
                parent_key: Some(parent_key),
                sort: self.sort.clone(),
            };
            self.last_query = query.clone();
            self.visible = 0..INITIAL_FETCH_ROWS;
            let node = self.config.node_key.clone();
            cx.on_next_frame(window, move |_, _, cx| {
                cx.emit(CollectionEvent::Visible {
                    node,
                    range: 0..INITIAL_FETCH_ROWS,
                    query,
                });
            });
        }
        cx.notify();
    }

    /// Click to sort the columns, switch the direction, and request a new snapshot from the host. The old query rows will remain visible.
    fn toggle_sort(&mut self, column: &TableColumn, cx: &mut Context<Self>) {
        if column.sortable == Some(false) {
            return;
        }
        let direction = match self.sort.as_ref() {
            Some(sort) if sort.column == column.key && sort.direction == ViewSortDirection::Asc => {
                ViewSortDirection::Desc
            }
            _ => ViewSortDirection::Asc,
        };
        let sort = ViewFetchSort {
            column: column.key.clone(),
            direction,
        };
        self.sort = Some(sort.clone());
        self.error = None;
        if collection_source(&self.config.node) == Some(CollectionSource::Rpc) {
            cx.emit(CollectionEvent::Sort {
                node: self.config.node_key.clone(),
                sort,
            });
        }
        cx.notify();
    }

    /// RPC only clones the snapshot handle, without copying the paginated JSON data for each frame; the inline list is still sorted according to bounded static data.
    fn rows_for(&self, query: &CollectionQuery) -> (usize, Rc<BTreeMap<usize, Value>>) {
        if collection_source(&self.config.node) == Some(CollectionSource::Rpc) {
            if let Some((_, page)) = self.pages.iter().find(|(key, _)| key == query) {
                return (page.total, page.rows.clone());
            }
            return self
                .pages
                .iter()
                .rev()
                .find(|(cached_query, _)| cached_query.parent_key == query.parent_key)
                .map(|(_, page)| (page.total, page.rows.clone()))
                .unwrap_or((0, Rc::new(BTreeMap::new())));
        }
        let mut rows = inline_rows(&self.config.data, &self.config.node);
        if let Some(sort) = self.sort.as_ref() {
            rows.sort_by(|left, right| {
                compare_values(left.get(&sort.column), right.get(&sort.column))
            });
            if sort.direction == ViewSortDirection::Desc {
                rows.reverse();
            }
        }
        (rows.len(), Rc::new(rows.into_iter().enumerate().collect()))
    }

    /// The displayed fields only include values corresponding to the object keys defined in the protocol. Custom HTML created by plugins is not considered part of the interface content.
    fn display_field(&self, row: &Value, field: &str) -> SharedString {
        row.get(field).map(display_value).unwrap_or_default().into()
    }

    /// In the complete empty state, priority should be given to using the plugin declaration text. If no declaration is available, the default bilingual values of the host should be used based on the type of node.
    fn empty_state(&self, empty: Option<&EmptyState>, cx: &App) -> AnyElement {
        let title = if let Some(empty) = empty {
            self.localized(&empty.title)
        } else {
            match &self.config.node.kind {
                NativeNodeKind::List { .. } => {
                    crate::locale::text("没有项目", "No items").to_string()
                }
                NativeNodeKind::Table { .. } => {
                    crate::locale::text("没有记录", "No records").to_string()
                }
                NativeNodeKind::Tree { .. } => {
                    crate::locale::text("没有子项", "No items").to_string()
                }
                _ => crate::locale::text("没有数据", "No data").to_string(),
            }
        };
        div()
            .w_full()
            .px_3()
            .py_5()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(title)
            .into_any_element()
    }

    /// Shows the empty state only when a non-RPC collection is empty, or when an RPC collection has confirmed at least one page with no current error;
    /// suppresses the empty-list placeholder during initial `view.fetch` loading and first-page failures to avoid flicker or false reports.
    ///
    /// @author kongweiguang
    fn should_show_empty_state(&self, count: usize) -> bool {
        if count > 0 {
            return false;
        }
        if collection_source(&self.config.node) == Some(CollectionSource::Rpc) {
            return !self.pages.is_empty() && self.error.is_none();
        }
        true
    }

    /// The translation template searches for the language mapping related to the currently frozen collection, using `%key%` as the reference. Other texts remain unchanged.
    fn localized(&self, text: &str) -> String {
        text.strip_prefix('%')
            .and_then(|text| text.strip_suffix('%'))
            .and_then(|key| self.config.translations.get(key))
            .cloned()
            .unwrap_or_else(|| text.to_owned())
    }

    /// The stable menu actions of the list row are processed through the same Activate event, ensuring that the runtime handle is not exposed to the plugin view.
    fn row_menu(&self) -> Vec<MenuItem> {
        match &self.config.node.kind {
            NativeNodeKind::List { menu, .. }
            | NativeNodeKind::Table { menu, .. }
            | NativeNodeKind::Tree { menu, .. } => menu.clone().unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// When a tree expands, it uses the stable business keys declared by the nodes. Nodes that are missing such keys are considered to be leaves.
    fn tree_has_children(&self, row: &Value) -> bool {
        row.get("has_children").and_then(Value::as_bool) == Some(true)
    }

    /// The tree is recursively expanded to generate virtual slots. The unloaded positions still occupy the placeholder positions, which can be used for visible callback calculations to determine the parent query range.
    fn flatten_tree(&self) -> Vec<TreeSlot> {
        let mut result = Vec::new();
        self.append_tree_slots(None, 0, &mut result);
        result
    }

    /// Even though JSON is no longer used, the parent row is still displayed beyond the screen boundary. This ensures that the sub-tree slots are preserved using lightweight coordinates, thereby avoiding sudden changes in the scroll length.
    fn append_tree_slots(
        &self,
        parent_key: Option<String>,
        depth: usize,
        result: &mut Vec<TreeSlot>,
    ) {
        let query = CollectionQuery {
            parent_key: parent_key.clone(),
            sort: self.sort.clone(),
        };
        let (total, rows) = self.rows_for(&query);
        let positions = self
            .pages
            .iter()
            .find(|(cached, _)| cached == &query)
            .or_else(|| {
                self.pages
                    .iter()
                    .rev()
                    .find(|(cached, _)| cached.parent_key == query.parent_key)
            })
            .and_then(|(cached, _)| self.tree_positions.get(cached));
        for index in 0..total {
            let row = rows.get(&index).cloned();
            let item_key = row
                .as_ref()
                .and_then(|row| row_key(row, &self.config.node))
                .or_else(|| {
                    positions
                        .and_then(|positions| positions.get(&index))
                        .cloned()
                });
            result.push(TreeSlot {
                query: query.clone(),
                index,
                depth,
                row: row.clone(),
            });
            if let Some(item_key) = item_key
                && (row.as_ref().is_some_and(|row| self.tree_has_children(row))
                    || positions.is_some_and(|positions| positions.contains_key(&index)))
                && self.expanded.contains(&item_key)
            {
                self.append_tree_slots(Some(item_key), depth + 1, result);
            }
        }
    }
}

impl Render for NativeCollection {
    /// The collection entity shares row data with fixed-size snapshots, with only elements generated within the visible range; RPC continues to be distributed to the next frame.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let node = self.config.node.clone();
        let entity = cx.entity().clone();
        let (total, rows) = self.rows_for(&self.query());
        let tree_slots =
            matches!(&node.kind, NativeNodeKind::Tree { .. }).then(|| self.flatten_tree());
        let count = tree_slots.as_ref().map_or(total, Vec::len);
        let row_height = window.rem_size() * 2.5;
        let row_sizes = self.row_sizes(count, row_height);
        let title = match &node.kind {
            NativeNodeKind::List { title, .. } | NativeNodeKind::Tree { title, .. } => {
                Some(self.localized(title))
            }
            _ => None,
        };
        let columns = match &node.kind {
            NativeNodeKind::Table { columns, .. } => Some(
                columns
                    .iter()
                    .map(|column| (column.clone(), self.localized(&column.title)))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        };
        let empty = match &node.kind {
            NativeNodeKind::List { empty, .. }
            | NativeNodeKind::Table { empty, .. }
            | NativeNodeKind::Tree { empty, .. } => empty.as_ref().cloned(),
            _ => None,
        };
        let query = self.query();
        let source_rpc = collection_source(&node) == Some(CollectionSource::Rpc);
        let bootstrap = self.bootstrap_pending && source_rpc;
        self.bootstrap_pending = false;
        let theme = crate::theme::ThemeTokens::current(window, cx).for_workbench();
        let theme_foreground = cx.theme().foreground;
        let theme_muted = cx.theme().muted_foreground;
        let mut body = div()
            .id(format!("native-collection-{}", self.config.node_key))
            .w_full()
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .text_color(theme_foreground);

        if let Some(title) = title {
            body = body.child(div().px_3().py_2().font_medium().child(title));
        }
        if let Some(columns) = columns.as_ref() {
            let header_entity = entity.clone();
            let active_sort = self.sort.clone();
            let node_id = node.id.clone().unwrap_or_else(|| "table".to_owned());
            body = body.child(
                div()
                    .flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .children(columns.iter().map(move |(column, title)| {
                        let column_for_click = column.clone();
                        let column_for_key = column.clone();
                        let header_entity = header_entity.clone();
                        let key_entity = header_entity.clone();
                        let indicator = active_sort
                            .as_ref()
                            .filter(|sort| sort.column == column.key)
                            .map(|sort| match sort.direction {
                                ViewSortDirection::Asc => " ↑",
                                ViewSortDirection::Desc => " ↓",
                            })
                            .unwrap_or("");
                        div()
                            .id(format!("native-column-{node_id}-{}", column.key))
                            .flex_1()
                            .text_sm()
                            .text_color(theme_muted)
                            .child(format!("{title}{indicator}"))
                            .when(column.sortable != Some(false), |this| {
                                this.cursor_pointer()
                                    .role(gpui_kit::Role::Button)
                                    .tab_index(0)
                                    .aria_label(crate::locale::text(
                                        format!("按 {title} 排序"),
                                        format!("Sort by {title}"),
                                    ))
                                    .aria_keyshortcuts("Enter Space")
                                    .on_click(move |_, _, cx| {
                                        header_entity.update(cx, |collection, cx| {
                                            collection.toggle_sort(&column_for_click, cx);
                                        });
                                    })
                                    .on_key_down(move |event: &KeyDownEvent, _, cx| {
                                        if matches!(
                                            event.keystroke.key.to_ascii_lowercase().as_str(),
                                            "enter" | "space" | " "
                                        ) {
                                            key_entity.update(cx, |collection, cx| {
                                                collection.toggle_sort(&column_for_key, cx);
                                            });
                                            cx.stop_propagation();
                                        }
                                    })
                            })
                    })),
            );
        }

        if self.should_show_empty_state(count) {
            body = body.child(self.empty_state(empty.as_ref(), cx));
        } else if count == 0 && source_rpc && self.pages.is_empty() {
            if self.error.is_none() {
                body = body.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(Spinner::new().small().color(theme.muted))
                        .child(crate::locale::text("正在加载…", "Loading…")),
                );
            }
        } else {
            let callback_node = node.clone();
            let callback_query = query.clone();
            let callback_rows = rows.clone();
            let callback_slots = tree_slots.clone();
            let list = v_virtual_list(
                entity.clone(),
                format!("native-collection-list-{}", self.config.node_key),
                row_sizes,
                move |this, range, window, cx| {
                    // The measurement callback and drawing callback respectively reconstruct the entire range of data, preventing any invisible lines from the previous frame from being permanently fixed in place.
                    this.visible_queries.clear();
                    #[cfg(feature = "right-rail-acceptance")]
                    this.rendered_visible_rows.clear();
                    if let Some(slots) = callback_slots.as_ref() {
                        return render_tree_range(
                            this,
                            slots,
                            range,
                            &callback_node,
                            source_rpc,
                            theme_muted,
                            window,
                            cx,
                        );
                    }
                    if source_rpc {
                        this.schedule_visible(range.clone(), callback_query.clone(), window, cx);
                    }
                    render_flat_range(this, &callback_node, &callback_rows, range, theme_muted, cx)
                },
            )
            .track_scroll(&self.scroll);
            body = body.child(list.flex_1().min_h_0());
        }

        if let Some(error) = self.error.clone() {
            let retry_entity = entity.clone();
            let range = self.visible.clone();
            let query = self.last_query.clone();
            body = body.child(
                div()
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.error.opacity(0.3))
                    .bg(theme.error.opacity(0.08))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .min_w_0()
                            .flex_1()
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .small()
                                    .text_color(theme.error)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_size(theme.text_sm)
                                    .text_color(theme.error)
                                    .whitespace_normal()
                                    .child(error),
                            ),
                    )
                    .child(
                        gpui_kit::component::button::Button::new(format!(
                            "native-collection-retry-{}",
                            self.config.node_key
                        ))
                        .small()
                        .ghost()
                        .flex_shrink_0()
                        .label(crate::locale::text("重试", "Retry"))
                        .on_click(move |_, window, app| {
                            retry_entity.update(app, |collection, cx| {
                                collection.error = None;
                                let node = collection.config.node_key.clone();
                                let range = range.clone();
                                let query = query.clone();
                                cx.on_next_frame(window, move |_, _, cx| {
                                    cx.emit(CollectionEvent::Visible { node, range, query });
                                });
                                cx.notify();
                            });
                        }),
                    ),
            );
        }

        if bootstrap {
            let query = self.query();
            cx.on_next_frame(window, move |this, window, cx| {
                this.schedule_visible(0..INITIAL_FETCH_ROWS, query, window, cx);
            });
        }
        body
    }
}

/// The list is organized only based on the viewport boundaries. Acceptance records are updated at the location where they are created. It’s important not to mistake those that are merely cached as being actually rendered.
fn render_flat_range(
    this: &mut NativeCollection,
    node: &NativeNode,
    rows: &BTreeMap<usize, Value>,
    range: Range<usize>,
    muted: gpui_kit::Hsla,
    cx: &mut Context<NativeCollection>,
) -> Vec<AnyElement> {
    range
        .map(|index| {
            let Some(row) = rows.get(&index) else {
                return div().h_10().into_any_element();
            };
            #[cfg(feature = "right-rail-acceptance")]
            if let Some(key) = row_key(row, node) {
                this.rendered_visible_rows.push((index, key));
            }
            render_row(this, node, row, 0, muted, cx)
        })
        .collect()
}

/// The tree fully captures all visible parent queries. The acceptance key is only recorded when
/// actual business operations are performed. The `view.fetch` scheduling mechanism is triggered
/// only when the collection statement specifies a remote `source_rpc` endpoint. Inline trees never
/// initiate any unnecessary RPC calls.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
fn render_tree_range(
    this: &mut NativeCollection,
    slots: &[TreeSlot],
    range: Range<usize>,
    node: &NativeNode,
    source_rpc: bool,
    muted: gpui_kit::Hsla,
    window: &mut Window,
    cx: &mut Context<NativeCollection>,
) -> Vec<AnyElement> {
    let mut visible_queries = Vec::<(CollectionQuery, Range<usize>)>::new();
    let mut elements = Vec::with_capacity(range.len());
    for index in range {
        let Some(slot) = slots.get(index) else {
            elements.push(div().h_10().into_any_element());
            continue;
        };
        if source_rpc {
            if let Some((_, visible_range)) = visible_queries
                .iter_mut()
                .find(|(query, _)| query == &slot.query)
            {
                visible_range.start = visible_range.start.min(slot.index);
                visible_range.end = visible_range.end.max(slot.index + 1);
            } else {
                visible_queries.push((slot.query.clone(), slot.index..slot.index + 1));
            }
        }
        if let Some(row) = &slot.row {
            #[cfg(feature = "right-rail-acceptance")]
            if let Some(key) = row_key(row, node) {
                this.rendered_visible_rows.push((index, key));
            }
            elements.push(render_row(this, node, row, slot.depth, muted, cx));
        } else {
            elements.push(div().h_10().into_any_element());
        }
    }
    if source_rpc {
        for (query, range) in visible_queries {
            this.schedule_visible(range, query, window, cx);
        }
    }
    elements
}

/// Single-line interactive operations include selection, double-click activation, tree expansion, and protocol menu navigation.
fn render_row(
    this: &mut NativeCollection,
    node: &NativeNode,
    row: &Value,
    depth: usize,
    muted: gpui_kit::Hsla,
    cx: &mut Context<NativeCollection>,
) -> AnyElement {
    let item_key = row_key(row, node).unwrap_or_default();
    let menu_items = this.row_menu();
    let key_for_click = item_key.clone();
    let key_for_keyboard = item_key.clone();
    let entity = cx.entity().clone();
    let keyboard_entity = entity.clone();
    let selected = this.selected.contains(&item_key);
    let accessible_label = row_accessible_label(row, node);
    let tree_row = matches!(&node.kind, NativeNodeKind::Tree { .. });
    let has_children = tree_row && this.tree_has_children(row);
    let mut element = div()
        .id(format!("native-row-{}-{item_key}", this.config.node_key))
        .h_10()
        .w_full()
        .role(gpui_kit::Role::Button)
        .tab_index(0)
        .aria_label(if selected {
            crate::locale::text(
                format!("{accessible_label}，已选择"),
                format!("{accessible_label}, selected"),
            )
            .to_string()
        } else {
            accessible_label
        })
        .aria_keyshortcuts("Enter Space")
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .when(selected, |this| this.bg(cx.theme().list_active))
        .when(!selected, |this| {
            this.hover(|style| style.bg(cx.theme().list_hover))
        })
        .on_click(move |event, _, cx| {
            entity.update(cx, |collection, cx| {
                collection.activate_or_select(key_for_click.clone(), event, cx);
            });
        })
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            let key = event.keystroke.key.to_ascii_lowercase();
            match key.as_str() {
                "enter" => {
                    keyboard_entity.update(cx, |collection, cx| {
                        collection.activate_or_select_key(key_for_keyboard.clone(), true, cx);
                    });
                    cx.stop_propagation();
                }
                "space" | " " => {
                    keyboard_entity.update(cx, |collection, cx| {
                        collection.activate_or_select_key(key_for_keyboard.clone(), false, cx);
                    });
                    cx.stop_propagation();
                }
                "arrowright" if has_children => {
                    keyboard_entity.update(cx, |collection, cx| {
                        if !collection.expanded.contains(&key_for_keyboard) {
                            collection.toggle_tree_parent(key_for_keyboard.clone(), window, cx);
                        }
                    });
                    cx.stop_propagation();
                }
                "arrowleft" if has_children => {
                    keyboard_entity.update(cx, |collection, cx| {
                        if collection.expanded.contains(&key_for_keyboard) {
                            collection.toggle_tree_parent(key_for_keyboard.clone(), window, cx);
                        }
                    });
                    cx.stop_propagation();
                }
                _ => {}
            }
        });
    if let NativeNodeKind::Tree { .. } = &node.kind {
        for _ in 0..depth {
            element = element.child(div().w_4().flex_shrink_0());
        }
        let can_expand = has_children;
        let expanded = this.expanded.contains(&item_key);
        if can_expand {
            let toggle_entity = cx.entity().clone();
            let keyboard_toggle_entity = toggle_entity.clone();
            let key = item_key.clone();
            let keyboard_key = item_key.clone();
            element = element.child(
                div()
                    .id(format!(
                        "native-tree-toggle-{}-{item_key}",
                        this.config.node_key
                    ))
                    .w_5()
                    .text_sm()
                    .text_color(muted)
                    .role(gpui_kit::Role::Button)
                    .tab_index(0)
                    .aria_label(crate::locale::text(
                        if expanded {
                            "收起子项"
                        } else {
                            "展开子项"
                        },
                        if expanded {
                            "Collapse items"
                        } else {
                            "Expand items"
                        },
                    ))
                    .aria_keyshortcuts("Enter Space")
                    .child(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        toggle_entity.update(cx, |collection, cx| {
                            collection.toggle_tree_parent(key.clone(), window, cx);
                        });
                    })
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        if matches!(
                            event.keystroke.key.to_ascii_lowercase().as_str(),
                            "enter" | "space" | " "
                        ) {
                            cx.stop_propagation();
                            keyboard_toggle_entity.update(cx, |collection, cx| {
                                collection.toggle_tree_parent(keyboard_key.clone(), window, cx);
                            });
                        }
                    }),
            );
        } else {
            element = element.child(div().w_5());
        }
    }
    match &node.kind {
        NativeNodeKind::List {
            title, subtitle, ..
        } => {
            element = element.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .child(this.display_field(row, title)),
            );
            if let Some(subtitle) = subtitle {
                element = element.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(muted)
                        .text_ellipsis()
                        .child(this.display_field(row, subtitle)),
                );
            }
        }
        NativeNodeKind::Tree { title, .. } => {
            element = element.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .child(this.display_field(row, title)),
            );
        }
        NativeNodeKind::Table { columns, .. } => {
            element = element.children(columns.iter().map(|column| {
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .child(this.display_field(row, &column.key))
            }));
        }
        _ => {}
    }
    if menu_items.is_empty() {
        element.into_any_element()
    } else {
        let menu_entity = cx.entity().clone();
        let node_key = this.config.node_key.clone();
        let translations = this.config.translations.clone();
        element
            .context_menu(move |mut menu, _, _| {
                for item in &menu_items {
                    let action = item.action.clone();
                    let item_key = item_key.clone();
                    let menu_entity = menu_entity.clone();
                    let node_key = node_key.clone();
                    let label = localize(&translations, &item.label);
                    let mut entry = PopupMenuItem::new(label).on_click(move |_, _, app| {
                        menu_entity.update(app, |_, cx| {
                            cx.emit(CollectionEvent::Activate {
                                node: node_key.clone(),
                                action: action.clone(),
                                item_key: item_key.clone(),
                            });
                        });
                    });
                    if item.danger == Some(true) {
                        entry = entry.danger();
                    }
                    menu = menu.item(entry);
                }
                menu
            })
            .into_any_element()
    }
}

/// Bound data can only be represented as JSON object chains of keys. Arrays and expressions are still rejected by the protocol verification layer.
fn inline_rows(data: &Value, node: &NativeNode) -> Vec<Value> {
    let path = match &node.kind {
        NativeNodeKind::List { items, .. }
        | NativeNodeKind::Table { items, .. }
        | NativeNodeKind::Tree { items, .. } => items.as_deref(),
        _ => None,
    };
    path.and_then(|path| resolve_binding(data, path))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The reordering plugin does not manipulate the underlying data objects. The key paths are used for user selection and action identification purposes.
fn row_key(row: &Value, node: &NativeNode) -> Option<String> {
    let key = match &node.kind {
        NativeNodeKind::List { key, .. }
        | NativeNodeKind::Table { key, .. }
        | NativeNodeKind::Tree { key, .. } => key,
        _ => return None,
    };
    row.get(key)
        .map(display_value)
        .filter(|key| !key.is_empty())
}

/// For accessible names, it is recommended to use fields that are readable by users. Only in cases where tables are necessary will the first column be used as the fallback option. Stable keys should not be exposed as the main text.
fn row_accessible_label(row: &Value, node: &NativeNode) -> String {
    let field = match &node.kind {
        NativeNodeKind::List { title, .. } | NativeNodeKind::Tree { title, .. } => Some(title),
        NativeNodeKind::Table { columns, .. } => columns.first().map(|column| &column.key),
        _ => None,
    };
    field
        .and_then(|field| row.get(field))
        .map(display_value)
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| crate::locale::text("集合行", "Collection row").to_string())
}

/// Activate dynamic parsing based on node variants, avoiding the need to guess protocol actions through flat-field analysis.
fn activation_action(node: &NativeNode) -> Option<&str> {
    match &node.kind {
        NativeNodeKind::List { on_activate, .. }
        | NativeNodeKind::Table { on_activate, .. }
        | NativeNodeKind::Tree { on_activate, .. } => on_activate.as_deref(),
        _ => None,
    }
}

/// Data binding reads values from the object keys starting after `$`; plugin expressions are not executed in this case.
fn resolve_binding<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    let path = path.strip_prefix('$').unwrap_or(path);
    path.split('.').try_fold(data, |value, key| value.get(key))
}

/// Only read the source from the protocol variants of the collection nodes. This prevents mistakenly identifying ordinary nodes as RPC data.
fn collection_source(node: &NativeNode) -> Option<CollectionSource> {
    match &node.kind {
        NativeNodeKind::List { source, .. }
        | NativeNodeKind::Table { source, .. }
        | NativeNodeKind::Tree { source, .. } => *source,
        _ => None,
    }
}

/// Reuse the frozen translation mapping when delaying the construction of the context menu, without capturing any completed drawing borrows.
fn localize(translations: &BTreeMap<String, String>, text: &str) -> String {
    text.strip_prefix('%')
        .and_then(|text| text.strip_suffix('%'))
        .and_then(|key| translations.get(key))
        .cloned()
        .unwrap_or_else(|| text.to_owned())
}

/// Table sorting only compares scalar values. For complex JSON structures, normalized text is used to maintain a consistent order.
fn compare_values(left: Option<&Value>, right: Option<&Value>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(Value::Number(left)), Some(Value::Number(right))) => left
            .as_f64()
            .partial_cmp(&right.as_f64())
            .unwrap_or(std::cmp::Ordering::Equal),
        (Some(Value::Bool(left)), Some(Value::Bool(right))) => left.cmp(right),
        (Some(left), Some(right)) => display_value(left).cmp(&display_value(right)),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/external_native_collections.rs"]
mod tests;

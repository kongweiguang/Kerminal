//! For the ten-thousand-level virtualization filterable list/formula: constant O(visible) rendering, stable primary key selection, keyboard navigation, and zero jitter.
//!
//! Key design considerations:
//! - The filtering and selection processes converge in the pure data model `VirtualCollectionModel<Row>`. It supports performing unit tests on over 10,000 rows, even when the application is not in the window interface.
//! - When the query range is narrowed down, the filtering is only performed within the current `filtered_indices` range. This prevents the need to scroll through all items every time a key is pressed.
//! - When refreshing data, restore the placeholder based on the domain primary key. If there is already data in `busy == true` area, keep the original list unchanged without inserting any placeholders.
//! - Pre-cached `item_sizes: Rc<Vec<Size<Pixels>>>`; steady-state rendering with O(1) reference cloning, zero allocation per frame at the ten-thousand level.
//!
//! @author kongweiguang

use std::{cell::RefCell, ops::Range, rc::Rc};

use gpui_kit::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, IntoElement, KeyDownEvent,
    Pixels, Render, ScrollStrategy, SharedString, Size, Window,
    assets::IconName,
    component::{VirtualListScrollHandle, scroll::Scrollbar, v_virtual_list},
    div,
    prelude::*,
    px, size,
};

use crate::{theme::ThemeTokens, ui_surface};

/// The semantic events sent out by the virtual collection are used to update the details panel in the host's view or to trigger opening/execution actions.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VirtualCollectionEvent {
    /// The user has changed the currently selected row using the mouse or keyboard. (`None` indicates that the list is empty or the selection has been cleared.)
    SelectionChanged(Option<SharedString>),
    /// The user activated the currently selected row by pressing `Enter`.
    Activated(SharedString),
}

/// Customizable messages for both empty states and states where no matches are found. By default, neutral and recoverable Chinese/English prompts are provided.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct VirtualCollectionEmptyCopy {
    empty_icon: IconName,
    empty_title: SharedString,
    empty_detail: Option<SharedString>,
    no_match_title: SharedString,
    no_match_detail: Option<SharedString>,
}

impl Default for VirtualCollectionEmptyCopy {
    /// Provide a unified fallback message for products in the empty state and those with no matching results.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            empty_icon: IconName::Search,
            empty_title: crate::locale::text("暂无数据", "No items"),
            empty_detail: None,
            no_match_title: crate::locale::text("没有匹配项", "No matching items"),
            no_match_detail: Some(crate::locale::text(
                "请调整搜索关键词或清除筛选。",
                "Adjust the query or clear the filter.",
            )),
        }
    }
}

impl VirtualCollectionEmptyCopy {
    /// The icon used when the list is empty.
    ///
    /// @author kongweiguang
    pub(crate) fn empty_icon(mut self, icon: IconName) -> Self {
        self.empty_icon = icon;
        self
    }

    /// The title when the list is empty.
    ///
    /// @author kongweiguang
    pub(crate) fn empty_title(mut self, title: impl Into<SharedString>) -> Self {
        self.empty_title = title.into();
        self
    }

    /// Supplementary instructions for when the list is empty.
    ///
    /// @author kongweiguang
    pub(crate) fn empty_detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.empty_detail = Some(detail.into());
        self
    }

    /// Set the title to be displayed when no matches are found during the search.
    ///
    /// @author kongweiguang
    pub(crate) fn no_match_title(mut self, title: impl Into<SharedString>) -> Self {
        self.no_match_title = title.into();
        self
    }

    /// Set up additional instructions to provide guidance in case no results are found during the search.
    ///
    /// @author kongweiguang
    pub(crate) fn no_match_detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.no_match_detail = Some(detail.into());
        self
    }
}

type KeyExtractor<Row> = Rc<dyn Fn(&Row) -> SharedString>;
type RowMatcher<Row> = Rc<dyn Fn(&Row, &str) -> bool>;
type RowRenderer<Row> =
    Rc<dyn Fn(&Row, usize, bool, ThemeTokens, &mut Window, &mut App) -> AnyElement>;

/// The virtual collection data, filtering mechanisms, and keyboard-based selection models can be tested independently, without the need to remain within the GPUI window.
///
/// @author kongweiguang
pub(crate) struct VirtualCollectionModel<Row> {
    rows: Vec<Row>,
    filtered_indices: Vec<usize>,
    query: String,
    normalized_query: String,
    selected_key: Option<SharedString>,
    selected_visible_index: Option<usize>,
    busy: bool,
    error: Option<SharedString>,
    key_fn: KeyExtractor<Row>,
    filter_fn: RowMatcher<Row>,
}

impl<Row> VirtualCollectionModel<Row> {
    /// Create an empty model and bind the domain primary key extractor with the row matching function.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        key_fn: impl Fn(&Row) -> SharedString + 'static,
        filter_fn: impl Fn(&Row, &str) -> bool + 'static,
    ) -> Self {
        Self {
            rows: Vec::new(),
            filtered_indices: Vec::new(),
            query: String::new(),
            normalized_query: String::new(),
            selected_key: None,
            selected_visible_index: None,
            busy: false,
            error: None,
            key_fn: Rc::new(key_fn),
            filter_fn: Rc::new(filter_fn),
        }
    }

    /// Replace the entire dataset with the updated data, and recalculate the filter indexes based on the current query. This ensures that `selected_key` remains selected, without any loss of functionality.
    ///
    /// @author kongweiguang
    pub(crate) fn set_rows(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.rebuild_filtered_full();
    }

    /// Update the search query: When a new query further narrows down the search range based on the old one, only the currently visible subset will be scanned.
    ///
    /// @author kongweiguang
    pub(crate) fn set_query(&mut self, query: impl Into<String>) {
        let query = query.into();
        let normalized = query.trim().to_lowercase();
        if normalized == self.normalized_query {
            self.query = query;
            return;
        }
        let is_narrowing = !self.normalized_query.is_empty()
            && !normalized.is_empty()
            && normalized.starts_with(&self.normalized_query);
        self.query = query;
        self.normalized_query = normalized;
        if is_narrowing {
            self.rebuild_filtered_incremental();
        } else {
            self.rebuild_filtered_full();
        }
    }

    /// Clear the search query and restore all data rows. Keep `selected_key` as it still appears in the results.
    ///
    /// @author kongweiguang
    pub(crate) fn clear_query(&mut self) {
        self.set_query(String::new());
    }

    /// Update the placeholder status; when existing data is refreshed, `is_initial_loading()` remains `false`, preventing the insertion of skeleton placeholders.
    ///
    /// @author kongweiguang
    pub(crate) fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    /// Update or clear error messages. Note that error messages cannot be cleared while existing row data is still present in the system.
    ///
    /// @author kongweiguang
    pub(crate) fn set_error(&mut self, error: Option<SharedString>) {
        self.error = error;
    }

    /// Select the row based on the visible index; if out of range, `false` will be returned.
    ///
    /// @author kongweiguang
    pub(crate) fn select_visible_index(&mut self, visible_index: usize) -> bool {
        let Some(&raw_index) = self.filtered_indices.get(visible_index) else {
            return false;
        };
        let key = (self.key_fn)(&self.rows[raw_index]);
        let changed = self.selected_visible_index != Some(visible_index)
            || self.selected_key.as_ref() != Some(&key);
        self.selected_key = Some(key);
        self.selected_visible_index = Some(visible_index);
        changed
    }

    /// Select rows based on domain primary keys. If the key is not found during the query, only the key will be recorded, and the corresponding index will be set to null.
    ///
    /// @author kongweiguang
    pub(crate) fn select_key(&mut self, key: Option<SharedString>) -> bool {
        let prev_key = self.selected_key.clone();
        let prev_index = self.selected_visible_index;
        self.selected_key = key;
        self.sync_selected_visible_index();
        self.selected_key != prev_key || self.selected_visible_index != prev_index
    }

    /// Select items by moving them along the visible list, based on the offset indicated by the `Up`/`Down`/`PageUp`/`PageDown` keys. The beginning and end of the list will be automatically adjusted accordingly.
    ///
    /// @author kongweiguang
    pub(crate) fn move_selection(&mut self, delta: isize) -> bool {
        let len = self.filtered_indices.len();
        if len == 0 {
            return false;
        }
        let target = match self.selected_visible_index {
            Some(current) => current.saturating_add_signed(delta).min(len - 1),
            None if delta >= 0 => 0,
            None => len - 1,
        };
        self.select_visible_index(target)
    }

    /// The first visible record is selected.
    ///
    /// @author kongweiguang
    pub(crate) fn select_first(&mut self) -> bool {
        if self.filtered_indices.is_empty() {
            return false;
        }
        self.select_visible_index(0)
    }

    /// The last visible record is selected.
    ///
    /// @author kongweiguang
    pub(crate) fn select_last(&mut self) -> bool {
        let Some(last) = self.filtered_indices.len().checked_sub(1) else {
            return false;
        };
        self.select_visible_index(last)
    }

    /// Read the number of rows that are currently visible (after filtering).
    ///
    /// @author kongweiguang
    pub(crate) fn visible_len(&self) -> usize {
        self.filtered_indices.len()
    }

    /// Number of rows before filtering.
    ///
    /// @author kongweiguang
    pub(crate) fn total_len(&self) -> usize {
        self.rows.len()
    }

    /// Is there absolutely no original data at all?
    ///
    /// @author kongweiguang
    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// It indicates whether the current state is “there are original data available, but no matches found in the current query”.
    ///
    /// @author kongweiguang
    pub(crate) fn is_no_match(&self) -> bool {
        !self.rows.is_empty()
            && self.filtered_indices.is_empty()
            && !self.normalized_query.is_empty()
    }

    /// Only returns `true` when there is no data for the first time and it is still loading; during the refresh phase, the existing list remains unchanged.
    ///
    /// @author kongweiguang
    pub(crate) fn is_initial_loading(&self) -> bool {
        self.busy && self.rows.is_empty()
    }

    /// Data is being refreshed in the background. Some data is already available for viewing.
    ///
    /// @author kongweiguang
    pub(crate) fn is_refreshing(&self) -> bool {
        self.busy && !self.rows.is_empty()
    }

    /// Read the current error message.
    ///
    /// @author kongweiguang
    pub(crate) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// Read the current original search term.
    ///
    /// @author kongweiguang
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    /// Read the primary key of the currently selected field.
    ///
    /// @author kongweiguang
    pub(crate) fn selected_key(&self) -> Option<&SharedString> {
        self.selected_key.as_ref()
    }

    /// Read the visible index of the currently selected item in the filtered results.
    ///
    /// @author kongweiguang
    pub(crate) fn selected_visible_index(&self) -> Option<usize> {
        self.selected_visible_index
    }

    /// Get the row references corresponding to the specified visible index (O(1)).
    ///
    /// @author kongweiguang
    pub(crate) fn row_at_visible(&self, visible_index: usize) -> Option<&Row> {
        let &raw_index = self.filtered_indices.get(visible_index)?;
        self.rows.get(raw_index)
    }

    /// Get the row key corresponding to the specified visible index (O(1)).
    ///
    /// @author kongweiguang
    pub(crate) fn key_at_visible(&self, visible_index: usize) -> Option<SharedString> {
        let row = self.row_at_visible(visible_index)?;
        Some((self.key_fn)(row))
    }

    /// Read the references associated with the currently selected row.
    ///
    /// @author kongweiguang
    pub(crate) fn selected_row(&self) -> Option<&Row> {
        self.selected_visible_index
            .and_then(|ix| self.row_at_visible(ix))
    }

    /// Rebuild the index completely, including all relevant entries, and synchronize it with the already selected indexes.
    ///
    /// @author kongweiguang
    fn rebuild_filtered_full(&mut self) {
        self.filtered_indices.clear();
        if self.normalized_query.is_empty() {
            self.filtered_indices.extend(0..self.rows.len());
        } else {
            let normalized = &self.normalized_query;
            let matcher = &self.filter_fn;
            self.filtered_indices.extend(
                self.rows
                    .iter()
                    .enumerate()
                    .filter_map(|(ix, row)| matcher(row, normalized).then_some(ix)),
            );
        }
        self.sync_selected_visible_index();
    }

    /// When the query range is narrowed down, any indexes that still match the criteria are retained. This helps to reduce the complexity of single-filtering operations, allowing the size of the filterable data set to be reduced accordingly.
    ///
    /// @author kongweiguang
    fn rebuild_filtered_incremental(&mut self) {
        let normalized = &self.normalized_query;
        let matcher = &self.filter_fn;
        let rows = &self.rows;
        self.filtered_indices
            .retain(|&raw_ix| matcher(&rows[raw_ix], normalized));
        self.sync_selected_visible_index();
    }

    /// Reposition `selected_visible_index` based on the domain primary key, to prevent changes in the selected value due to data addition, deletion, or sorting operations.
    ///
    /// @author kongweiguang
    fn sync_selected_visible_index(&mut self) {
        let Some(selected_key) = self.selected_key.as_ref() else {
            self.selected_visible_index = None;
            return;
        };
        let key_fn = &self.key_fn;
        self.selected_visible_index = self
            .filtered_indices
            .iter()
            .position(|&raw_ix| &key_fn(&self.rows[raw_ix]) == selected_key);
    }
}

struct ItemSizesCache {
    row_height: Pixels,
    sizes: Rc<Vec<Size<Pixels>>>,
}

/// The ten-thousand-level virtual collection view based on `gpui_kit::component::v_virtual_list` strictly adheres to the principles of Pure Render Law.
///
/// In steady-state rendering, no reallocation is performed for `item_sizes`, full scanning is not
/// carried out, and loading skeletons are not inserted. Only callbacks are made for the visible
/// area, `render_row`. `item_sizes_cache` only saves the layout dimension vectors memoized in an
/// inert manner by `(row_height, visible_len)`. This does not affect the business state and does
/// not trigger repaint notifications.
///
/// @author kongweiguang
pub(crate) struct VirtualCollectionView<Row: 'static> {
    id: SharedString,
    model: VirtualCollectionModel<Row>,
    scroll_handle: VirtualListScrollHandle,
    focus_handle: FocusHandle,
    row_height_override: Option<Pixels>,
    item_sizes_cache: RefCell<ItemSizesCache>,
    empty_copy: VirtualCollectionEmptyCopy,
    page_step: usize,
    render_row: RowRenderer<Row>,
}

impl<Row: 'static> EventEmitter<VirtualCollectionEvent> for VirtualCollectionView<Row> {}

impl<Row: 'static> Focusable for VirtualCollectionView<Row> {
    /// Returns the keyboard focus handle of the collection itself, supporting activation via up/down keys, `Home`/`End`, and `Enter`.
    ///
    /// @author kongweiguang
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl<Row: 'static> VirtualCollectionView<Row> {
    /// Created a virtual collection view. `key_fn` is used to extract the stable primary key, while `filter_fn` is used to receive the query terms that have been converted to lowercase and stripped of any whitespace.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        id: impl Into<SharedString>,
        key_fn: impl Fn(&Row) -> SharedString + 'static,
        filter_fn: impl Fn(&Row, &str) -> bool + 'static,
        render_row: impl Fn(&Row, usize, bool, ThemeTokens, &mut Window, &mut App) -> AnyElement
        + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            model: VirtualCollectionModel::new(key_fn, filter_fn),
            scroll_handle: VirtualListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            row_height_override: None,
            item_sizes_cache: RefCell::new(ItemSizesCache {
                row_height: px(0.),
                sizes: Rc::new(Vec::new()),
            }),
            empty_copy: VirtualCollectionEmptyCopy::default(),
            page_step: 10,
            render_row: Rc::new(render_row),
        }
    }

    /// Overlaps the height of a single line (e.g., used for dual-line layouts specific to host trees). If not specified, it will automatically follow `theme.metrics.row_height`.
    ///
    /// @author kongweiguang
    pub(crate) fn set_row_height(&mut self, height: Option<Pixels>, cx: &mut Context<Self>) {
        if self.row_height_override == height {
            return;
        }
        self.row_height_override = height;
        if let Some(height) = height {
            self.invalidate_item_sizes(height);
        }
        cx.notify();
    }

    /// Customize the empty state design and avoid any matching prompts.
    ///
    /// @author kongweiguang
    pub(crate) fn set_empty_copy(
        &mut self,
        copy: VirtualCollectionEmptyCopy,
        cx: &mut Context<Self>,
    ) {
        self.empty_copy = copy;
        cx.notify();
    }

    /// Replace the data rows and synchronize the size cache according to the current number of rows. This will ensure that `selected_key` remains selected and the scrolling function continues to work properly.
    ///
    /// @author kongweiguang
    pub(crate) fn set_rows(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.model.set_rows(rows);
        self.sync_item_sizes_for_current_height();
        cx.notify();
    }

    /// Update the search terms and perform incremental filtering on the collection based on user requirements. At the same time, ensure that those items that still match the criteria remain in the filtered list.
    ///
    /// @author kongweiguang
    pub(crate) fn set_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        self.model.set_query(query);
        self.sync_item_sizes_for_current_height();
        cx.notify();
    }

    /// Clear the search terms and restore all data rows.
    ///
    /// @author kongweiguang
    pub(crate) fn clear_query(&mut self, cx: &mut Context<Self>) {
        self.model.clear_query();
        self.sync_item_sizes_for_current_height();
        cx.notify();
    }

    /// Set to busy status; existing list contents will not be cleared, and no skeleton rows will be inserted.
    ///
    /// @author kongweiguang
    pub(crate) fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        if self.model.busy == busy {
            return;
        }
        self.model.set_busy(busy);
        cx.notify();
    }

    /// Set or clear error messages; existing readable data will not be deleted.
    ///
    /// @author kongweiguang
    pub(crate) fn set_error(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        if self.model.error == error {
            return;
        }
        self.model.set_error(error);
        cx.notify();
    }

    /// Select the item by clicking on its primary key, then scroll it into the visible area.
    ///
    /// @author kongweiguang
    pub(crate) fn select_key(&mut self, key: Option<SharedString>, cx: &mut Context<Self>) {
        if self.model.select_key(key) {
            if let Some(ix) = self.model.selected_visible_index() {
                self.scroll_handle
                    .scroll_to_item(ix, ScrollStrategy::Nearest);
            }
            cx.emit(VirtualCollectionEvent::SelectionChanged(
                self.model.selected_key().cloned(),
            ));
            cx.notify();
        }
    }

    /// The underlying model is read-only, allowing the host to easily access the selected items, total number of rows, and filtering status.
    ///
    /// @author kongweiguang
    pub(crate) fn model(&self) -> &VirtualCollectionModel<Row> {
        &self.model
    }

    /// Borrow the scroll handle for external programmatic positioning.
    ///
    /// @author kongweiguang
    pub(crate) fn scroll_handle(&self) -> &VirtualListScrollHandle {
        &self.scroll_handle
    }

    /// The `item_sizes` cache is only recreated when the number of visible rows or the row height changes. This ensures that steady-state frames can achieve O(1) reference cloning efficiency.
    ///
    /// @author kongweiguang
    fn item_sizes_for(&self, row_height: Pixels, visible_len: usize) -> Rc<Vec<Size<Pixels>>> {
        let mut cache = self.item_sizes_cache.borrow_mut();
        if cache.row_height != row_height || cache.sizes.len() != visible_len {
            cache.row_height = row_height;
            cache.sizes = Rc::new(vec![size(px(0.), row_height); visible_len]);
        }
        Rc::clone(&cache.sizes)
    }

    /// Explicitly update the cache based on the determined row height (e.g., after `set_row_height` is applied).
    ///
    /// @author kongweiguang
    fn invalidate_item_sizes(&self, row_height: Pixels) {
        let len = self.model.visible_len();
        let mut cache = self.item_sizes_cache.borrow_mut();
        cache.row_height = row_height;
        cache.sizes = Rc::new(vec![size(px(0.), row_height); len]);
    }

    /// When the number of data rows or the filtered collection changes, the system reuses the last accurately measured row height for synchronization purposes. This prevents unnecessary degradation to the default hardcoded height.
    ///
    /// @author kongweiguang
    fn sync_item_sizes_for_current_height(&self) {
        let height = self
            .row_height_override
            .unwrap_or_else(|| self.item_sizes_cache.borrow().row_height);
        if height > px(0.) {
            self.invalidate_item_sizes(height);
        } else {
            self.item_sizes_cache.borrow_mut().sizes = Rc::new(Vec::new());
        }
    }

    /// The list navigation interface is unified with `Enter` activation. This prevents any consumed key presses from continuing to trigger additional pop-ups.
    ///
    /// @author kongweiguang
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let changed = match event.keystroke.key.as_str() {
            "up" => self.model.move_selection(-1),
            "down" => self.model.move_selection(1),
            "home" => self.model.select_first(),
            "end" => self.model.select_last(),
            "pageup" => self.model.move_selection(-(self.page_step as isize)),
            "pagedown" => self.model.move_selection(self.page_step as isize),
            "enter" => {
                if let Some(key) = self.model.selected_key().cloned() {
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.emit(VirtualCollectionEvent::Activated(key));
                }
                return;
            }
            _ => return,
        };
        window.prevent_default();
        cx.stop_propagation();
        if changed {
            if let Some(ix) = self.model.selected_visible_index() {
                self.scroll_handle
                    .scroll_to_item(ix, ScrollStrategy::Nearest);
            }
            cx.emit(VirtualCollectionEvent::SelectionChanged(
                self.model.selected_key().cloned(),
            ));
            cx.notify();
        }
    }

    /// Only the visible area calculated by `v_virtual_list` is rendered, maintaining a constant O(visible) cost.
    ///
    /// @author kongweiguang
    fn render_visible_rows(
        &mut self,
        visible_range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = ThemeTokens::current(window, cx);
        let selected_index = self.model.selected_visible_index();
        let render_row = Rc::clone(&self.render_row);
        let mut elements = Vec::with_capacity(visible_range.len());
        for visible_index in visible_range {
            let Some(row) = self.model.row_at_visible(visible_index) else {
                continue;
            };
            let is_selected = selected_index == Some(visible_index);
            elements.push(render_row(
                row,
                visible_index,
                is_selected,
                theme,
                window,
                cx,
            ));
        }
        elements
    }
}

impl<Row: 'static> Render for VirtualCollectionView<Row> {
    /// Pure declarative rendering of virtual scrolling areas, error messages, and empty/matchless states; `item_sizes` operates with O(1) efficiency based on density and rem inertia caching.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let row_height = self.row_height_override.unwrap_or(theme.metrics.row_height);
        let visible_len = self.model.visible_len();
        let error = self.model.error().cloned();
        let focused = self.focus_handle.is_focused(window);

        let body: AnyElement = if visible_len == 0 {
            if let Some(error) = error {
                ui_surface::panel_empty_state(
                    theme,
                    IconName::TriangleAlert,
                    crate::locale::text("加载失败", "Failed to load"),
                    Some(error),
                )
                .into_any_element()
            } else if self.model.is_no_match() {
                ui_surface::panel_empty_state(
                    theme,
                    IconName::Search,
                    self.empty_copy.no_match_title.clone(),
                    self.empty_copy.no_match_detail.clone(),
                )
                .into_any_element()
            } else {
                ui_surface::panel_empty_state(
                    theme,
                    self.empty_copy.empty_icon,
                    self.empty_copy.empty_title.clone(),
                    self.empty_copy.empty_detail.clone(),
                )
                .into_any_element()
            }
        } else {
            let item_sizes = self.item_sizes_for(row_height, visible_len);
            let list = v_virtual_list(
                cx.entity().clone(),
                self.id.clone(),
                item_sizes,
                Self::render_visible_rows,
            )
            .with_scroll_handle(&self.scroll_handle);
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap / 2.)
                // If the refresh attempt fails, the existing readable data will be retained. Only error messages that are clearly identifiable will be displayed at the top.
                .when_some(error, |col, error| {
                    col.child(super::form_builder::render_error_notice(theme, error))
                })
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(list)
                        .child(Scrollbar::vertical(&self.scroll_handle)),
                )
                .into_any_element()
        };

        div()
            .id(SharedString::from(format!("{}-container", self.id)))
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // `kit.rs` globally disables the extended focus ring; always reserves a 1px border space and highlights during focus, preventing 1px layout jitter.
            .border_1()
            .border_color(if focused {
                theme.accent
            } else {
                theme.border.opacity(0.)
            })
            .rounded(theme.control_radius)
            .track_focus(&self.focus_handle)
            .key_context("VirtualCollection")
            .on_key_down(cx.listener(Self::on_key_down))
            .child(body)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_virtual_collection.rs"]
mod tests;

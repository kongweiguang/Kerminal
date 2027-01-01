//! 万级虚拟化可筛选列表/表格原语：恒定 O(visible) 渲染、稳定主键选择、键盘导航与零占位抖动。
//!
//! 设计要点：
//! - 过滤与选择状态收敛在纯数据模型 `VirtualCollectionModel<Row>` 中，支持脱离窗口做 10,000+ 行单测；
//! - 查询追加收窄时仅在当前 `filtered_indices` 内增量过滤，避免每次按键重扫全集；
//! - 刷新数据时按领域主键恢复 `selected_key`，且 `busy == true` 且已有数据时保留原列表不插骨架占位；
//! - 预缓存 `item_sizes: Rc<Vec<Size<Pixels>>>`，稳态渲染 O(1) 引用克隆，零每帧万级分配。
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

/// 虚拟集合对外发出的语义事件，供宿主视图更新详情面板或触发打开/执行动作。
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VirtualCollectionEvent {
    /// 用户通过鼠标或键盘变更了当前选中行（`None` 表示列表为空或选择被清空）。
    SelectionChanged(Option<SharedString>),
    /// 用户按 `Enter` 激活了当前选中行。
    Activated(SharedString),
}

/// 空态与无匹配态的可定制文案，默认提供中性且可恢复的中文/英文提示。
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
    /// 提供产品统一的空态与无匹配回退文案。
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
    /// 设置列表为空时的图标。
    ///
    /// @author kongweiguang
    pub(crate) fn empty_icon(mut self, icon: IconName) -> Self {
        self.empty_icon = icon;
        self
    }

    /// 设置列表为空时的标题。
    ///
    /// @author kongweiguang
    pub(crate) fn empty_title(mut self, title: impl Into<SharedString>) -> Self {
        self.empty_title = title.into();
        self
    }

    /// 设置列表为空时的辅助说明。
    ///
    /// @author kongweiguang
    pub(crate) fn empty_detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.empty_detail = Some(detail.into());
        self
    }

    /// 设置搜索无匹配时的标题。
    ///
    /// @author kongweiguang
    pub(crate) fn no_match_title(mut self, title: impl Into<SharedString>) -> Self {
        self.no_match_title = title.into();
        self
    }

    /// 设置搜索无匹配时的辅助说明。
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

/// 脱离 GPUI 窗口可独立测试的虚拟集合数据、过滤与键盘选择模型。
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
    /// 创建空模型并绑定领域主键提取器与行匹配函数。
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

    /// 替换完整数据集并按当前查询重算过滤索引，尽可能保持 `selected_key` 选中不丢失。
    ///
    /// @author kongweiguang
    pub(crate) fn set_rows(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.rebuild_filtered_full();
    }

    /// 更新搜索查询：当新查询在旧查询基础上继续收窄时，仅扫描当前可见子集。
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

    /// 清空搜索查询并恢复全部数据行，同时保留仍在结果中的 `selected_key`。
    ///
    /// @author kongweiguang
    pub(crate) fn clear_query(&mut self) {
        self.set_query(String::new());
    }

    /// 更新忙标志；已有数据刷新时 `is_initial_loading()` 仍为 `false`，禁止插入骨架占位。
    ///
    /// @author kongweiguang
    pub(crate) fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    /// 更新或清除错误消息；错误不清空当前已有行数据。
    ///
    /// @author kongweiguang
    pub(crate) fn set_error(&mut self, error: Option<SharedString>) {
        self.error = error;
    }

    /// 按可见索引选中行；越界时返回 `false`。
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

    /// 按领域主键选中行（若当前查询过滤掉了该键，仅记录键并将可见索引置空）。
    ///
    /// @author kongweiguang
    pub(crate) fn select_key(&mut self, key: Option<SharedString>) -> bool {
        let prev_key = self.selected_key.clone();
        let prev_index = self.selected_visible_index;
        self.selected_key = key;
        self.sync_selected_visible_index();
        self.selected_key != prev_key || self.selected_visible_index != prev_index
    }

    /// 沿可见列表按偏移移动选择（支持键盘 `Up`/`Down`/`PageUp`/`PageDown`），首尾自动夹紧。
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

    /// 选中第一条可见记录。
    ///
    /// @author kongweiguang
    pub(crate) fn select_first(&mut self) -> bool {
        if self.filtered_indices.is_empty() {
            return false;
        }
        self.select_visible_index(0)
    }

    /// 选中最后一条可见记录。
    ///
    /// @author kongweiguang
    pub(crate) fn select_last(&mut self) -> bool {
        let Some(last) = self.filtered_indices.len().checked_sub(1) else {
            return false;
        };
        self.select_visible_index(last)
    }

    /// 读取当前可见（过滤后）行数。
    ///
    /// @author kongweiguang
    pub(crate) fn visible_len(&self) -> usize {
        self.filtered_indices.len()
    }

    /// 读取过滤前总行数。
    ///
    /// @author kongweiguang
    pub(crate) fn total_len(&self) -> usize {
        self.rows.len()
    }

    /// 是否完全没有原始数据。
    ///
    /// @author kongweiguang
    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// 是否处于“有原始数据但当前查询无匹配”的状态。
    ///
    /// @author kongweiguang
    pub(crate) fn is_no_match(&self) -> bool {
        !self.rows.is_empty()
            && self.filtered_indices.is_empty()
            && !self.normalized_query.is_empty()
    }

    /// 仅当首次无任何数据且正在加载时返回 `true`；刷新阶段保持已有列表不抖动。
    ///
    /// @author kongweiguang
    pub(crate) fn is_initial_loading(&self) -> bool {
        self.busy && self.rows.is_empty()
    }

    /// 后台刷新中且已有可见数据。
    ///
    /// @author kongweiguang
    pub(crate) fn is_refreshing(&self) -> bool {
        self.busy && !self.rows.is_empty()
    }

    /// 读取当前错误消息。
    ///
    /// @author kongweiguang
    pub(crate) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// 读取当前原始搜索词。
    ///
    /// @author kongweiguang
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    /// 读取当前选中项领域主键。
    ///
    /// @author kongweiguang
    pub(crate) fn selected_key(&self) -> Option<&SharedString> {
        self.selected_key.as_ref()
    }

    /// 读取当前选中项在过滤结果中的可见索引。
    ///
    /// @author kongweiguang
    pub(crate) fn selected_visible_index(&self) -> Option<usize> {
        self.selected_visible_index
    }

    /// 获取指定可见索引对应的行引用（O(1)）。
    ///
    /// @author kongweiguang
    pub(crate) fn row_at_visible(&self, visible_index: usize) -> Option<&Row> {
        let &raw_index = self.filtered_indices.get(visible_index)?;
        self.rows.get(raw_index)
    }

    /// 获取指定可见索引对应的行键（O(1)）。
    ///
    /// @author kongweiguang
    pub(crate) fn key_at_visible(&self, visible_index: usize) -> Option<SharedString> {
        let row = self.row_at_visible(visible_index)?;
        Some((self.key_fn)(row))
    }

    /// 读取当前选中行引用。
    ///
    /// @author kongweiguang
    pub(crate) fn selected_row(&self) -> Option<&Row> {
        self.selected_visible_index
            .and_then(|ix| self.row_at_visible(ix))
    }

    /// 全量重建过滤索引并同步稳定选中索引。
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

    /// 查询收窄时原地保留仍匹配的索引，将单次过滤复杂度收敛到上一次可见集规模。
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

    /// 按领域主键重新定位 `selected_visible_index`，防止数据增删或排序导致选中漂移。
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

/// 基于 `gpui_kit::component::v_virtual_list` 的万级虚拟集合视图，严格遵循 Pure Render Law。
///
/// 稳态渲染不重分配 `item_sizes`、不执行全量扫描、不插入加载骨架，仅对可视区间回调 `render_row`。
/// `item_sizes_cache` 仅保存按 `(row_height, visible_len)` 惰性 memoize 的布局尺寸向量，
/// 不影响业务状态且不触发重绘通知。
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
    /// 返回集合自身的键盘焦点句柄，支撑上下键、`Home`/`End` 与 `Enter` 激活。
    ///
    /// @author kongweiguang
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl<Row: 'static> VirtualCollectionView<Row> {
    /// 创建虚拟集合视图；`key_fn` 提取稳定主键，`filter_fn` 接收已小写去空白的查询词。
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

    /// 覆盖单行高度（例如主机树专用双行密度），未设置时自动跟随 `theme.metrics.row_height`。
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

    /// 定制空态与无匹配提示文案。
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

    /// 替换数据行并使尺寸缓存按当前行数同步，保持 `selected_key` 选中与滚动稳定。
    ///
    /// @author kongweiguang
    pub(crate) fn set_rows(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.model.set_rows(rows);
        self.sync_item_sizes_for_current_height();
        cx.notify();
    }

    /// 更新搜索词并按需增量收缩过滤集合，同时保持仍匹配的选中项。
    ///
    /// @author kongweiguang
    pub(crate) fn set_query(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        self.model.set_query(query);
        self.sync_item_sizes_for_current_height();
        cx.notify();
    }

    /// 清除搜索词并恢复全部数据行。
    ///
    /// @author kongweiguang
    pub(crate) fn clear_query(&mut self, cx: &mut Context<Self>) {
        self.model.clear_query();
        self.sync_item_sizes_for_current_height();
        cx.notify();
    }

    /// 设置忙碌状态；不会清空既有列表内容或插入骨架行。
    ///
    /// @author kongweiguang
    pub(crate) fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        if self.model.busy == busy {
            return;
        }
        self.model.set_busy(busy);
        cx.notify();
    }

    /// 设置或清除错误消息；不抹除已有可读数据。
    ///
    /// @author kongweiguang
    pub(crate) fn set_error(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        if self.model.error == error {
            return;
        }
        self.model.set_error(error);
        cx.notify();
    }

    /// 按领域主键选中并滚动至可视区域。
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

    /// 只读借用底层模型，方便宿主读取选中项、总行数与筛选状态。
    ///
    /// @author kongweiguang
    pub(crate) fn model(&self) -> &VirtualCollectionModel<Row> {
        &self.model
    }

    /// 借用滚动句柄，供外部程序化定位。
    ///
    /// @author kongweiguang
    pub(crate) fn scroll_handle(&self) -> &VirtualListScrollHandle {
        &self.scroll_handle
    }

    /// 仅在可见行数或行高变化时重建 `item_sizes` 缓存，使稳态帧实现 O(1) 引用克隆。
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

    /// 显式按已确定的行高更新缓存（如 `set_row_height` 覆盖后）。
    ///
    /// @author kongweiguang
    fn invalidate_item_sizes(&self, row_height: Pixels) {
        let len = self.model.visible_len();
        let mut cache = self.item_sizes_cache.borrow_mut();
        cache.row_height = row_height;
        cache.sizes = Rc::new(vec![size(px(0.), row_height); len]);
    }

    /// 数据行或过滤集合变化时复用上一次真实测得的行高同步缓存，避免无谓退化为默认硬编码高度。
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

    /// 统一处理列表键盘导航与 `Enter` 激活，阻止已消费按键继续冒泡至外层弹窗。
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

    /// 仅渲染 `v_virtual_list` 计算出的可视区间，保持恒定 O(visible) 成本。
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
    /// 纯声明式渲染虚拟滚动区、错误信息与空态/无匹配态；`item_sizes` 按密度与 rem 惰性缓存为 O(1)。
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
                // 刷新失败时保留既有可读行数据，仅在顶部展示可辨识错误提示。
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
            // `kit.rs` 全局关闭外扩 focus_ring；始终预留 1px 边框槽并在聚焦时高亮，避免 1px 布局抖动。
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

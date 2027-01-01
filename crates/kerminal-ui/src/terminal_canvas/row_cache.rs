//! 终端画布持久行布局缓存与零分配 scratch 缓冲区。
//!
//! 稳态帧下每行以 `(viewport_row -> Arc::ptr_eq(&row.runs))` 走 O(1) 数组索引命中，
//! 滚动时再回退到按 `Arc::as_ptr` 建立的指针表，从而消除重复 text shaping 与逐段堆分配。
//! 每个缓存槽强引用 `Arc<[TerminalRun]>`，从根源杜绝释放后地址复用造成的 ABA 误命中。
//! 光标闪烁、视觉响铃与快捷提示位于独立轻量覆盖层，不进入行缓存键，因此闪烁帧完全跳过行循环。
//!
//! @author kongweiguang

use std::collections::HashMap;
#[cfg(feature = "acceptance-metrics")]
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{Bounds, Hsla, Path, Pixels, Point, ShapedLine, SharedString, point, px, size};
use kerminal_application::preferences::TerminalFontWeight;
use kerminal_domain::identity::SessionId;
use kerminal_terminal::snapshot::{
    TerminalCursorCell, TerminalCursorShape, TerminalPalette, TerminalRgb, TerminalRow,
    TerminalRun, TerminalSelection,
};

use super::overlay::{CellOverlaySpan, TerminalCellOverlay, TerminalOverlayKind};
use super::selection_geometry::SelectionRowSpan;
#[cfg(feature = "acceptance-metrics")]
use crate::acceptance_metrics::TerminalEchoTarget;
use crate::terminal_metrics::TerminalMetrics;

/// 行缓存最大容量上限；避免异常大窗口或剧烈滚动时长期持有过多已塑形字形。
const MAX_ROW_CACHE_ENTRIES: usize = 512;
/// 最小保留槽位，覆盖常见 24–64 行终端并给 1 行滚动留出完整复用空间。
const MIN_ROW_CACHE_ENTRIES: usize = 128;

/// 字体度量与缩放的精确缓存键；任一影响塑形或网格几何的参数变化都必须失效旧行布局。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MetricsCacheKey {
    pub font_family: SharedString,
    pub font_fallbacks: Option<Arc<Vec<String>>>,
    pub font_size_bits: u32,
    pub line_height_bits: u32,
    pub cell_width_bits: u32,
    pub font_weight: TerminalFontWeight,
    pub font_ligatures: bool,
    pub minimum_contrast_bits: u32,
    pub inset_bits: u32,
    pub scale_factor_bits: u32,
}

impl MetricsCacheKey {
    /// 从当前帧度量与真实设备缩放提取不可变键，避免浮点 NaN/负零导致误命中。
    ///
    /// @author kongweiguang
    pub(crate) fn from_metrics(
        metrics: &TerminalMetrics,
        cell_width: Pixels,
        scale_factor: f32,
    ) -> Self {
        Self {
            font_family: metrics.font_family.clone(),
            font_fallbacks: metrics.font_fallbacks.as_ref().map(|fb| fb.0.clone()),
            font_size_bits: metrics.font_size.to_bits(),
            line_height_bits: metrics.line_height.to_bits(),
            cell_width_bits: cell_width.as_f32().to_bits(),
            font_weight: metrics.font_weight,
            font_ligatures: metrics.font_ligatures,
            minimum_contrast_bits: metrics.minimum_contrast.to_bits(),
            inset_bits: metrics.inset.to_bits(),
            scale_factor_bits: scale_factor.to_bits(),
        }
    }
}

/// 行级缓存共享的全局环境键；仅在字体、调色板、选区配色或可见列数变化时清空行缓存。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RowCacheEpoch {
    pub metrics: MetricsCacheKey,
    pub palette: TerminalPalette,
    /// 直接保存 `(background, foreground_fallback)` 满足 `Eq` 且不改动共享 `theme/terminal.rs`。
    pub selection_style_rgb: (TerminalRgb, TerminalRgb),
    pub visible_columns: u16,
}

/// 整层行绘制快照键；光标闪烁与视觉响铃不进入此键，命中后直接跳过整轮行迭代。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RowLayerCacheKey {
    pub session_id: SessionId,
    pub revision: u64,
    pub scrollback_offset: usize,
    pub selection: Option<TerminalSelection>,
    pub overlays: Arc<[TerminalCellOverlay]>,
    pub row_limit: u16,
    pub visible_columns: u16,
    pub bounds_origin_bits: (u32, u32),
    pub bounds_size_bits: (u32, u32),
    pub metrics: MetricsCacheKey,
    pub palette: TerminalPalette,
}

/// 相对内容左上角与单行顶部的局部矩形；垂直滚动与窗格平移时无需重新塑形。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LocalRect {
    pub x: f32,
    pub width: f32,
}

impl LocalRect {
    /// 将行局部横向矩形投影到当前帧屏幕坐标，并夹紧到内容区右底边界。
    ///
    /// @author kongweiguang
    #[inline]
    pub(crate) fn to_bounds(
        self,
        content_left: Pixels,
        row_top: Pixels,
        content_right: Pixels,
        row_bottom: Pixels,
    ) -> Option<Bounds<Pixels>> {
        let left = (content_left + px(self.x)).max(content_left);
        let right = (content_left + px(self.x + self.width)).min(content_right);
        (right > left && row_bottom > row_top).then(|| {
            gpui_kit::bounds(
                point(left, row_top),
                size(right - left, row_bottom - row_top),
            )
        })
    }
}

/// 行局部已塑形文本 run；保存原始列范围供 `acceptance-metrics` 精确匹配探针字符。
#[derive(Clone, Debug)]
pub(crate) struct LocalPaintedRun {
    pub origin_offset_x: f32,
    pub origin_offset_y: f32,
    pub clip_left: f32,
    pub clip_right: f32,
    pub line: ShapedLine,
    #[cfg(feature = "acceptance-metrics")]
    pub columns: Range<u16>,
}

/// 单行缓存条目；强持有 `runs_arc` 阻止 ABA 指针复用，同时保留完整覆盖区间做精确校验。
#[derive(Clone, Debug)]
pub(crate) struct CachedRowLayout {
    pub runs_arc: Arc<[TerminalRun]>,
    pub row_spans: Vec<CellOverlaySpan>,
    pub selection_span: Option<(u16, u16)>,
    pub terminal_backgrounds: Vec<(LocalRect, Hsla)>,
    pub overlay_backgrounds: Vec<(LocalRect, Hsla)>,
    pub painted_runs: Vec<LocalPaintedRun>,
    /// Linux 缩放 PUA 图标会按绝对基线做设备像素对齐；仅此类行额外记录原点相位。
    pub has_fitted_icon: bool,
    pub icon_origin_phase_bits: Option<(u32, u32)>,
    pub last_used_frame: u64,
}

impl CachedRowLayout {
    /// 判断该条目是否与目标行内容及覆盖状态完全一致；`ptr_eq` 为最常见 O(1) 快路径。
    ///
    /// @author kongweiguang
    #[inline]
    pub(crate) fn matches_row(
        &self,
        row: &TerminalRow,
        row_spans: &[CellOverlaySpan],
        icon_origin_phase_bits: (u32, u32),
    ) -> bool {
        if self.has_fitted_icon && self.icon_origin_phase_bits != Some(icon_origin_phase_bits) {
            return false;
        }
        if self.row_spans.as_slice() != row_spans {
            return false;
        }
        Arc::ptr_eq(&self.runs_arc, &row.runs)
    }

    /// 当引擎未复用 `Arc` 但文本与样式字节未变时，仍可复用已塑形结果并刷新强引用指针。
    ///
    /// 字节比对远快于 HarfBuzz/DirectWrite 塑形，因此即便上游暂未共享 `Arc` 也能避免重塑。
    ///
    /// @author kongweiguang
    #[inline]
    pub(crate) fn matches_row_content(
        &self,
        row: &TerminalRow,
        row_spans: &[CellOverlaySpan],
        icon_origin_phase_bits: (u32, u32),
    ) -> bool {
        if self.has_fitted_icon && self.icon_origin_phase_bits != Some(icon_origin_phase_bits) {
            return false;
        }
        if self.row_spans.as_slice() != row_spans {
            return false;
        }
        self.runs_arc.as_ref() == row.runs.as_ref()
    }
}

/// 缓存命中与重建计数，供单测和基准量化验证稳态零重塑特性。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RowCacheStats {
    pub row_layer_hits: u64,
    pub row_ptr_hits: u64,
    pub row_content_hits: u64,
    pub row_misses: u64,
    pub shapes_performed: u64,
    pub selection_path_hits: u64,
    pub selection_path_rebuilds: u64,
    pub cursor_glyph_hits: u64,
    pub cursor_glyph_shapes: u64,
    pub epoch_resets: u64,
}

/// 持久行布局缓存：先查 `viewport_row` 平铺槽（零哈希），未命中再查 `Arc` 指针表以复用滚动行。
///
/// @author kongweiguang
#[derive(Default)]
pub(crate) struct RowLayoutCache {
    epoch: Option<RowCacheEpoch>,
    frame_counter: u64,
    entries: Vec<Option<CachedRowLayout>>,
    free_slots: Vec<usize>,
    by_viewport: Vec<Option<usize>>,
    by_runs_ptr: HashMap<usize, usize>,
    pub(crate) stats: RowCacheStats,
}

impl RowLayoutCache {
    /// 开始新一帧：若全局字体、调色板、选区配色或列数改变，则清空全部行条目。
    ///
    /// @author kongweiguang
    pub(crate) fn begin_frame(&mut self, epoch: &RowCacheEpoch) {
        self.frame_counter = self.frame_counter.saturating_add(1);
        if self.epoch.as_ref() != Some(epoch) {
            self.clear_entries();
            self.epoch = Some(epoch.clone());
            self.stats.epoch_resets = self.stats.epoch_resets.saturating_add(1);
        }
    }

    /// 清空全部缓存条目但保留底层 `Vec`/`HashMap` 容量，防止切换主题时产生瞬时内存抖动。
    ///
    /// @author kongweiguang
    pub(crate) fn clear_entries(&mut self) {
        self.entries.clear();
        self.free_slots.clear();
        self.by_viewport.clear();
        self.by_runs_ptr.clear();
    }

    /// 返回当前已驻留的有效行缓存条目数，供淘汰决策与有界性回归测试共用。
    ///
    /// @author kongweiguang
    pub(crate) fn live_entry_count(&self) -> usize {
        self.entries.len().saturating_sub(self.free_slots.len())
    }

    /// 先按 `viewport_row` 做 O(1) 指针命中，再按 `Arc::as_ptr` 查找滚动行，最后做内容比对回退。
    ///
    /// 命中时直接更新 `last_used_frame` 并返回槽位索引，避免任何拷贝或哈希分配。
    ///
    /// @author kongweiguang
    pub(crate) fn lookup_row(
        &mut self,
        row: &TerminalRow,
        row_spans: &[CellOverlaySpan],
        icon_origin_phase_bits: (u32, u32),
    ) -> Option<usize> {
        let viewport_index = usize::from(row.viewport_row);
        if let Some(Some(slot)) = self.by_viewport.get(viewport_index)
            && let Some(entry) = self.entries.get_mut(*slot).and_then(Option::as_mut)
            && entry.matches_row(row, row_spans, icon_origin_phase_bits)
        {
            entry.last_used_frame = self.frame_counter;
            self.stats.row_ptr_hits = self.stats.row_ptr_hits.saturating_add(1);
            return Some(*slot);
        }

        let ptr_key = Arc::as_ptr(&row.runs) as *const () as usize;
        if let Some(&slot) = self.by_runs_ptr.get(&ptr_key)
            && let Some(entry) = self.entries.get_mut(slot).and_then(Option::as_mut)
            && entry.matches_row(row, row_spans, icon_origin_phase_bits)
        {
            entry.last_used_frame = self.frame_counter;
            self.bind_viewport(viewport_index, slot);
            self.stats.row_ptr_hits = self.stats.row_ptr_hits.saturating_add(1);
            return Some(slot);
        }

        if let Some(Some(slot)) = self.by_viewport.get(viewport_index)
            && let Some(entry) = self.entries.get_mut(*slot).and_then(Option::as_mut)
            && entry.matches_row_content(row, row_spans, icon_origin_phase_bits)
        {
            let slot = *slot;
            let old_ptr = Arc::as_ptr(&entry.runs_arc) as *const () as usize;
            if old_ptr != ptr_key {
                if self.by_runs_ptr.get(&old_ptr) == Some(&slot) {
                    self.by_runs_ptr.remove(&old_ptr);
                }
                entry.runs_arc = row.runs.clone();
                self.by_runs_ptr.insert(ptr_key, slot);
            }
            entry.last_used_frame = self.frame_counter;
            self.stats.row_content_hits = self.stats.row_content_hits.saturating_add(1);
            return Some(slot);
        }

        self.stats.row_misses = self.stats.row_misses.saturating_add(1);
        None
    }

    /// 按槽位借用已命中的行布局；仅在 `lookup_row` 或 `insert_row` 返回有效槽位后调用。
    ///
    /// @author kongweiguang
    #[inline]
    pub(crate) fn entry(&self, slot: usize) -> Option<&CachedRowLayout> {
        self.entries.get(slot).and_then(Option::as_ref)
    }

    /// 写入新塑形的行布局，并在超出窗口自适应上限时淘汰最久未访问的槽位。
    ///
    /// @author kongweiguang
    pub(crate) fn insert_row(
        &mut self,
        viewport_row: u16,
        row_limit: u16,
        mut layout: CachedRowLayout,
    ) -> usize {
        layout.last_used_frame = self.frame_counter;
        let ptr_key = Arc::as_ptr(&layout.runs_arc) as *const () as usize;
        let max_entries = usize::from(row_limit)
            .saturating_mul(2)
            .clamp(MIN_ROW_CACHE_ENTRIES, MAX_ROW_CACHE_ENTRIES);
        self.evict_if_needed(max_entries);

        let slot = if let Some(slot) = self.free_slots.pop() {
            if let Some(previous) = self.entries[slot].replace(layout) {
                self.remove_ptr_binding(slot, &previous.runs_arc);
            }
            slot
        } else {
            let slot = self.entries.len();
            self.entries.push(Some(layout));
            slot
        };
        self.by_runs_ptr.insert(ptr_key, slot);
        self.bind_viewport(usize::from(viewport_row), slot);
        slot
    }

    /// 记录指定行已关联的 `viewport_row`，必要时扩张平铺槽数组。
    ///
    /// @author kongweiguang
    fn bind_viewport(&mut self, viewport_index: usize, slot: usize) {
        if self.by_viewport.len() <= viewport_index {
            self.by_viewport.resize(viewport_index + 1, None);
        }
        self.by_viewport[viewport_index] = Some(slot);
    }

    /// 从指针索引表中移除旧槽位，避免错误删除新条目已覆写的同地址记录。
    ///
    /// @author kongweiguang
    fn remove_ptr_binding(&mut self, slot: usize, runs_arc: &Arc<[TerminalRun]>) {
        let ptr_key = Arc::as_ptr(runs_arc) as *const () as usize;
        if self.by_runs_ptr.get(&ptr_key) == Some(&slot) {
            self.by_runs_ptr.remove(&ptr_key);
        }
    }

    /// 超出容量上限时仅淘汰非当前帧访问的最旧条目，保证同帧内不会相互驱逐。
    ///
    /// @author kongweiguang
    fn evict_if_needed(&mut self, max_entries: usize) {
        let live_count = self.live_entry_count();
        if live_count < max_entries {
            return;
        }
        let target_count = max_entries.saturating_sub(1);
        let mut excess = live_count.saturating_sub(target_count);
        while excess > 0 {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter_map(|(slot, entry)| {
                    entry
                        .as_ref()
                        .filter(|entry| entry.last_used_frame < self.frame_counter)
                        .map(|entry| (slot, entry.last_used_frame))
                })
                .min_by_key(|&(_, frame)| frame);
            let Some((slot, _)) = oldest else {
                break;
            };
            if let Some(removed) = self.entries[slot].take() {
                self.remove_ptr_binding(slot, &removed.runs_arc);
                for mapped in &mut self.by_viewport {
                    if *mapped == Some(slot) {
                        *mapped = None;
                    }
                }
                self.free_slots.push(slot);
            }
            excess -= 1;
        }
    }
}

/// 连续选区路径缓存；仅在选区区间或画布几何变更时重建 `PathBuilder`。
#[derive(Default)]
pub(crate) struct CachedSelectionPaths {
    spans: Vec<SelectionRowSpan>,
    bounds_bits: Option<((u32, u32), (u32, u32))>,
    cell_width_bits: u32,
    line_height_bits: u32,
    inset_bits: u32,
    color: Option<Hsla>,
    pub(crate) paths: Vec<(Path, Hsla)>,
}

/// 连续选区路径的几何与配色键；打包后消除长参数列表并确保判等与更新同源。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SelectionPathStyle {
    pub bounds: Bounds<Pixels>,
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub inset: Pixels,
    pub color: Hsla,
}

impl CachedSelectionPaths {
    /// 判断现有路径是否可零分配复用；相同几何与区间直接保留 `Arc<[PathCurve]>`。
    ///
    /// @author kongweiguang
    pub(crate) fn matches(&self, spans: &[SelectionRowSpan], style: SelectionPathStyle) -> bool {
        self.bounds_bits == Some(bounds_bits(style.bounds))
            && self.cell_width_bits == style.cell_width.as_f32().to_bits()
            && self.line_height_bits == style.line_height.as_f32().to_bits()
            && self.inset_bits == style.inset.as_f32().to_bits()
            && self.color == Some(style.color)
            && self.spans.as_slice() == spans
    }

    /// 写入新构建的路径集合，并复用 `spans` 缓冲区容量。
    ///
    /// @author kongweiguang
    pub(crate) fn update(
        &mut self,
        spans: &[SelectionRowSpan],
        style: SelectionPathStyle,
        paths: Vec<(Path, Hsla)>,
    ) {
        self.spans.clear();
        self.spans.extend_from_slice(spans);
        self.bounds_bits = Some(bounds_bits(style.bounds));
        self.cell_width_bits = style.cell_width.as_f32().to_bits();
        self.line_height_bits = style.line_height.as_f32().to_bits();
        self.inset_bits = style.inset.as_f32().to_bits();
        self.color = Some(style.color);
        self.paths = paths;
    }

    /// 清空当前选区路径但保留 `spans` 容量。
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.spans.clear();
        self.bounds_bits = None;
        self.color = None;
        self.paths.clear();
    }
}

/// 块光标反色字形缓存；光标闪烁切换时零文本塑形。
#[derive(Clone, Debug)]
pub(crate) struct CachedCursorGlyph {
    pub cell: TerminalCursorCell,
    pub shape: TerminalCursorShape,
    pub cursor_row: u16,
    pub cursor_column: u16,
    pub visible_columns: u16,
    pub metrics: MetricsCacheKey,
    pub palette: TerminalPalette,
    pub origin_phase_bits: (u32, u32),
    pub line: ShapedLine,
    pub origin_offset: Point<Pixels>,
}

/// 滚动回底箭头缓存；避免每帧重复塑形固定符号 `"↓"`。
#[derive(Clone, Debug)]
pub(crate) struct CachedScrollArrow {
    pub font_family: SharedString,
    pub color: Hsla,
    pub line: ShapedLine,
}

/// 快捷选择标签字形缓存；前缀高亮切换或静止帧不重复塑形相同标签。
#[derive(Clone, Debug)]
pub(crate) struct CachedHintGlyph {
    pub text: String,
    pub font_family: SharedString,
    pub font_size_bits: u32,
    pub color: Hsla,
    pub line: ShapedLine,
}

/// 已定位到屏幕坐标的运行态绘制条目，与行布局分离以便覆盖层独立刷新。
pub(crate) struct PaintedRun {
    pub origin: Point<Pixels>,
    pub clip: Bounds<Pixels>,
    pub line_height: Pixels,
    pub line: ShapedLine,
    #[cfg(feature = "acceptance-metrics")]
    pub echo_target: Option<TerminalEchoTarget>,
}

/// 可跨帧复用的稳定行层（背景、高亮、连续选区轮廓、正文 runs）；闪烁/响铃帧直接借用。
#[derive(Default)]
pub(crate) struct CachedRowLayer {
    pub key: Option<RowLayerCacheKey>,
    pub terminal_backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    pub overlay_backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    pub selection_backgrounds: Vec<(Path, Hsla)>,
    pub runs: Vec<PaintedRun>,
}

impl CachedRowLayer {
    /// 清空各数组但保留容量，供增量重建复用。
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.terminal_backgrounds.clear();
        self.overlay_backgrounds.clear();
        self.selection_backgrounds.clear();
        self.runs.clear();
    }
}

/// 独立于行缓存的轻量覆盖层；光标闪烁、视觉响铃、提示徽标与滚动条每帧在此轻量刷新。
#[derive(Default)]
pub(crate) struct VolatileOverlayState {
    pub cursor_backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    pub cursor_glyphs: Vec<PaintedRun>,
    pub cursor_marks: Vec<(Bounds<Pixels>, Hsla)>,
    pub copy_cursor: Option<Bounds<Pixels>>,
    pub ime_runs: Vec<PaintedRun>,
    pub hints: Vec<super::paint_overlay::TerminalHintPaint>,
    pub visual_bell_active: bool,
    pub scroll_chrome: Option<super::paint_overlay::TerminalScrollChromePaint>,
    /// 独立持有滚动条 prompt 刻度缓冲，即便本帧因裁剪跳过 `paint()` 也能保留堆容量。
    pub prompt_markers: Vec<(Bounds<Pixels>, Hsla)>,
}

impl VolatileOverlayState {
    /// 清空轻量覆盖层但保留 `Vec` 容量，确保高频闪烁周期零堆分配。
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.cursor_backgrounds.clear();
        self.cursor_glyphs.clear();
        self.cursor_marks.clear();
        self.copy_cursor = None;
        self.ime_runs.clear();
        self.hints.clear();
        self.visual_bell_active = false;
        self.scroll_chrome = None;
        self.prompt_markers.clear();
    }
}

/// 跨帧复用的临时计算缓冲；每次 `prepare_frame` 只执行 `.clear()`，稳态零 `Vec::new`。
#[derive(Default)]
pub(crate) struct TerminalCanvasScratch {
    pub selection_spans: Vec<SelectionRowSpan>,
    pub row_spans: Vec<CellOverlaySpan>,
    pub overlay_spans_sorted: Vec<CellOverlaySpan>,
    pub text_segments: Vec<super::overlay::CellTextSegment>,
    pub active_spans: Vec<CellOverlaySpan>,
}

impl TerminalCanvasScratch {
    /// 统一重置单帧工作缓冲，保留已预热的堆容量。
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.selection_spans.clear();
        self.row_spans.clear();
        self.overlay_spans_sorted.clear();
        self.text_segments.clear();
        self.active_spans.clear();
    }
}

/// 绑定到 GPUI `ElementState` 的画布持久状态；随 pane 卸载自动释放，绝不产生全局泄露。
#[derive(Default)]
pub(crate) struct TerminalCanvasPersistentState {
    pub row_cache: RowLayoutCache,
    pub row_layer: CachedRowLayer,
    pub selection_paths: CachedSelectionPaths,
    pub cursor_glyph: Option<CachedCursorGlyph>,
    pub scroll_arrow: Option<CachedScrollArrow>,
    pub hint_glyphs: Vec<CachedHintGlyph>,
    pub volatile: VolatileOverlayState,
    pub scratch: TerminalCanvasScratch,
    #[cfg(feature = "acceptance-metrics")]
    pub echo_candidate: Option<super::paint::TerminalPaintEchoCandidate>,
}

/// 判断给定行覆盖区间切片是否包含选区；用于跳过无选区行的选区收集。
///
/// @author kongweiguang
#[inline]
pub(crate) fn first_selection_span(spans: &[CellOverlaySpan]) -> Option<(u16, u16)> {
    spans
        .iter()
        .find(|span| span.kind == TerminalOverlayKind::Selection)
        .map(|span| (span.start_column, span.end_column))
}

/// 将 GPUI `Bounds<Pixels>` 转成可精确判等的位模式元组，避免浮点误差误命中缓存。
///
/// @author kongweiguang
#[inline]
pub(crate) fn bounds_bits(bounds: Bounds<Pixels>) -> ((u32, u32), (u32, u32)) {
    (
        (
            bounds.origin.x.as_f32().to_bits(),
            bounds.origin.y.as_f32().to_bits(),
        ),
        (
            bounds.size.width.as_f32().to_bits(),
            bounds.size.height.as_f32().to_bits(),
        ),
    )
}

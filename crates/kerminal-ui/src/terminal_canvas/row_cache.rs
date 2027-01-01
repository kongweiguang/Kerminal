//! The terminal canvas maintains a persistent row layout cache and zero-allocation scratch buffer.
//!
//! Under the steady-state frame, each row is accessed using array indexing at O(1), and during
//! scrolling, it reverts to the pointer table established by `Arc::as_ptr` to eliminate duplicate
//! text shaping and segment-based heap allocation. Each cache slot has a strong reference to
//! `Arc<[TerminalRun]>`, thereby preventing ABA false hits caused by address reuse after release.
//! Cursor blinking, visual alerts, and quick tips are located in an independent lightweight overlay
//! layer, which does not affect the row cache keys. Therefore, blinking frames completely skip the
//! row loop.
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

/// The maximum capacity of the cache is limited. This prevents the need to retain too many shaped characters for long periods of time, especially during situations where there are large windows or rapid scrolling actions.
const MAX_ROW_CACHE_ENTRIES: usize = 512;
/// The minimum number of reserved slots allows for covering up to 24–64 lines of text, while still leaving enough space for one additional line of scrolling.
const MIN_ROW_CACHE_ENTRIES: usize = 128;

/// A precise cache key for font size and scaling; any changes to parameters that affect shape or grid geometry must invalidate the previous layout.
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
    /// Extract immutable keys based on the metrics from the current frame and the actual device scaling settings. This helps prevent false hits caused by floating-point NaN/negative zeros.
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

/// It is a global environment key that is shared among rows. The row cache is only cleared when there are changes to the font, palette, selected colors, or the number of visible columns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RowCacheEpoch {
    pub metrics: MetricsCacheKey,
    pub palette: TerminalPalette,
    /// Directly save `(background, foreground_fallback)`, satisfying `Eq` conditions, without modifying the shared `theme/terminal.rs`.
    pub selection_style_rgb: (TerminalRgb, TerminalRgb),
    pub visible_columns: u16,
}

/// The snapshot of the entire row is drawn; the cursor blinks and a visual alert is triggered. This key does not affect the current iteration. After hitting this key, the entire row iteration is skipped directly.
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

/// The rectangular area located at the upper left corner of the content, as well as at the top of a single line of text. This area does not need to be re-shaped during vertical scrolling or panegging.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LocalRect {
    pub x: f32,
    pub width: f32,
}

impl LocalRect {
    /// The horizontal rectangular region of the row is projected onto the screen coordinates of the current frame, and then positioned at the right-bottom boundary of the content area.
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

/// Run the local shaped text; save the original column range for precise matching of probe characters by `acceptance-metrics`.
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

/// It’s a single-line cache entry. The `runs_arc` flag ensures that ABA pointer reuse is prevented, while also maintaining a complete coverage of the relevant area for accurate validation purposes.
#[derive(Clone, Debug)]
pub(crate) struct CachedRowLayout {
    pub runs_arc: Arc<[TerminalRun]>,
    pub row_spans: Vec<CellOverlaySpan>,
    pub selection_span: Option<(u16, u16)>,
    pub terminal_backgrounds: Vec<(LocalRect, Hsla)>,
    pub overlay_backgrounds: Vec<(LocalRect, Hsla)>,
    pub painted_runs: Vec<LocalPaintedRun>,
    /// In Linux, the scaling of PUA icons is performed with absolute baseline alignment based on device pixels. Only these lines include additional information regarding the origin phase.
    pub has_fitted_icon: bool,
    pub icon_origin_phase_bits: Option<(u32, u32)>,
    pub last_used_frame: u64,
}

impl CachedRowLayout {
    /// Determine whether the content of this entry is completely consistent with that of the target row, as well as its coverage status. `ptr_eq` represents the most common O(1) fast path approach.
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

    /// When the engine is not reused for `Arc`, but the text and formatting remain unchanged, it’s still possible to reuse the transformed results and refresh the strong reference pointers.
    ///
    /// Byte-level comparison is much faster than what HarfBuzz/DirectWrite can do. Therefore, it’s possible to avoid the need for reshaping even when `Arc` isn’t yet shared between parties.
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

/// Cache hit and reconstruction counts are used for unit testing and benchmark validation to ensure that the zero-resculpting behavior remains consistent under stable conditions.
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

/// Persistent row layout caching: First, check the `viewport_row` tile slot (zero hash). If it is not hit, then check the `Arc` pointer table to reuse the scrolling rows.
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
    /// Start a new frame: If the global font settings, color palette, selection colors, or number of columns change, all row entries will be cleared.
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

    /// Clear all cache entries while retaining the underlying `Vec`/`HashMap` capacity, to prevent instantaneous memory fluctuations when switching themes.
    ///
    /// @author kongweiguang
    pub(crate) fn clear_entries(&mut self) {
        self.entries.clear();
        self.free_slots.clear();
        self.by_viewport.clear();
        self.by_runs_ptr.clear();
    }

    /// Returns the number of valid row cache entries currently resident, which is used for eviction decisions and bounded regression testing.
    ///
    /// @author kongweiguang
    pub(crate) fn live_entry_count(&self) -> usize {
        self.entries.len().saturating_sub(self.free_slots.len())
    }

    /// First, perform an O(1) pointer hit using `viewport_row`, then search for the scrolling row using `Arc::as_ptr`, and finally perform a content comparison and fallback.
    ///
    /// Upon hit, the value of `last_used_frame` is updated directly, and the slot index is returned. This avoids any need for copying or hash-based allocation processes.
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

    /// Borrow the row layout that has been hit according to the slot position; only call this function after returning valid slots in `lookup_row` or `insert_row`.
    ///
    /// @author kongweiguang
    #[inline]
    pub(crate) fn entry(&self, slot: usize) -> Option<&CachedRowLayout> {
        self.entries.get(slot).and_then(Option::as_ref)
    }

    /// Write new shaped row layouts, and eliminate the slot that has not been accessed for a long time when it exceeds the window's adaptive limit.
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

    /// Record that the specified row is associated with `viewport_row`. Expand the tiled array if necessary.
    ///
    /// @author kongweiguang
    fn bind_viewport(&mut self, viewport_index: usize, slot: usize) {
        if self.by_viewport.len() <= viewport_index {
            self.by_viewport.resize(viewport_index + 1, None);
        }
        self.by_viewport[viewport_index] = Some(slot);
    }

    /// Remove old slots from the pointer index table to prevent accidental deletion of new entries that overwrite records with the same address.
    ///
    /// @author kongweiguang
    fn remove_ptr_binding(&mut self, slot: usize, runs_arc: &Arc<[TerminalRun]>) {
        let ptr_key = Arc::as_ptr(runs_arc) as *const () as usize;
        if self.by_runs_ptr.get(&ptr_key) == Some(&slot) {
            self.by_runs_ptr.remove(&ptr_key);
        }
    }

    /// When the capacity limit is exceeded, only the oldest entries that are not accessed by the current frame will be removed. This ensures that no two frames expel each other from their respective frames.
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

/// Continuous cache of the selection path; only recreated when the selection area or the canvas geometry changes. `PathBuilder`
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

/// Geometric and color scheme parameters for continuous electoral districts; after packaging, long parameter lists are eliminated to ensure accurate comparison and updates across the same origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SelectionPathStyle {
    pub bounds: Bounds<Pixels>,
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub inset: Pixels,
    pub color: Hsla,
}

impl CachedSelectionPaths {
    /// Determine whether the existing path can be reused with zero allocation; paths with identical geometry and interval values will be retained directly `Arc<[PathCurve]>`.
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

    /// The newly constructed path collection is written to the buffer, utilizing the capacity of the `spans` buffer.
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

    /// Clear the current selection range, but retain a capacity of `spans`.
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.spans.clear();
        self.bounds_bits = None;
        self.color = None;
        self.paths.clear();
    }
}

/// The block cursor’s font color is cached; when the cursor flashes, the text is updated accordingly.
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

/// Scroll back to the bottom arrow for caching purposes; this prevents the need to re-apply the shape of symbols like `"↓"` every frame.
#[derive(Clone, Debug)]
pub(crate) struct CachedScrollArrow {
    pub font_family: SharedString,
    pub color: Hsla,
    pub line: ShapedLine,
}

/// Quickly select tag styles for caching purposes; highlight prefixes for easy switching, or avoid duplicate shaping of the same tags.
#[derive(Clone, Debug)]
pub(crate) struct CachedHintGlyph {
    pub text: String,
    pub font_family: SharedString,
    pub font_size_bits: u32,
    pub color: Hsla,
    pub line: ShapedLine,
}

/// The running state drawing entries that have been positioned to the screen coordinates are separated from the row layout, allowing the overlay layer to be refreshed independently.
pub(crate) struct PaintedRun {
    pub origin: Point<Pixels>,
    pub clip: Bounds<Pixels>,
    pub line_height: Pixels,
    pub line: ShapedLine,
    #[cfg(feature = "acceptance-metrics")]
    pub echo_target: Option<TerminalEchoTarget>,
}

/// Stable line layers that can be reused across frames (background, highlighted areas, continuous selection outlines, text runs); flickering/sounding frames can be directly borrowed.
#[derive(Default)]
pub(crate) struct CachedRowLayer {
    pub key: Option<RowLayerCacheKey>,
    pub terminal_backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    pub overlay_backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    pub selection_backgrounds: Vec<(Path, Hsla)>,
    pub runs: Vec<PaintedRun>,
}

impl CachedRowLayer {
    /// Clear all arrays, but retain the capacity for incremental reconstruction and reuse.
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.terminal_backgrounds.clear();
        self.overlay_backgrounds.clear();
        self.selection_backgrounds.clear();
        self.runs.clear();
    }
}

/// A lightweight overlay layer that operates independently of the row caching mechanism. Features such as cursor blinking, visual alerts, status icons, and scroll bars are all refreshed at each frame.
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
    /// Independently holding the scroll bar prompt scale buffer ensures that even if the frame is skipped due to clipping `paint()`, the heap capacity will still be preserved.
    pub prompt_markers: Vec<(Bounds<Pixels>, Hsla)>,
}

impl VolatileOverlayState {
    /// Clear the lightweight overlay layer, but retain `Vec` bytes of space. This ensures that there is no heap allocation during high-frequency flashing periods.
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

/// Temporary calculation buffer for frame-wide sharing; each time `prepare_frame` is executed, only `.clear()` is performed. In steady-state conditions, `Vec::new` is zero.
#[derive(Default)]
pub(crate) struct TerminalCanvasScratch {
    pub selection_spans: Vec<SelectionRowSpan>,
    pub row_spans: Vec<CellOverlaySpan>,
    pub overlay_spans_sorted: Vec<CellOverlaySpan>,
    pub text_segments: Vec<super::overlay::CellTextSegment>,
    pub active_spans: Vec<CellOverlaySpan>,
}

impl TerminalCanvasScratch {
    /// Resets the working buffer for each frame uniformly, maintaining the capacity reserved for already preheated frames.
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

/// The canvas is bound to GPUI `ElementState` and has a persistent state. It will be automatically released when the pane is unmounted, ensuring no global leaks occur.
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

/// Determine whether the coverage interval of a given row includes the selected regions. This is useful for skipping rows that do not contain any selected regions during the collection process.
///
/// @author kongweiguang
#[inline]
pub(crate) fn first_selection_span(spans: &[CellOverlaySpan]) -> Option<(u16, u16)> {
    spans
        .iter()
        .find(|span| span.kind == TerminalOverlayKind::Selection)
        .map(|span| (span.start_column, span.end_column))
}

/// Convert GPUI `Bounds<Pixels>` into a bit pattern that allows for precise comparisons, thereby avoiding false hits in the cache due to floating-point errors.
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

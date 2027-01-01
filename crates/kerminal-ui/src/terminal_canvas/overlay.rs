//! Map the absolute terminal coordinates to a drawing interval that is aligned with grapheme units.
//!
//! @author kongweiguang

use std::ops::Range;

use kerminal_terminal::snapshot::{
    TerminalPoint, TerminalRgb, TerminalRow, TerminalSelection, TerminalSelectionKind,
    TerminalTextCellSpan,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The screen overlay is represented using absolute rows for the terminals and columns for the cells. The end points are indicated using semi-open intervals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TerminalCellOverlay {
    pub range: Range<TerminalPoint>,
    pub kind: TerminalOverlayKind,
    pub style: Option<TerminalOverlayStyle>,
}

/// Optional color for the search or keyword overlay layer. The value is automatically converted into actual RGB values according to the current theme in the UI layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalOverlayStyle {
    pub foreground: Option<TerminalRgb>,
    pub background: Option<TerminalRgb>,
}

/// The highlight type only describes the priority of the element. The color is determined by the current terminal’s palette used by the Canvas.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum TerminalOverlayKind {
    Keyword,
    Search,
    ActiveSearch,
    Selection,
}

/// It refers to the partially open cell area within a certain viewport row. This area is used to map asynchronous search and selection operations to the visible grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CellOverlaySpan {
    pub start_column: u16,
    pub end_column: u16,
    pub kind: TerminalOverlayKind,
    pub style: Option<TerminalOverlayStyle>,
}

/// The parsed text overlay serves to combine graphemes that are adjacent to each other and have the same final visual appearance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CellOverlayPaint {
    pub kind: TerminalOverlayKind,
    pub style: Option<TerminalOverlayStyle>,
}

/// The optional RGB value can be set to "None" as a priority, or it can follow the channel dictionary order. The type aliases will not change the overwrite order or result in new assignments.
type OverlayColorSortKey = Option<(u8, u8, u8)>;

/// The original cell range corresponding to a complete grapheme, as well as the currently visible range; the render process starts from the original starting point and clips according to the visible area.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CellTextSegment {
    pub byte_range: Range<usize>,
    pub column_range: Range<u16>,
    pub visible_columns: Range<u16>,
    pub paint: Option<CellOverlayPaint>,
}

/// The search range is the absolute coordinates of a certain revision of the engine. After the snapshot is advanced, the old projection must be hidden, and a new query must be waited for.
///
/// @author kongweiguang
pub(crate) fn search_result_revision_matches(
    result_revision: Option<u64>,
    snapshot_revision: u64,
) -> bool {
    result_revision == Some(snapshot_revision)
}

/// The selected area will be cropped to the current grid size, ensuring that coordinates outside the cached region are not included in the rendering process.
///
/// @author kongweiguang
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "兼容字形裁剪单测；热路径统一调用 spans_for_row_into"
    )
)]
pub(crate) fn spans_for_row(
    row: &TerminalRow,
    columns: u16,
    selection: Option<TerminalSelection>,
    overlays: &[TerminalCellOverlay],
) -> Vec<CellOverlaySpan> {
    let mut spans = Vec::new();
    spans_for_row_into(row, columns, selection, overlays, &mut spans);
    spans
}

/// Write the current row into the ordered overwrite area of the reuse caller’s buffer. This avoids the need for line-by-line allocation during steady-state scenarios `Vec`.
///
/// The sorting rules are completely consistent with those defined in `spans_for_row`. Therefore, these rules can be directly used for subsequent background data collection and text segmentation processes.
///
/// @author kongweiguang
pub(crate) fn spans_for_row_into(
    row: &TerminalRow,
    columns: u16,
    selection: Option<TerminalSelection>,
    overlays: &[TerminalCellOverlay],
    spans: &mut Vec<CellOverlaySpan>,
) {
    spans.clear();
    if columns == 0 {
        return;
    }

    if let Some(selection) = selection
        && let Some((start_column, end_column)) =
            selection_span(selection, row.absolute_line, columns)
    {
        spans.push(CellOverlaySpan {
            start_column,
            end_column,
            kind: TerminalOverlayKind::Selection,
            style: None,
        });
    }

    spans.extend(overlays.iter().filter_map(|overlay| {
        range_span(&overlay.range, row.absolute_line, columns).map(|(start_column, end_column)| {
            CellOverlaySpan {
                start_column,
                end_column,
                kind: overlay.kind,
                style: overlay.style,
            }
        })
    }));
    expand_spans_to_cell_boundaries(spans, row);
    for span in spans.iter_mut() {
        span.start_column = span.start_column.min(columns);
        span.end_column = span.end_column.min(columns);
    }
    spans.retain(|span| span.start_column < span.end_column);
    spans.sort_unstable_by_key(|span| {
        (
            span.start_column,
            span.end_column,
            span.kind,
            style_sort_key(span.style),
        )
    });
}

/// When a column contains wide characters, it will be rendered as a complete glyph to avoid displaying half of a character or text in reverse color. This ensures accurate rendering of text.
///
/// @author kongweiguang
fn expand_spans_to_cell_boundaries(spans: &mut [CellOverlaySpan], row: &TerminalRow) {
    for span in spans {
        for run in row.runs.iter() {
            for cell in run.cell_spans.iter() {
                if cell.column_range.start < span.end_column
                    && span.start_column < cell.column_range.end
                {
                    span.start_column = span.start_column.min(cell.column_range.start);
                    span.end_column = span.end_column.max(cell.column_range.end);
                }
            }
        }
    }
}

/// Divide a segment of terminal text into individual graphemes and overlays, with priority given to those that are more likely to be encountered in actual use. This approach ensures that wide characters are handled properly, by covering the entire cell area associated with them.
///
/// @author kongweiguang
#[allow(
    dead_code,
    reason = "兼容现有覆盖层单测；热路径统一调用 text_overlay_segments_into"
)]
pub(crate) fn text_overlay_segments(
    text: &str,
    cell_spans: &[TerminalTextCellSpan],
    start_column: u16,
    end_column: u16,
    spans: &[CellOverlaySpan],
) -> Vec<CellTextSegment> {
    let mut segments = Vec::new();
    let mut active_spans = Vec::new();
    text_overlay_segments_into(
        text,
        cell_spans,
        start_column,
        end_column,
        spans,
        &mut segments,
        &mut active_spans,
    );
    segments
}

/// Reused segmentation and active interval buffering are used to perform grapheme splitting, thereby eliminating the need for per-run heap allocation on hot paths.
///
/// For common runs that are purely ASCII-based and lack any overlay layers, there’s no need to
/// access `unicode_segmentation`; they can be handled directly via the shortcut path. If this
/// function is still called, the algorithm remains 100% equivalent to that used in
/// `text_overlay_segments`.
///
/// @author kongweiguang
pub(crate) fn text_overlay_segments_into(
    text: &str,
    cell_spans: &[TerminalTextCellSpan],
    start_column: u16,
    end_column: u16,
    spans: &[CellOverlaySpan],
    segments: &mut Vec<CellTextSegment>,
    active_spans: &mut Vec<CellOverlaySpan>,
) {
    segments.clear();
    active_spans.clear();
    if text.is_empty() || end_column <= start_column {
        return;
    }

    let mut next_span = 0;
    let mut next_cell_span = 0;
    let mut next_column = start_column;
    for (byte_start, grapheme) in text.grapheme_indices(true) {
        let byte_end = byte_start + grapheme.len();
        let (column_start, column_end) = grapheme_columns(
            byte_start..byte_end,
            grapheme,
            cell_spans,
            &mut next_cell_span,
            next_column,
        );
        next_column = next_column.max(column_end);
        let visible_start = column_start.max(start_column);
        let visible_end = column_end.min(end_column);
        if visible_end <= visible_start {
            continue;
        }

        active_spans.retain(|span: &CellOverlaySpan| span.end_column > visible_start);
        while let Some(span) = spans
            .get(next_span)
            .filter(|span| span.start_column < visible_end)
        {
            if span.end_column > visible_start {
                active_spans.push(*span);
            }
            next_span += 1;
        }
        let paint = active_spans
            .iter()
            .filter(|span| span.start_column < visible_end && visible_start < span.end_column)
            .max_by_key(|span| (span.kind, style_sort_key(span.style)))
            .map(|span| CellOverlayPaint {
                kind: span.kind,
                style: span.style,
            });
        segments.push(CellTextSegment {
            byte_range: byte_start..byte_end,
            column_range: column_start..column_end,
            visible_columns: visible_start..visible_end,
            paint,
        });
    }
}

/// Prioritize the UTF-8 to cell mapping provided by the engine; only use the grapheme width as a fallback for degraded snapshots where no mapping exists.
///
/// @author kongweiguang
fn grapheme_columns(
    byte_range: Range<usize>,
    grapheme: &str,
    cell_spans: &[TerminalTextCellSpan],
    next_cell_span: &mut usize,
    start_column: u16,
) -> (u16, u16) {
    while cell_spans
        .get(*next_cell_span)
        .is_some_and(|span| span.byte_range.end <= byte_range.start)
    {
        *next_cell_span += 1;
    }
    let mut mapped: Option<(u16, u16)> = None;
    while let Some(span) = cell_spans
        .get(*next_cell_span)
        .filter(|span| span.byte_range.start < byte_range.end)
    {
        mapped = Some(match mapped {
            Some((start, end)) => (
                start.min(span.column_range.start),
                end.max(span.column_range.end),
            ),
            None => (span.column_range.start, span.column_range.end),
        });
        *next_cell_span += 1;
    }
    mapped.unwrap_or_else(|| {
        let width = UnicodeWidthStr::width(grapheme)
            .max(1)
            .min(usize::from(u16::MAX)) as u16;
        (start_column, start_column.saturating_add(width))
    })
}

/// Sort the layers with optional RGB values in their original order, ensuring that layers of the same priority are covered by each other. This prevents overlapping keywords from flashing or changing color due to the input order.
///
/// @author kongweiguang
pub(super) fn style_sort_key(
    style: Option<TerminalOverlayStyle>,
) -> (OverlayColorSortKey, OverlayColorSortKey) {
    let color_key = |color: Option<TerminalRgb>| color.map(|rgb| (rgb.red, rgb.green, rgb.blue));
    style.map_or((None, None), |style| {
        (color_key(style.foreground), color_key(style.background))
    })
}

/// Convert the absolute row boundaries into a semi-open range of individual rows; regions outside the rows will not generate any drawing objects.
///
/// @author kongweiguang
fn range_span(range: &Range<TerminalPoint>, line: i64, columns: u16) -> Option<(u16, u16)> {
    if line < range.start.line || line > range.end.line || range.start.line > range.end.line {
        return None;
    }
    let start = if line == range.start.line {
        range.start.column.min(columns)
    } else {
        0
    };
    let end = if line == range.end.line {
        range.end.column.min(columns)
    } else {
        columns
    };
    (start < end).then_some((start, end))
}

/// Convert the start and end positions of Alacritty’s selection to a visible, semi-open range. Keep the differences between row-based, character-based, and block-based selections intact.
///
/// @author kongweiguang
fn selection_span(selection: TerminalSelection, line: i64, columns: u16) -> Option<(u16, u16)> {
    let (start, end) = if point_order(selection.start, selection.end).is_gt() {
        (selection.end, selection.start)
    } else {
        (selection.start, selection.end)
    };
    if line < start.line || line > end.line {
        return None;
    }

    match selection.kind {
        TerminalSelectionKind::Line => Some((0, columns)),
        TerminalSelectionKind::Block => inclusive_columns(start.column, end.column, columns),
        TerminalSelectionKind::Character | TerminalSelectionKind::Word => {
            let first = if line == start.line { start.column } else { 0 };
            let last_inclusive = if line == end.line {
                end.column
            } else {
                columns.saturating_sub(1)
            };
            inclusive_columns(first, last_inclusive, columns)
        }
    }
}

/// Convert the text selection that contains endpoints into a bounded semi-open range.
///
/// @author kongweiguang
fn inclusive_columns(start: u16, end: u16, columns: u16) -> Option<(u16, u16)> {
    if columns == 0 {
        return None;
    }
    let start = start.min(columns.saturating_sub(1));
    let end = end.min(columns.saturating_sub(1));
    let (start, end) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    Some((start, end.saturating_add(1).min(columns)))
}

/// Normalize the selection endpoints generated by user reverse dragging, using a stable order of rows and columns.
///
/// @author kongweiguang
fn point_order(left: TerminalPoint, right: TerminalPoint) -> std::cmp::Ordering {
    (left.line, left.column).cmp(&(right.line, right.column))
}

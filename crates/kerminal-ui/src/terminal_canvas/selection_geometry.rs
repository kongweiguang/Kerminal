//! Combine the individual line selection regions into a continuous, rounded-filled contour.
//!
//! The selection area is filled with solid colors based on connected regions, rather than being
//! drawn as individual rectangles. Rectangles drawn line by line will leave narrow gaps at the
//! column boundaries. Additionally, when selecting wide characters, the color transition between
//! adjacent rectangles becomes more noticeable. Only rows that overlap pixel-wise are considered
//! part of the same region. Non-overlapping rows are not connected together, thereby avoiding
//! coloring unselected columns. For contour transitions, small-radius quadratic curves are used;
//! the radius is reduced to half that of adjacent edges. This ensures that the curves neither cross
//! narrow cells nor extend beyond the boundaries of the viewport, resulting in circles that are not
//! cut in half during rendering.
//!
//! @author kongweiguang

use gpui_kit::{Bounds, Path, PathBuilder, Pixels, point, px};

/// The reference radius for turning in the electoral area; the small rounded corners are used only to smooth out the edges of the steps, without affecting the coverage area of the cells.
const SELECTION_CORNER_RADIUS: f32 = 2.0;
/// Only when adjacent rows have a positive overlap of more than half a pixel can they be considered to belong to the same connected region. This prevents sub-pixel seams from being incorrectly identified as being part of the same connected region.
const MIN_CONNECTED_OVERLAP: f32 = 0.5;
/// The tolerance for floating-point coordinates is relatively low. Geometric inputs come from an integer-based cell grid, so errors should only occur during multiplication operations involving rounding.
const EDGE_EPSILON: f32 = 0.01;

/// The semi-open intervals on a specific viewport row; the Canvas has been expanded in width using spans_for_row, and the range has been normalized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SelectionRowSpan {
    pub(super) viewport_row: u16,
    pub(super) start_column: u16,
    pub(super) end_column: u16,
}

/// The single selection rectangle that has been clipped to the content boundary is represented in Canvas pixels, and is shared by the outline and testing processes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SelectionBand {
    pub(super) x0: f32,
    pub(super) x1: f32,
    pub(super) y0: f32,
    pub(super) y1: f32,
}

/// The vertices where the contour changes direction must remain at a right angle. The other vertices can have small rounded corners.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct OutlineVertex {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) on_boundary: bool,
}

/// Generate a solid-colored filling path for each connected electoral district. The caller only needs to draw these paths in sequence.
///
/// @author kongweiguang
pub(super) fn selection_paths(
    spans: &[SelectionRowSpan],
    canvas_bounds: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    inset: Pixels,
) -> Vec<Path> {
    let left = canvas_bounds.origin.x.as_f32() + inset.as_f32();
    let top = canvas_bounds.origin.y.as_f32() + inset.as_f32();
    let right =
        canvas_bounds.origin.x.as_f32() + canvas_bounds.size.width.as_f32() - inset.as_f32();
    let bottom =
        canvas_bounds.origin.y.as_f32() + canvas_bounds.size.height.as_f32() - inset.as_f32();
    if right <= left || bottom <= top {
        return Vec::new();
    }

    let cell_width = cell_width.as_f32();
    let line_height = line_height.as_f32();
    let mut paths = Vec::new();
    for region in selection_regions(spans, left, cell_width, right) {
        let bands = selection_bands(&region, left, right, top, bottom, cell_width, line_height);
        if bands.is_empty() {
            continue;
        }
        let vertices = outline_vertices(&bands, left, right, top, bottom);
        if vertices.len() < 3 {
            continue;
        }
        // If the construction of a single region fails, only that portion of the selected area will be skipped; the rest of the text and other elements should continue to be rendered normally.
        match build_outline_path(&vertices) {
            Ok(path) => paths.push(path),
            Err(error) => {
                tracing::warn!(error = %error, "terminal selection outline build failed");
            }
        }
    }
    paths
}

/// Group rows into contiguous regions based on the condition that adjacent rows have overlapping pixel areas. After sorting, only the last row in each region remains.
///
/// Only comparisons with the previous region are performed, without looking back at earlier
/// connected blocks. When there is no overlap between two rows, even if the interval between them
/// intersects again, it will not result in a “bridge” formation. Otherwise, it would create an
/// illusion where the selected text appears discontinuous, while the entire background area seems
/// to be continuous.
///
/// @author kongweiguang
pub(super) fn selection_regions(
    spans: &[SelectionRowSpan],
    left: f32,
    cell_width: f32,
    right: f32,
) -> Vec<Vec<SelectionRowSpan>> {
    if cell_width <= 0.0 || right <= left {
        return Vec::new();
    }

    let mut rows: Vec<SelectionRowSpan> = spans
        .iter()
        .copied()
        .filter(|span| span.start_column < span.end_column)
        .collect();
    rows.sort_unstable_by_key(|span| (span.viewport_row, span.start_column, span.end_column));

    // In a normal snapshot, there can be at most one Selection span per row. When input contains
    // duplicate entries, the duplicates are removed based on the last entry in the sorted list. The
    // result is independent of the order of the rows, and no overlapping intervals will be merged
    // into a single interval across multiple columns.
    let mut unique: Vec<SelectionRowSpan> = Vec::with_capacity(rows.len());
    for span in rows {
        match unique.last_mut() {
            Some(last) if last.viewport_row == span.viewport_row => *last = span,
            _ => unique.push(span),
        }
    }

    let mut regions: Vec<Vec<SelectionRowSpan>> = Vec::new();
    for span in unique {
        let Some((x0, x1)) = column_interval(span, left, cell_width, right) else {
            continue;
        };
        if let Some(region) = regions.last_mut()
            && let Some(previous) = region.last()
            && previous.viewport_row.checked_add(1) == Some(span.viewport_row)
            && let Some((previous_x0, previous_x1)) =
                column_interval(*previous, left, cell_width, right)
            && (x1.min(previous_x1) - x0.max(previous_x0)) > MIN_CONNECTED_OVERLAP
        {
            region.push(span);
            continue;
        }
        regions.push(vec![span]);
    }
    regions
}

/// Convert a range of column intervals into a width in pixels that can be used for rendering. Place these widths right at the right boundary of the content. Negative widths will be discarded.
///
/// @author kongweiguang
fn column_interval(
    span: SelectionRowSpan,
    left: f32,
    cell_width: f32,
    right: f32,
) -> Option<(f32, f32)> {
    let start = left + cell_width * f32::from(span.start_column);
    let end = (left + cell_width * f32::from(span.end_column)).min(right);
    let start = start.max(left);
    (end - start > EDGE_EPSILON).then_some((start, end))
}

/// Project the connected regions as row-by-row pixel rectangles. Blank rows at the top or bottom that are cut off by the viewport size are simply discarded.
///
/// @author kongweiguang
pub(super) fn selection_bands(
    region: &[SelectionRowSpan],
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    cell_width: f32,
    line_height: f32,
) -> Vec<SelectionBand> {
    region
        .iter()
        .filter_map(|span| {
            let (x0, x1) = column_interval(*span, left, cell_width, right)?;
            let y0 = (top + line_height * f32::from(span.viewport_row)).max(top);
            let y1 = (y0 + line_height).min(bottom);
            (y1 - y0 > EDGE_EPSILON).then_some(SelectionBand { x0, x1, y0, y1 })
        })
        .collect()
}

/// Generating the clockwise outer contour: the top edge points to the right, the right-side steps descend, the bottom edge points to the left, and the left-side steps rise.
///
/// Multiple consecutive rows in the same column should only have turning points where there is actually a change in the position of x. This helps prevent the accumulation of meaningless vertices in the middle of straight edges.
///
/// @author kongweiguang
pub(super) fn outline_vertices(
    bands: &[SelectionBand],
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
) -> Vec<OutlineVertex> {
    if bands.is_empty() {
        return Vec::new();
    }

    let mut points: Vec<(f32, f32)> = Vec::with_capacity(bands.len() * 2 + 4);
    let first = bands[0];
    points.push((first.x1, first.y0));
    for pair in bands.windows(2) {
        let (above, below) = (pair[0], pair[1]);
        if (below.x1 - above.x1).abs() > EDGE_EPSILON {
            points.push((above.x1, below.y0));
            points.push((below.x1, below.y0));
        }
    }
    let last = bands[bands.len() - 1];
    points.push((last.x1, last.y1));
    points.push((last.x0, last.y1));
    for index in (1..bands.len()).rev() {
        let (above, below) = (bands[index - 1], bands[index]);
        if (below.x0 - above.x0).abs() > EDGE_EPSILON {
            points.push((below.x0, below.y0));
            points.push((above.x0, below.y0));
        }
    }
    points.push((first.x0, first.y0));

    let mut vertices: Vec<OutlineVertex> = Vec::with_capacity(points.len());
    for (x, y) in points {
        if let Some(previous) = vertices.last()
            && (previous.x - x).abs() <= EDGE_EPSILON
            && (previous.y - y).abs() <= EDGE_EPSILON
        {
            continue;
        }
        vertices.push(OutlineVertex {
            x,
            y,
            // The transition at the border of the viewport content remains at a right angle, preventing the area from being cut off and leaving only a half-circular corner.
            on_boundary: x <= left + EDGE_EPSILON
                || x >= right - EDGE_EPSILON
                || y <= top + EDGE_EPSILON
                || y >= bottom - EDGE_EPSILON,
        });
    }
    vertices
}

/// Calculate the acceptable rounded radius for each transition point. The rounded regions should be half the length of the adjacent segments, ensuring that the rounded regions do not overlap with each other.
///
/// @author kongweiguang
pub(super) fn corner_rounding_radius(
    previous: (f32, f32),
    current: (f32, f32),
    next: (f32, f32),
    base: f32,
) -> f32 {
    let incoming = distance(previous, current);
    let outgoing = distance(current, next);
    if incoming <= EDGE_EPSILON || outgoing <= EDGE_EPSILON {
        return 0.0;
    }
    base.min(incoming * 0.5).min(outgoing * 0.5).max(0.0)
}

/// The starting point, control points, and ending point of the quadratic curve; these names are used separately to clarify the meaning of the coordinates during the contour construction process.
type RoundedCorner = ((f32, f32), (f32, f32), (f32, f32));

/// Use quadratic curves to replace sharp angles with rounded ones. Return the starting point, control point, and ending point of the line segment.
///
/// @author kongweiguang
pub(super) fn rounded_corner(
    previous: &OutlineVertex,
    current: &OutlineVertex,
    next: &OutlineVertex,
) -> Option<RoundedCorner> {
    if current.on_boundary {
        return None;
    }
    let previous_point = (previous.x, previous.y);
    let current_point = (current.x, current.y);
    let next_point = (next.x, next.y);
    let radius = corner_rounding_radius(
        previous_point,
        current_point,
        next_point,
        SELECTION_CORNER_RADIUS,
    );
    if radius <= EDGE_EPSILON {
        return None;
    }
    let incoming = distance(previous_point, current_point);
    let outgoing = distance(current_point, next_point);
    let start = (
        current.x + (previous.x - current.x) * (radius / incoming),
        current.y + (previous.y - current.y) * (radius / incoming),
    );
    let end = (
        current.x + (next.x - current.x) * (radius / outgoing),
        current.y + (next.y - current.y) * (radius / outgoing),
    );
    Some((start, current_point, end))
}

/// Compile the contour with right-angle markings into a filled path. If there are any geometric degenerations, return an error and let the caller handle those cases accordingly.
///
/// @author kongweiguang
fn build_outline_path(vertices: &[OutlineVertex]) -> Result<Path, String> {
    if vertices.len() < 3 {
        return Err("selection outline needs at least three vertices".to_owned());
    }
    let count = vertices.len();
    let corner_at = |index: usize| {
        let previous = &vertices[(index + count - 1) % count];
        let current = &vertices[index];
        let next = &vertices[(index + 1) % count];
        rounded_corner(previous, current, next)
    };

    let mut builder = PathBuilder::fill();
    let start = corner_at(0).map_or((vertices[0].x, vertices[0].y), |corner| corner.0);
    builder.move_to(point(px(start.0), px(start.1)));
    for (index, vertex) in vertices.iter().enumerate() {
        match corner_at(index) {
            Some((corner_start, control, corner_end)) => {
                if index != 0 {
                    builder.line_to(point(px(corner_start.0), px(corner_start.1)));
                }
                builder.curve_to(
                    point(px(corner_end.0), px(corner_end.1)),
                    point(px(control.0), px(control.1)),
                );
            }
            None => {
                if index != 0 {
                    builder.line_to(point(px(vertex.x), px(vertex.y)));
                }
            }
        }
    }
    builder.close();
    builder.build().map_err(|error| error.to_string())
}

/// The distance between two points on a plane is calculated using pixel values; the coordinates of the contour are also represented in pixels, so no additional scaling is required.
///
/// @author kongweiguang
fn distance(left: (f32, f32), right: (f32, f32)) -> f32 {
    let dx = right.0 - left.0;
    let dy = right.1 - left.1;
    (dx * dx + dy * dy).sqrt()
}

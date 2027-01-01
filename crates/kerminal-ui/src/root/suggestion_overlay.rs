//! The current frame anchor point recommended by the terminal, along with the visual replacement strategy.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, AvailableSpace, Bounds, ContentMask, Entity, Hsla, IntoElement, Pixels, Point,
    ShapedLine, SharedString, Size, TextAlign, Window, canvas, div, point, prelude::*, px, size,
};
use kerminal_terminal::snapshot::{RenderSnapshot, TerminalCursor};

use super::command_suggestions::TerminalCommandSuggestionMenu;
use crate::terminal_metrics::TerminalMetrics;

/// When scrolling through history, selecting a region, or hiding the cursor, it is not possible to determine the current input position based on the screen coordinates.
pub(super) fn anchor_available(snapshot: &RenderSnapshot, has_selection: bool) -> bool {
    !has_selection
        && snapshot.selection.is_none()
        && snapshot.scrollback_offset == 0
        && !snapshot.modes.alternate_screen
        && snapshot.cursor.visible
        && usize::from(snapshot.cursor.row) < snapshot.rows.len()
        && snapshot.cursor.column < snapshot.size.columns()
}

/// It only checks whether there are any visible characters after the cursor has been moved, thereby allowing room for the Shell’s own prediction mechanisms to work effectively. It never relies on this check to determine the actual command text.
pub(super) fn has_native_prediction(snapshot: &RenderSnapshot) -> bool {
    snapshot
        .rows
        .iter()
        .find(|row| row.viewport_row == snapshot.cursor.row)
        .is_some_and(|row| {
            row.runs
                .iter()
                .filter(|run| !run.style.attributes.hidden)
                .any(|run| {
                    run.cell_spans.iter().any(|span| {
                        span.column_range.end > snapshot.cursor.column
                            && run.text.get(span.byte_range.clone()).is_none_or(|text| {
                                text.chars().any(|character| !character.is_whitespace())
                            })
                    })
                })
        })
}

/// Save the parameters actually submitted to the text renderer, independently of the UI node layout that is only for observation purposes.
struct InlineGhostLine {
    origin: Point<Pixels>,
    clip: Bounds<Pixels>,
    line_height: Pixels,
    line: ShapedLine,
}

impl InlineGhostLine {
    /// ASCII uses the same cell advancement as regular text; wide characters are naturally shaped, and both line height and origin are calculated without rounding to nearest UI pixels.
    fn new(
        pane: Bounds<Pixels>,
        cursor: TerminalCursor,
        metrics: &TerminalMetrics,
        text: SharedString,
        color: Hsla,
        window: &mut Window,
    ) -> Self {
        let cell_width = metrics.cell_width(window);
        let (origin, clip) = inline_ghost_geometry(pane, cursor, metrics, cell_width);
        let mut style = metrics.text_style(window);
        style.color = color;
        let force_width = text.is_ascii().then_some(cell_width);
        let run = style.to_run(text.len());
        let line =
            window
                .text_system()
                .shape_line(text, px(metrics.font_size), &[run], force_width);
        Self {
            origin,
            clip,
            line_height: px(metrics.line_height),
            line,
        }
    }
}

/// It is recommended to use the ShapedLine drawing path for the main text. Ordinary Text elements
/// will round the row height and adjust the layout coordinates, resulting in misalignment of
/// adjacent text characters. The observation nodes only mark the clipping area and cannot be
/// involved in character positioning. It is always a single-line clip, and it does not occupy any
/// terminal layout or input focus.
pub(super) fn inline_ghost(
    selector: SharedString,
    text: SharedString,
    cursor: TerminalCursor,
    metrics: TerminalMetrics,
    color: Hsla,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let ghost = InlineGhostLine::new(bounds, cursor, &metrics, text, color, window);
            let clip = ghost.clip;
            let mut marker = div()
                .id(selector.clone())
                .debug_selector(move || selector.to_string())
                .w(clip.size.width)
                .h(clip.size.height)
                .into_any_element();
            marker.layout_as_root(
                Size {
                    width: AvailableSpace::Definite(clip.size.width),
                    height: AvailableSpace::Definite(clip.size.height),
                },
                window,
                cx,
            );
            marker.prepaint_at(clip.origin, window, cx);
            (marker, ghost)
        },
        |_, (mut marker, ghost), window, cx| {
            marker.paint(window, cx);
            window.with_content_mask(Some(ContentMask { bounds: ghost.clip }), |window| {
                if let Err(error) = ghost.line.paint(
                    ghost.origin,
                    ghost.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                ) {
                    tracing::warn!(%error, "failed to paint terminal inline suggestion");
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// The original position of the cursor retains the full accuracy of the text; only the clip area is constrained by the pane boundaries, preventing the text baseline from being moved for edge alignment purposes.
fn inline_ghost_geometry(
    pane: Bounds<Pixels>,
    cursor: TerminalCursor,
    metrics: &TerminalMetrics,
    cell_width: Pixels,
) -> (Point<Pixels>, Bounds<Pixels>) {
    let origin = metrics.cell_origin(pane.origin, cursor.row, cursor.column, cell_width);
    let clip = Bounds::new(
        origin,
        size(
            (pane.right() - origin.x).max(px(0.)),
            px(metrics.line_height),
        ),
    )
    .intersect(&pane);
    (origin, clip)
}

/// In the terminal pane, place the menu where the real cursor is located. If there isn’t enough
/// space, scroll to the top and limit the position within the pane. The overlay explicitly fixes
/// itself at the upper-left corner; it cannot use the static position of the terminal canvas.
/// Otherwise, the entire overlay will be displaced below the pane.
pub(super) fn anchored_menu(
    menu: Entity<TerminalCommandSuggestionMenu>,
    cursor: TerminalCursor,
    metrics: TerminalMetrics,
) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let mut content: AnyElement = div()
                .w(bounds.size.width.min(px(440.)))
                .max_h(bounds.size.height)
                .overflow_hidden()
                .child(menu)
                .into_any_element();
            let content_size = content.layout_as_root(
                Size {
                    width: AvailableSpace::Definite(bounds.size.width),
                    height: AvailableSpace::Definite(bounds.size.height),
                },
                window,
                cx,
            );
            let cell_width = metrics.cell_width(window);
            let cursor_origin =
                metrics.cell_origin(bounds.origin, cursor.row, cursor.column, cell_width);
            let position =
                menu_position(bounds, cursor_origin, px(metrics.line_height), content_size);
            content.prepaint_at(position, window, cx);
            content
        },
        |_, mut content, window, cx| content.paint(window, cx),
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Geometric calculations use the measurements from the current frame, ensuring that coordinates are not reused after scaling, splitting the pane, or window changes.
fn menu_position(
    pane: Bounds<Pixels>,
    cursor: Point<Pixels>,
    line_height: Pixels,
    menu: Size<Pixels>,
) -> Point<Pixels> {
    let left = pane.origin.x.as_f32();
    let top = pane.origin.y.as_f32();
    let right = left + pane.size.width.as_f32();
    let bottom = top + pane.size.height.as_f32();
    let width = menu.width.as_f32().min(pane.size.width.as_f32()).max(0.);
    let height = menu.height.as_f32().min(pane.size.height.as_f32()).max(0.);
    let x = cursor.x.as_f32().clamp(left, (right - width).max(left));
    let below = cursor.y.as_f32() + line_height.as_f32();
    let y = if below + height <= bottom {
        below
    } else {
        cursor.y.as_f32() - height
    }
    .clamp(top, (bottom - height).max(top));
    point(px(x), px(y))
}

#[cfg(test)]
#[path = "../../tests/unit/root_suggestion_overlay.rs"]
mod tests;

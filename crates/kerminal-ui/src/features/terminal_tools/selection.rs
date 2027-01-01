//! Terminal selection coordinate mapping and copy controls; never decodes character widths or reads session resources itself.
//!
//! @author kongweiguang

use gpui_kit::component::Sizable as _;
use gpui_kit::{
    ClickEvent, Context, EventEmitter, IntoElement, Render, Window, component::button::Button, div,
    prelude::*, px,
};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::identity::SessionId;
use kerminal_terminal::snapshot::{
    RenderSnapshot, SelectionViewport, TerminalPoint, TerminalRow, TerminalSelection,
    TerminalSelectionKind, TerminalSelectionSide,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;

static NEXT_TERMINAL_SELECTION_GESTURE_ID: AtomicU64 = AtomicU64::new(1);

/// Starts a drag selection from pointer coordinates already converted to terminal grid cells.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportCell {
    pub row: u16,
    pub column: u16,
}

/// Preserves the absolute grid origin across GPUI repaints, so scrollback movement never reinterprets it as another row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewportSelectionDrag {
    session_id: SessionId,
    binding: Option<UiSessionBinding>,
    generation: u64,
    gesture_id: u64,
    next_scroll_request_id: u64,
    start: TerminalPoint,
    start_side: Option<TerminalSelectionSide>,
    start_scroll_origin: Option<u64>,
    start_grid_epoch: Option<u64>,
    last_end: TerminalPoint,
    last_viewport: Option<SelectionViewport>,
    selection_kind: TerminalSelectionKind,
    last_cell: Option<ViewportCell>,
    last_side: Option<TerminalSelectionSide>,
    edge_direction: i8,
    pending_scroll: Option<PendingSelectionScroll>,
    pending_release: Option<PendingSelectionRelease>,
    open_link_on_click: bool,
    clear_selection_on_click: bool,
}

/// Binds the drag callback to the full session owner and generation, so a late next-frame callback never scrolls a new target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalSelectionGestureToken {
    binding: UiSessionBinding,
    generation: u64,
    gesture_id: u64,
}

impl TerminalSelectionGestureToken {
    /// Returns the owner frozen at gesture start, which Root uses each frame to reject late callbacks after pane switches or reconnects.
    ///
    /// @author kongweiguang
    pub(crate) fn binding(&self) -> &UiSessionBinding {
        &self.binding
    }

    /// A generation is valid only for the current uncancelled gesture and is never reused by the next drag.
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// A global id isolates destroyed-and-rebuilt ToolsViews of the same session; the engine uses it only to pin one drag anchor.
    ///
    /// @author kongweiguang
    pub(crate) fn for_canvas_gesture(binding: UiSessionBinding, generation: u64) -> Self {
        let gesture_id = NEXT_TERMINAL_SELECTION_GESTURE_ID
            .fetch_add(1, Ordering::Relaxed)
            .max(1);
        Self {
            binding,
            generation,
            gesture_id,
        }
    }

    /// Passes the globally unique gesture id to the owner-bound selection API instead of a session-local generation.
    ///
    /// @author kongweiguang
    pub(crate) fn gesture_id(&self) -> u64 {
        self.gesture_id
    }
}

/// One-frame auto-scroll exposes only data needed for local selection, never storing Canvas or GPUI objects in tool state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalSelectionGestureFrame {
    pub start: TerminalPoint,
    pub cell: ViewportCell,
    pub side: Option<TerminalSelectionSide>,
    pub selection_kind: TerminalSelectionKind,
    pub edge_direction: i8,
    pub gesture_id: u64,
    pub pending_scroll: Option<PendingSelectionScroll>,
    pub pending_release: Option<PendingSelectionRelease>,
}

/// Until the auto-scroll request is ACKed and the minimum snapshot revision arrives, old viewport rows must not be used to interpret new selection endpoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingSelectionScroll {
    pub offset: usize,
    pub requested_at: Instant,
    pub request_id: u64,
    pub min_snapshot_revision: Option<u64>,
}

impl PendingSelectionScroll {
    /// Endpoint mapping is allowed only after a real ACK for that request and once the Canvas holds the matching or newer snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn is_acknowledged_by(&self, snapshot_revision: u64) -> bool {
        self.min_snapshot_revision
            .is_some_and(|minimum| snapshot_revision >= minimum)
    }
}

/// If release occurs before the viewport-scroll ACK, the release intent is saved instead of freezing an old viewport cell as a wrong absolute row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingSelectionRelease {
    pub cell: ViewportCell,
    pub side: Option<TerminalSelectionSide>,
    pub plain_unmodified_release: bool,
    pub modifier_is_held: bool,
    pub click_count: usize,
}

/// Canvas gesture-start parameter bundle, consolidating owner, coordinates, geometry type, and click policy to avoid argument-order mistakes.
///
/// @author kongweiguang
pub(crate) struct CanvasGestureStart {
    pub(crate) binding: UiSessionBinding,
    pub(crate) generation: u64,
    pub(crate) gesture_id: u64,
    pub(crate) start: TerminalPoint,
    pub(crate) cell: ViewportCell,
    pub(crate) selection_kind: TerminalSelectionKind,
    pub(crate) open_link_on_click: bool,
    pub(crate) clear_selection_on_click: bool,
}

impl ViewportSelectionDrag {
    /// Keeps the original drag API; never produces click-clear intents unless explicitly requested.
    ///
    /// @author kongweiguang
    pub fn new(session_id: SessionId, start: TerminalPoint, open_link_on_click: bool) -> Self {
        Self::new_with_clear_selection_on_click(session_id, start, open_link_on_click, false)
    }

    /// Stores the absolute origin, link gesture, and verified clear intent; actual clearing is deferred to MouseUp to avoid racing drag-selection receipts.
    ///
    /// @author kongweiguang
    pub fn new_with_clear_selection_on_click(
        session_id: SessionId,
        start: TerminalPoint,
        open_link_on_click: bool,
        clear_selection_on_click: bool,
    ) -> Self {
        Self {
            session_id,
            binding: None,
            generation: 0,
            gesture_id: 0,
            next_scroll_request_id: 1,
            start,
            start_side: None,
            start_scroll_origin: None,
            start_grid_epoch: None,
            last_end: start,
            last_viewport: None,
            selection_kind: TerminalSelectionKind::Character,
            last_cell: None,
            last_side: None,
            edge_direction: 0,
            pending_scroll: None,
            pending_release: None,
            open_link_on_click,
            clear_selection_on_click,
        }
    }

    /// Canvas gestures freeze the full owner, origin, geometry type, and click policy; generation rejects late frames after cancellation.
    ///
    /// @author kongweiguang
    pub(crate) fn for_canvas_gesture(params: CanvasGestureStart) -> Self {
        Self {
            session_id: params.binding.session_id.clone(),
            binding: Some(params.binding),
            generation: params.generation,
            gesture_id: params.gesture_id,
            next_scroll_request_id: 1,
            start: params.start,
            start_side: None,
            start_scroll_origin: None,
            start_grid_epoch: None,
            last_end: params.start,
            last_viewport: None,
            selection_kind: params.selection_kind,
            last_cell: Some(params.cell),
            last_side: None,
            edge_direction: 0,
            pending_scroll: None,
            pending_release: None,
            open_link_on_click: params.open_link_on_click,
            clear_selection_on_click: params.clear_selection_on_click,
        }
    }

    /// Binds the half-cell boundary at press time, cumulative scroll watermark, and grid generation, keeping single-character box selection, cross-cell jitter rejection, and streaming-output settlement precise,
    /// while prefilling the initial viewport so a first pixel that does not cross half a cell avoids a meaningless async SetSelection round-trip.
    ///
    /// @author kongweiguang
    pub(crate) fn with_start_viewport(mut self, viewport: &SelectionViewport) -> Self {
        self.start_side = viewport.endpoint_side;
        self.start_scroll_origin = Some(viewport.scroll_origin);
        self.start_grid_epoch = Some(viewport.grid_epoch);
        self.last_side = viewport.endpoint_side;
        self.last_viewport = Some(viewport.clone());
        self
    }

    /// Commits only when the endpoint or its projected viewport changes; retaining a single-line Arc of evidence identifies streaming output at the same cell without copying history.
    ///
    /// @author kongweiguang
    pub(crate) fn update(
        &mut self,
        end: TerminalPoint,
        cell: ViewportCell,
        edge_direction: i8,
        viewport: &SelectionViewport,
    ) -> Option<TerminalSelection> {
        self.last_cell = Some(cell);
        self.last_side = viewport.endpoint_side;
        self.edge_direction = edge_direction.signum();
        // An Arc clone only bumps the refcount of the current endpoint row evidence; PartialEq compares evidence content to avoid per-frame resends,
        // while also covering scroll origin, grid epoch, offset, half-cell Side, or changed line content at the same coordinate.
        let viewport_changed = self.last_viewport.as_ref() != Some(viewport);
        self.last_viewport = Some(viewport.clone());
        let changed = self.last_end != end || viewport_changed;
        self.last_end = end;
        if !changed {
            return None;
        }
        Some(TerminalSelection {
            start: self.start,
            end,
            kind: self.selection_kind,
        })
    }

    /// The auto-scroll callback reads the current anchor and edge direction only while the same full binding and generation remain active.
    ///
    /// @author kongweiguang
    pub(crate) fn frame_state(
        &self,
        binding: &UiSessionBinding,
        generation: u64,
    ) -> Option<TerminalSelectionGestureFrame> {
        if self.binding.as_ref() != Some(binding) || self.generation != generation {
            return None;
        }
        Some(TerminalSelectionGestureFrame {
            start: self.start,
            cell: self.last_cell?,
            side: self.last_side,
            selection_kind: self.selection_kind,
            edge_direction: self.edge_direction,
            gesture_id: self.gesture_id,
            pending_scroll: self.pending_scroll,
            pending_release: self.pending_release,
        })
    }

    /// Only updates pointer and edge position; never projects endpoints from an old viewport into engine selection before the scroll ACK.
    ///
    /// @author kongweiguang
    pub(crate) fn update_pointer(
        &mut self,
        cell: ViewportCell,
        side: Option<TerminalSelectionSide>,
        edge_direction: i8,
    ) {
        self.last_cell = Some(cell);
        self.last_side = side;
        self.edge_direction = edge_direction.signum();
    }

    /// MouseUp before an in-flight scroll ACK only records the release intent; absolute endpoint is converted once the new offset arrives.
    ///
    /// @author kongweiguang
    pub(crate) fn defer_release_until_scroll_ack(
        &mut self,
        cell: ViewportCell,
        side: Option<TerminalSelectionSide>,
        plain_unmodified_release: bool,
        modifier_is_held: bool,
        click_count: usize,
    ) {
        self.update_pointer(cell, side, 0);
        self.pending_release = Some(PendingSelectionRelease {
            cell,
            side,
            plain_unmodified_release,
            modifier_is_held,
            click_count,
        });
    }

    /// Allocates a monotonic request id for the current gesture of the same owner and keeps a single in-flight scroll; ACKs are fed back by Root.
    ///
    /// @author kongweiguang
    pub(crate) fn register_pending_scroll(
        &mut self,
        binding: &UiSessionBinding,
        gesture_id: u64,
        offset: usize,
        requested_at: Instant,
    ) -> Option<u64> {
        if self.binding.as_ref() != Some(binding)
            || self.gesture_id != gesture_id
            || self.pending_scroll.is_some()
        {
            return None;
        }
        let request_id = self.next_scroll_request_id;
        self.next_scroll_request_id = request_id.checked_add(1)?;
        self.pending_scroll = Some(PendingSelectionScroll {
            offset,
            requested_at,
            request_id,
            min_snapshot_revision: None,
        });
        Some(request_id)
    }

    /// Accepts only real Root ACKs for the current in-flight scroll; snapshot offsets do not count as confirmation while streaming output advances them.
    ///
    /// @author kongweiguang
    pub(crate) fn acknowledge_pending_scroll(
        &mut self,
        binding: &UiSessionBinding,
        gesture_id: u64,
        request_id: u64,
        min_snapshot_revision: u64,
    ) -> bool {
        if self.binding.as_ref() != Some(binding) || self.gesture_id != gesture_id {
            return false;
        }
        let Some(pending) = self.pending_scroll.as_mut() else {
            return false;
        };
        if pending.request_id != request_id {
            return false;
        }
        pending.min_snapshot_revision = Some(min_snapshot_revision);
        true
    }

    /// After the scroll offset is confirmed or the wait times out, endpoint mapping may continue using the current authoritative snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn clear_pending_scroll(&mut self) {
        self.pending_scroll = None;
    }

    /// The event closure only acquires a token matching the input handler's full binding, so a new mouse event never continues an old pane's drag.
    ///
    /// @author kongweiguang
    pub(crate) fn token_for_binding(
        &self,
        binding: &UiSessionBinding,
    ) -> Option<TerminalSelectionGestureToken> {
        (self.binding.as_ref() == Some(binding)).then(|| TerminalSelectionGestureToken {
            binding: binding.clone(),
            generation: self.generation,
            gesture_id: self.gesture_id,
        })
    }

    /// When the pointer enters a different readonly view binding, the owning layer cancels the current gesture; the legacy API does not use it to continue across panes.
    ///
    /// @author kongweiguang
    pub(crate) fn belongs_to_binding(&self, binding: Option<&UiSessionBinding>) -> bool {
        self.binding.as_ref() == binding
    }

    /// Cancellation messages expose only Canvas gesture identity; legacy session-only drags have no anchor token and emit no cancel event.
    ///
    /// @author kongweiguang
    pub(crate) fn canvas_cancellation_identity(&self) -> Option<(SessionId, u64)> {
        self.binding
            .as_ref()
            .map(|binding| (binding.session_id.clone(), self.gesture_id))
    }

    /// Generates an absolute selection consistent with live preview, fully aligned with Alacritty's empty-selection rule when half-cell bounds and cumulative scroll watermark are present.
    ///
    /// @author kongweiguang
    fn selection_for_in_viewport(
        &self,
        end: TerminalPoint,
        viewport: Option<&SelectionViewport>,
    ) -> Option<TerminalSelection> {
        let effective_start = match (self.start_scroll_origin, viewport) {
            (Some(start_origin), Some(viewport))
                if self.start_grid_epoch.is_none()
                    || self.start_grid_epoch == Some(viewport.grid_epoch) =>
            {
                let shifted_line = i128::from(self.start.line) + i128::from(start_origin)
                    - i128::from(viewport.scroll_origin);
                TerminalPoint {
                    line: shifted_line.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
                    column: self.start.column,
                }
            }
            _ => self.start,
        };
        let end_side = viewport.and_then(|viewport| viewport.endpoint_side);
        let empty = selection_endpoints_are_empty(
            effective_start,
            self.start_side,
            end,
            end_side,
            self.selection_kind,
        );
        (!empty).then_some(TerminalSelection {
            start: self.start,
            end,
            kind: self.selection_kind,
        })
    }

    /// Keeps the original finish API; callers that have not verified release are not allowed to trigger click clearing through it.
    ///
    /// @author kongweiguang
    pub fn finish(
        self,
        session_id: &SessionId,
        end: TerminalPoint,
    ) -> Option<CompletedViewportSelectionDrag> {
        self.finish_after_release(session_id, end, false)
    }

    /// Re-verifies same session, unmodified release, and zero-length click at finish, guaranteeing a gesture emits either clearing or a new selection, never both.
    ///
    /// @author kongweiguang
    pub fn finish_after_release(
        self,
        session_id: &SessionId,
        end: TerminalPoint,
        plain_unmodified_release: bool,
    ) -> Option<CompletedViewportSelectionDrag> {
        self.finish_after_release_with_viewport(session_id, end, None, plain_unmodified_release)
    }

    /// Settles the gesture with the viewport half-cell and scroll watermark at release time, keeping single-character box selection, cross-cell jitter clicks, and streaming output consistent.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_after_release_in_viewport(
        self,
        session_id: &SessionId,
        end: TerminalPoint,
        viewport: &SelectionViewport,
        plain_unmodified_release: bool,
    ) -> Option<CompletedViewportSelectionDrag> {
        self.finish_after_release_with_viewport(
            session_id,
            end,
            Some(viewport),
            plain_unmodified_release,
        )
    }

    /// Consolidates same-session verification, half-cell empty check, and click-clear decision so old and new finish entry points share one rule.
    ///
    /// @author kongweiguang
    fn finish_after_release_with_viewport(
        self,
        session_id: &SessionId,
        end: TerminalPoint,
        viewport: Option<&SelectionViewport>,
        plain_unmodified_release: bool,
    ) -> Option<CompletedViewportSelectionDrag> {
        if &self.session_id != session_id {
            return None;
        }

        let selection = self.selection_for_in_viewport(end, viewport);
        let clear_selection =
            self.clear_selection_on_click && plain_unmodified_release && selection.is_none();
        Some(CompletedViewportSelectionDrag {
            start: self.start,
            open_link_on_click: self.open_link_on_click,
            selection,
            clear_selection,
        })
    }
}

/// Applies the half-cell boundary rule matching Alacritty's `Selection::is_empty` to decide whether the final gesture selection is empty.
///
/// Word and line selections are always non-empty; when half-cell info is missing, falls back to the legacy rule (only Character at the same point is empty).
///
/// @author kongweiguang
fn selection_endpoints_are_empty(
    start: TerminalPoint,
    start_side: Option<TerminalSelectionSide>,
    end: TerminalPoint,
    end_side: Option<TerminalSelectionSide>,
    kind: TerminalSelectionKind,
) -> bool {
    match kind {
        TerminalSelectionKind::Word | TerminalSelectionKind::Line => false,
        TerminalSelectionKind::Character => match (start_side, end_side) {
            (Some(start_side), Some(end_side)) => {
                let ((first, first_side), (second, second_side)) =
                    if (start.line, start.column) > (end.line, end.column) {
                        ((end, end_side), (start, start_side))
                    } else {
                        ((start, start_side), (end, end_side))
                    };
                (first == second && first_side == second_side)
                    || (first.line == second.line
                        && first.column.checked_add(1) == Some(second.column)
                        && first_side == TerminalSelectionSide::Right
                        && second_side == TerminalSelectionSide::Left)
            }
            _ => start == end,
        },
        TerminalSelectionKind::Block => match (start_side, end_side) {
            (Some(start_side), Some(end_side)) => {
                (start.column == end.column && start_side == end_side)
                    || (start.column.checked_add(1) == Some(end.column)
                        && start_side == TerminalSelectionSide::Right
                        && end_side == TerminalSelectionSide::Left)
                    || (end.column.checked_add(1) == Some(start.column)
                        && start_side == TerminalSelectionSide::Left
                        && end_side == TerminalSelectionSide::Right)
            }
            _ => false,
        },
    }
}

/// Stable origin of one drag, click-link intent, selection result, and clear decision already verified at MouseUp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompletedViewportSelectionDrag {
    pub start: TerminalPoint,
    pub open_link_on_click: bool,
    pub selection: Option<TerminalSelection>,
    pub clear_selection: bool,
}

/// Copy and clear both bind explicitly to one session, preventing reading another selection after an async tab switch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalSelectionEvent {
    Copy { session_id: SessionId },
    Clear { session_id: SessionId },
}

/// The copy status bar displays only the selection summary returned by the application; clipboard writing stays with Root and SessionService.
pub struct SelectionControls {
    session_id: Option<SessionId>,
    selected_chars: Option<usize>,
}

impl EventEmitter<TerminalSelectionEvent> for SelectionControls {}

impl SelectionControls {
    /// Creates a lightweight control with a stable session identity and offers no copy entry until a real selection arrives.
    pub fn new(session_id: Option<SessionId>) -> Self {
        Self {
            session_id,
            selected_chars: None,
        }
    }

    /// Drops stale selection hints after terminal switching, so the clipboard control never appears to act on the new session while reading the old target.
    pub fn set_session(&mut self, session_id: Option<SessionId>, cx: &mut Context<Self>) {
        if self.session_id != session_id {
            self.session_id = session_id;
            self.selected_chars = None;
            cx.notify();
        }
    }

    /// Accepts extraction results only for the current session; None means the selection was cleared or no copyable text exists.
    pub fn set_selected_chars(
        &mut self,
        session_id: &SessionId,
        selected_chars: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.selected_chars = selected_chars.filter(|count| *count > 0);
        cx.notify();
    }
}

impl Render for SelectionControls {
    /// Shows the quick action only when copyable content exists; clipboard and async reads remain with the host view.
    /// Copy sits next to the character count with an explicit label for the selected terminal text; clearing selection preserves the text.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let selected_chars = self.selected_chars;
        let copy_session = self.session_id.clone();
        let clear_session = self.session_id.clone();
        div()
            .id("terminal-selection-controls")
            .flex()
            .items_center()
            .gap_1()
            .text_color(theme.muted)
            .when_some(
                selected_chars.filter(|_| self.session_id.is_some()),
                |bar, count| {
                    bar.child(div().text_size(px(11.)).child(crate::locale::text(
                        format!("已选 {count} 字符"),
                        format!("{count} characters selected"),
                    )))
                    .child(
                        icon_button(
                            "terminal-selection-copy",
                            gpui_kit::assets::IconName::Copy,
                            crate::locale::text("复制所选终端文本", "Copy selected terminal text"),
                        )
                        .with_size(gpui_kit::component::Size::Medium)
                        .on_click(cx.listener(
                            move |_, _: &ClickEvent, _, cx| {
                                if let Some(session_id) = copy_session.clone() {
                                    cx.emit(TerminalSelectionEvent::Copy { session_id });
                                }
                            },
                        )),
                    )
                    .child(
                        Button::new("terminal-selection-clear")
                            .compact()
                            .label(crate::locale::text("清除选择", "Clear selection"))
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                if let Some(session_id) = clear_session.clone() {
                                    cx.emit(TerminalSelectionEvent::Clear { session_id });
                                }
                            })),
                    )
                },
            )
    }
}

/// Maps canvas cells to absolute line numbers via row.viewport_row, compatible with sparse incremental snapshots without recalculating character widths.
///
/// @author kongweiguang
pub fn selection_from_viewport_drag(
    rows: &[TerminalRow],
    columns: u16,
    start: ViewportCell,
    end: ViewportCell,
    kind: TerminalSelectionKind,
) -> Option<TerminalSelection> {
    let start = terminal_point_from_cell(rows, columns, start)?;
    let end = terminal_point_from_cell(rows, columns, end)?;
    Some(TerminalSelection { start, end, kind })
}

/// Maps pixel-converted viewport cells to absolute line numbers provided by the engine snapshot, rejecting missing sparse incremental rows.
///
/// @author kongweiguang
pub fn terminal_point_from_cell(
    rows: &[TerminalRow],
    columns: u16,
    cell: ViewportCell,
) -> Option<TerminalPoint> {
    if columns == 0 {
        return None;
    }
    let row = rows.iter().find(|row| row.viewport_row == cell.row)?;
    Some(TerminalPoint {
        line: row.absolute_line,
        column: cell.column.min(columns.saturating_sub(1)),
    })
}

/// Maps the endpoint, viewport generation, row evidence, and pointer horizontal half-cell from the same snapshot for Canvas box selection to pass into the engine.
///
/// @author kongweiguang
pub(crate) fn terminal_point_and_viewport_from_cell_with_side(
    snapshot: &RenderSnapshot,
    cell: ViewportCell,
    endpoint_side: Option<TerminalSelectionSide>,
) -> Option<(TerminalPoint, SelectionViewport)> {
    let point = terminal_point_from_cell(&snapshot.rows, snapshot.size.columns(), cell)?;
    // absolute_line shifts with viewport offset; only after restoring the viewport row in that snapshot can the evidence
    // be paired with the same rendered content, letting the engine detect stale endpoints overwritten or clipped during async execution.
    let endpoint_row_witness = i64::try_from(snapshot.scrollback_offset)
        .ok()
        .and_then(|offset| point.line.checked_add(offset))
        .and_then(|row| u16::try_from(row).ok())
        .and_then(|viewport_row| {
            snapshot
                .rows
                .iter()
                .find(|row| row.viewport_row == viewport_row && row.absolute_line == point.line)
        })
        .map(TerminalRow::witness);
    Some((
        point,
        SelectionViewport {
            size: snapshot.size,
            scrollback_offset: snapshot.scrollback_offset,
            scroll_origin: snapshot.scroll_origin,
            grid_epoch: snapshot.grid_epoch,
            endpoint_row_witness,
            endpoint_side,
        },
    ))
}

#[cfg(test)]
#[path = "../../../tests/unit/terminal_selection_drag.rs"]
mod tests;

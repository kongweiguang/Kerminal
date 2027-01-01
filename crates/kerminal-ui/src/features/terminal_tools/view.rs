//! In the right rail of the terminal tools, there is a GPUI combined view. Business actions are uniformly returned to Root as typed events.
//!
//! @author kongweiguang

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, EventEmitter, IntoElement, Render,
    Subscription, Window, WindowAppearance, component::button::Button, div, prelude::*,
};
use kerminal_application::preferences::{TerminalKeywordHighlightSettings, ThemeMode};
use kerminal_application::sessions::{
    UiSessionBinding,
    logging::{SessionLogFormat, SessionLogState},
};
use kerminal_domain::identity::{AgentSessionId, SessionId};
use kerminal_terminal::snapshot::{
    RenderSnapshot, SelectionViewport, TerminalPoint, TerminalRow, TerminalSearchRequest,
    TerminalSearchResult, TerminalSelection, TerminalSelectionKind, TerminalSelectionSide,
};

use crate::terminal_canvas::{
    TerminalCellOverlay, TerminalOverlayKind, TerminalOverlayStyle, scrollbar_drag_offset,
};
use crate::theme::ThemeTokens;

use super::selection::{
    CompletedViewportSelectionDrag, TerminalSelectionGestureFrame, TerminalSelectionGestureToken,
    ViewportCell, ViewportSelectionDrag,
};
use super::{
    BroadcastEvent, BroadcastTargetPicker, BroadcastTargetProjection, CommandBlockAction,
    CommandBlockProjection, CommandBlockTimeline, LatestSubmittedCommandBlock, SafeTerminalLink,
    SelectionControls, TerminalLogControls, TerminalLogEvent, TerminalSearchEvent,
    TerminalSearchToolbar, TerminalSelectionEvent, selection_from_viewport_drag,
    validate_terminal_link,
};

/// The terminal UI conveys user intentions, while the Root verifies the session and invokes the Application use case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalToolsEvent {
    Search {
        session_id: SessionId,
        request_id: u64,
        request: TerminalSearchRequest,
        navigate: bool,
        safe_top_rows: u16,
    },
    SelectMatch {
        session_id: SessionId,
        request_id: u64,
        request: TerminalSearchRequest,
        selected_match: usize,
        safe_top_rows: u16,
    },
    RefreshSearch {
        session_id: SessionId,
        request_id: u64,
        request: TerminalSearchRequest,
        selected_match: Option<usize>,
    },
    ToggleSearch {
        session_id: SessionId,
    },
    ClearSearch {
        session_id: SessionId,
    },
    CloseSearch {
        session_id: SessionId,
        via_escape: bool,
        restore_focus: bool,
    },
    SetSelection {
        session_id: SessionId,
        selection: Option<TerminalSelection>,
        gesture_id: Option<u64>,
        started: bool,
        finalized: bool,
        expected_revision: Option<u64>,
        viewport: Option<SelectionViewport>,
    },
    CancelSelectionGesture {
        session_id: SessionId,
        gesture_id: u64,
    },
    CopySelection {
        session_id: SessionId,
    },
    ClearSelection {
        session_id: SessionId,
    },
    OpenLink {
        link: SafeTerminalLink,
    },
    BroadcastStart {
        session_ids: Vec<SessionId>,
    },
    BroadcastStop,
    BroadcastCancel,
    LogStart {
        session_id: SessionId,
        format: SessionLogFormat,
    },
    LogStop {
        session_id: SessionId,
    },
    LogRefresh {
        session_id: SessionId,
    },
    CommandBlockAction {
        session_id: SessionId,
        block_id: kerminal_application::sessions::CommandBlockId,
        capture_revision: Option<u64>,
        action: CommandBlockAction,
    },
}

/// The Root component is responsible for maintaining business services and the session registry. This view only includes tool controls and read-only projections.
pub struct TerminalToolsView {
    session_id: Option<SessionId>,
    search: Entity<TerminalSearchToolbar>,
    selection: Entity<SelectionControls>,
    broadcast: Entity<BroadcastTargetPicker>,
    logs: Entity<TerminalLogControls>,
    command_blocks: Entity<CommandBlockTimeline>,
    keyword_overlays: super::KeywordOverlayProjector,
    search_result: Option<TerminalSearchResult>,
    search_result_revision: Option<u64>,
    search_overlay_cache: RefCell<Option<SearchOverlayCache>>,
    selection_drag: Option<ViewportSelectionDrag>,
    selection_drag_generation: u64,
    selection_autoscroll_last: Option<Instant>,
    selection_autoscroll_scheduled: Option<(UiSessionBinding, u64)>,
    scrollbar_drag: Option<TerminalScrollbarDrag>,
    active_search_request_id: u64,
    search_visible: bool,
    broadcast_visible: bool,
    command_block_rail_visible: bool,
    log_available: bool,
    keyword_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// Saves the geometry and position of the scroll bar at the beginning, ensuring that the redrawn position still corresponds to the same viewport track.
#[derive(Clone, Debug, PartialEq)]
struct TerminalScrollbarDrag {
    binding: UiSessionBinding,
    initial_offset: usize,
    max_offset: usize,
    pointer_start_y: f32,
    thumb_travel: f32,
}

/// Only the search projection of a visible snapshot is cached to avoid repeated comparisons of the same frame or highlighting of certain elements.
struct SearchOverlayCache {
    snapshot: RenderSnapshot,
    overlays: Arc<[TerminalCellOverlay]>,
}

impl SearchOverlayCache {
    /// The Arc identity distinguishes between rolling snapshots of the same revision. The topology level prevents cross-grid reuse of coordinates.
    fn matches(&self, snapshot: &RenderSnapshot) -> bool {
        self.snapshot.session_id == snapshot.session_id
            && self.snapshot.revision == snapshot.revision
            && self.snapshot.size == snapshot.size
            && self.snapshot.grid_epoch == snapshot.grid_epoch
            && self.snapshot.scroll_origin == snapshot.scroll_origin
            && self.snapshot.history_size == snapshot.history_size
            && self.snapshot.scrollback_offset == snapshot.scrollback_offset
            && Arc::ptr_eq(&self.snapshot.rows, &snapshot.rows)
    }
}

impl EventEmitter<TerminalToolsEvent> for TerminalToolsView {}

impl TerminalToolsView {
    /// Inject the current target session and establish event forwarding for child controls. Maintain a hierarchical structure between the GPUI sub-state and the Root business state.
    pub fn new(session_id: Option<SessionId>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| TerminalSearchToolbar::new(session_id.clone(), window, cx));
        let selection = cx.new(|_| SelectionControls::new(session_id.clone()));
        let broadcast = cx.new(|_| BroadcastTargetPicker::new(Vec::new()));
        let logs = cx.new(|_| TerminalLogControls::new(session_id.clone()));
        let command_blocks = cx.new(|cx| {
            let mut timeline = CommandBlockTimeline::new();
            timeline.set_session(session_id.clone(), cx);
            timeline
        });

        let search_subscription = cx.subscribe(&search, |view, _, event, cx| match event.clone() {
            TerminalSearchEvent::Search {
                session_id,
                request_id,
                request,
                navigate,
                safe_top_rows,
            } => {
                if view.session_id.as_ref() != Some(&session_id)
                    || !view.search_visible
                    || request_id != view.search.read(cx).current_request_id()
                    || request_id == view.active_search_request_id
                {
                    return;
                }
                view.active_search_request_id = request_id;
                view.clear_search_result();
                cx.emit(TerminalToolsEvent::Search {
                    session_id,
                    request_id,
                    request,
                    navigate,
                    safe_top_rows,
                });
                cx.notify();
            }
            TerminalSearchEvent::SelectMatch {
                session_id,
                request_id,
                request,
                selected_match,
                safe_top_rows,
            } => {
                if view.session_id.as_ref() != Some(&session_id)
                    || !view.search_visible
                    || request_id != view.search.read(cx).current_request_id()
                    || request_id == view.active_search_request_id
                {
                    return;
                }
                view.active_search_request_id = request_id;
                view.clear_search_result();
                cx.emit(TerminalToolsEvent::SelectMatch {
                    session_id,
                    request_id,
                    request,
                    selected_match,
                    safe_top_rows,
                });
                cx.notify();
            }
            TerminalSearchEvent::Refresh {
                session_id,
                request_id,
                request,
                selected_match,
            } => {
                if view.session_id.as_ref() != Some(&session_id)
                    || !view.search_visible
                    || request_id != view.search.read(cx).current_request_id()
                    || request_id == view.active_search_request_id
                {
                    return;
                }
                view.active_search_request_id = request_id;
                view.clear_search_result();
                cx.emit(TerminalToolsEvent::RefreshSearch {
                    session_id,
                    request_id,
                    request,
                    selected_match,
                });
                cx.notify();
            }
            TerminalSearchEvent::Clear {
                session_id,
                request_id,
            } => {
                if view.session_id.as_ref() != Some(&session_id) {
                    return;
                }
                // Use the generation carried by events to avoid prematurely raising the generation level when Clear is executed first within the same batch of effect flush, thereby preventing errors in subsequent Search operations.
                view.active_search_request_id = request_id;
                view.clear_search_result();
                cx.emit(TerminalToolsEvent::ClearSearch { session_id });
                cx.notify();
            }
            TerminalSearchEvent::Close {
                session_id,
                request_id,
                via_escape,
                restore_focus,
            } => {
                if view.session_id.as_ref() != Some(&session_id) {
                    return;
                }
                view.active_search_request_id = request_id;
                view.search_visible = false;
                view.clear_search_result();
                cx.emit(TerminalToolsEvent::CloseSearch {
                    session_id,
                    via_escape,
                    restore_focus,
                });
                cx.notify();
            }
        });
        let selection_subscription =
            cx.subscribe(&selection, |_, _, event, cx| match event.clone() {
                TerminalSelectionEvent::Copy { session_id } => {
                    cx.emit(TerminalToolsEvent::CopySelection { session_id });
                }
                TerminalSelectionEvent::Clear { session_id } => {
                    cx.emit(TerminalToolsEvent::ClearSelection { session_id });
                }
            });
        let broadcast_subscription =
            cx.subscribe(&broadcast, |view, _, event, cx| match event.clone() {
                BroadcastEvent::Start { session_ids } => {
                    cx.emit(TerminalToolsEvent::BroadcastStart { session_ids });
                }
                BroadcastEvent::Stop => cx.emit(TerminalToolsEvent::BroadcastStop),
                BroadcastEvent::Cancel => {
                    view.broadcast_visible = false;
                    cx.emit(TerminalToolsEvent::BroadcastCancel);
                    cx.notify();
                }
            });
        let logs_subscription = cx.subscribe(&logs, |_, _, event, cx| match event.clone() {
            TerminalLogEvent::Start { session_id, format } => {
                cx.emit(TerminalToolsEvent::LogStart { session_id, format });
            }
            TerminalLogEvent::Stop { session_id } => {
                cx.emit(TerminalToolsEvent::LogStop { session_id });
            }
            TerminalLogEvent::Refresh { session_id } => {
                cx.emit(TerminalToolsEvent::LogRefresh { session_id });
            }
        });
        let command_blocks_subscription = cx.subscribe(&command_blocks, |view, _, event, cx| {
            if view.session_id.as_ref() != Some(&event.session_id) {
                return;
            }
            cx.emit(TerminalToolsEvent::CommandBlockAction {
                session_id: event.session_id.clone(),
                block_id: event.block_id,
                capture_revision: event.capture_revision,
                action: event.action,
            });
        });

        Self {
            session_id,
            search,
            selection,
            broadcast,
            logs,
            command_blocks,
            keyword_overlays: super::KeywordOverlayProjector::default(),
            search_result: None,
            search_result_revision: None,
            search_overlay_cache: RefCell::new(None),
            selection_drag: None,
            selection_drag_generation: 0,
            selection_autoscroll_last: None,
            selection_autoscroll_scheduled: None,
            scrollbar_drag: None,
            active_search_request_id: 0,
            search_visible: false,
            broadcast_visible: false,
            command_block_rail_visible: false,
            log_available: false,
            keyword_error: None,
            _subscriptions: vec![
                search_subscription,
                selection_subscription,
                broadcast_subscription,
                logs_subscription,
                command_blocks_subscription,
            ],
        }
    }

    /// After the target is switched, the session and search coordinates are reset, and the
    /// generation is synchronized from the toolbar to continue handling pending suspended events.
    /// Clearing may result in old sessions being discarded during asynchronous subscription, so the
    /// parent view does not automatically guess how many times the sub-entity has advanced.
    ///
    /// @author kongweiguang
    pub fn set_session(
        &mut self,
        session_id: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session_id == session_id {
            return;
        }
        self.session_id = session_id.clone();
        self.selection_drag = None;
        self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
        self.selection_autoscroll_last = None;
        self.selection_autoscroll_scheduled = None;
        self.scrollbar_drag = None;
        self.clear_search_result();
        self.active_search_request_id = self.search.update(cx, |search, cx| {
            search.set_session(session_id.clone(), window, cx);
            search.current_request_id()
        });
        self.selection.update(cx, |selection, cx| {
            selection.set_session(session_id.clone(), cx);
        });
        self.logs.update(cx, |logs, cx| {
            logs.set_session(session_id.clone(), cx);
        });
        self.command_blocks
            .update(cx, |timeline, cx| timeline.set_session(session_id, cx));
        self.search_visible = false;
        cx.notify();
    }

    /// The language will be displayed alongside the search input field, ensuring that users’ query status is not lost due to the need to rebuild the tool panel.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |search, cx| search.refresh_locale(window, cx));
    }

    /// Only the session bound during construction is opened and focused for searching. Old actions are not transferred to another terminal.
    ///
    /// @author kongweiguang
    pub fn open_search_for(
        &mut self,
        session_id: &SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.session_id.as_ref() != Some(session_id) {
            return false;
        }
        let changed = !self.search_visible;
        self.search_visible = true;
        // Align the request generation before opening it, ensuring that any discarded draft files in the closed state will not cause permanent out-of-sync during subsequent queries.
        self.active_search_request_id = self.search.read(cx).current_request_id();
        self.search
            .update(cx, |search, cx| search.focus(window, cx));
        if changed {
            cx.notify();
        }
        true
    }

    /// Only the search controls that are currently open and still bound to valid sessions are exposed, allowing the central terminal to draw floating layers.
    ///
    /// @author kongweiguang
    pub(crate) fn search_overlay(&self) -> Option<Entity<TerminalSearchToolbar>> {
        (self.search_visible && self.session_id.is_some()).then(|| self.search.clone())
    }

    /// Only those still open in the same session will be allowed to re-enter the submitted queries. Updates related to dimensions/tags will not restore the hidden search functionality.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_search_after_view_revision(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.session_id.as_ref() != Some(session_id) || !self.search_visible {
            return false;
        }
        self.search
            .update(cx, |search, cx| search.refresh_after_view_revision(cx))
    }

    /// The results are stored together with the rows captured during the same scan. Requests for identity verification and coordinate projection help to prevent delays and misalignments.
    ///
    /// @author kongweiguang
    pub fn set_search_result(
        &mut self,
        session_id: &SessionId,
        request_id: u64,
        result: TerminalSearchResult,
        revision: u64,
        reveal_safe_margin_reached: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id)
            || self.active_search_request_id != request_id
        {
            return;
        }
        self.clear_search_result();
        self.search_result = Some(result.clone());
        self.search_result_revision = Some(revision);
        self.search.update(cx, |search, cx| {
            search.set_result(
                session_id,
                request_id,
                result,
                reveal_safe_margin_reached,
                cx,
            );
        });
    }

    /// The hidden or invalid pane cancels the search lifecycle and clears the coordinates; when restored, only the queries that are still open will be rechecked.
    ///
    /// @author kongweiguang
    pub(crate) fn set_search_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) -> bool {
        self.search.update(cx, |search, cx| {
            if suspended {
                search.suspend_pending(cx)
            } else {
                search.resume_pending(cx)
            }
        })
    }

    /// If the search fails, clear the old coordinates and their revisions to avoid leaving highlights that do not correspond to the current snapshot after an error occurs.
    ///
    /// @author kongweiguang
    pub fn set_search_error(
        &mut self,
        session_id: &SessionId,
        request_id: u64,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id)
            || self.active_search_request_id != request_id
        {
            return;
        }
        self.clear_search_result();
        let message = message.into();
        self.search.update(cx, |search, cx| {
            search.set_error(session_id, request_id, message, cx);
        });
    }

    /// The search operation is driven by the status of the root request. The disabled buttons only indicate actual asynchronous operations that are still ongoing.
    pub fn set_search_busy(
        &mut self,
        session_id: &SessionId,
        request_id: u64,
        busy: bool,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id)
            || self.active_search_request_id != request_id
        {
            return;
        }
        self.search.update(cx, |search, cx| {
            search.set_busy(session_id, request_id, busy, cx);
        });
    }

    /// Number of characters returned from the real selection process; copying operations are hidden if no text is found.
    pub fn set_selection_summary(
        &mut self,
        session_id: &SessionId,
        selected_chars: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.selection.update(cx, |selection, cx| {
            selection.set_selected_chars(session_id, selected_chars, cx);
        });
    }

    /// Only the session projections provided by the Root are displayed. The selector does not infer the broadcast target based on the UI order or active tabs.
    pub fn set_broadcast_targets(
        &mut self,
        targets: Vec<BroadcastTargetProjection>,
        cx: &mut Context<Self>,
    ) {
        self.broadcast
            .update(cx, |picker, cx| picker.set_targets(targets, cx));
    }

    /// The broadcast status is determined by the Root at the application layer. The broadcasting can be started or stopped once it is successfully initiated. Clicking the button does not necessarily mean that the change has been applied.
    pub fn set_broadcast_active(&mut self, active: bool, cx: &mut Context<Self>) {
        self.broadcast
            .update(cx, |picker, cx| picker.set_active(active, cx));
        self.broadcast_visible = active || self.broadcast_visible;
        cx.notify();
    }

    /// Root locks the target operation during the broadcast use case, preventing the same target from being started or stopped repeatedly.
    pub fn set_broadcast_pending(&mut self, pending: bool, cx: &mut Context<Self>) {
        self.broadcast
            .update(cx, |picker, cx| picker.set_pending(pending, cx));
    }

    /// The report broadcasting failed. The server remains in an “active” state, allowing users to attempt the operation again after making any necessary adjustments to the target.
    pub fn set_broadcast_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.broadcast
            .update(cx, |picker, cx| picker.set_error(message, cx));
        self.broadcast_visible = true;
        cx.notify();
    }

    /// The log control panel will only be displayed when the CLS is actually installed, thereby avoiding the appearance of useless buttons.
    pub fn set_log_available(&mut self, available: bool, cx: &mut Context<Self>) {
        if self.log_available == available {
            return;
        }
        self.log_available = available;
        cx.notify();
    }

    /// The system now restores the actual status of the log, and unlocks all pending operations.
    pub fn set_log_state(
        &mut self,
        session_id: &SessionId,
        state: SessionLogState,
        cx: &mut Context<Self>,
    ) {
        self.logs
            .update(cx, |logs, cx| logs.set_state(session_id, state, cx));
    }

    /// Display the failure of the use case, and retain the accurate status returned by the server without pretending that the start or stop was successful.
    pub fn set_log_error(
        &mut self,
        session_id: &SessionId,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        self.logs
            .update(cx, |logs, cx| logs.set_error(session_id, message, cx));
    }

    /// Allows for avoiding duplicate deliveries during the process of querying log status, as well as during startup or shutdown. This functionality can also be resolved by the Root entity.
    pub fn set_log_pending(
        &mut self,
        session_id: &SessionId,
        pending: bool,
        cx: &mut Context<Self>,
    ) {
        self.logs.update(cx, |logs, cx| {
            logs.set_pending(session_id, pending, cx);
        });
    }

    /// Returns the availability, active status, busy status, and format of the current session recording, which can be used as read-only information for the recording button at the page header.
    ///
    /// @author kongweiguang
    pub fn log_status_projection(&self, cx: &App) -> (bool, bool, bool, Option<SessionLogFormat>) {
        let logs = self.logs.read(cx);
        (
            self.log_available && self.session_id.is_some(),
            logs.is_active(),
            logs.is_pending(),
            logs.active_format(),
        )
    }

    /// The command block only accepts projections that are actually integrated with OSC/shell. Empty lists will be hidden in the interface.
    pub fn set_command_blocks(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        revision: u64,
        blocks: Vec<CommandBlockProjection>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.command_blocks.update(cx, |timeline, cx| {
            timeline.set_blocks(session_id, session_generation, revision, blocks, cx)
        });
    }

    /// Display the masking errors encountered during snapshot reading, while maintaining the visibility of the rail. This allows users to retry the refresh process.
    pub fn set_command_block_snapshot_error(
        &mut self,
        session_id: &SessionId,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.command_blocks.update(cx, |timeline, cx| {
            timeline.set_snapshot_error(session_id, message, cx)
        });
    }

    /// Returned transactions with valid transcripts are displayed as results. Late transcripts from different panes, generations, or already evicted blocks will be ignored.
    pub fn set_command_block_content(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: kerminal_application::sessions::CommandBlockId,
        content: super::command_blocks::CommandBlockContent,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.command_blocks.update(cx, |timeline, cx| {
            timeline.set_content_state(session_id, session_generation, block_id, content, cx)
        });
    }

    /// The replication/Agent operation notifications are only displayed when the captured blocks still belong to the same binding.
    pub fn set_command_block_notice(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: kerminal_application::sessions::CommandBlockId,
        notice: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.command_blocks.update(cx, |timeline, cx| {
            timeline.set_notice(session_id, session_generation, block_id, notice, cx)
        });
    }

    /// Project unknown submission risks onto cards that still belong to the current session generation. Do not consider the new output as a written receipt.
    pub(crate) fn mark_agent_submission_unknown(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: kerminal_application::sessions::CommandBlockId,
        agent_session_id: AgentSessionId,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.command_blocks.update(cx, |timeline, cx| {
            timeline.mark_agent_submission_unknown(
                session_id,
                session_generation,
                block_id,
                agent_session_id,
                cx,
            );
        });
    }

    /// Root only retrieves the copied content from the current projection of the initiating entity. It does not need to query the active pane or terminal grid again.
    pub(crate) fn command_block_export_text(
        &self,
        block_id: kerminal_application::sessions::CommandBlockId,
        cx: &App,
    ) -> Option<String> {
        self.command_blocks.read(cx).export_text(block_id)
    }

    /// The clipboard/Agent actions provided to the Root are bound to the current generation, to prevent the content from being replaced during confirmation.
    pub(crate) fn command_block_export_revision(
        &self,
        block_id: kerminal_application::sessions::CommandBlockId,
        cx: &App,
    ) -> Option<u64> {
        self.command_blocks.read(cx).export_revision(block_id)
    }

    /// Confirm that the output is expanded according to the current state of the card, to prevent the watcher from reading the transcript as if it were a hidden block.
    pub(crate) fn command_block_is_expanded(
        &self,
        block_id: kerminal_application::sessions::CommandBlockId,
        cx: &App,
    ) -> bool {
        self.command_blocks.read(cx).is_expanded(block_id)
    }

    /// Only the blocks that still belong to authoritative snapshots are exported, so that the Root can clip the asynchronous tasks that have already evicted the blocks.
    pub(crate) fn command_block_ids(
        &self,
        cx: &App,
    ) -> Vec<kerminal_application::sessions::CommandBlockId> {
        self.command_blocks.read(cx).block_ids()
    }

    /// Only those blocks that are explicitly selected by the user will be queried. This prevents the need to read the entire session’s transcript every time a notification is generated.
    pub(crate) fn expanded_command_block_ids(
        &self,
        cx: &App,
    ) -> Vec<kerminal_application::sessions::CommandBlockId> {
        self.command_blocks.read(cx).expanded_block_ids()
    }

    /// Determine whether the operation source is still within the current snapshot, and promptly ignore late button events after reusing components.
    pub(crate) fn contains_command_block(
        &self,
        block_id: kerminal_application::sessions::CommandBlockId,
        cx: &App,
    ) -> bool {
        self.command_blocks.read(cx).contains_block(block_id)
    }

    /// Asynchronous operations can only be based on the OSC generation in the current projection. The reconnection generation is not inferred from the session ID.
    pub(crate) fn command_block_binding(&self, cx: &App) -> Option<(SessionId, u64)> {
        self.command_blocks
            .read(cx)
            .binding()
            .map(|(session_id, generation)| (session_id.clone(), generation))
    }

    /// Only the stable block identifier of the currently confirmed command is exposed to the Root. The output still needs to be retrieved through the Application’s transcript mechanism.
    ///
    /// @author kongweiguang
    pub(crate) fn latest_submitted_command_block(
        &self,
        expected_session_id: &SessionId,
        cx: &App,
    ) -> Option<LatestSubmittedCommandBlock> {
        if self.session_id.as_ref() != Some(expected_session_id) {
            return None;
        }
        let timeline = self.command_blocks.read(cx);
        if timeline.binding()?.0 != expected_session_id {
            return None;
        }
        timeline.latest_submitted_command_block()
    }

    /// Set the visibility of the command block timeline; folding only hides the projection, without clearing the current session data.
    pub fn set_command_block_rail_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.command_block_rail_visible == visible {
            return;
        }
        self.command_block_rail_visible = visible;
        cx.notify();
    }

    /// Expose the current binding, allowing the host to check whether the event target is still valid before asynchronous return.
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// Only notify when there are significant changes in the projection or visibility of errors. In case of failure, the last valid rules will be retained, and a prompt indicating the incorrect input will be displayed.
    pub fn update_keyword_rules(
        &mut self,
        settings: TerminalKeywordHighlightSettings,
        theme_mode: ThemeMode,
        appearance: WindowAppearance,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let dark_theme = effective_dark_theme(theme_mode, appearance);
        match self.keyword_overlays.update(settings, dark_theme) {
            Ok(projection_changed) => {
                let error_cleared = self.keyword_error.take().is_some();
                let visible_state_changed = projection_changed || error_cleared;
                if visible_state_changed {
                    cx.notify();
                }
                Ok(visible_state_changed)
            }
            Err(error) => {
                let message = crate::locale::text(
                    "终端关键词设置无效，已保留上一套有效规则",
                    "Terminal keyword settings are invalid; the last valid rules remain active",
                )
                .to_string();
                if self.keyword_error.as_ref() != Some(&message) {
                    self.keyword_error = Some(message);
                    cx.notify();
                }
                Err(error)
            }
        }
    }

    /// The search results and keywords are projected onto the current grid respectively. Only those valid entries are displayed, and historical data is not rechecked.
    ///
    /// @author kongweiguang
    pub(crate) fn render_overlays(&self, snapshot: &RenderSnapshot) -> Arc<[TerminalCellOverlay]> {
        if self.session_id.as_ref() != Some(&snapshot.session_id) || snapshot.size.columns() == 0 {
            return Arc::from([]);
        }

        let mut overlays = self.search_overlays(snapshot).to_vec();
        overlays.extend(
            self.keyword_overlays
                .project(snapshot)
                .iter()
                .map(|matched| TerminalCellOverlay {
                    range: matched.range.clone(),
                    kind: TerminalOverlayKind::Keyword,
                    style: Some(TerminalOverlayStyle {
                        foreground: matched.style.foreground,
                        background: matched.style.background,
                    }),
                }),
        );
        Arc::from(overlays)
    }

    /// All completed operations, switched paths, and new query results are cleared along with any cached data. This helps prevent the retention of outdated or ineffective data.
    fn clear_search_result(&mut self) {
        self.search_result = None;
        self.search_result_revision = None;
        *self.search_overlay_cache.get_mut() = None;
    }

    /// The results from the real engine are presented row by row, showing the mapped new coordinates. There are no results available for those that have not been verified; only the original revisions can be used. It’s not possible to infer the validity of these results based on them alone.
    fn search_overlays(&self, snapshot: &RenderSnapshot) -> Arc<[TerminalCellOverlay]> {
        let Some(result) = self.search_result.as_ref() else {
            return Arc::from([]);
        };
        if let Some(cache) = self.search_overlay_cache.borrow().as_ref()
            && cache.matches(snapshot)
        {
            return cache.overlays.clone();
        }
        let projected = if result.projection.is_some() {
            result.project_visible_matches(snapshot)
        } else if crate::terminal_canvas::search_result_revision_matches(
            self.search_result_revision,
            snapshot.revision,
        ) {
            Some(Arc::from(
                result
                    .matches
                    .iter()
                    .cloned()
                    .enumerate()
                    .collect::<Vec<_>>(),
            ))
        } else {
            None
        };
        let mut overlays = Vec::new();
        if let Some(projected) = projected {
            for (match_index, matched) in projected.iter() {
                for row in snapshot.rows.iter() {
                    let line = row.absolute_line;
                    if line < matched.range.start.line || line > matched.range.end.line {
                        continue;
                    }
                    let start_column = if line == matched.range.start.line {
                        matched.range.start.column.min(snapshot.size.columns())
                    } else {
                        0
                    };
                    let end_column = if line == matched.range.end.line {
                        matched.range.end.column.min(snapshot.size.columns())
                    } else {
                        snapshot.size.columns()
                    };
                    if start_column >= end_column {
                        continue;
                    }
                    overlays.push(TerminalCellOverlay {
                        range: TerminalPoint {
                            line,
                            column: start_column,
                        }..TerminalPoint {
                            line,
                            column: end_column,
                        },
                        kind: if result.selected_match == Some(*match_index) {
                            TerminalOverlayKind::ActiveSearch
                        } else {
                            TerminalOverlayKind::Search
                        },
                        style: None,
                    });
                }
            }
        }
        let overlays: Arc<[TerminalCellOverlay]> = Arc::from(overlays);
        *self.search_overlay_cache.borrow_mut() = Some(SearchOverlayCache {
            snapshot: snapshot.clone(),
            overlays: overlays.clone(),
        });
        overlays
    }

    /// The canvas first converts the pixels into viewport cells, and then uses a unified mechanism to write the selected elements into the current session.
    ///
    /// @author kongweiguang
    pub fn emit_viewport_selection(
        &mut self,
        rows: &[TerminalRow],
        columns: u16,
        start: ViewportCell,
        end: ViewportCell,
        kind: TerminalSelectionKind,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(session_id), Some(selection)) = (
            self.session_id.clone(),
            selection_from_viewport_drag(rows, columns, start, end, kind),
        ) else {
            return false;
        };
        cx.emit(TerminalToolsEvent::SetSelection {
            session_id,
            selection: Some(selection),
            gesture_id: None,
            started: false,
            finalized: true,
            expected_revision: None,
            viewport: None,
        });
        true
    }

    /// The original drag-and-drop interface remains unchanged. By default, no cleanup intention is attached to the interface, to prevent other parties from accidentally altering the selection semantics.
    ///
    /// @author kongweiguang
    pub fn begin_terminal_selection_drag(
        &mut self,
        session_id: SessionId,
        start: TerminalPoint,
        open_link_on_click: bool,
    ) -> bool {
        self.begin_terminal_selection_drag_with_clear(session_id, start, open_link_on_click, false)
    }

    /// Save the cleared intention determined during the pressing operation for the current pane/session. The clearing decision will be postponed until the release phase, to avoid any potential rearrangements of events.
    ///
    /// @author kongweiguang
    pub fn begin_terminal_selection_drag_with_clear(
        &mut self,
        session_id: SessionId,
        start: TerminalPoint,
        open_link_on_click: bool,
        clear_selection_on_click: bool,
    ) -> bool {
        self.selection_autoscroll_last = None;
        self.selection_autoscroll_scheduled = None;
        self.scrollbar_drag = None;
        if self.session_id.as_ref() != Some(&session_id) {
            self.selection_drag = None;
            self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
            return false;
        }
        self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
        self.selection_drag = Some(ViewportSelectionDrag::new_with_clear_selection_on_click(
            session_id,
            start,
            open_link_on_click,
            clear_selection_on_click,
        ));
        true
    }

    /// Create owner-bound anchors for the Canvas, and freeze the coordinates, revisions, viewport
    /// settings, as well as click strategies. This helps prevent conflicts between asynchronous
    /// endpoints. By retaining this set of boundary parameters, we can avoid temporary DTOs passing
    /// through the Canvas invocation chain, and ensure that fields are not concatenated from
    /// different events.
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_canvas_selection_gesture(
        &mut self,
        binding: UiSessionBinding,
        start: TerminalPoint,
        cell: ViewportCell,
        selection_kind: TerminalSelectionKind,
        expected_revision: u64,
        viewport: SelectionViewport,
        open_link_on_click: bool,
        clear_selection_on_click: bool,
        cx: &mut Context<Self>,
    ) -> Option<TerminalSelectionGestureToken> {
        // The new version of Press must first abandon the use of the old runtime anchor mechanism. Otherwise, moves made later in the same ToolsView may still be associated with the old gesture.
        if self.selection_drag.is_some() {
            self.cancel_canvas_selection_gesture(cx);
        }
        self.selection_autoscroll_last = None;
        self.selection_autoscroll_scheduled = None;
        self.scrollbar_drag = None;
        if self.session_id.as_ref() != Some(&binding.session_id) {
            self.cancel_viewport_selection_drag();
            return None;
        }
        self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
        let generation = self.selection_drag_generation;
        let token = TerminalSelectionGestureToken::for_canvas_gesture(binding.clone(), generation);
        self.selection_drag = Some(
            ViewportSelectionDrag::for_canvas_gesture(super::selection::CanvasGestureStart {
                binding: binding.clone(),
                generation,
                gesture_id: token.gesture_id(),
                start,
                cell,
                selection_kind,
                open_link_on_click,
                clear_selection_on_click,
            })
            .with_start_viewport(&viewport),
        );
        cx.emit(TerminalToolsEvent::SetSelection {
            session_id: binding.session_id,
            selection: Some(TerminalSelection {
                start,
                end: start,
                kind: selection_kind,
            }),
            gesture_id: Some(token.gesture_id()),
            started: true,
            finalized: false,
            expected_revision: Some(expected_revision),
            viewport: Some(viewport),
        });
        Some(token)
    }

    /// Only accepts the pointer and viewport of the current gesture. Queued edge scrolling is handled by the frame callback to avoid requeuing when crossing edges quickly.
    ///
    /// @author kongweiguang
    pub(crate) fn update_canvas_selection_gesture(
        &mut self,
        token: &TerminalSelectionGestureToken,
        end: TerminalPoint,
        cell: ViewportCell,
        edge_direction: i8,
        viewport: SelectionViewport,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.session_id.as_ref() != Some(&token.binding().session_id) {
            return false;
        }
        let Some(drag) = self.selection_drag.as_mut() else {
            return false;
        };
        let Some(_) = drag.frame_state(token.binding(), token.generation()) else {
            return false;
        };
        if let Some(selection) = drag.update(end, cell, edge_direction, &viewport) {
            cx.emit(TerminalToolsEvent::SetSelection {
                session_id: token.binding().session_id.clone(),
                selection: Some(selection),
                gesture_id: Some(token.gesture_id()),
                started: false,
                finalized: false,
                expected_revision: None,
                viewport: Some(viewport),
            });
        }
        true
    }

    /// The scroll request only updates the mouse cell, half-cell, and edge states before the snapshot is submitted. It does not falsify the selected row numbers.
    ///
    /// @author kongweiguang
    pub(crate) fn update_canvas_selection_pointer(
        &mut self,
        token: &TerminalSelectionGestureToken,
        cell: ViewportCell,
        side: Option<TerminalSelectionSide>,
        edge_direction: i8,
    ) -> bool {
        if self.session_id.as_ref() != Some(&token.binding().session_id) {
            return false;
        }
        let Some(drag) = self.selection_drag.as_mut() else {
            return false;
        };
        if drag
            .frame_state(token.binding(), token.generation())
            .is_none()
        {
            return false;
        }
        drag.update_pointer(cell, side, edge_direction);
        true
    }

    /// Register a unique identifier for the specified gesture, with automatic scrolling during transmission. The request ID will be used to accurately associate this identifier with the asynchronous Root ACK message.
    ///
    /// @author kongweiguang
    pub(crate) fn register_canvas_selection_scroll(
        &mut self,
        binding: &UiSessionBinding,
        gesture_id: u64,
        offset: usize,
        requested_at: Instant,
    ) -> Option<u64> {
        if self.session_id.as_ref() != Some(&binding.session_id) {
            return None;
        }
        let drag = self.selection_drag.as_mut()?;
        drag.register_pending_scroll(binding, gesture_id, offset, requested_at)
    }

    /// Only the successful acknowledgments for the exact owner, gesture, and request are saved. The actual revision snapshot will be held by Canvas later on.
    ///
    /// @author kongweiguang
    pub(crate) fn acknowledge_canvas_selection_scroll(
        &mut self,
        binding: &UiSessionBinding,
        gesture_id: u64,
        request_id: u64,
        min_snapshot_revision: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.session_id.as_ref() != Some(&binding.session_id) {
            return false;
        }
        let acknowledged = self.selection_drag.as_mut().is_some_and(|drag| {
            drag.acknowledge_pending_scroll(binding, gesture_id, request_id, min_snapshot_revision)
        });
        if acknowledged {
            cx.notify();
        }
        acknowledged
    }

    /// After the real rolling ACK and the minimum snapshot revision are reached, the update endpoint is restored from the current snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn clear_canvas_pending_scroll(
        &mut self,
        token: &TerminalSelectionGestureToken,
    ) -> bool {
        let Some(drag) = self.selection_drag.as_mut() else {
            return false;
        };
        if drag
            .frame_state(token.binding(), token.generation())
            .is_none()
        {
            return false;
        }
        drag.clear_pending_scroll();
        true
    }

    /// When the release occurs during the ongoing rolling process, the release information is retained. Only after the new offset snapshot is created will the final absolute row and half-row be submitted.
    ///
    /// @author kongweiguang
    pub(crate) fn defer_canvas_selection_release(
        &mut self,
        token: &TerminalSelectionGestureToken,
        cell: ViewportCell,
        side: Option<TerminalSelectionSide>,
        plain_unmodified_release: bool,
        modifier_is_held: bool,
        click_count: usize,
    ) -> bool {
        let Some(drag) = self.selection_drag.as_mut() else {
            return false;
        };
        if drag
            .frame_state(token.binding(), token.generation())
            .is_none()
        {
            return false;
        }
        drag.defer_release_until_scroll_ack(
            cell,
            side,
            plain_unmodified_release,
            modifier_is_held,
            click_count,
        );
        true
    }

    /// Automatically scrolls through each frame to retrieve small-scale coordinate data from the view. This prevents issues related to long-lived callbacks holding outdated snapshots or Canvas geometries.
    ///
    /// @author kongweiguang
    pub(crate) fn canvas_selection_gesture_frame(
        &self,
        token: &TerminalSelectionGestureToken,
    ) -> Option<TerminalSelectionGestureFrame> {
        if self.session_id.as_ref() != Some(&token.binding().session_id) {
            return None;
        }
        self.selection_drag
            .as_ref()?
            .frame_state(token.binding(), token.generation())
    }

    /// Only the drag token associated with the current binding is exposed to the Canvas. Mouse movements are not calculated based on the active pane.
    ///
    /// @author kongweiguang
    pub(crate) fn active_canvas_selection_gesture(
        &self,
        binding: &UiSessionBinding,
    ) -> Option<TerminalSelectionGestureToken> {
        if self.session_id.as_ref() != Some(&binding.session_id) {
            return None;
        }
        self.selection_drag.as_ref()?.token_for_binding(binding)
    }

    /// Used for the Ctrl+C shortcut in Root mode. Gestures used in other panes do not interfere with the interrupt keys used in the current binding.
    ///
    /// @author kongweiguang
    pub(crate) fn has_active_selection_gesture(&self, binding: &UiSessionBinding) -> bool {
        self.active_canvas_selection_gesture(binding).is_some()
    }

    /// When different Canvas elements are hit simultaneously, the dragging action of the previous owner is canceled. This prevents the pointer from continuing to move across different panes, thereby avoiding the possibility of affecting the old viewport.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_canvas_interaction_for_other_binding(
        &mut self,
        binding: Option<&UiSessionBinding>,
        cx: &mut Context<Self>,
    ) {
        let selection_mismatch = self
            .selection_drag
            .as_ref()
            .is_some_and(|drag| !drag.belongs_to_binding(binding));
        let scrollbar_mismatch = self
            .scrollbar_drag
            .as_ref()
            .is_some_and(|drag| Some(&drag.binding) != binding);
        if selection_mismatch || scrollbar_mismatch {
            self.cancel_canvas_selection_gesture(cx);
        }
    }

    /// Cancel the unfinished Canvas gesture and notify the Root to abandon the same anchor token. The selected options that have been submitted remain unchanged.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_canvas_selection_gesture(&mut self, cx: &mut Context<Self>) {
        if let Some((session_id, gesture_id)) = self
            .selection_drag
            .as_ref()
            .and_then(ViewportSelectionDrag::canvas_cancellation_identity)
        {
            cx.emit(TerminalToolsEvent::CancelSelectionGesture {
                session_id,
                gesture_id,
            });
        }
        self.cancel_viewport_selection_drag();
    }

    /// The late ACK from Root can only cancel the original gesture, and cannot clear the newly initiated mouse drag selection.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_canvas_selection_gesture_if(
        &mut self,
        gesture_id: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let matches = self
            .selection_drag
            .as_ref()
            .and_then(ViewportSelectionDrag::canvas_cancellation_identity)
            .is_some_and(|(_, current)| current == gesture_id);
        if matches {
            self.cancel_canvas_selection_gesture(cx);
        }
        matches
    }

    /// The same gesture can only be included in one animation sequence. Even when the pointer returns to the canvas during the scrolling process of the ACK, this frame sequence must remain intact.
    ///
    /// @author kongweiguang
    pub(crate) fn begin_canvas_autoscroll_schedule(
        &mut self,
        token: &TerminalSelectionGestureToken,
    ) -> bool {
        if self
            .canvas_selection_gesture_frame(token)
            .is_none_or(|frame| frame.edge_direction == 0 && frame.pending_scroll.is_none())
        {
            return false;
        }
        let key = (token.binding().clone(), token.generation());
        if self.selection_autoscroll_scheduled.as_ref() == Some(&key) {
            return false;
        }
        self.selection_autoscroll_scheduled = Some(key);
        true
    }

    /// Only the animation chain markers of the current generation are cleared. The animation chains that were delayed in previous frames cannot be undone due to the new dragging and queuing process.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_canvas_autoscroll_schedule(
        &mut self,
        token: &TerminalSelectionGestureToken,
    ) {
        let key = (token.binding().clone(), token.generation());
        if self.selection_autoscroll_scheduled.as_ref() == Some(&key) {
            self.selection_autoscroll_scheduled = None;
        }
    }

    /// Only scrolling is allowed every 50 milliseconds, provided that the cursor remains on the edge during the dragging process. This prevents issues caused by high refresh rates, which might cause the system to display past moments too quickly.
    ///
    /// @author kongweiguang
    pub(crate) fn should_autoscroll_canvas_gesture(
        &mut self,
        token: &TerminalSelectionGestureToken,
        now: Instant,
    ) -> bool {
        if self
            .canvas_selection_gesture_frame(token)
            .is_none_or(|frame| frame.edge_direction == 0)
        {
            self.selection_autoscroll_last = None;
            return false;
        }
        let elapsed = self
            .selection_autoscroll_last
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_millis(50));
        if elapsed {
            self.selection_autoscroll_last = Some(now);
        }
        elapsed
    }

    /// Complete the generation of the nuclear owner and generation, and also send out the viewport belonging to the End endpoint. This helps prevent reusing the same mapping due to resizing or scrolling.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_canvas_selection_gesture(
        &mut self,
        token: &TerminalSelectionGestureToken,
        end: TerminalPoint,
        viewport: SelectionViewport,
        plain_unmodified_release: bool,
        cx: &mut Context<Self>,
    ) -> Option<CompletedViewportSelectionDrag> {
        if self.session_id.as_ref() != Some(&token.binding().session_id)
            || self
                .selection_drag
                .as_ref()?
                .frame_state(token.binding(), token.generation())
                .is_none()
        {
            return None;
        }
        self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
        self.selection_autoscroll_last = None;
        self.selection_autoscroll_scheduled = None;
        let drag = self.selection_drag.take()?;
        let completed = drag.finish_after_release_in_viewport(
            &token.binding().session_id,
            end,
            &viewport,
            plain_unmodified_release,
        )?;
        if completed.clear_selection {
            cx.emit(TerminalToolsEvent::ClearSelection {
                session_id: token.binding().session_id.clone(),
            });
        } else {
            cx.emit(TerminalToolsEvent::SetSelection {
                session_id: token.binding().session_id.clone(),
                selection: completed.selection,
                gesture_id: Some(token.gesture_id()),
                started: false,
                finalized: true,
                expected_revision: None,
                viewport: Some(viewport),
            });
        }
        Some(completed)
    }

    /// The original exit point remains intact. If the release is not explicitly verified, clicking to clear the item will not be triggered.
    ///
    /// @author kongweiguang
    pub fn finish_terminal_selection_drag(
        &mut self,
        session_id: &SessionId,
        end: TerminalPoint,
        cx: &mut Context<Self>,
    ) -> Option<CompletedViewportSelectionDrag> {
        self.finish_terminal_selection_drag_after_release(session_id, end, false, cx)
    }

    /// After completing the gestures during the same session, only one type of selection event will be triggered. Both pressing and releasing gestures are considered as normal click events.
    ///
    /// @author kongweiguang
    pub fn finish_terminal_selection_drag_after_release(
        &mut self,
        session_id: &SessionId,
        end: TerminalPoint,
        plain_unmodified_release: bool,
        cx: &mut Context<Self>,
    ) -> Option<CompletedViewportSelectionDrag> {
        if self.session_id.as_ref() != Some(session_id) {
            self.selection_drag = None;
            return None;
        }
        let drag = self.selection_drag.take()?;
        let completed = drag.finish_after_release(session_id, end, plain_unmodified_release)?;
        if let Some(selection) = completed.selection {
            cx.emit(TerminalToolsEvent::SetSelection {
                session_id: session_id.clone(),
                selection: Some(selection),
                gesture_id: None,
                started: false,
                finalized: true,
                expected_revision: None,
                viewport: None,
            });
        } else if completed.clear_selection {
            cx.emit(TerminalToolsEvent::ClearSelection {
                session_id: session_id.clone(),
            });
        }
        Some(completed)
    }

    /// When the terminal enters mouse protocol mode or loses its target, any unfinished drags will be cleared to prevent the submission of outdated coordinates in future operations.
    ///
    /// @author kongweiguang
    pub fn cancel_viewport_selection_drag(&mut self) {
        self.selection_drag = None;
        self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
        self.selection_autoscroll_last = None;
        self.selection_autoscroll_scheduled = None;
        self.scrollbar_drag = None;
    }

    /// When the fixed scroll bar is pressed, ensure that the offset and thumb movement are consistent, to avoid layout repainting and changes in scale during dragging.
    ///
    /// @author kongweiguang
    pub(crate) fn begin_terminal_scrollbar_drag(
        &mut self,
        binding: UiSessionBinding,
        pointer_y: f32,
        offset: usize,
        max_offset: usize,
        thumb_travel: f32,
    ) -> bool {
        if self.session_id.as_ref() != Some(&binding.session_id)
            || !pointer_y.is_finite()
            || !thumb_travel.is_finite()
            || thumb_travel <= 0.0
            || max_offset == 0
        {
            self.scrollbar_drag = None;
            return false;
        }
        self.selection_drag = None;
        self.selection_drag_generation = self.selection_drag_generation.wrapping_add(1);
        self.selection_autoscroll_last = None;
        self.selection_autoscroll_scheduled = None;
        self.scrollbar_drag = Some(TerminalScrollbarDrag {
            binding,
            initial_offset: offset.min(max_offset),
            max_offset,
            pointer_start_y: pointer_y,
            thumb_travel,
        });
        true
    }

    /// This window-level drag-and-drop mechanism allows only the dragging of the scroll bars that are currently bound to the canvas. It does not interfere with other panels.
    ///
    /// @author kongweiguang
    pub(crate) fn has_active_scrollbar_drag(&self, binding: &UiSessionBinding) -> bool {
        self.session_id.as_ref() == Some(&binding.session_id)
            && self
                .scrollbar_drag
                .as_ref()
                .is_some_and(|drag| &drag.binding == binding)
    }

    /// During the dragging process, verify the values using the “owner” parameter, and convert pixel displacements into offsets. Any malicious use of NaN or zero values will not affect the viewport configuration.
    ///
    /// @author kongweiguang
    pub(crate) fn update_terminal_scrollbar_drag(
        &self,
        binding: &UiSessionBinding,
        pointer_y: f32,
    ) -> Option<usize> {
        let drag = self.scrollbar_drag.as_ref()?;
        if &drag.binding != binding || !pointer_y.is_finite() || drag.thumb_travel <= 0.0 {
            return None;
        }
        scrollbar_drag_offset(
            drag.initial_offset,
            pointer_y - drag.pointer_start_y,
            drag.max_offset,
            drag.thumb_travel,
        )
    }

    /// When lifting or moving the object, clear the scroll bar anchor points to prevent the next click from inheriting the previous drag behavior.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_terminal_scrollbar_drag(&mut self, binding: &UiSessionBinding) -> bool {
        if self
            .scrollbar_drag
            .as_ref()
            .is_some_and(|drag| &drag.binding == binding)
        {
            self.scrollbar_drag = None;
            true
        } else {
            false
        }
    }

    /// The terminal OSC 8 must first pass through the HTTP(S) allowlist before it can provide a secure link that cannot be forged to Root.
    pub fn emit_open_link(
        &mut self,
        raw_uri: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), super::TerminalLinkError> {
        let link = validate_terminal_link(raw_uri)?;
        cx.emit(TerminalToolsEvent::OpenLink { link });
        Ok(())
    }

    /// The query is terminated, any highlighted items are cleared, and the results are discarded. The focus is then restored to the same panel that was still active before the query ended.
    ///
    /// @author kongweiguang
    pub(crate) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restore_focus = self.search.read(cx).contains_focus(window, cx);
        self.search_visible = false;
        self.clear_search_result();
        self.active_search_request_id = self.search.update(cx, |search, cx| {
            search.dismiss_local(window, cx);
            search.current_request_id()
        });
        if let Some(session_id) = self.session_id.clone() {
            cx.emit(TerminalToolsEvent::CloseSearch {
                session_id,
                via_escape: false,
                restore_focus,
            });
        }
        cx.notify();
    }

    /// Active broadcasts cannot be implicitly stopped due to panel folding; explicit target selections are only cleared when the draft is canceled.
    fn toggle_broadcast(&mut self, cx: &mut Context<Self>) {
        let is_active = self.broadcast_active(cx);
        if is_active || self.broadcast.read(cx).is_pending() {
            self.broadcast_visible = true;
        } else if self.broadcast_visible {
            self.broadcast_visible = false;
            self.broadcast
                .update(cx, |picker, cx| picker.cancel_selection(cx));
        } else {
            self.broadcast_visible = true;
        }
        cx.notify();
    }

    /// Read the actual activity status from the picker, to avoid relying solely on the buttons in the right rail to determine the broadcast status of the Root.
    fn broadcast_active(&self, cx: &Context<Self>) -> bool {
        self.broadcast.read(cx).is_active()
    }
}

impl Render for TerminalToolsView {
    /// The search bar is only mounted on the overlay at the top of the pane; the right rail retains
    /// the search switch and other essential tools. Command recognition data is still available for
    /// navigation and other tools. Only the search, broadcast, and log functions that can be
    /// configured by users are mounted here. All side effects still go through the Root and
    /// Application services to prevent the same search entity from being rendered repeatedly.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let selection = self.selection.clone();
        let broadcast = self.broadcast.clone();
        let logs = self.logs.clone();
        let keyword_error = self.keyword_error.clone();
        let show_search = self.search_visible;
        let show_broadcast = self.broadcast_visible;
        let show_logs = self.log_available && self.session_id.is_some();
        let search_label = if show_search {
            crate::locale::text("收起搜索", "Hide search")
        } else {
            crate::locale::text("搜索终端", "Search terminal")
        };
        let broadcast_label = if self.broadcast_active(cx) {
            crate::locale::text("广播已启用", "Broadcast is active")
        } else if show_broadcast {
            crate::locale::text("取消广播选择", "Cancel broadcast selection")
        } else {
            crate::locale::text("选择广播目标", "Choose broadcast targets")
        };

        let panel = div()
            .id("terminal-tools-view")
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.materials.panel)
            .text_color(theme.foreground)
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .bg(theme.materials.chrome)
                    .child(
                        Button::new("terminal-tools-search-toggle")
                            .compact()
                            .label(search_label)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                // Unify the search by switching to the Root mode, ensure that the selection gesture is canceled, clear the command suggestions, and refresh the split pane overlay.
                                if let Some(session_id) = view.session_id.clone() {
                                    cx.emit(TerminalToolsEvent::ToggleSearch { session_id });
                                }
                            })),
                    )
                    .child(
                        Button::new("terminal-tools-broadcast-toggle")
                            .compact()
                            .label(broadcast_label)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.toggle_broadcast(cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(selection),
            );

        let mut content = div()
            .id("terminal-tools-content")
            .w_full()
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        if let Some(error) = keyword_error {
            content = content.child(
                div()
                    .id("terminal-tools-keyword-error")
                    .w_full()
                    .p_2()
                    .rounded_md()
                    .text_color(theme.error)
                    .child(error),
            );
        }
        if show_broadcast {
            content = content.child(broadcast);
        }
        if show_logs {
            content = content.child(logs);
        }
        panel.child(content)
    }
}

/// Parsing user theme policies; The System only uses dark-colored keyword palettes when the system’s appearance is set to dark mode.
fn effective_dark_theme(mode: ThemeMode, appearance: WindowAppearance) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    }
}

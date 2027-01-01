//! The terminal search control only emits SessionService search requests and hit navigation intents.
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, IntoElement, KeyDownEvent, MouseButton, Pixels, Render, Subscription, Task,
    Window,
    assets::IconName,
    base::Selectable as _,
    component::button::{Button, ButtonVariants as _},
    component::{
        Disableable,
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::identity::SessionId;
use kerminal_terminal::snapshot::{
    TerminalSearchMatch, TerminalSearchRequest, TerminalSearchResult,
};

use crate::{gpui::Focusable as _, theme::ThemeTokens};

const MAX_SEARCH_QUERY_BYTES: usize = 1024;
const MAX_SEARCH_MATCHES: usize = 512;
const SEARCH_PREVIEW_DEBOUNCE: Duration = Duration::from_millis(200);
const SEARCH_IME_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SEARCH_COMPACT_BREAKPOINT: f32 = 400.0;
const SEARCH_OVERLAY_WIDTH: f32 = 440.0;

/// The search bar delegates async lookup and current-hit positioning to Root; cross-output navigation passes only the query and target index, never stale snapshot coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalSearchEvent {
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
    Refresh {
        session_id: SessionId,
        request_id: u64,
        request: TerminalSearchRequest,
        selected_match: Option<usize>,
    },
    Clear {
        session_id: SessionId,
        request_id: u64,
    },
    Close {
        session_id: SessionId,
        request_id: u64,
        via_escape: bool,
        restore_focus: bool,
    },
}

/// The search popup moves to the bottom when it cannot avoid a hit at the top; its position is stored on the pane's stable search entity.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SearchOverlayPlacement {
    #[default]
    TopRight,
    BottomRight,
}

/// When the query is unchanged but results are empty, Enter still re-reads terminal history so a zero-hit result never sticks permanently.
///
/// @author kongweiguang
fn should_submit_before_navigation(
    submitted_query_revision: Option<u64>,
    query_revision: u64,
    match_count: usize,
) -> bool {
    submitted_query_revision != Some(query_revision) || match_count == 0
}

/// Converts local wrap-around navigation into a target index in the new result set; Root re-queries on the new snapshot and clamps the index.
///
/// @author kongweiguang
fn next_search_match_index(
    selected: Option<usize>,
    count: usize,
    backwards: bool,
) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let selected = selected.unwrap_or(0).min(count - 1);
    Some(if backwards {
        (selected + count - 1) % count
    } else {
        (selected + 1) % count
    })
}

/// Reuses an exact committed query and hit index only while the input generation still matches, preventing view refreshes from replaying drafts.
///
/// @author kongweiguang
fn submitted_search_refresh_request(
    submitted_query_revision: Option<u64>,
    query_revision: u64,
    request: Option<&TerminalSearchRequest>,
    selected_match: Option<usize>,
) -> Option<(TerminalSearchRequest, Option<usize>)> {
    if submitted_query_revision != Some(query_revision) {
        return None;
    }
    Some((request?.clone(), selected_match))
}

/// Matches only the search-option shortcuts agreed for the current platform: macOS uses ⌥⌘C / ⌥⌘R to avoid Option character entry, Windows/Linux use Alt+C / Alt+R.
///
/// @author kongweiguang
fn is_search_option_shortcut(event: &KeyDownEvent) -> bool {
    let modifiers = event.keystroke.modifiers;
    if cfg!(target_os = "macos") {
        modifiers.platform && modifiers.alt && !modifiers.control && !modifiers.shift
    } else {
        !event.prefer_character_input && modifiers.alt && modifiers.number_of_modifiers() == 1
    }
}

/// The search bar's input and hit index are view state; the terminal session and snapshots stay owned by Root.
pub struct TerminalSearchToolbar {
    session_id: Option<SessionId>,
    query: Entity<InputState>,
    toolbar_focus_handle: FocusHandle,
    case_sensitive: bool,
    regex: bool,
    matches: Arc<[TerminalSearchMatch]>,
    selected_match: Option<usize>,
    request_id: u64,
    query_revision: u64,
    submitted_query_revision: Option<u64>,
    last_submitted_request: Option<TerminalSearchRequest>,
    last_request_navigates: bool,
    /// Tracks whether Enter was triggered from an IME composition in the current key cycle, so composition confirmation is never mistaken for search navigation.
    suppress_composition_enter: bool,
    /// Input actions run before element capture callbacks; records composed Esc so later callbacks can pass it through to the IME.
    suppress_composition_escape: bool,
    truncated: bool,
    busy: bool,
    error: Option<String>,
    is_open: bool,
    suspended: bool,
    debounce_task: Option<Task<()>>,
    debounce_generation: u64,
    available_width: Pixels,
    safe_top_rows: u16,
    overlay_placement: SearchOverlayPlacement,
    observed_query: String,
    observed_composition: bool,
    _query_subscription: Subscription,
    _query_observer: Subscription,
    _ime_key_subscription: Subscription,
}

impl EventEmitter<TerminalSearchEvent> for TerminalSearchToolbar {}

impl TerminalSearchToolbar {
    /// Returns the request generation maintained by the toolbar itself, so the parent view can sync its gate baseline after target switches without guessing increments.
    /// The generation is advanced only by the search entity, preventing parent/child counters from diverging when an async Clear is filtered by an old session.
    ///
    /// @author kongweiguang
    pub(crate) fn current_request_id(&self) -> u64 {
        self.request_id
    }

    /// Creates the control with a fixed session and GPUI input state, so switching tabs never redirects the search to another terminal.
    /// Hint copy stays short to leave room for the result count and navigation buttons.
    ///
    /// @author kongweiguang
    pub fn new(session_id: Option<SessionId>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("搜索终端内容", "Find in terminal"))
        });
        let query_for_events = query.clone();
        let toolbar_focus_handle = cx.focus_handle();
        let ime_query = query.clone();
        let ime_focus_handle = query.read(cx).focus_handle(cx);
        let ime_toolbar = cx.weak_entity();
        let ime_key_subscription = cx.intercept_keystrokes(move |event, window, app| {
            let key = event.keystroke.key.as_str();
            let is_enter = key.eq_ignore_ascii_case("enter");
            let is_escape = key.eq_ignore_ascii_case("escape");
            if (!is_enter && !is_escape) || !ime_focus_handle.is_focused(window) {
                return;
            }
            if !ime_query.read(app).is_composing() {
                return;
            }

            if let Some(toolbar) = ime_toolbar.upgrade() {
                toolbar.update(app, |toolbar, _| {
                    if is_enter {
                        toolbar.suppress_composition_enter = true;
                    } else {
                        toolbar.suppress_composition_escape = true;
                    }
                });
            }

            // Interceptors run before InputState dispatches Enter/Escape. Clear after that
            // dispatch so an IME-consumed key cannot leave a stale one-shot suppression flag.
            let toolbar_for_cleanup = ime_toolbar.clone();
            window.defer(app, move |_, app| {
                if let Some(toolbar) = toolbar_for_cleanup.upgrade() {
                    toolbar.update(app, |toolbar, _| {
                        if is_enter {
                            toolbar.suppress_composition_enter = false;
                        } else {
                            toolbar.suppress_composition_escape = false;
                        }
                    });
                }
            });
        });
        let query_subscription = cx.subscribe(&query, move |toolbar, _, event, cx| match event {
            InputEvent::Change => toolbar.observe_query_input(cx),
            InputEvent::PressEnter {
                secondary: false,
                shift,
            } => {
                if toolbar.suppress_composition_enter {
                    toolbar.suppress_composition_enter = false;
                    return;
                }
                // Reads InputState::is_composing directly, since calling window_handle.update inside the window borrow stack is guaranteed to fail.
                if !query_for_events.read(cx).is_composing() {
                    toolbar.navigate_or_submit(*shift, cx);
                }
            }
            InputEvent::PressEnter { .. } => {}
            InputEvent::Focus | InputEvent::Blur => {}
        });
        let query_observer = cx.observe(&query, |toolbar, _, cx| toolbar.observe_query_input(cx));
        Self {
            session_id,
            query,
            toolbar_focus_handle,
            case_sensitive: false,
            regex: false,
            matches: Arc::from([]),
            selected_match: None,
            request_id: 0,
            query_revision: 0,
            submitted_query_revision: None,
            last_submitted_request: None,
            last_request_navigates: false,
            suppress_composition_enter: false,
            suppress_composition_escape: false,
            truncated: false,
            busy: false,
            error: None,
            is_open: false,
            suspended: false,
            debounce_task: None,
            debounce_generation: 0,
            available_width: px(SEARCH_OVERLAY_WIDTH),
            safe_top_rows: 0,
            overlay_placement: SearchOverlayPlacement::TopRight,
            observed_query: String::new(),
            observed_composition: false,
            _query_subscription: query_subscription,
            _query_observer: query_observer,
            _ime_key_subscription: ime_key_subscription,
        }
    }

    /// Clears old results when switching target sessions, so coordinates from the previous terminal are never scrolled into the new one.
    pub fn set_session(
        &mut self,
        session_id: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session_id == session_id {
            return;
        }
        self.session_id = session_id;
        self.clear_local(window, cx);
    }

    /// Only updates the hint text of the fixed search entity, preserving the query draft, focus, subscriptions, and hits.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索终端内容", "Find in terminal"),
                window,
                cx,
            );
        });
    }

    /// Reuses the same input entity on open and selects the query; preview restarts only on reopening, avoiding focus jitter and rescanning.
    ///
    /// @author kongweiguang
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reopened = !self.is_open;
        self.is_open = true;
        self.query.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        if reopened && !self.suspended {
            self.schedule_query_preview(cx);
        }
    }

    /// Revokes all in-flight searches when the target is temporarily hidden or invalid, while keeping the edit draft and popup toggle for restoration.
    /// With no session there is no valid request to feed back, so only the query generation advances; request_id is left for the view and subsequent binding to increment together.
    ///
    /// @author kongweiguang
    pub fn suspend_pending(&mut self, cx: &mut Context<Self>) -> bool {
        if self.suspended {
            return false;
        }
        self.cancel_debounce_task();
        self.suspended = true;
        self.query_revision = self.query_revision.wrapping_add(1);
        self.submitted_query_revision = None;
        self.last_submitted_request = None;
        self.last_request_navigates = false;
        self.suppress_composition_enter = false;
        self.suppress_composition_escape = false;
        self.matches = Arc::from([]);
        self.selected_match = None;
        self.truncated = false;
        self.busy = false;
        self.error = None;
        if let Some(session_id) = self.session_id.clone() {
            // Only a bound target yields a revocable request; with no session, later set_session and view increment together.
            self.request_id = self.request_id.wrapping_add(1);
            cx.emit(TerminalSearchEvent::Clear {
                session_id,
                request_id: self.request_id,
            });
        }
        cx.notify();
        true
    }

    /// When the session becomes visible again, only restores the current query if the popup is still open; clears the pending flag before starting debounce to avoid duplicate restoration.
    ///
    /// @author kongweiguang
    pub fn resume_pending(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.suspended {
            return false;
        }
        self.suspended = false;
        if self.is_open {
            self.schedule_query_preview(cx);
        }
        cx.notify();
        true
    }

    /// Receives host-measured available width and top safe rows; does not notify when dimensions are unchanged to avoid layout callback loops.
    ///
    /// @author kongweiguang
    pub fn set_overlay_metrics(
        &mut self,
        available_width: Pixels,
        safe_top_rows: u16,
        cx: &mut Context<Self>,
    ) {
        if self.available_width == available_width && self.safe_top_rows == safe_top_rows {
            return;
        }
        self.available_width = available_width;
        self.safe_top_rows = safe_top_rows;
        cx.notify();
    }

    /// Returns the pane's current popup anchor, so the host can move it to the bottom-right on hit avoidance without recreating the input.
    ///
    /// @author kongweiguang
    pub fn overlay_placement(&self) -> SearchOverlayPlacement {
        self.overlay_placement
    }

    /// Returns the query field's own focus handle, so close ACKs can tell precisely whether the user still has focus in this terminal's search field.
    /// The handle is generated from the search Entity and cannot be inferred from a generic Editor scope, which would pull other input boxes into the handoff.
    ///
    /// @author kongweiguang
    pub(crate) fn query_focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.read(cx).focus_handle(cx)
    }

    /// Returns whether the query field or a toolbar button currently holds focus, so the parent view knows whether to refocus the terminal on close.
    ///
    /// @author kongweiguang
    pub(crate) fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.toolbar_focus_handle.contains_focused(window, cx)
            || self.query.read(cx).focus_handle(cx).is_focused(window)
    }

    /// On mouse-down on a non-close tool button or empty card area, keeps or returns focus to the query input and stops outer track_focus from trapping dead focus.
    /// When the input is already focused, preserves the caret and selection with zero jitter; when focus was in the terminal, reclaims it promptly so later Enter or typing does not leak into the PTY.
    ///
    /// @author kongweiguang
    fn focus_query_on_mouse_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.query_focus_handle(cx).is_focused(window) {
            self.query.update(cx, |input, cx| input.focus(window, cx));
        }
        window.prevent_default();
    }

    /// On session switch clears the query draft and revokes all async generations, so old pane state never bleeds into the new target.
    ///
    /// @author kongweiguang
    pub fn clear_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_debounce_task();
        self.is_open = false;
        self.suspended = false;
        self.request_id = self.request_id.wrapping_add(1);
        self.query_revision = self.query_revision.wrapping_add(1);
        self.submitted_query_revision = None;
        self.last_submitted_request = None;
        self.last_request_navigates = false;
        self.suppress_composition_enter = false;
        self.suppress_composition_escape = false;
        self.query
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.matches = Arc::from([]);
        self.selected_match = None;
        self.truncated = false;
        self.busy = false;
        self.error = None;
        self.overlay_placement = SearchOverlayPlacement::TopRight;
        cx.notify();
    }

    /// On close ends the current IME flag and cancels runtime tasks while keeping text and options, so no leftover composition state blocks queries after reopen.
    ///
    /// @author kongweiguang
    pub fn dismiss_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_debounce_task();
        self.query
            .update(cx, |input, cx| input.unmark_text(window, cx));
        self.observed_composition = false;
        self.is_open = false;
        self.suspended = false;
        self.request_id = self.request_id.wrapping_add(1);
        self.query_revision = self.query_revision.wrapping_add(1);
        self.submitted_query_revision = None;
        self.last_submitted_request = None;
        self.last_request_navigates = false;
        self.suppress_composition_enter = false;
        self.suppress_composition_escape = false;
        self.matches = Arc::from([]);
        self.selected_match = None;
        self.truncated = false;
        self.busy = false;
        self.error = None;
        self.overlay_placement = SearchOverlayPlacement::TopRight;
        cx.notify();
    }

    /// Accepts only still-valid session/request acknowledgements; safe-margin results also decide whether the popup must move to the bottom.
    ///
    /// @author kongweiguang
    pub fn set_result(
        &mut self,
        session_id: &SessionId,
        request_id: u64,
        result: TerminalSearchResult,
        reveal_safe_margin_reached: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if self.suspended
            || self.session_id.as_ref() != Some(session_id)
            || self.request_id != request_id
        {
            return;
        }
        self.matches = result.matches;
        self.selected_match = result
            .selected_match
            .filter(|index| *index < self.matches.len());
        self.truncated = result.truncated;
        self.busy = false;
        self.error = None;
        match reveal_safe_margin_reached {
            Some(false) => self.overlay_placement = SearchOverlayPlacement::BottomRight,
            Some(true) => {
                self.overlay_placement = SearchOverlayPlacement::TopRight;
            }
            None => {}
        }
        cx.notify();
    }

    /// Displays query or application-layer errors and drops the old query baseline, so view refreshes never replay failed requests.
    ///
    /// @author kongweiguang
    pub fn set_error(
        &mut self,
        session_id: &SessionId,
        request_id: u64,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        if self.suspended
            || self.session_id.as_ref() != Some(session_id)
            || self.request_id != request_id
        {
            return;
        }
        self.matches = Arc::from([]);
        self.selected_match = None;
        self.last_submitted_request = None;
        self.truncated = false;
        self.busy = false;
        self.error = Some(message.into());
        cx.notify();
    }

    /// Projects busy state only for the current async generation; stale acknowledgements never override pending or newer query state.
    ///
    /// @author kongweiguang
    pub fn set_busy(
        &mut self,
        session_id: &SessionId,
        request_id: u64,
        busy: bool,
        cx: &mut Context<Self>,
    ) {
        if self.suspended
            || self.session_id.as_ref() != Some(session_id)
            || self.request_id != request_id
        {
            return;
        }
        self.busy = busy;
        cx.notify();
    }

    /// Reads the current input to construct a request; saves the last committed options for display-only refreshes without rebuilding the query.
    /// Does not advance request_id while closed or suspended, preventing desync with the parent view's active_search_request_id.
    ///
    /// @author kongweiguang
    fn submit(&mut self, backwards: bool, navigate: bool, cx: &mut Context<Self>) {
        self.cancel_debounce_task();
        if !self.is_open {
            return;
        }
        let query = self.query.read(cx).value().to_owned();
        let Some(session_id) = self.session_id.clone().filter(|_| !self.suspended) else {
            return;
        };
        if query.trim().is_empty() {
            self.request_id = self.request_id.wrapping_add(1);
            self.submitted_query_revision = None;
            self.last_submitted_request = None;
            self.last_request_navigates = false;
            self.matches = Arc::from([]);
            self.selected_match = None;
            self.truncated = false;
            self.error = None;
            self.busy = false;
            self.overlay_placement = SearchOverlayPlacement::TopRight;
            cx.emit(TerminalSearchEvent::Clear {
                session_id,
                request_id: self.request_id,
            });
            cx.notify();
            return;
        }
        if query.len() > MAX_SEARCH_QUERY_BYTES {
            self.request_id = self.request_id.wrapping_add(1);
            self.submitted_query_revision = Some(self.query_revision);
            self.last_submitted_request = None;
            self.last_request_navigates = false;
            self.matches = Arc::from([]);
            self.selected_match = None;
            self.truncated = false;
            self.busy = false;
            cx.emit(TerminalSearchEvent::Clear {
                session_id: session_id.clone(),
                request_id: self.request_id,
            });
            self.set_error(
                &session_id,
                self.request_id,
                crate::locale::text(
                    "搜索内容不能超过 1 KiB",
                    "Search queries cannot exceed 1 KiB.",
                ),
                cx,
            );
            return;
        }
        self.error = None;
        self.busy = true;
        self.request_id = self.request_id.wrapping_add(1);
        self.submitted_query_revision = Some(self.query_revision);
        self.matches = Arc::from([]);
        self.selected_match = None;
        self.truncated = false;
        let request = TerminalSearchRequest {
            query: query.to_string(),
            case_sensitive: self.case_sensitive,
            regex: self.regex,
            backwards,
            max_matches: MAX_SEARCH_MATCHES,
        };
        self.last_submitted_request = Some(request.clone());
        self.last_request_navigates = navigate;
        cx.emit(TerminalSearchEvent::Search {
            session_id,
            request_id: self.request_id,
            request,
            navigate,
            safe_top_rows: self.safe_top_rows,
        });
        cx.notify();
    }

    /// Re-emits refresh events only for committed queries still matching the current input, preserving the old hit index and focus.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_after_view_revision(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.is_open || self.suspended {
            return false;
        }
        let Some(session_id) = self.session_id.clone() else {
            return false;
        };
        let Some((request, selected_match)) = submitted_search_refresh_request(
            self.submitted_query_revision,
            self.query_revision,
            self.last_submitted_request.as_ref(),
            self.selected_match,
        ) else {
            return false;
        };

        self.request_id = self.request_id.wrapping_add(1);
        self.busy = true;
        self.error = None;
        cx.emit(TerminalSearchEvent::Refresh {
            session_id,
            request_id: self.request_id,
            request,
            selected_match,
        });
        cx.notify();
        true
    }

    /// IME preedit only notifies and does not always emit Change; dedups observations by text and composition flags so caret blinking or selection does not re-query.
    ///
    /// @author kongweiguang
    fn observe_query_input(&mut self, cx: &mut Context<Self>) {
        let value = self.query.read(cx).value().to_string();
        let composing = self.query.read(cx).is_composing();
        if self.observed_query == value && self.observed_composition == composing {
            return;
        }
        if value.trim().is_empty() {
            self.overlay_placement = SearchOverlayPlacement::TopRight;
        }
        self.observed_query = value;
        self.observed_composition = composing;
        self.invalidate_query(cx);
    }

    /// On input or search-option change invalidates old hits and the refresh baseline, so theme callbacks never replay stale queries.
    ///
    /// @author kongweiguang
    fn invalidate_query(&mut self, cx: &mut Context<Self>) {
        self.cancel_debounce_task();
        self.query_revision = self.query_revision.wrapping_add(1);
        self.request_id = self.request_id.wrapping_add(1);
        self.submitted_query_revision = None;
        self.last_submitted_request = None;
        self.matches = Arc::from([]);
        self.selected_match = None;
        self.truncated = false;
        self.busy = false;
        self.error = None;
        if let Some(session_id) = self.session_id.clone() {
            cx.emit(TerminalSearchEvent::Clear {
                session_id,
                request_id: self.request_id,
            });
        }
        self.schedule_query_preview(cx);
        cx.notify();
    }

    /// Input edits first revoke the previous generation's task, then debounce the latest query; after the IME flag transaction ends, waits for the full interval again.
    ///
    /// @author kongweiguang
    fn schedule_query_preview(&mut self, cx: &mut Context<Self>) {
        self.cancel_debounce_task();
        if !self.is_open
            || self.suspended
            || self.session_id.is_none()
            || self.query.read(cx).value().trim().is_empty()
        {
            return;
        }

        let query_revision = self.query_revision;
        let debounce_generation = self.debounce_generation;
        let query_entity = self.query.clone();
        let mut await_composition_commit = query_entity.read(cx).is_composing();
        let initial_delay = if await_composition_commit {
            SEARCH_IME_POLL_INTERVAL
        } else {
            SEARCH_PREVIEW_DEBOUNCE
        };
        self.debounce_task = Some(cx.spawn(async move |toolbar_entity, cx| {
            let mut delay = initial_delay;
            loop {
                cx.background_executor().timer(delay).await;
                let task_is_current = toolbar_entity.update(cx, |toolbar, _| {
                    toolbar.is_open
                        && !toolbar.suspended
                        && toolbar.query_revision == query_revision
                        && toolbar.debounce_generation == debounce_generation
                });
                if !matches!(task_is_current, Ok(true)) {
                    break;
                }
                let is_composing = query_entity.read_with(cx, |input, _| input.is_composing());
                if is_composing {
                    await_composition_commit = true;
                    delay = SEARCH_IME_POLL_INTERVAL;
                    continue;
                }
                if await_composition_commit {
                    let _ = toolbar_entity.update(cx, |toolbar, _| {
                        if toolbar.debounce_generation == debounce_generation {
                            toolbar.observed_composition = false;
                        }
                    });
                    await_composition_commit = false;
                    delay = SEARCH_PREVIEW_DEBOUNCE;
                    continue;
                }

                let _ = toolbar_entity.update(cx, |toolbar, cx| {
                    if toolbar.is_open
                        && !toolbar.suspended
                        && toolbar.query_revision == query_revision
                        && toolbar.debounce_generation == debounce_generation
                        && toolbar.submitted_query_revision != Some(query_revision)
                    {
                        toolbar.submit(false, false, cx);
                    }
                });
                break;
            }
        }));
    }

    /// Handle drops can race queued timer callbacks, so generations are incremented and verified at every feedback point.
    ///
    /// @author kongweiguang
    fn cancel_debounce_task(&mut self) {
        self.debounce_task = None;
        self.debounce_generation = self.debounce_generation.wrapping_add(1);
    }

    /// Enter starts a search when the query changed, otherwise wraps navigation; Shift+Enter keeps the legacy reverse-search convention.
    ///
    /// @author kongweiguang
    fn navigate_or_submit(&mut self, backwards: bool, cx: &mut Context<Self>) {
        if !self.is_open || self.busy || self.session_id.is_none() || self.suspended {
            if self.is_open
                && self.busy
                && !self.last_request_navigates
                && self.selected_match.is_none()
            {
                self.submit(backwards, true, cx);
            }
            return;
        }
        let query = self.query.read(cx).value().to_owned();
        if query.trim().is_empty() {
            self.submit(backwards, true, cx);
            return;
        }
        if should_submit_before_navigation(
            self.submitted_query_revision,
            self.query_revision,
            self.matches.len(),
        ) || self.selected_match.is_none()
        {
            self.submit(backwards, true, cx);
        } else {
            self.move_match(backwards, cx);
        }
    }

    /// × and Esc share the close event; composition interception belongs only to keyboard Esc, while an explicit close click must still work reliably.
    /// Notifies Root to refocus the original terminal only when triggered by Esc or when focus was inside this search bar before closing,
    /// avoiding a click on × in a non-focused split pane stealing focus from the currently active pane.
    ///
    /// @author kongweiguang
    fn close(&mut self, via_escape: bool, window: &mut Window, cx: &mut Context<Self>) {
        let session_id = self.session_id.clone();
        let restore_focus = via_escape || self.contains_focus(window, cx);
        self.dismiss_local(window, cx);
        if let Some(session_id) = session_id {
            // After Root restores terminal focus, the duplicate and release of this Escape still need to be swallowed.
            cx.emit(TerminalSearchEvent::Close {
                session_id,
                request_id: self.request_id,
                via_escape,
                restore_focus,
            });
        }
    }

    /// Reads the real IME marked range, so Esc/Enter during composition return to native input handling first.
    ///
    /// @author kongweiguang
    fn query_is_composing(&self, cx: &App) -> bool {
        self.query.read(cx).is_composing()
    }

    /// Next/Prev save the target index and committed request, so a theme refresh replacing an in-flight navigation still preserves the user's newer target.
    ///
    /// @author kongweiguang
    fn move_match(&mut self, backwards: bool, cx: &mut Context<Self>) {
        if !self.is_open || self.matches.is_empty() {
            return;
        }
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let count = self.matches.len();
        let Some(next) = next_search_match_index(self.selected_match, count, backwards) else {
            return;
        };
        self.selected_match = Some(next);
        self.request_id = self.request_id.wrapping_add(1);
        self.busy = true;
        self.error = None;
        let request = TerminalSearchRequest {
            query: self.query.read(cx).value().to_string(),
            case_sensitive: self.case_sensitive,
            regex: self.regex,
            backwards,
            max_matches: MAX_SEARCH_MATCHES,
        };
        self.last_submitted_request = Some(request.clone());
        self.last_request_navigates = true;
        self.selected_match = Some(next);
        cx.emit(TerminalSearchEvent::SelectMatch {
            session_id,
            request_id: self.request_id,
            request,
            selected_match: next,
            safe_top_rows: self.safe_top_rows,
        });
        cx.notify();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/terminal_search_toolbar.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/terminal_search_interaction.rs"]
mod interaction_tests;

impl Render for TerminalSearchToolbar {
    /// The search card only displays local query state; it intercepts interaction events itself while the outer positioning container stays transparent to allow clicking the terminal.
    /// The hit count uses a fixed status slot, so busy state, no-results, and count changes never push navigation controls around.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let selected = self.selected_match.map(|index| index + 1);
        let total = self.matches.len();
        let query_is_empty = self.query.read(cx).value().trim().is_empty();
        let can_interrupt_preview =
            self.busy && !self.last_request_navigates && self.selected_match.is_none();
        let can_navigate = self.session_id.is_some()
            && !query_is_empty
            && !self.suspended
            && (!self.busy || can_interrupt_preview);
        let count_label = if total == 0 {
            if self.error.is_none()
                && !query_is_empty
                && self.submitted_query_revision == Some(self.query_revision)
                && !self.busy
            {
                crate::locale::text("无匹配", "No matches").to_string()
            } else {
                String::new()
            }
        } else if let Some(selected) = selected {
            if self.truncated {
                format!("{selected}/{total}+")
            } else {
                format!("{selected}/{total}")
            }
        } else if self.truncated {
            format!("{total}+")
        } else {
            total.to_string()
        };
        let count_label = if self.busy && count_label.is_empty() {
            crate::locale::text("搜索中", "Searching").to_string()
        } else {
            count_label
        };
        let case_accessibility_label = if self.case_sensitive {
            crate::locale::text("区分大小写，已开启", "Match case, enabled")
        } else {
            crate::locale::text("区分大小写，已关闭", "Match case, disabled")
        };
        let regex_accessibility_label = if self.regex {
            crate::locale::text("正则表达式，已开启", "Regular expression, enabled")
        } else {
            crate::locale::text("正则表达式，已关闭", "Regular expression, disabled")
        };
        let width = if self.available_width < px(SEARCH_OVERLAY_WIDTH) {
            self.available_width
        } else {
            px(SEARCH_OVERLAY_WIDTH)
        };
        let compact = width < px(SEARCH_COMPACT_BREAKPOINT);
        let close_button = Button::new("terminal-search-close")
            .debug_selector(|| "terminal-search-close".to_owned())
            .compact()
            .ghost()
            .flex_shrink_0()
            .icon(IconName::Close)
            .accessibility_label(crate::locale::text("关闭搜索", "Close search"))
            .tooltip(crate::locale::text("关闭搜索 (Esc)", "Close search (Esc)"))
            // On mouse-down, stop buttons and the card from taking focus via track_focus before the active pane does,
            // so contains_focus in on_click truthfully reflects whether focus was inside this search bar before the click;
            // buttons keep focusable to preserve keyboard Tab + Enter/Space accessibility.
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(cx.listener(|toolbar, _: &ClickEvent, window, cx| {
                toolbar.close(false, window, cx);
            }));
        let case_shortcut_hint = if cfg!(target_os = "macos") {
            "⌥⌘C"
        } else {
            "Alt+C"
        };
        let regex_shortcut_hint = if cfg!(target_os = "macos") {
            "⌥⌘R"
        } else {
            "Alt+R"
        };
        let case_button = Button::new("terminal-search-case")
            .debug_selector(|| "terminal-search-case".to_owned())
            .compact()
            .ghost()
            .flex_shrink_0()
            .label("Aa")
            .selected(self.case_sensitive)
            .accessibility_label(case_accessibility_label)
            .tooltip(crate::locale::text(
                format!("区分大小写 ({case_shortcut_hint})"),
                format!("Match case ({case_shortcut_hint})"),
            ))
            // Keep or reclaim query-input focus when clicking options by mouse, so users can keep typing or press Enter seamlessly; keyboard Tab still works.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|toolbar, _, window, cx| {
                    toolbar.focus_query_on_mouse_down(window, cx);
                }),
            )
            .on_click(cx.listener(|toolbar, _: &ClickEvent, _, cx| {
                toolbar.case_sensitive = !toolbar.case_sensitive;
                toolbar.invalidate_query(cx);
            }));
        let regex_button = Button::new("terminal-search-regex")
            .debug_selector(|| "terminal-search-regex".to_owned())
            .compact()
            .ghost()
            .flex_shrink_0()
            .label(".*")
            .selected(self.regex)
            .accessibility_label(regex_accessibility_label)
            .tooltip(crate::locale::text(
                format!("使用正则表达式 ({regex_shortcut_hint})"),
                format!("Use regular expressions ({regex_shortcut_hint})"),
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|toolbar, _, window, cx| {
                    toolbar.focus_query_on_mouse_down(window, cx);
                }),
            )
            .on_click(cx.listener(|toolbar, _: &ClickEvent, _, cx| {
                toolbar.regex = !toolbar.regex;
                toolbar.invalidate_query(cx);
            }));
        let count = div()
            .id("terminal-search-count")
            .debug_selector(|| "terminal-search-count".to_owned())
            .role(gpui_kit::Role::Status)
            .w(gpui_kit::rems(5.))
            .px_1()
            .flex_shrink_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_right()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(count_label);
        let previous_button = Button::new("terminal-search-previous")
            .debug_selector(|| "terminal-search-previous".to_owned())
            .compact()
            .ghost()
            .flex_shrink_0()
            .icon(IconName::ArrowUp)
            .accessibility_label(crate::locale::text("上一个匹配项", "Previous match"))
            .tooltip(crate::locale::text(
                "上一个匹配项 (Shift+Enter / Shift+F3)",
                "Previous match (Shift+Enter / Shift+F3)",
            ))
            .disabled(!can_navigate)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|toolbar, _, window, cx| {
                    toolbar.focus_query_on_mouse_down(window, cx);
                }),
            )
            .on_click(cx.listener(|toolbar, _: &ClickEvent, _, cx| {
                if !toolbar.query_is_composing(cx) {
                    toolbar.navigate_or_submit(true, cx);
                }
            }));
        let next_button = Button::new("terminal-search-next")
            .debug_selector(|| "terminal-search-next".to_owned())
            .compact()
            .ghost()
            .flex_shrink_0()
            .icon(IconName::ArrowDown)
            .accessibility_label(crate::locale::text("下一个匹配项", "Next match"))
            .tooltip(crate::locale::text(
                "下一个匹配项 (Enter / F3)",
                "Next match (Enter / F3)",
            ))
            .disabled(!can_navigate)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|toolbar, _, window, cx| {
                    toolbar.focus_query_on_mouse_down(window, cx);
                }),
            )
            .on_click(cx.listener(|toolbar, _: &ClickEvent, _, cx| {
                if !toolbar.query_is_composing(cx) {
                    toolbar.navigate_or_submit(false, cx);
                }
            }));
        let mut card = div()
            .id("terminal-search-toolbar")
            .cursor_default()
            .track_focus(&self.toolbar_focus_handle)
            .w(width)
            .px_2()
            .py_1()
            .flex()
            .flex_col()
            .gap_1()
            .bg(theme.floating_surface)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .shadow_sm()
            .text_color(theme.foreground)
            .capture_key_down(cx.listener(|toolbar, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let is_search_shortcut = event.keystroke.key.eq_ignore_ascii_case("f")
                    && modifiers.secondary(cx)
                    && !modifiers.alt
                    && !modifiers.shift
                    && modifiers.number_of_modifiers() == 1;
                let is_find_next_key = event.keystroke.key.eq_ignore_ascii_case("f3")
                    && (modifiers.number_of_modifiers() == 0
                        || (modifiers.shift && modifiers.number_of_modifiers() == 1));
                let is_alt_option_shortcut = is_search_option_shortcut(event);
                if is_search_shortcut && !toolbar.query_is_composing(cx) {
                    toolbar.focus(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                } else if is_find_next_key && !toolbar.query_is_composing(cx) {
                    if !event.is_held {
                        toolbar.navigate_or_submit(modifiers.shift, cx);
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                } else if is_alt_option_shortcut
                    && event.keystroke.key.eq_ignore_ascii_case("c")
                    && !toolbar.query_is_composing(cx)
                {
                    if !event.is_held {
                        toolbar.case_sensitive = !toolbar.case_sensitive;
                        toolbar.invalidate_query(cx);
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                } else if is_alt_option_shortcut
                    && event.keystroke.key.eq_ignore_ascii_case("r")
                    && !toolbar.query_is_composing(cx)
                {
                    if !event.is_held {
                        toolbar.regex = !toolbar.regex;
                        toolbar.invalidate_query(cx);
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                } else if event.keystroke.key.eq_ignore_ascii_case("enter")
                    && (modifiers.number_of_modifiers() == 0
                        || (modifiers.shift && modifiers.number_of_modifiers() == 1))
                    && toolbar.query_focus_handle(cx).is_focused(window)
                    && !toolbar.suppress_composition_enter
                    && !toolbar.query_is_composing(cx)
                {
                    // Swallow Enter only when focus is inside the query input, preventing it from continuing to character input and producing a fake Change;
                    // when focus is on toolbar buttons such as Aa/.*, pass it through to the button's own keyboard activation.
                    window.prevent_default();
                    cx.stop_propagation();
                } else if event.keystroke.key.eq_ignore_ascii_case("escape")
                    && modifiers.number_of_modifiers() == 0
                {
                    if toolbar.suppress_composition_escape {
                        toolbar.suppress_composition_escape = false;
                    } else {
                        if !event.is_held {
                            toolbar.close(true, window, cx);
                        }
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|toolbar, _, window, cx| {
                    // Clicking empty popup areas or the count slot returns focus to the query input, preventing the card's own track_focus
                    // from trapping dead focus with no typing; clicks already consumed by children (input or buttons) are not overridden.
                    if !window.default_prevented() {
                        toolbar.focus_query_on_mouse_down(window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation());

        let search_input = div()
            .id("terminal-search-query-input")
            .debug_selector(|| "terminal-search-query-input".to_owned())
            .flex_1()
            .min_w(px(80.))
            .child(Input::new(&self.query).cleanable(true).w_full());
        if compact {
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(search_input)
                    .child(close_button),
            );
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(case_button)
                    .child(regex_button)
                    .child(count)
                    .child(previous_button)
                    .child(next_button),
            );
        } else {
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(search_input)
                    .child(case_button)
                    .child(regex_button)
                    .child(count)
                    .child(previous_button)
                    .child(next_button)
                    .child(close_button),
            );
        }
        if let Some(error) = self.error.as_ref() {
            card = card.child(
                div()
                    .w_full()
                    .px_1()
                    .pb_1()
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(error.clone()),
            );
        }
        crate::ui_backdrop::floating_surface(card, theme, theme.radius)
    }
}

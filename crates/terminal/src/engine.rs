//! Pure Rust adapter between Alacritty VT state and stable snapshots.
//!
//! @author kongweiguang

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Flags, LineLength};
use alacritty_terminal::term::{
    ClipboardType, Config, ResizeStrategy as TermResizeStrategy, Term, TermDamage, TermMode,
};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use regex::RegexBuilder;

use crate::cursor_style::CursorStyleTracker;
use crate::osc_filter::OscInputFilter;
use crate::output_capture::{
    OutputCapture, TerminalOutputEvent, TerminalTranscriptSnapshot, TranscriptCaptureId,
    TranscriptIncompleteReason, TranscriptUnavailableReason,
};
use crate::prompt_index::PromptHistory;
use crate::shell_integration::{Osc133Scanner, ShellIntegrationMarker};
use crate::snapshot::{
    OutputRevision, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
    RenderSnapshotRequest, SelectionViewport, TerminalAttributes, TerminalColor, TerminalCursor,
    TerminalCursorCell, TerminalCursorShape, TerminalHyperlink, TerminalModes, TerminalPalette,
    TerminalPoint, TerminalPromptMarker, TerminalRgb, TerminalRow, TerminalRowWitness, TerminalRun,
    TerminalSearchLogicalLineWitness, TerminalSearchMatch, TerminalSearchProjection,
    TerminalSearchRequest, TerminalSearchResult, TerminalSearchRowWitness, TerminalSelection,
    TerminalSelectionKind, TerminalSelectionSide, TerminalStyle, TerminalTextCellSpan,
    UnderlineStyle,
};

/// Selects the terminal row-expansion contract based on the real transport; default behavior stays compatible with existing constructors.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TerminalResizePolicy {
    /// Uses Alacritty's generic history pull-in behavior.
    #[default]
    Generic,
    /// Only for Windows local ConPTY; row expansion preserves history and old line coordinates.
    ConPty,
}

/// Hard upper limits for grid and scrollback; unlimited allocation is not allowed even when input comes from MCP or a remote.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalLimits {
    pub max_columns: u16,
    pub max_rows: u16,
    pub max_cells: usize,
    pub max_scrollback_lines: usize,
}

impl Default for TerminalLimits {
    /// Uses explicit column, row, and history cell budgets so an abnormal resize cannot trigger a huge grid allocation.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            max_columns: 1000,
            max_rows: 500,
            max_cells: 2_000_000,
            max_scrollback_lines: 10_000,
        }
    }
}

/// Pure domain error for terminal grid overflow, invalid search regex, or cancellation.
///
/// @author kongweiguang
#[derive(Debug)]
pub enum TerminalEngineError {
    Capacity {
        max_columns: u16,
        max_rows: u16,
        max_cells: usize,
    },
    InvalidSearch(regex::Error),
    SearchCancelled,
}

impl std::fmt::Display for TerminalEngineError {
    /// Outputs a stable error description without terminal buffer content, for the application layer to convert to AppError.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capacity {
                max_columns,
                max_rows,
                max_cells,
            } => write!(
                formatter,
                "终端尺寸超过允许容量（最大 {max_columns} 列、{max_rows} 行、{max_cells} 个单元格）"
            ),
            Self::InvalidSearch(_) => formatter.write_str("终端搜索表达式无效"),
            Self::SearchCancelled => formatter.write_str("终端搜索已取消"),
        }
    }
}

impl std::error::Error for TerminalEngineError {
    /// Preserves the regex compilation failure source for internal diagnostics, but keeps the public message stable.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidSearch(error) => Some(error),
            Self::Capacity { .. } | Self::SearchCancelled => None,
        }
    }
}

/// Minimal thread-safe event queue for Parser callbacks; the `has_events` fast gate avoids repeated locking when there are no events.
#[derive(Default)]
struct EventProxyInner {
    has_events: AtomicBool,
    events: Mutex<Vec<Event>>,
}

#[derive(Clone, Default)]
struct EventProxy(Arc<EventProxyInner>);

impl EventProxy {
    /// Skips the Mutex lock when the atomic flag says the queue is empty, reducing synchronization overhead on high-throughput OSC streams.
    ///
    /// @author kongweiguang
    fn drain(&self) -> Vec<Event> {
        if !self.0.has_events.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let mut guard = self
            .0
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    /// Temporarily saves and restores pending events, for `clear_history` to mask duplicate title events produced by `set_options`.
    ///
    /// @author kongweiguang
    fn restore(&self, events: Vec<Event>) {
        let mut guard = self
            .0
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let has_events = !events.is_empty();
        *guard = events;
        self.0.has_events.store(has_events, Ordering::Release);
    }
}

impl EventListener for EventProxy {
    /// Stages synchronous parser callbacks into a short critical section, to be written back to the transport in order by the runtime later.
    ///
    /// Sets `has_events` while holding the `events` lock, avoiding a lost-event race with a concurrent `drain()`.
    ///
    /// @author kongweiguang
    fn send_event(&self, event: Event) {
        let mut guard = self
            .0
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.push(event);
        self.0.has_events.store(true, Ordering::Release);
    }
}

const SEARCH_PROJECTION_MAX_LOGICAL_LINES: usize = 512;
const SEARCH_PROJECTION_MAX_ROWS: usize = 1024;
const SEARCH_PROJECTION_MAX_TEXT_BYTES: usize = 512 * 1024;
const SEARCH_PROJECTION_MAX_CELL_SPANS: usize = 128 * 1024;
const SEARCH_PROJECTION_MAX_MATCHES: usize = 1024;
const SEARCH_PROJECTION_MAX_LINE_ROWS: usize = 64;
const SEARCH_PROJECTION_MAX_LINE_TEXT_BYTES: usize = 32 * 1024;
const SEARCH_PROJECTION_MAX_LINE_CELL_SPANS: usize = 8192;

/// A logical line composed of multiple Alacritty physical lines and its mapping from search text to cells.
///
/// Line evidence is read from the same grid only when the logical line actually matches, avoiding a second copy of text for non-matching history lines.
///
/// @author kongweiguang
#[derive(Default)]
struct SearchLogicalLine {
    text: String,
    byte_cells: Vec<(TerminalPoint, u16)>,
}

impl SearchLogicalLine {
    /// Reuses the internal buffer to avoid repeated heap allocation per line search; keeps capacity after clearing.
    ///
    /// @author kongweiguang
    fn clear(&mut self) {
        self.text.clear();
        self.byte_cells.clear();
    }

    /// Synchronously appends matcher text and its UTF-8 bytes mapping to real terminal cells.
    ///
    /// @author kongweiguang
    fn push_char(&mut self, character: char, point: TerminalPoint, width: u16) {
        let previous_len = self.text.len();
        self.text.push(character);
        self.byte_cells.resize(
            self.byte_cells.len() + self.text.len() - previous_len,
            (point, width),
        );
    }

    /// Projects a non-empty regex byte range to first/last cells, with the end keeping an end-exclusive coordinate across physical lines.
    ///
    /// @author kongweiguang
    fn project_range(&self, range: Range<usize>, columns: u16) -> Option<Range<TerminalPoint>> {
        let start = self.byte_cells.get(range.start)?.0;
        let (last, width) = *self.byte_cells.get(range.end.checked_sub(1)?)?;
        Some(
            start..TerminalPoint {
                line: last.line,
                column: last.column.saturating_add(width).min(columns),
            },
        )
    }
}

/// Aggregates shared state during parallel search scanning, avoiding parameter bloat in `flush_search_logical_line`.
struct SearchScanState<'a> {
    regex: &'a regex::Regex,
    max_matches: usize,
    columns: u16,
    matches: Vec<TerminalSearchMatch>,
    projection_lines: Vec<TerminalSearchLogicalLineWitness>,
    projection_budget: SearchProjectionBudget,
    truncated: bool,
}

/// Hard budget aggregating all committed logical lines; full search is still controlled by the requested max_matches.
///
/// @author kongweiguang
#[derive(Default)]
struct SearchProjectionBudget {
    rows: usize,
    text_bytes: usize,
    cell_spans: usize,
    matches: usize,
}

impl SearchProjectionBudget {
    /// After the budget is exhausted, stops rebuilding evidence for subsequent matching lines, but continues completing the search result itself.
    ///
    /// @author kongweiguang
    fn has_capacity(&self) -> bool {
        self.rows < SEARCH_PROJECTION_MAX_ROWS
            && self.text_bytes < SEARCH_PROJECTION_MAX_TEXT_BYTES
            && self.cell_spans < SEARCH_PROJECTION_MAX_CELL_SPANS
            && self.matches < SEARCH_PROJECTION_MAX_MATCHES
    }
}

/// Keeps only shared evidence for matching logical lines, and simultaneously limits total lines, text, spans, and match references.
///
/// @author kongweiguang
fn append_search_projection_line(
    rows: Vec<TerminalSearchRowWitness>,
    first_match_index: usize,
    matches: &[TerminalSearchMatch],
    budget: &mut SearchProjectionBudget,
) -> Option<TerminalSearchLogicalLineWitness> {
    let hit_count = matches.len().saturating_sub(first_match_index);
    let (last, preceding) = rows.split_last()?;
    let text_bytes = rows.iter().fold(0usize, |total, row| {
        total.saturating_add(row.witness.text.len())
    });
    let cell_spans = rows.iter().fold(0usize, |total, row| {
        total.saturating_add(row.witness.cell_spans.len())
    });
    if hit_count == 0
        || last.witness.wrapped
        || preceding.iter().any(|row| !row.witness.wrapped)
        || rows.len() > SEARCH_PROJECTION_MAX_LINE_ROWS
        || text_bytes > SEARCH_PROJECTION_MAX_LINE_TEXT_BYTES
        || cell_spans > SEARCH_PROJECTION_MAX_LINE_CELL_SPANS
        || budget.rows.saturating_add(rows.len()) > SEARCH_PROJECTION_MAX_ROWS
        || budget.text_bytes.saturating_add(text_bytes) > SEARCH_PROJECTION_MAX_TEXT_BYTES
        || budget.cell_spans.saturating_add(cell_spans) > SEARCH_PROJECTION_MAX_CELL_SPANS
        || budget.matches >= SEARCH_PROJECTION_MAX_MATCHES
    {
        return None;
    }

    let retained_matches = hit_count.min(SEARCH_PROJECTION_MAX_MATCHES - budget.matches);
    let line_matches = matches[first_match_index..first_match_index + retained_matches]
        .iter()
        .cloned()
        .enumerate()
        .map(|(offset, matched)| (first_match_index + offset, matched))
        .collect::<Vec<_>>();
    budget.rows += rows.len();
    budget.text_bytes += text_bytes;
    budget.cell_spans += cell_spans;
    budget.matches += retained_matches;
    Some(TerminalSearchLogicalLineWitness {
        rows: rows.into(),
        matches: line_matches.into(),
    })
}

/// Maps matches of one complete logical line to terminal coordinates, and marks truncation only when there are additional matches.
///
/// @author kongweiguang
fn collect_logical_line_matches(
    logical_line: &SearchLogicalLine,
    regex: &regex::Regex,
    max_matches: usize,
    columns: u16,
    matches: &mut Vec<TerminalSearchMatch>,
    truncated: &mut bool,
) {
    for found in regex.find_iter(&logical_line.text) {
        if found.start() == found.end() {
            continue;
        }
        if matches.len() == max_matches {
            *truncated = true;
            break;
        }
        if let Some(range) = logical_line.project_range(found.start()..found.end(), columns) {
            matches.push(TerminalSearchMatch { range });
        }
    }
}

/// Lightweight size implementation required by Alacritty; pixel size belongs to the renderer/PTy and does not enter the emulation grid.
#[derive(Clone, Copy)]
struct GridDimensions {
    columns: usize,
    rows: usize,
}

impl Dimensions for GridDimensions {
    /// Treats the visible screen as the emulator total lines; history is managed separately by Alacritty scrollback.
    ///
    /// @author kongweiguang
    fn total_lines(&self) -> usize {
        self.rows
    }

    /// Returns the current visible row count, avoiding the size being determined by external mutable renderer state.
    ///
    /// @author kongweiguang
    fn screen_lines(&self) -> usize {
        self.rows
    }

    /// Returns the current column count, ensuring Parser writes and PTY resize use the same grid dimension.
    ///
    /// @author kongweiguang
    fn columns(&self) -> usize {
        self.columns
    }
}

/// Damage record for a single revision; full-screen damage reuses a shared enum variant, avoiding a duplicated row-number Vec.
enum DamageEntry {
    Full,
    Rows(Vec<u16>),
}

/// Caches complete snapshot metadata matching `rows` and `Arc` slices, for zero-allocation short-circuit reuse on steady-state reads.
struct CachedSnapshot {
    rows: Arc<[TerminalRow]>,
    prompt_markers: Arc<[TerminalPromptMarker]>,
    snapshot: RenderSnapshot,
}

/// Alacritty terminal state and its persistent VT parser; holds no GPUI, PTY, or network objects.
///
/// @author kongweiguang
pub struct TerminalEngine {
    session_id: SessionId,
    term: Term<EventProxy>,
    parser: Processor,
    event_proxy: EventProxy,
    limits: TerminalLimits,
    size: TerminalSize,
    scrollback_limit: usize,
    resize_policy: TerminalResizePolicy,
    revision: u64,
    /// The last global revision that may have changed absolute grid row coordinates; viewport and selection changes do not advance this watermark.
    last_grid_revision: OutputRevision,
    /// Current coordinate-space epoch; separate from the Term epoch so old snapshots can still be rejected after reconnecting the same session.
    grid_epoch: u64,
    /// Last synced Alacritty coordinate-space epoch, used to merge multiple topology changes within one VT chunk.
    observed_term_grid_epoch: u64,
    damage_history: VecDeque<(u64, DamageEntry)>,
    /// Caches the current viewport all-row-number and blank-row-number slices, so `None` and no-change snapshots return with zero allocation.
    full_dirty_rows: Arc<[u16]>,
    empty_dirty_rows: Arc<[u16]>,
    /// Caches the merged runs of each current viewport row; the snapshot still returns the full row table, but clean rows reuse Arc.
    render_row_cache: Vec<Option<CachedRenderRow>>,
    /// Skips the full-screen scan when all `render_row_cache` slots are valid and aligned with `cached_display_offset`.
    rows_clean: bool,
    cached_display_offset: usize,
    /// Recomputes the `term.colors()` 269-entry override table only after a palette/OSC color change.
    cached_effective_palette: Option<TerminalPalette>,
    /// Marks whether prompt_markers need reprojection against the current grid bounds.
    prompt_markers_dirty: bool,
    /// The last built complete snapshot, for zero-allocation reuse when `revision`/`display_offset`/`selection`/`modes`/`cursor` are unchanged.
    cached_snapshot: Option<CachedSnapshot>,
    /// Alternate and primary screens may reuse the same row numbers; on switch, row cache hits from the other screen must be avoided.
    alternate_screen: bool,
    palette: TerminalPalette,
    title: Option<Arc<str>>,
    current_working_directory: Option<Arc<str>>,
    selection: Option<TerminalSelection>,
    /// Records the largest gesture id this engine has seen; gesture ids increase globally in the UI, so old events must not regress and rebuild the anchor.
    selection_gesture_id: Option<u64>,
    /// Resize or an ordinary selection operation ends the current id, but keeps it as the rejection watermark for late UI events.
    selection_gesture_ended: bool,
    /// Records the active drag-selection anchor's coordinates and scroll watermark, used to check whether the anchor is still in valid history on a zero-width drag back.
    selection_gesture_anchor: Option<SelectionGestureAnchor>,
    /// All VT consumers share the same bounded input, avoiding the parser accumulating an unclosed OSC.
    osc_filter: OscInputFilter,
    shell_integration_scanner: Osc133Scanner,
    /// Stores only mappable primary-screen command blocks; row coordinates use stable values before origin translation.
    prompt_history: PromptHistory,
    output_capture: OutputCapture,
    last_completed_capture: Option<TranscriptCaptureId>,
    cursor_style_tracker: CursorStyleTracker,
}

/// The active drag-selection anchor's grid coordinates and scroll watermark at creation; full-screen scroll is mappable, while topology changes and history trimming reject continuation.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct SelectionGestureAnchor {
    line: i64,
    column: u16,
    scroll_origin: u64,
    grid_epoch: u64,
}

/// Responses that need to be written back to the PTY by the application runtime after Parser input, and UI-observable events.
///
/// @author kongweiguang
#[derive(Default)]
pub struct TerminalOutput {
    pub pty_writes: Vec<Vec<u8>>,
    pub title_changed: Option<Option<Arc<str>>>,
    pub bell_count: usize,
    pub close_requested: bool,
    /// Operations that need the host policy layer before replying to the parser; the engine does not access the clipboard or window system.
    pub host_events: Vec<TerminalHostEvent>,
    /// Contains only OSC 133 markers actually parsed from this input byte batch.
    pub shell_integration: Vec<ShellIntegrationMarker>,
    /// Shell markers and text transcript changes are ordered by input byte order; the adapter should consume only this ordered event stream.
    pub events: Vec<TerminalOutputEvent>,
}

/// Host operations requested by the VT parser; keeps the formatter for the adapter to generate accurate OSC/CSI responses.
///
/// @author kongweiguang
pub enum TerminalHostEvent {
    /// Text provided by the PTY; the host decides whether to show a notification.
    DesktopNotification {
        title: Option<String>,
        body: String,
    },
    ClipboardStore {
        kind: ClipboardType,
        text: String,
    },
    ClipboardLoad {
        kind: ClipboardType,
        format: Arc<dyn Fn(&str) -> String + Send + Sync>,
    },
    ColorRequest {
        index: usize,
        format: Arc<dyn Fn(Rgb) -> String + Send + Sync>,
    },
    TextAreaSizeRequest {
        format: Arc<dyn Fn(WindowSize) -> String + Send + Sync>,
    },
}

/// Keeps single-row grid mapping and frozen runs, so snapshot creation skips string and span allocation for unchanged rows.
#[derive(Clone)]
struct CachedRenderRow {
    absolute_line: i64,
    wrapped: bool,
    runs: Arc<[TerminalRun]>,
}

/// A contiguous segment of drawable cells within a row sharing style and link.
struct RunBuilder {
    start_column: u16,
    end_column: u16,
    text: String,
    cell_spans: Vec<crate::snapshot::TerminalTextCellSpan>,
    style: TerminalStyle,
    hyperlink: Option<TerminalHyperlink>,
}

impl TerminalEngine {
    /// Validates column/row and scrollback budgets before starting the PTY, preventing an untrusted resize from triggering system resource allocation first.
    ///
    /// @author kongweiguang
    pub fn validate_size(
        size: TerminalSize,
        limits: TerminalLimits,
    ) -> Result<(), TerminalEngineError> {
        checked_scrollback(size, limits).map(|_| ())
    }

    /// Creates a generic grid after validating capacity, maintaining the default row-growth semantics of all existing calls.
    ///
    /// @author kongweiguang
    pub fn new(
        session_id: SessionId,
        size: TerminalSize,
        limits: TerminalLimits,
    ) -> Result<Self, TerminalEngineError> {
        Self::new_with_resize_policy(session_id, size, limits, TerminalResizePolicy::Generic)
    }

    /// Creates the grid according to the validated transport capability, without guessing OS or target type in the pure terminal layer.
    ///
    /// @author kongweiguang
    pub fn new_with_resize_policy(
        session_id: SessionId,
        size: TerminalSize,
        limits: TerminalLimits,
        resize_policy: TerminalResizePolicy,
    ) -> Result<Self, TerminalEngineError> {
        let scrollback = checked_scrollback(size, limits)?;
        let event_proxy = EventProxy::default();
        let dimensions = GridDimensions {
            columns: usize::from(size.columns()),
            rows: usize::from(size.rows()),
        };
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };
        let mut term = Term::new(config, &dimensions, event_proxy.clone());
        term.reset_damage();
        let observed_term_grid_epoch = term.grid_epoch();
        let full_dirty_rows: Arc<[u16]> = (0..size.rows()).collect::<Vec<_>>().into();
        Ok(Self {
            session_id,
            term,
            parser: Processor::new(),
            event_proxy,
            limits,
            size,
            scrollback_limit: scrollback,
            resize_policy,
            revision: 0,
            last_grid_revision: 0,
            grid_epoch: 0,
            observed_term_grid_epoch,
            damage_history: VecDeque::from([(0, DamageEntry::Full)]),
            full_dirty_rows,
            empty_dirty_rows: Arc::from([]),
            render_row_cache: (0..size.rows()).map(|_| None).collect(),
            rows_clean: false,
            cached_display_offset: 0,
            cached_effective_palette: None,
            prompt_markers_dirty: true,
            cached_snapshot: None,
            alternate_screen: false,
            palette: TerminalPalette::default(),
            title: None,
            current_working_directory: None,
            selection: None,
            selection_gesture_id: None,
            selection_gesture_ended: false,
            selection_gesture_anchor: None,
            osc_filter: OscInputFilter::default(),
            shell_integration_scanner: Osc133Scanner::default(),
            prompt_history: PromptHistory::default(),
            output_capture: OutputCapture::default(),
            last_completed_capture: None,
            cursor_style_tracker: CursorStyleTracker::default(),
        })
    }

    /// OSC7 on the same PTY only updates directory metadata; it cannot authenticate the sender as a shell or expand the host permission for file access.
    /// Any non-empty VT chunk may move row coordinates, so advance the grid watermark; a zero-byte observation does not invalidate coordinates.
    /// Does not filter the alternate screen by chunk end state, avoiding losing the directory when a real prompt and screen switch are in the same chunk; OSC133 still keeps an exact offset.
    ///
    /// Untrusted OSC is bounded-filtered before reaching any VTE parser; event offsets are based on the same filtered stream.
    ///
    /// @author kongweiguang
    pub fn process_output(&mut self, bytes: &[u8]) -> TerminalOutput {
        if bytes.is_empty() {
            return TerminalOutput::default();
        }
        let filtered = self.osc_filter.advance(bytes);
        let bytes = filtered.as_ref();
        let scanned_markers = self.shell_integration_scanner.advance_with_offsets(bytes);
        self.cursor_style_tracker.advance(bytes);
        let notifications = self.shell_integration_scanner.take_notifications();
        let mut output = TerminalOutput::default();
        if scanned_markers.is_empty() && notifications.is_empty() {
            self.parser.advance(&mut self.term, bytes);
            self.sync_term_grid_epoch();
            self.drain_host_events(&mut output);
        } else {
            let mut offset = 0;
            let mut markers = scanned_markers.iter().peekable();
            let mut notifications = notifications.into_iter().peekable();
            while markers.peek().is_some() || notifications.peek().is_some() {
                let marker_offset = markers
                    .peek()
                    .map_or(usize::MAX, |marker| marker.end_offset);
                let notification_offset = notifications
                    .peek()
                    .map_or(usize::MAX, |event| event.end_offset);
                let end = marker_offset
                    .min(notification_offset)
                    .min(bytes.len())
                    .max(offset);
                if end > offset {
                    self.parser.advance(&mut self.term, &bytes[offset..end]);
                    self.sync_term_grid_epoch();
                    self.drain_host_events(&mut output);
                }
                if marker_offset <= notification_offset {
                    if let Some(marker) = markers.next() {
                        self.record_prompt_marker(marker.marker);
                    }
                } else if let Some(notification) = notifications.next() {
                    output
                        .host_events
                        .push(TerminalHostEvent::DesktopNotification {
                            title: notification.title,
                            body: notification.body,
                        });
                }
                offset = end;
            }
            if offset < bytes.len() {
                self.parser.advance(&mut self.term, &bytes[offset..]);
                self.sync_term_grid_epoch();
                self.drain_host_events(&mut output);
            }
        }
        if !self.prompt_history.is_empty() {
            self.prune_prompt_history();
        }
        let alternate_screen = self.term.mode().contains(TermMode::ALT_SCREEN);
        if alternate_screen != self.alternate_screen {
            self.invalidate_all_render_rows();
            self.alternate_screen = alternate_screen;
        }
        if let Some(directory) = self
            .shell_integration_scanner
            .take_current_working_directory()
        {
            self.current_working_directory = Some(directory.into());
        }
        self.cached_effective_palette = None;
        self.prompt_markers_dirty = true;
        self.revision = self.revision.wrapping_add(1);
        // Any non-empty VT input may wrap, scroll, or switch the grid, so conservatively invalidate old row coordinates.
        self.last_grid_revision = self.revision;
        self.collect_damage();
        self.capture_output_segments(bytes, &scanned_markers, &mut output);
        output
    }

    /// Consumes VT callbacks at each scan boundary, keeping notifications and host events in PTY byte order.
    ///
    /// @author kongweiguang
    fn drain_host_events(&mut self, output: &mut TerminalOutput) {
        let events = self.event_proxy.drain();
        if events.is_empty() {
            return;
        }
        for event in events {
            match event {
                Event::PtyWrite(text) => output.pty_writes.push(text.into_bytes()),
                Event::Title(title) => {
                    let title: Arc<str> = title.into();
                    self.title = Some(title.clone());
                    output.title_changed = Some(Some(title));
                }
                Event::ResetTitle => {
                    self.title = None;
                    output.title_changed = Some(None);
                }
                Event::Bell => output.bell_count += 1,
                Event::Exit => output.close_requested = true,
                Event::ChildExit(_)
                | Event::Wakeup
                | Event::MouseCursorDirty
                | Event::CursorBlinkingChange => {}
                Event::ClipboardStore(kind, text) => output
                    .host_events
                    .push(TerminalHostEvent::ClipboardStore { kind, text }),
                Event::ClipboardLoad(kind, format) => {
                    output.pty_writes.push(format("").into_bytes());
                    output
                        .host_events
                        .push(TerminalHostEvent::ClipboardLoad { kind, format });
                }
                Event::ColorRequest(index, format) => {
                    let color = self.effective_palette().named_index(index);
                    if let Some(color) = color {
                        output.pty_writes.push(
                            format(Rgb {
                                r: color.red,
                                g: color.green,
                                b: color.blue,
                            })
                            .into_bytes(),
                        );
                    }
                    output
                        .host_events
                        .push(TerminalHostEvent::ColorRequest { index, format });
                }
                Event::TextAreaSizeRequest(format) => {
                    output.pty_writes.push(
                        format(WindowSize {
                            num_lines: self.size.rows(),
                            num_cols: self.size.columns(),
                            cell_width: 0,
                            cell_height: 0,
                        })
                        .into_bytes(),
                    );
                    output
                        .host_events
                        .push(TerminalHostEvent::TextAreaSizeRequest { format });
                }
            }
        }
    }

    /// Makes transcript capture and OSC markers share the same wire order, avoiding block-ID mismatch for C/D in the same chunk.
    ///
    /// @author kongweiguang
    fn capture_output_segments(
        &mut self,
        bytes: &[u8],
        markers: &[crate::shell_integration::ScannedShellMarker],
        output: &mut TerminalOutput,
    ) {
        if markers.is_empty() && self.output_capture.active_id().is_none() {
            return;
        }
        let mut offset = 0usize;
        for scanned in markers {
            let end_offset = scanned.end_offset.min(bytes.len()).max(offset);
            if end_offset > offset && self.output_capture.active_id().is_some() {
                output
                    .events
                    .extend(self.output_capture.advance(&bytes[offset..end_offset]));
            }

            let marker = scanned.marker;
            output.shell_integration.push(marker);
            let capture_id = match marker {
                ShellIntegrationMarker::CommandStart => {
                    let (id, events) = self.output_capture.start();
                    output.events.extend(events);
                    Some(id)
                }
                ShellIntegrationMarker::CommandFinished { exit_code } => {
                    let id = self.output_capture.active_id();
                    output.events.extend(self.output_capture.finish(exit_code));
                    if id.is_some() {
                        self.last_completed_capture = id;
                    }
                    id
                }
                ShellIntegrationMarker::PromptStart | ShellIntegrationMarker::PromptEnd => None,
            };
            output
                .events
                .push(TerminalOutputEvent::ShellMarker { marker, capture_id });
            offset = end_offset;
        }

        if offset < bytes.len() && self.output_capture.active_id().is_some() {
            output
                .events
                .extend(self.output_capture.advance(&bytes[offset..]));
        }
    }

    /// Records a command block at the real VT position where the marker completes; alternate screens and boundaries missing a prompt do not guess an association.
    ///
    /// @author kongweiguang
    fn record_prompt_marker(&mut self, marker: ShellIntegrationMarker) {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let grid = self.term.grid();
        self.prompt_history.record(
            marker,
            i64::from(grid.cursor.point.line.0),
            grid.scroll_origin(),
        );
        self.prompt_markers_dirty = true;
    }

    /// Origin keeps increasing after history is full; only prompts still in the grid can be used for jumping.
    ///
    /// @author kongweiguang
    fn prune_prompt_history(&mut self) {
        let grid = self.term.grid();
        self.prompt_history.prune(
            grid.scroll_origin(),
            i64::from(grid.topmost_line().0),
            i64::from(grid.bottommost_line().0),
        );
    }

    /// Converts verified stable lines to the current grid, avoiding exposing old coordinates after history trimming to the UI.
    ///
    /// @author kongweiguang
    fn prompt_markers(&self) -> Vec<TerminalPromptMarker> {
        let grid = self.term.grid();
        self.prompt_history.markers(
            grid.scroll_origin(),
            i64::from(grid.topmost_line().0),
            i64::from(grid.bottommost_line().0),
        )
    }

    /// Searches from the current viewport top toward history for the nearest scrollable prompt, returning an absolute offset.
    ///
    /// @author kongweiguang
    pub fn previous_prompt_scroll_offset(&self) -> Option<usize> {
        let current = self.term.grid().display_offset();
        self.prompt_markers()
            .into_iter()
            .filter_map(|marker| usize::try_from(-i128::from(marker.absolute_line)).ok())
            .filter(|offset| *offset > current)
            .min()
    }

    /// Searches from the current viewport top toward the live screen for the next prompt; returns to the bottom when there is no nearer target.
    ///
    /// @author kongweiguang
    pub fn next_prompt_scroll_offset(&self) -> Option<usize> {
        let current = self.term.grid().display_offset();
        if current == 0 {
            return None;
        }
        self.prompt_markers()
            .into_iter()
            .filter_map(|marker| usize::try_from((-i128::from(marker.absolute_line)).max(0)).ok())
            .filter(|offset| *offset < current)
            .max()
            .or(Some(0))
    }

    /// Prefers reusing the most recent complete transcript; the read budget only takes a UTF-8 prefix, not treating active or disconnected commands as complete.
    ///
    /// @author kongweiguang
    pub fn last_command_output(&self, max_bytes: usize) -> Option<String> {
        let id = self.last_completed_capture?;
        self.output_capture
            .snapshot(id, max_bytes)
            .ok()
            .map(|snapshot| snapshot.text.to_string())
    }

    /// Clears the active screen and primary-screen history while keeping the parser, session, and transcript handles; all old grid coordinates are immediately invalidated.
    ///
    /// @author kongweiguang
    pub fn clear_history(&mut self) {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            // Alacritty only exposes the active grid; temporarily shrinking history capacity can safely clear the hidden primary screen,
            // without switching screens or rewriting its saved cursor. set_options only additionally produces a title event.
            let pending = self.event_proxy.drain();
            self.term.set_options(Config {
                scrolling_history: 0,
                ..Config::default()
            });
            self.term.set_options(Config {
                scrolling_history: self.scrollback_limit,
                ..Config::default()
            });
            self.event_proxy.restore(pending);
            self.sync_term_grid_epoch();
        }
        self.term.grid_mut().reset_region(..);
        self.term.grid_mut().clear_history();
        self.term.selection = None;
        self.selection = None;
        self.selection_gesture_ended = self.selection_gesture_id.is_some();
        self.selection_gesture_anchor = None;
        self.prompt_history.clear();
        self.prompt_markers_dirty = true;
        self.last_completed_capture = None;
        self.grid_epoch = self.grid_epoch.wrapping_add(1);
        self.invalidate_all_render_rows();
        self.cached_effective_palette = None;
        self.revision = self.revision.wrapping_add(1);
        self.last_grid_revision = self.revision;
        self.record_full_damage();
        self.term.reset_damage();
    }

    /// Queries the command transcript retained by the current engine; the byte limit is trimmed at a UTF-8 boundary.
    ///
    /// @author kongweiguang
    pub fn transcript_snapshot(
        &self,
        capture_id: TranscriptCaptureId,
        max_bytes: usize,
    ) -> Result<TerminalTranscriptSnapshot, TranscriptUnavailableReason> {
        self.output_capture.snapshot(capture_id, max_bytes)
    }

    /// Terminates the active transcript on session EOF, explicit close, or disconnect, without faking OSC 133 D.
    ///
    /// @author kongweiguang
    pub fn invalidate_active_transcript(
        &mut self,
        reason: TranscriptIncompleteReason,
    ) -> Vec<TerminalOutputEvent> {
        self.output_capture.invalidate_active(reason)
    }

    /// Resizes per the transport contract after validating the cell budget; ends drag selection and advances the grid watermark to reject old snapshot coordinates.
    ///
    /// @author kongweiguang
    pub fn resize(&mut self, size: TerminalSize) -> Result<(), TerminalEngineError> {
        let maximum_scrollback = checked_scrollback(size, self.limits)?;
        let scrollback = self.scrollback_limit.min(maximum_scrollback);
        let dimensions = GridDimensions {
            columns: usize::from(size.columns()),
            rows: usize::from(size.rows()),
        };
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };
        self.term.set_options(config);
        let strategy = match self.resize_policy {
            TerminalResizePolicy::Generic => TermResizeStrategy::Generic,
            TerminalResizePolicy::ConPty => TermResizeStrategy::ConPty,
        };
        self.term.resize_with_strategy(dimensions, strategy);
        self.sync_term_grid_epoch();
        self.selection_gesture_ended = self.selection_gesture_id.is_some();
        self.selection_gesture_anchor = None;
        self.size = size;
        self.scrollback_limit = scrollback;
        self.full_dirty_rows = (0..size.rows()).collect::<Vec<_>>().into();
        self.render_row_cache = (0..size.rows()).map(|_| None).collect();
        self.rows_clean = false;
        self.cached_rows_invalidate();
        self.prompt_markers_dirty = true;
        self.revision = self.revision.wrapping_add(1);
        self.last_grid_revision = self.revision;
        self.record_full_damage();
        self.term.reset_damage();
        Ok(())
    }

    /// Reconnecting in place within the same session resets the VT state and advances the coordinate watermark, so existing view/watch can keep observing the new epoch output.
    ///
    /// @author kongweiguang
    pub fn reset_for_reconnect(&mut self) -> Result<(), TerminalEngineError> {
        let next_revision = self.revision.wrapping_add(1);
        let next_grid_epoch = self.grid_epoch.wrapping_add(1);
        let next_screen_epoch = self.cursor_style_tracker.screen_epoch().wrapping_add(1);
        let palette = self.palette;
        let mut output_capture = std::mem::take(&mut self.output_capture);
        output_capture.invalidate_active(TranscriptIncompleteReason::Reconnected);
        let mut fresh = Self::new_with_resize_policy(
            self.session_id.clone(),
            self.size,
            self.limits,
            self.resize_policy,
        )?;
        fresh.set_scrollback_limit(self.scrollback_limit);
        fresh.palette = palette;
        fresh.output_capture = output_capture;
        fresh.revision = next_revision;
        fresh.last_grid_revision = next_revision;
        fresh.grid_epoch = next_grid_epoch;
        fresh
            .cursor_style_tracker
            .restore_screen_epoch_after_reconnect(next_screen_epoch);
        fresh.observed_term_grid_epoch = fresh.term.grid_epoch();
        fresh.damage_history = VecDeque::from([(next_revision, DamageEntry::Full)]);
        *self = fresh;
        Ok(())
    }

    /// Updates the Alacritty viewport offset; reaching the boundary still advances revision to keep the explicit scroll receipt contract,
    /// but keeps the row cache and `cached_rows` to avoid a meaningless full-screen rebuild.
    ///
    /// @author kongweiguang
    pub fn scroll(&mut self, lines: i32) {
        let previous_offset = self.term.grid().display_offset();
        self.term.scroll_display(Scroll::Delta(lines));
        let moved = self.term.grid().display_offset() != previous_offset;
        if moved {
            self.invalidate_all_render_rows();
        }
        self.revision = self.revision.wrapping_add(1);
        if moved {
            self.record_full_damage();
        }
        self.term.reset_damage();
    }

    /// Jumps by absolute scrollback offset, leaving write-viewport permission to the explicit scroll command.
    ///
    /// The offset is clamped by the history limit of the Alacritty current active grid; the same position does not create an extra revision,
    /// so read-only snapshots do not override wheel or jump results during UI refresh.
    ///
    /// @author kongweiguang
    pub fn scroll_to_offset(&mut self, offset: usize) {
        let current_offset = self.term.grid().display_offset();
        let target_offset = offset.min(self.term.grid().history_size());
        if target_offset == current_offset {
            return;
        }

        let distance = target_offset
            .abs_diff(current_offset)
            .min(i32::MAX as usize) as i32;
        self.term
            .scroll_display(Scroll::Delta(if target_offset > current_offset {
                distance
            } else {
                -distance
            }));
        self.invalidate_all_render_rows();
        self.revision = self.revision.wrapping_add(1);
        self.record_full_damage();
        self.term.reset_damage();
    }

    /// Performs a pure viewport scroll and advances the projection epoch of same-epoch search results; the type boundary ensures only pure scrolls align that epoch.
    ///
    /// @author kongweiguang
    pub fn scroll_to_offset_preserving_search_projection(
        &mut self,
        offset: usize,
        result: &mut TerminalSearchResult,
    ) {
        let revision_before = self.revision;
        self.scroll_to_offset(offset);
        if self.revision != revision_before {
            result.advance_projection_revision_for_viewport_scroll(
                &self.session_id,
                revision_before,
                self.revision,
            );
        }
    }

    /// Saves typed coordinates with the emulator selection model, ensuring copy follows wrap and wide-character rules; an ordinary click replaces the old selection and ends the current token.
    ///
    /// `TerminalSelection` `start`/`end` are inclusive cell coordinates; calls Alacritty `include_all`
    /// to align both ends `Side`, ensuring reverse character selections and four-direction rectangle selections fully include the first and last characters.
    ///
    /// @author kongweiguang
    pub fn set_selection(&mut self, selection: Option<TerminalSelection>) {
        if self.selection_gesture_id.is_some() {
            self.selection_gesture_ended = true;
        }
        self.selection_gesture_anchor = None;
        self.selection = selection;
        self.term.selection = self.selection.map(|selection| {
            let kind = alacritty_selection_type(selection.kind);
            let start = point(selection.start);
            let end = point(selection.end);
            let mut result = Selection::new(kind, start, Side::Left);
            result.update(end, Side::Right);
            result.include_all();
            result
        });
        self.revision = self.revision.wrapping_add(1);
        self.record_full_damage();
    }

    /// Legacy drag-selection entry for old callers; keeps the existing coordinate contract when there is no snapshot version.
    ///
    /// @author kongweiguang
    pub fn update_selection_gesture(
        &mut self,
        gesture_id: u64,
        selection: TerminalSelection,
    ) -> bool {
        self.update_selection_gesture_at_revision(gesture_id, selection, None)
    }

    /// Maps a Canvas snapshot point to the current grid by Alacritty's cumulative full-screen scroll amount, and rejects wrong selection of new content with exact line evidence.
    ///
    /// A size or coordinate-epoch change represents topology that cannot be preserved; trimming out of range and line content changes are also rejected, not clamping old points to another row.
    /// A new gesture only supports a start range on the same snapshot row; UI MouseDown starts with a same-point anchor, and subsequent Move can cross rows.
    ///
    /// @author kongweiguang
    pub fn update_selection_gesture_in_viewport(
        &mut self,
        gesture_id: u64,
        selection: TerminalSelection,
        viewport: SelectionViewport,
    ) -> bool {
        let Some(starts_new_gesture) = self.selection_gesture_start_state(gesture_id) else {
            return false;
        };
        if viewport.size != self.size || viewport.grid_epoch != self.grid_epoch {
            if starts_new_gesture {
                // Consumes a new token under stale coordinates, preventing a late Move from rebuilding a wrong anchor after refresh.
                self.tombstone_selection_gesture(gesture_id);
            }
            return false;
        }

        let Some(end) = self.current_point_for_viewport(selection.end, &viewport) else {
            if starts_new_gesture {
                self.tombstone_selection_gesture(gesture_id);
            }
            return false;
        };
        let start = if starts_new_gesture {
            // The current viewport carries only endpoint line evidence; the MouseDown start and end points must be on the same original snapshot row.
            if selection.start.line != selection.end.line {
                self.tombstone_selection_gesture(gesture_id);
                return false;
            }
            let Some(start) = self.current_point_for_viewport(selection.start, &viewport) else {
                self.tombstone_selection_gesture(gesture_id);
                return false;
            };
            start
        } else {
            // The Move/End start is still the first snapshot coordinate; the active anchor has already been moved by Alacritty with output.
            selection.start
        };
        let mapped = TerminalSelection {
            start,
            end,
            kind: selection.kind,
        };
        self.update_selection_gesture_with_side(gesture_id, mapped, None, viewport.endpoint_side)
    }

    /// Checks whether the snapshot crossed the grid coordinate change watermark only when creating a new anchor; selection and viewport updates do not invalidate absolute coordinates.
    ///
    /// A new globally increasing token establishes one selection; subsequent coordinates with the same token only advance the original Alacritty anchor; a stale start leaves an
    /// ended tombstone, preventing a late Move with the same token from bypassing validation. A same-point start for character drag selection still keeps an empty anchor.
    ///
    /// @author kongweiguang
    pub fn update_selection_gesture_at_revision(
        &mut self,
        gesture_id: u64,
        selection: TerminalSelection,
        expected_revision: Option<OutputRevision>,
    ) -> bool {
        self.update_selection_gesture_with_side(gesture_id, selection, expected_revision, None)
    }

    /// Uniformly handles the drag-selection state machine with sub-cell `Side` (from real Canvas mouse) and without `Side` (inclusive legacy path).
    ///
    /// The Canvas path hands real half-cell left/right boundaries to the native Alacritty `Selection`, supporting forward/reverse, single character, and four-direction rectangles
    /// and allowing drag back to the anchor and reverse past it; the legacy path uses `include_all` to keep both ends inclusive without losing the first or last character.
    ///
    /// @author kongweiguang
    fn update_selection_gesture_with_side(
        &mut self,
        gesture_id: u64,
        selection: TerminalSelection,
        expected_revision: Option<OutputRevision>,
        endpoint_side: Option<TerminalSelectionSide>,
    ) -> bool {
        let Some(starts_new_gesture) = self.selection_gesture_start_state(gesture_id) else {
            return false;
        };
        if starts_new_gesture {
            if expected_revision
                .is_some_and(|expected| !self.is_grid_coordinate_revision_valid(expected))
            {
                // The UI coordinate already comes from an old grid; keeps the confirmed selection and consumes this increasing token, rejecting its late Move.
                self.tombstone_selection_gesture(gesture_id);
                return false;
            }

            // An ordinary setter ends the previous token; below, an increasing new id is explicitly installed as the current gesture.
            self.set_selection(Some(selection));
            if selection.start == selection.end {
                if let Some(side) = endpoint_side {
                    // A Canvas pointer press establishes a native Alacritty anchor with a real half-cell Side: Simple/Block
                    // are zero-width anchors, Semantic/Lines immediately expand to word/line, and rotate automatically with subsequent scrolling.
                    self.term.selection = Some(Selection::new(
                        alacritty_selection_type(selection.kind),
                        point(selection.start),
                        alacritty_side(side),
                    ));
                } else if selection.kind == TerminalSelectionKind::Character {
                    // The legacy entry without half-cell info keeps an empty anchor on a same-point Character press, avoiding a single click selecting 1 character.
                    self.term.selection = Some(Selection::new(
                        SelectionType::Simple,
                        point(selection.start),
                        Side::Left,
                    ));
                }
            }
            let grid = self.term.grid();
            self.selection_gesture_anchor = Some(SelectionGestureAnchor {
                line: selection.start.line,
                column: selection.start.column,
                scroll_origin: grid.scroll_origin(),
                grid_epoch: self.grid_epoch,
            });
            self.selection_gesture_id = Some(gesture_id);
            self.selection_gesture_ended = false;
            return true;
        }

        let Some(active_ref) = self.term.selection.as_ref() else {
            // Alacritty has already cleared the selection due to scroll rotation; keep the current token as a tombstone, forbidding subsequent move from rebuilding the anchor.
            self.clear_selection_for_tombstone(gesture_id);
            return false;
        };
        let active_is_empty = active_ref.is_empty();
        let effective_range_exists = active_ref.to_range(&self.term).is_some();
        let anchor_epoch_stale = self
            .selection_gesture_anchor
            .is_some_and(|anchor| anchor.grid_epoch != self.grid_epoch);
        if anchor_epoch_stale
            || (active_is_empty
                && self
                    .selection_gesture_anchor
                    .is_some_and(|anchor| !self.selection_anchor_is_valid(anchor)))
        {
            // When the grid epoch switches or a zero-width anchor goes out of the scroll boundary, the token ends; continuing new endpoints with the old coordinate system is forbidden.
            self.clear_selection_for_tombstone(gesture_id);
            return false;
        }
        if !active_is_empty && !effective_range_exists {
            // A non-empty selection losing a valid range means both ends are out of the scrollback trim boundary; reviving the old gesture is forbidden.
            self.clear_selection_for_tombstone(gesture_id);
            return false;
        }

        let Some(current) = self.selection else {
            self.clear_selection_for_tombstone(gesture_id);
            return false;
        };
        let end_point = point(selection.end);
        let anchor_matches_end = self
            .selection_gesture_anchor
            .and_then(|anchor| self.current_anchor_point(anchor))
            .is_some_and(|anchor_point| anchor_point == selection.end);
        let Some(active) = self.term.selection.as_mut() else {
            return false;
        };

        match endpoint_side {
            Some(side) => {
                active.update(end_point, alacritty_side(side));
            }
            None => {
                if current.kind == TerminalSelectionKind::Character
                    && active_is_empty
                    && anchor_matches_end
                {
                    active.update(end_point, Side::Left);
                } else {
                    active.update(end_point, Side::Right);
                    active.include_all();
                }
            }
        }
        self.selection = Some(TerminalSelection {
            start: current.start,
            end: selection.end,
            kind: current.kind,
        });
        self.revision = self.revision.wrapping_add(1);
        self.record_full_damage();
        true
    }

    /// Maps rows by the difference of two full-screen scroll origins, then requires the current row to still exactly match the snapshot witness.
    ///
    /// Does not infer scrolling from history_size, because it saturates when history is full; a mapping out of the current Grid is treated as trimmed.
    ///
    /// @author kongweiguang
    fn current_point_for_viewport(
        &self,
        point: TerminalPoint,
        viewport: &SelectionViewport,
    ) -> Option<TerminalPoint> {
        let snapshot_row = i128::from(point.line) + viewport.scrollback_offset as i128;
        if snapshot_row < 0 || snapshot_row >= i128::from(viewport.size.rows()) {
            return None;
        }
        if point.column >= viewport.size.columns() {
            return None;
        }
        let witness = viewport.endpoint_row_witness.as_deref()?;
        let current_line = i128::from(point.line) + i128::from(viewport.scroll_origin)
            - i128::from(self.term.grid().scroll_origin());
        if current_line < i128::from(i32::MIN) || current_line > i128::from(i32::MAX) {
            return None;
        }
        let line = Line(current_line as i32);
        let grid = self.term.grid();
        if line < grid.topmost_line() || line > grid.bottommost_line() {
            return None;
        }
        if self.witness_for_grid_row(line).as_deref() != Some(witness) {
            return None;
        }
        Some(TerminalPoint {
            line: i64::from(line.0),
            column: point.column,
        })
    }

    /// Builds line evidence directly, skipping `TerminalStyle` and `TerminalHyperlink` allocation, shared by selection validation and search.
    ///
    /// @author kongweiguang
    fn witness_for_grid_row(&self, line: Line) -> Option<Arc<TerminalRowWitness>> {
        let grid = self.term.grid();
        if line < grid.topmost_line() || line > grid.bottommost_line() {
            return None;
        }

        let row = &grid[line];
        let columns = usize::from(self.size.columns());
        let mut wrapped = false;
        let mut text = String::with_capacity(columns);
        let mut cell_spans = Vec::with_capacity(columns);
        for column in 0..columns {
            let column_u16 = column.min(usize::from(u16::MAX)) as u16;
            let cell = &row[Column(column)];
            if column + 1 == columns && cell.flags.contains(Flags::WRAPLINE) {
                wrapped = true;
            }
            let spacer = cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
            let start_byte = text.len();
            if !spacer {
                text.push(cell.c);
            }
            if let Some(extra) = cell.zerowidth() {
                text.extend(extra);
            }
            if text.len() > start_byte {
                let width = if !spacer && cell.flags.contains(Flags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                cell_spans.push(TerminalTextCellSpan {
                    byte_range: start_byte..text.len(),
                    column_range: column_u16..column_u16.saturating_add(width),
                });
            }
        }
        Some(Arc::new(TerminalRowWitness {
            wrapped,
            text: Arc::from(text),
            cell_spans: cell_spans.into(),
        }))
    }

    /// Reads full physical line evidence only for matching logical lines at byte-cell ends, reusing the same cell geometry as rendering.
    ///
    /// A single line has strict row, text, and span limits; non-matching logical lines do not create extra line text or coordinate copies.
    ///
    /// @author kongweiguang
    fn witnesses_for_search_logical_line(
        &self,
        logical_line: &SearchLogicalLine,
    ) -> Option<Vec<TerminalSearchRowWitness>> {
        let (first, _) = logical_line.byte_cells.first()?;
        let (last, _) = logical_line.byte_cells.last()?;
        let row_count = usize::try_from(last.line.checked_sub(first.line)?.checked_add(1)?).ok()?;
        if row_count == 0 || row_count > SEARCH_PROJECTION_MAX_LINE_ROWS {
            return None;
        }

        let mut rows = Vec::with_capacity(row_count);
        let mut text_bytes = 0usize;
        let mut cell_spans = 0usize;
        for absolute_line in first.line..=last.line {
            let line = Line(i32::try_from(absolute_line).ok()?);
            let witness = self.witness_for_grid_row(line)?;
            text_bytes = text_bytes.saturating_add(witness.text.len());
            cell_spans = cell_spans.saturating_add(witness.cell_spans.len());
            if text_bytes > SEARCH_PROJECTION_MAX_LINE_TEXT_BYTES
                || cell_spans > SEARCH_PROJECTION_MAX_LINE_CELL_SPANS
            {
                return None;
            }
            rows.push(TerminalSearchRowWitness {
                absolute_line,
                witness,
            });
        }
        Some(rows)
    }

    /// Merges Term coordinate epochs; multiple internal operations of one parser.advance only need to invalidate old coordinates once.
    ///
    /// @author kongweiguang
    fn sync_term_grid_epoch(&mut self) {
        let term_epoch = self.term.grid_epoch();
        if term_epoch != self.observed_term_grid_epoch {
            self.grid_epoch = self.grid_epoch.wrapping_add(1);
            self.observed_term_grid_epoch = term_epoch;
            self.prompt_history.clear();
            self.prompt_markers_dirty = true;
        }
    }

    /// Recognizes a new monotonic gesture token that can start, and uniformly rejects late events for old tokens and ended tokens.
    ///
    /// @author kongweiguang
    fn selection_gesture_start_state(&self, gesture_id: u64) -> Option<bool> {
        match self.selection_gesture_id {
            Some(last_id) if gesture_id < last_id => None,
            Some(last_id) if gesture_id == last_id => {
                (!self.selection_gesture_ended).then_some(false)
            }
            Some(_) | None => Some(true),
        }
    }

    /// Clears the selection and advances revision/damage in sync when drag selection enters the tombstone, avoiding stale selection left in the snapshot cache.
    ///
    /// @author kongweiguang
    fn clear_selection_for_tombstone(&mut self, gesture_id: u64) {
        self.term.selection = None;
        if self.selection.take().is_some() {
            self.revision = self.revision.wrapping_add(1);
            self.record_full_damage();
        }
        self.tombstone_selection_gesture(gesture_id);
    }

    /// Records a new token rejected by size or snapshot revision, preventing its late Move from bypassing the start check.
    ///
    /// @author kongweiguang
    fn tombstone_selection_gesture(&mut self, gesture_id: u64) {
        self.selection_gesture_id = Some(gesture_id);
        self.selection_gesture_ended = true;
        self.selection_gesture_anchor = None;
    }

    /// Translates the anchor at gesture creation to the latest grid by the current cumulative scroll amount; returns None on out of range or epoch change.
    ///
    /// Full-screen scroll-up translates old rows via cumulative origin; if the anchor goes past the topmost after history capacity saturates, continuation must be rejected,
    /// because the Alacritty range projection clamps a stale start to the current oldest row. Ordinary append does not change the epoch,
    /// so a valid anchor can still be kept and drag selection continued.
    ///
    /// @author kongweiguang
    fn current_anchor_point(&self, anchor: SelectionGestureAnchor) -> Option<TerminalPoint> {
        if anchor.grid_epoch != self.grid_epoch {
            return None;
        }
        let grid = self.term.grid();
        let line = i128::from(anchor.line) + i128::from(anchor.scroll_origin)
            - i128::from(grid.scroll_origin());
        if line < i128::from(grid.topmost_line().0) || line > i128::from(grid.bottommost_line().0) {
            return None;
        }
        Some(TerminalPoint {
            line: line as i64,
            column: anchor.column,
        })
    }

    /// Verifies a zero-width drag-selection anchor is still within the same grid epoch and readable history.
    ///
    /// @author kongweiguang
    fn selection_anchor_is_valid(&self, anchor: SelectionGestureAnchor) -> bool {
        self.current_anchor_point(anchor).is_some()
    }

    /// Determines whether there is no grid coordinate rearrangement between the snapshot revision and the current state, allowing only selection or viewport changes in between.
    ///
    /// Uses wrapping distance comparison, consistent with the global revision wrap semantics; both ends of the valid interval are inclusive.
    ///
    /// @author kongweiguang
    fn is_grid_coordinate_revision_valid(&self, revision: OutputRevision) -> bool {
        let interval = self.revision.wrapping_sub(self.last_grid_revision);
        let offset = revision.wrapping_sub(self.last_grid_revision);
        offset <= interval
    }

    /// Commits select-all based on the real scrollback and screen boundaries of the Alacritty current active grid, not inferring coordinates from the UI snapshot.
    ///
    /// Clears the selection for an empty grid with no history; the alternate screen only covers its active grid, not bringing in primary history.
    /// Endpoints use bottommost_line rather than total_lines, avoiding landing on an invalid grid row after the last line.
    ///
    /// @author kongweiguang
    pub fn select_all(&mut self) {
        let grid = self.term.grid();
        let top = grid.topmost_line();
        let bottom = grid.bottommost_line();
        let has_scrollback = grid.history_size() > 0;
        let has_visible_content =
            (0..self.size.rows()).any(|line| grid[Line(i32::from(line))].line_length().0 > 0);

        if !has_scrollback && !has_visible_content {
            self.set_selection(None);
            return;
        }

        self.set_selection(Some(TerminalSelection {
            start: TerminalPoint {
                line: i64::from(top.0),
                column: 0,
            },
            end: TerminalPoint {
                line: i64::from(bottom.0),
                column: self.size.columns().saturating_sub(1),
            },
            kind: TerminalSelectionKind::Character,
        }));
    }

    /// Returns the selection text already extracted by Alacritty per terminal wide-character and soft-wrap rules.
    ///
    /// @author kongweiguang
    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    /// Read-only export of the current grid and scrollback text, without modifying the user's current selection; when exceeding the byte limit, keeps the latest tail.
    ///
    /// @author kongweiguang
    pub fn export_text(&self, max_bytes: usize) -> String {
        if max_bytes == 0 {
            return String::new();
        }
        let grid = self.term.grid();
        let top = grid.topmost_line();
        let bottom = grid.bottommost_line();
        let has_scrollback = grid.history_size() > 0;
        let has_visible_content =
            (0..self.size.rows()).any(|line| grid[Line(i32::from(line))].line_length().0 > 0);
        if !has_scrollback && !has_visible_content {
            return String::new();
        }
        let raw = self.term.bounds_to_string(
            alacritty_terminal::index::Point::new(top, Column(0)),
            alacritty_terminal::index::Point::new(bottom, self.term.last_column()),
        );
        // Strips consecutive blank lines caused by unwritten content at the bottom of the screen, while keeping internal blank lines.
        let trimmed = raw
            .lines()
            .rev()
            .skip_while(|line| line.trim().is_empty())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        if trimmed.len() <= max_bytes {
            return trimmed;
        }
        let mut start = trimmed.len().saturating_sub(max_bytes);
        while start < trimmed.len() && !trimmed.is_char_boundary(start) {
            start += 1;
        }
        if let Some(newline_offset) = trimmed[start..].find('\n') {
            let line_start = start + newline_offset + 1;
            if line_start < trimmed.len() {
                return trimmed[line_start..].to_owned();
            }
        }
        trimmed[start..].to_owned()
    }

    /// Generates a snapshot only when `revision`, `display_offset`, `selection`, `modes`, or `cursor` differ from the known state.
    ///
    /// For the lock-free double-buffer publisher and poller to short-circuit directly in steady state, avoiding unnecessary structure copies.
    ///
    /// @author kongweiguang
    pub fn render_snapshot_if_changed(
        &mut self,
        known_revision: OutputRevision,
    ) -> Option<RenderSnapshot> {
        if self.rows_clean
            && let Some(cached) = self.cached_snapshot.as_ref()
            && known_revision == self.revision
            && cached.snapshot.revision == self.revision
            && cached.snapshot.scrollback_offset == self.term.grid().display_offset()
            && cached.snapshot.history_size == self.term.grid().history_size()
            && cached.snapshot.scroll_origin == self.term.grid().scroll_origin()
            && cached.snapshot.grid_epoch == self.grid_epoch
        {
            return None;
        }
        Some(self.render_snapshot(RenderSnapshotRequest {
            since_revision: Some(known_revision),
        }))
    }

    /// Generates an incremental snapshot from the current engine viewport; clean rows directly reuse `Arc`, rebuilding visible rows only by damaged slot.
    ///
    /// Design points:
    /// 1. Completely removes the O(rows x cols) full-grid traversal `grid.display_iter()`, rebuilding only dirty rows in `render_row_cache` that are
    ///    missing or whose `absolute_line` drifted, via direct `grid[Line]` row indexing.
    /// 2. `cursor_cell` reads via O(1) grid indexing, falling back to the base glyph for wide-character trailing spacers.
    /// 3. When `revision`/`display_offset`/`selection`/`modes`/`cursor` are unchanged, directly reuses the cached
    ///    `rows`, `prompt_markers`, `effective_palette`, and `dirty_rows` slices (zero row-level heap allocation).
    ///
    /// @author kongweiguang
    pub fn render_snapshot(&mut self, request: RenderSnapshotRequest) -> RenderSnapshot {
        let row_count = usize::from(self.size.rows());
        let columns = self.size.columns();
        let renderable = self.term.renderable_content();
        let cursor_point = renderable.cursor.point;
        let display_offset = renderable.display_offset;
        let cursor_row = cursor_point.line.0 as i64 + display_offset as i64;
        let cursor_row_visible = cursor_row >= 0 && cursor_row < i64::from(self.size.rows());
        let cursor = TerminalCursor {
            row: cursor_row.clamp(0, i64::from(self.size.rows().saturating_sub(1))) as u16,
            column: cursor_point
                .column
                .0
                .min(usize::from(columns.saturating_sub(1))) as u16,
            shape: match renderable.cursor.shape {
                CursorShape::Block | CursorShape::HollowBlock => TerminalCursorShape::Block,
                CursorShape::Underline => TerminalCursorShape::Underline,
                CursorShape::Beam => TerminalCursorShape::Beam,
                CursorShape::Hidden => TerminalCursorShape::Block,
            },
            style_from_terminal: self.cursor_style_tracker.is_terminal_styled(),
            blink_from_terminal: self.cursor_style_tracker.is_terminal_blink_styled(),
            blinking: self.term.cursor_style().blinking,
            visible: renderable.cursor.shape != CursorShape::Hidden && cursor_row_visible,
        };
        let modes = snapshot_modes(
            renderable.mode,
            matches!(self.resize_policy, TerminalResizePolicy::ConPty)
                && self.cursor_style_tracker.conpty_mouse_recovery(),
            self.cursor_style_tracker.screen_epoch(),
        );
        let selection = self.selection.and_then(|stored| {
            renderable.selection.map(|range| TerminalSelection {
                start: TerminalPoint {
                    line: i64::from(range.start.line.0),
                    column: range.start.column.0.min(usize::from(u16::MAX)) as u16,
                },
                end: TerminalPoint {
                    line: i64::from(range.end.line.0),
                    column: range.end.column.0.min(usize::from(u16::MAX)) as u16,
                },
                kind: if range.is_block {
                    TerminalSelectionKind::Block
                } else {
                    stored.kind
                },
            })
        });
        let grid = self.term.grid();
        let history_size = grid.history_size();
        let scroll_origin = grid.scroll_origin();

        // Steady-state zero-rebuild fast path: when all view metadata and the row cache are unchanged, directly clone the frozen snapshot.
        if self.rows_clean
            && self.cached_display_offset == display_offset
            && !self.prompt_markers_dirty
            && self.cached_effective_palette.is_some()
            && let Some(cached) = self.cached_snapshot.as_ref()
            && cached.snapshot.revision == self.revision
            && cached.snapshot.scrollback_offset == display_offset
            && cached.snapshot.history_size == history_size
            && cached.snapshot.scroll_origin == scroll_origin
            && cached.snapshot.grid_epoch == self.grid_epoch
            && cached.snapshot.cursor == cursor
            && cached.snapshot.modes == modes
            && cached.snapshot.selection == selection
        {
            let dirty_rows = self.dirty_since(request.since_revision);
            if dirty_rows.is_empty() && cached.snapshot.dirty_rows.is_empty() {
                return cached.snapshot.clone();
            }
            let mut snapshot = cached.snapshot.clone();
            snapshot.dirty_rows = dirty_rows;
            return snapshot;
        }

        // O(dirty_rows) incremental rebuild: scans only viewport rows whose cache is invalid or whose absolute line number drifted.
        let offset = display_offset as i64;
        let mut any_row_rebuilt = false;
        let top = grid.topmost_line();
        let bottom = grid.bottommost_line();
        if !self.rows_clean || self.cached_display_offset != display_offset {
            for row_index in 0..row_count {
                let absolute_line = row_index as i64 - offset;
                let hit = self
                    .render_row_cache
                    .get(row_index)
                    .and_then(Option::as_ref)
                    .is_some_and(|cached| cached.absolute_line == absolute_line);
                if hit {
                    continue;
                }
                let built = build_viewport_row(grid, top, bottom, absolute_line, columns);
                self.render_row_cache[row_index] = Some(built);
                any_row_rebuilt = true;
            }
            self.rows_clean = true;
            self.cached_display_offset = display_offset;
        }

        let rows: Arc<[TerminalRow]> = if any_row_rebuilt || self.cached_snapshot.is_none() {
            let mut next_rows = Vec::with_capacity(row_count);
            for (index, slot) in self.render_row_cache.iter().enumerate() {
                let (absolute_line, wrapped, runs) = match slot.as_ref() {
                    Some(cached) => (
                        cached.absolute_line,
                        cached.wrapped,
                        Arc::clone(&cached.runs),
                    ),
                    None => (index as i64 - offset, false, Arc::from([])),
                };
                next_rows.push(TerminalRow {
                    viewport_row: index as u16,
                    absolute_line,
                    wrapped,
                    runs,
                });
            }
            next_rows.into()
        } else {
            self.cached_snapshot
                .as_ref()
                .map_or_else(|| Arc::from([]), |cached| Arc::clone(&cached.rows))
        };

        let cursor_cell = if cursor.visible {
            read_cursor_cell(grid, cursor_point, columns)
        } else {
            None
        };
        let prompt_markers: Arc<[TerminalPromptMarker]> =
            if self.prompt_markers_dirty || self.cached_snapshot.is_none() {
                self.prompt_markers_dirty = false;
                self.prompt_markers().into()
            } else {
                self.cached_snapshot.as_ref().map_or_else(
                    || Arc::from([]),
                    |cached| Arc::clone(&cached.prompt_markers),
                )
            };
        let palette = self.cached_effective_palette.unwrap_or_else(|| {
            let effective = self.effective_palette();
            self.cached_effective_palette = Some(effective);
            effective
        });
        let base_snapshot = RenderSnapshot {
            session_id: self.session_id.clone(),
            revision: self.revision,
            size: self.size,
            scrollback_offset: display_offset,
            history_size,
            scroll_origin,
            grid_epoch: self.grid_epoch,
            title: self.title.clone(),
            current_working_directory: self.current_working_directory.clone(),
            cursor,
            cursor_cell,
            modes,
            palette,
            rows: Arc::clone(&rows),
            prompt_markers: Arc::clone(&prompt_markers),
            dirty_rows: Arc::clone(&self.empty_dirty_rows),
            selection,
            search_matches: Arc::from([]),
        };
        self.cached_snapshot = Some(CachedSnapshot {
            rows,
            prompt_markers,
            snapshot: base_snapshot.clone(),
        });
        let dirty_rows = self.dirty_since(request.since_revision);
        if dirty_rows.is_empty() {
            base_snapshot
        } else {
            let mut snapshot = base_snapshot;
            snapshot.dirty_rows = dirty_rows;
            snapshot
        }
    }

    /// Returns an independent plain-text window; limits row count first, then UTF-8 bytes, and recomputes actual metadata.
    ///
    /// @author kongweiguang
    pub fn plaintext_snapshot(&self, request: PlainTextSnapshotRequest) -> PlainTextSnapshot {
        let grid = self.term.grid();
        let total_lines = grid.total_lines();
        let visible_rows = usize::from(self.size.rows());
        let available = if request.include_scrollback {
            total_lines
        } else {
            visible_rows
        };
        let line_limit = request.max_lines.min(available);
        let start = available.saturating_sub(line_limit);
        let first_line = if request.include_scrollback {
            i64::from(grid.topmost_line().0) + start as i64
        } else {
            -(grid.display_offset() as i64) + start as i64
        };
        let byte_limit = request.max_bytes.unwrap_or(usize::MAX);
        let mut lines = Vec::with_capacity(line_limit);
        for line_offset in start..available {
            let absolute = if request.include_scrollback {
                grid.topmost_line() + (line_offset as i32)
            } else {
                Line(-(grid.display_offset() as i32) + line_offset as i32)
            };
            let mut line = String::new();
            for column in 0..self.size.columns() {
                let cell = &grid[absolute][Column(column as usize)];
                if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    line.push(cell.c);
                    if let Some(extra) = cell.zerowidth() {
                        line.extend(extra);
                    }
                }
            }
            trim_line(&mut line);
            lines.push((line_offset, line));
        }
        let mut tail = Vec::new();
        let mut used_bytes = 0usize;
        let mut byte_truncated = false;
        for (line_offset, line) in lines.into_iter().rev() {
            let separator = usize::from(!tail.is_empty());
            let remaining = byte_limit.saturating_sub(used_bytes.saturating_add(separator));
            if line.len() > remaining {
                byte_truncated = true;
                if tail.is_empty() && remaining > 0 {
                    tail.push((line_offset, utf8_suffix(&line, remaining).to_owned()));
                }
                break;
            }
            used_bytes = used_bytes
                .saturating_add(separator)
                .saturating_add(line.len());
            tail.push((line_offset, line));
        }
        let returned_lines = tail.len();
        tail.reverse();
        let actual_first_line = tail
            .first()
            .map(|(line_offset, _)| {
                first_line.saturating_add(line_offset.saturating_sub(start) as i64)
            })
            .unwrap_or(first_line);
        let text = tail
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n");
        PlainTextSnapshot {
            session_id: self.session_id.clone(),
            first_line: actual_first_line,
            line_count: returned_lines,
            total_scrollback_lines: grid.history_size(),
            truncated: byte_truncated
                || returned_lines < line_limit
                || (request.include_scrollback && line_limit < available),
            text,
        }
    }

    /// Merges bounded scrollback logical lines per Alacritty WRAPLINE, then restores matches to physical cell coordinates.
    ///
    /// @author kongweiguang
    pub fn search(
        &self,
        request: &TerminalSearchRequest,
    ) -> Result<TerminalSearchResult, TerminalEngineError> {
        self.search_cancellable(request, || false)
    }

    /// Checks the cancellation signal at bounded cell scan points; on cancellation discards intermediate matches, not disguising it as a complete search result.
    ///
    /// This core layer depends only on a side-effect-free predicate, so callers can bridge a CancellationToken without bringing the async runtime
    /// into the VT engine; checked once per physical row and per 256 cells, bounding cancellation latency on long history scans.
    ///
    /// @author kongweiguang
    pub fn search_cancellable(
        &self,
        request: &TerminalSearchRequest,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<TerminalSearchResult, TerminalEngineError> {
        if is_cancelled() {
            return Err(TerminalEngineError::SearchCancelled);
        }
        let regex = if request.regex {
            RegexBuilder::new(&request.query)
                .case_insensitive(!request.case_sensitive)
                .build()
        } else {
            RegexBuilder::new(&regex::escape(&request.query))
                .case_insensitive(!request.case_sensitive)
                .build()
        }
        .map_err(TerminalEngineError::InvalidSearch)?;
        let grid = self.term.grid();
        let search_scroll_origin = grid.scroll_origin();
        let search_history_size = grid.history_size();
        if request.max_matches == 0 {
            return Ok(TerminalSearchResult {
                matches: Arc::from([]),
                selected_match: None,
                truncated: false,
                projection: Some(Arc::new(TerminalSearchProjection {
                    session_id: self.session_id.clone(),
                    revision: self.revision,
                    size: self.size,
                    grid_epoch: self.grid_epoch,
                    scroll_origin: search_scroll_origin,
                    history_size: search_history_size,
                    logical_lines: Arc::from([]),
                })),
            });
        }
        let columns = self.size.columns();
        let mut scan_state = SearchScanState {
            regex: &regex,
            max_matches: request.max_matches,
            columns,
            matches: Vec::new(),
            projection_lines: Vec::new(),
            projection_budget: SearchProjectionBudget::default(),
            truncated: false,
        };
        let total = grid.total_lines();
        let top = grid.topmost_line();
        let mut logical_line = SearchLogicalLine::default();
        for line_index in 0..total {
            if is_cancelled() {
                return Err(TerminalEngineError::SearchCancelled);
            }
            let line = top + line_index as i32;
            for column in 0..columns {
                if usize::from(column) % 256 == 0 && is_cancelled() {
                    return Err(TerminalEngineError::SearchCancelled);
                }
                let cell = &grid[line][Column(column as usize)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                let point = TerminalPoint {
                    line: i64::from(line.0),
                    column,
                };
                logical_line.push_char(cell.c, point, width);
                for zero in cell.zerowidth().unwrap_or(&[]) {
                    logical_line.push_char(*zero, point, width);
                }
            }
            let wrapped = grid[line][Column(usize::from(columns.saturating_sub(1)))]
                .flags
                .contains(Flags::WRAPLINE);
            if !wrapped {
                if is_cancelled() {
                    return Err(TerminalEngineError::SearchCancelled);
                }
                self.flush_search_logical_line(&logical_line, &mut scan_state);
                if is_cancelled() {
                    return Err(TerminalEngineError::SearchCancelled);
                }
                logical_line.clear();
            }
            if scan_state.truncated {
                break;
            }
        }
        if !scan_state.truncated && !logical_line.text.is_empty() {
            if is_cancelled() {
                return Err(TerminalEngineError::SearchCancelled);
            }
            self.flush_search_logical_line(&logical_line, &mut scan_state);
            if is_cancelled() {
                return Err(TerminalEngineError::SearchCancelled);
            }
        }
        let SearchScanState {
            mut matches,
            mut projection_lines,
            truncated,
            ..
        } = scan_state;
        if request.backwards {
            matches.reverse();
            let match_count = matches.len();
            for line in &mut projection_lines {
                line.matches = line
                    .matches
                    .iter()
                    .map(|(match_index, matched)| (match_count - 1 - match_index, matched.clone()))
                    .collect::<Vec<_>>()
                    .into();
            }
        }
        let selected_match = (!matches.is_empty()).then_some(0);
        Ok(TerminalSearchResult {
            matches: matches.into(),
            selected_match,
            truncated,
            projection: Some(Arc::new(TerminalSearchProjection {
                session_id: self.session_id.clone(),
                revision: self.revision,
                size: self.size,
                grid_epoch: self.grid_epoch,
                scroll_origin: search_scroll_origin,
                history_size: search_history_size,
                logical_lines: projection_lines.into(),
            })),
        })
    }

    /// Uniformly settles matching results and bounded line evidence for closed logical lines, removing duplicated logic in the main loop and the tail line.
    ///
    /// @author kongweiguang
    fn flush_search_logical_line(
        &self,
        logical_line: &SearchLogicalLine,
        state: &mut SearchScanState<'_>,
    ) {
        let first_match_index = state.matches.len();
        collect_logical_line_matches(
            logical_line,
            state.regex,
            state.max_matches,
            state.columns,
            &mut state.matches,
            &mut state.truncated,
        );
        if state.matches.len() > first_match_index
            && state.projection_lines.len() < SEARCH_PROJECTION_MAX_LOGICAL_LINES
            && state.projection_budget.has_capacity()
            && let Some(rows) = self.witnesses_for_search_logical_line(logical_line)
            && let Some(witness) = append_search_projection_line(
                rows,
                first_match_index,
                &state.matches,
                &mut state.projection_budget,
            )
        {
            state.projection_lines.push(witness);
        }
    }

    /// Returns the current revision, for the application watch to merge terminal updates.
    ///
    /// @author kongweiguang
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the validated size, keeping the PTY and emulator consistent.
    ///
    /// @author kongweiguang
    pub const fn size(&self) -> TerminalSize {
        self.size
    }

    /// Reads only the current visible cursor coordinates; diagnostics must not call render_snapshot, which changes viewport/cache/revision.
    ///
    /// @author kongweiguang
    pub fn diagnostic_cursor_position(&self) -> (u16, u16) {
        let renderable = self.term.renderable_content();
        let cursor_point = renderable.cursor.point;
        let row = (cursor_point.line.0 as i64 + renderable.display_offset as i64)
            .clamp(0, i64::from(self.size.rows().saturating_sub(1))) as u16;
        let column = cursor_point
            .column
            .0
            .min(usize::from(self.size.columns().saturating_sub(1))) as u16;
        (row, column)
    }

    /// Exposes the emulator-negotiated keyboard/mouse modes, so the application does not reparse protocol state when encoding input.
    ///
    /// @author kongweiguang
    pub fn input_modes(&self) -> TerminalModes {
        snapshot_modes(
            self.term.renderable_content().mode,
            matches!(self.resize_policy, TerminalResizePolicy::ConPty)
                && self.cursor_style_tracker.conpty_mouse_recovery(),
            self.cursor_style_tracker.screen_epoch(),
        )
    }

    /// Updates the same color source used for drawing and OSC queries; syncing an identical palette keeps revision/damage stable, avoiding duplicate theme notifications invalidating version state.
    ///
    /// @author kongweiguang
    pub fn set_palette(&mut self, palette: TerminalPalette) {
        if self.palette == palette {
            return;
        }

        self.palette = palette;
        self.cached_effective_palette = None;
        self.revision = self.revision.wrapping_add(1);
        self.record_full_damage();
    }

    /// Adjusts Alacritty history line count per preference; actual trimming advances the grid watermark, clears the reordering cache, and refreshes the viewport.
    ///
    /// @author kongweiguang
    pub fn set_scrollback_limit(&mut self, requested: usize) -> usize {
        let maximum = checked_scrollback(self.size, self.limits).unwrap_or_default();
        let actual = requested.min(maximum);
        if actual == self.scrollback_limit {
            return actual;
        }
        let config = Config {
            scrolling_history: actual,
            ..Config::default()
        };
        self.term.set_options(config);
        self.sync_term_grid_epoch();
        self.scrollback_limit = actual;
        self.invalidate_all_render_rows();
        self.prompt_markers_dirty = true;
        self.revision = self.revision.wrapping_add(1);
        self.last_grid_revision = self.revision;
        self.record_full_damage();
        self.term.reset_damage();
        actual
    }

    /// Builds the snapshot palette from the user theme base palette and Alacritty's current OSC overrides, keeping drawing, queries, and reset consistent.
    ///
    /// @author kongweiguang
    fn effective_palette(&self) -> TerminalPalette {
        let mut palette = self.palette;
        // Alacritty stores colors in a private fixed-size array and exposes only indexed access; reads each item by its public COUNT constant.
        for index in 0..alacritty_terminal::term::color::COUNT {
            if let Some(color) = self.term.colors()[index] {
                palette.apply_named_override(index, TerminalRgb::new(color.r, color.g, color.b));
            }
        }
        palette
    }

    /// Aggregates Alacritty's built-in damage iterator; snapshot reads do not consume other views' dirty state.
    ///
    /// @author kongweiguang
    fn collect_damage(&mut self) {
        let rows = usize::from(self.size.rows());
        match self.term.damage() {
            TermDamage::Full => {
                self.invalidate_all_render_rows();
                self.record_full_damage();
            }
            TermDamage::Partial(damage) => {
                let dirty_rows: Vec<u16> = damage
                    .filter_map(|line| (line.line < rows).then_some(line.line as u16))
                    .collect();
                self.invalidate_render_rows(&dirty_rows);
                self.record_damage(dirty_rows);
            }
        }
        self.term.reset_damage();
    }

    /// Invalidates the current viewport rows given by Alacritty; a no-op preserves other row Arcs to reduce allocation.
    ///
    /// @author kongweiguang
    fn invalidate_render_rows(&mut self, rows: &[u16]) {
        if rows.is_empty() {
            return;
        }
        for row in rows {
            if let Some(cached) = self.render_row_cache.get_mut(usize::from(*row)) {
                *cached = None;
            }
        }
        self.rows_clean = false;
    }

    /// Clears all viewport row caches, for full-screen remapping from scrolling, resizing, and screen identity changes.
    ///
    /// @author kongweiguang
    fn invalidate_all_render_rows(&mut self) {
        self.render_row_cache.fill(None);
        self.rows_clean = false;
        self.cached_rows_invalidate();
    }

    /// Clears only the frozen snapshot pointer, for forcing a row table reload after a thorough row layout change (resize/scroll/clear).
    ///
    /// @author kongweiguang
    fn cached_rows_invalidate(&mut self) {
        self.cached_snapshot = None;
    }

    /// Records full-screen damage without allocating a whole-screen row-number Vec.
    ///
    /// @author kongweiguang
    fn record_full_damage(&mut self) {
        self.damage_history
            .push_back((self.revision, DamageEntry::Full));
        while self.damage_history.len() > 256 {
            self.damage_history.pop_front();
        }
    }

    /// Accumulates row damage across multiple output batches, avoiding missing earlier changes when the watch merges updates.
    ///
    /// @author kongweiguang
    fn record_damage(&mut self, mut rows: Vec<u16>) {
        if rows.is_empty() {
            return;
        }
        rows.sort_unstable();
        rows.dedup();
        self.damage_history
            .push_back((self.revision, DamageEntry::Rows(rows)));
        while self.damage_history.len() > 256 {
            self.damage_history.pop_front();
        }
    }

    /// Aggregates dirty rows since the requested revision; returns `full_dirty_rows` with zero allocation when history was trimmed or full-screen damage occurred.
    ///
    /// @author kongweiguang
    fn dirty_since(&self, since_revision: Option<u64>) -> Arc<[u16]> {
        let Some(since_revision) = since_revision else {
            return Arc::clone(&self.full_dirty_rows);
        };
        if since_revision >= self.revision {
            return Arc::clone(&self.empty_dirty_rows);
        }
        let Some((oldest_revision, _)) = self.damage_history.front() else {
            return Arc::clone(&self.full_dirty_rows);
        };
        if since_revision.saturating_add(1) < *oldest_revision {
            return Arc::clone(&self.full_dirty_rows);
        }
        let mut single_rows: Option<&[u16]> = None;
        let mut merged: Option<Vec<u16>> = None;
        for (revision, entry) in &self.damage_history {
            if *revision <= since_revision {
                continue;
            }
            match entry {
                DamageEntry::Full => return Arc::clone(&self.full_dirty_rows),
                DamageEntry::Rows(changed) => {
                    if let Some(buffer) = merged.as_mut() {
                        buffer.extend_from_slice(changed);
                    } else if let Some(first) = single_rows {
                        let mut buffer = Vec::with_capacity(first.len() + changed.len());
                        buffer.extend_from_slice(first);
                        buffer.extend_from_slice(changed);
                        merged = Some(buffer);
                    } else {
                        single_rows = Some(changed.as_slice());
                    }
                }
            }
        }
        if let Some(mut rows) = merged {
            rows.sort_unstable();
            rows.dedup();
            rows.into()
        } else if let Some(rows) = single_rows {
            rows.into()
        } else {
            Arc::clone(&self.empty_dirty_rows)
        }
    }
}

/// Uniformly validates each size limit first, and trims scrollback to the maximum allowed by the cell budget.
///
/// Explicitly rejects zero-column or zero-row input, ensuring no divide-by-zero panic even if external callers bypass the domain constructor.
///
/// @author kongweiguang
fn checked_scrollback(
    size: TerminalSize,
    limits: TerminalLimits,
) -> Result<usize, TerminalEngineError> {
    let columns = usize::from(size.columns());
    let rows = usize::from(size.rows());
    if columns == 0
        || rows == 0
        || size.columns() > limits.max_columns
        || size.rows() > limits.max_rows
        || columns.saturating_mul(rows) > limits.max_cells
    {
        return Err(TerminalEngineError::Capacity {
            max_columns: limits.max_columns,
            max_rows: limits.max_rows,
            max_cells: limits.max_cells,
        });
    }
    let history_budget = limits
        .max_cells
        .saturating_sub(columns.saturating_mul(rows))
        / columns;
    Ok(limits.max_scrollback_lines.min(history_budget))
}

/// Converts a domain logical point into a bounded Alacritty integer grid point.
///
/// @author kongweiguang
fn point(point: TerminalPoint) -> Point {
    Point::new(
        Line(point.line.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32),
        Column(usize::from(point.column)),
    )
}

/// Maps domain selection types to native Alacritty selection types, keeping setter and gesture paths consistent.
///
/// @author kongweiguang
fn alacritty_selection_type(kind: TerminalSelectionKind) -> SelectionType {
    match kind {
        TerminalSelectionKind::Character => SelectionType::Simple,
        TerminalSelectionKind::Line => SelectionType::Lines,
        TerminalSelectionKind::Block => SelectionType::Block,
        TerminalSelectionKind::Word => SelectionType::Semantic,
    }
}

/// Maps the domain horizontal half-cell to Alacritty `Side`, keeping mouse hit boundaries one-to-one with engine semantics.
///
/// @author kongweiguang
fn alacritty_side(side: TerminalSelectionSide) -> Side {
    match side {
        TerminalSelectionSide::Left => Side::Left,
        TerminalSelectionSide::Right => Side::Right,
    }
}

/// Keeps the text tail from a UTF-8 boundary, so the MCP byte budget does not produce invalid UTF-8.
///
/// @author kongweiguang
fn utf8_suffix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut start = value.len() - max_bytes;
    while !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

/// Preserves the independent semantics of default color, special foreground, and palette index, avoiding UI color mapping confusing terminal protocol values.
///
/// @author kongweiguang
fn terminal_color(color: Color) -> TerminalColor {
    match color {
        Color::Named(NamedColor::Foreground) => TerminalColor::DefaultForeground,
        Color::Named(NamedColor::Background) => TerminalColor::DefaultBackground,
        Color::Named(NamedColor::Cursor) => TerminalColor::Cursor,
        Color::Named(NamedColor::BrightForeground) => TerminalColor::BrightForeground,
        Color::Named(NamedColor::DimForeground) => TerminalColor::DimForeground,
        Color::Named(named) => {
            let index = named as u16;
            if (0..=15).contains(&index) {
                TerminalColor::Ansi(index as u8)
            } else if (259..=266).contains(&index) {
                TerminalColor::DimAnsi((index - 259) as u8)
            } else {
                TerminalColor::DefaultForeground
            }
        }
        Color::Indexed(index) => TerminalColor::Indexed(index),
        Color::Spec(rgb) => TerminalColor::Rgb {
            red: rgb.r,
            green: rgb.g,
            blue: rgb.b,
        },
    }
}

/// Converts a terminal cell's color and display attributes into a comparable run style.
///
/// @author kongweiguang
fn cell_style(cell: &alacritty_terminal::term::cell::Cell) -> TerminalStyle {
    let flags = cell.flags;
    let underline = if flags.contains(Flags::UNDERCURL) {
        UnderlineStyle::Curly
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        UnderlineStyle::Double
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        UnderlineStyle::Dotted
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        UnderlineStyle::Dashed
    } else if flags.contains(Flags::UNDERLINE) {
        UnderlineStyle::Single
    } else {
        UnderlineStyle::None
    };
    TerminalStyle {
        foreground: terminal_color(cell.fg),
        background: terminal_color(cell.bg),
        underline_color: cell.underline_color().map(terminal_color),
        attributes: TerminalAttributes {
            bold: flags.contains(Flags::BOLD),
            dim: flags.contains(Flags::DIM),
            italic: flags.contains(Flags::ITALIC),
            underline,
            inverse: flags.contains(Flags::INVERSE),
            hidden: flags.contains(Flags::HIDDEN),
            strikethrough: flags.contains(Flags::STRIKEOUT),
        },
    }
}

/// Reads the written grapheme, style, and Alacritty wide-character flags from the VT cell for reverse-video cursor drawing.
///
/// Also treats `WIDE_CHAR_SPACER` and `LEADING_WIDE_CHAR_SPACER` as placeholder spaces, consistent with `push_cell_run` semantics.
///
/// @author kongweiguang
fn cursor_cell_from_cell(
    cell: &alacritty_terminal::term::cell::Cell,
    start_column: u16,
) -> TerminalCursorCell {
    let spacer = cell
        .flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
    let mut text = String::new();
    text.push(if spacer { ' ' } else { cell.c });
    if !spacer && let Some(zerowidth) = cell.zerowidth() {
        text.extend(zerowidth);
    }
    TerminalCursorCell {
        text: text.into(),
        columns: if !spacer && cell.flags.contains(Flags::WIDE_CHAR) {
            2
        } else {
            1
        },
        start_column,
        style: cell_style(cell),
    }
}

/// Reads the cursor cell in O(1) via direct grid row/column indexing; falls back to the left base glyph when hitting a wide-character trailing spacer.
///
/// @author kongweiguang
fn read_cursor_cell(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    cursor_point: Point,
    columns: u16,
) -> Option<TerminalCursorCell> {
    let col = cursor_point.column.0;
    if col >= usize::from(columns)
        || cursor_point.line < grid.topmost_line()
        || cursor_point.line > grid.bottommost_line()
    {
        return None;
    }
    let row = &grid[cursor_point.line];
    let cell = &row[Column(col)];
    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && col > 0 {
        let previous = &row[Column(col - 1)];
        if previous.flags.contains(Flags::WIDE_CHAR) {
            return Some(cursor_cell_from_cell(previous, (col - 1) as u16));
        }
    }
    Some(cursor_cell_from_cell(cell, col as u16))
}

/// Rebuilds a single dirty viewport row directly by absolute line number, avoiding touching any clean row's cells.
///
/// @author kongweiguang
fn build_viewport_row(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    top: Line,
    bottom: Line,
    absolute_line: i64,
    columns: u16,
) -> CachedRenderRow {
    let Ok(line_i32) = i32::try_from(absolute_line) else {
        return CachedRenderRow {
            absolute_line,
            wrapped: false,
            runs: Arc::from([]),
        };
    };
    let line = Line(line_i32);
    if line < top || line > bottom {
        return CachedRenderRow {
            absolute_line,
            wrapped: false,
            runs: Arc::from([]),
        };
    }
    let row = &grid[line];
    let column_count = usize::from(columns);
    let mut wrapped = false;
    let mut runs: Vec<RunBuilder> = Vec::new();
    for col in 0..column_count {
        let column = col as u16;
        let cell = &row[Column(col)];
        if col + 1 == column_count && cell.flags.contains(Flags::WRAPLINE) {
            wrapped = true;
        }
        let style = cell_style(cell);
        push_cell_run(&mut runs, column, cell, style);
    }
    CachedRenderRow {
        absolute_line,
        wrapped,
        runs: freeze_runs(runs),
    }
}

/// Determines whether adjacent cells' hyperlinks match the previous run, avoiding allocating an `Arc<str>` for every character in the same link.
///
/// @author kongweiguang
fn same_hyperlink(
    existing: &Option<TerminalHyperlink>,
    incoming: Option<&alacritty_terminal::term::cell::Hyperlink>,
) -> bool {
    match (existing, incoming) {
        (None, None) => true,
        (Some(prev), Some(next)) => {
            prev.id.as_ref() == next.id() && prev.uri.as_ref() == next.uri()
        }
        _ => false,
    }
}

/// Merges adjacent same-style cells; wide-character spacers only occupy columns and must not enter the soft-wrapped logical text.
///
/// @author kongweiguang
fn push_cell_run(
    runs: &mut Vec<RunBuilder>,
    column: u16,
    cell: &alacritty_terminal::term::cell::Cell,
    style: TerminalStyle,
) {
    let spacer = cell
        .flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
    let incoming_link = cell.hyperlink();
    if let Some(last) = runs.last_mut().filter(|last| {
        last.style == style
            && last.end_column == column
            && same_hyperlink(&last.hyperlink, incoming_link.as_ref())
    }) {
        last.end_column = column.saturating_add(1);
        let start_byte = last.text.len();
        if !spacer || cell.zerowidth().is_some() {
            if !spacer {
                last.text.push(cell.c);
            }
            if let Some(extra) = cell.zerowidth() {
                last.text.extend(extra);
            }
        }
        if last.text.len() > start_byte {
            let column_width = if !spacer && cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            let end_byte = last.text.len();
            last.cell_spans.push(TerminalTextCellSpan {
                byte_range: start_byte..end_byte,
                column_range: column..column.saturating_add(column_width),
            });
        }
    } else {
        let hyperlink = incoming_link.map(|link| TerminalHyperlink {
            id: Arc::from(link.id()),
            uri: Arc::from(link.uri()),
        });
        let mut text = String::new();
        if !spacer {
            text.push(cell.c);
        }
        if let Some(extra) = cell.zerowidth() {
            text.extend(extra);
        }
        let cell_spans = if text.is_empty() {
            Vec::new()
        } else {
            let column_width = if !spacer && cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            vec![TerminalTextCellSpan {
                byte_range: 0..text.len(),
                column_range: column..column.saturating_add(column_width),
            }]
        };
        runs.push(RunBuilder {
            start_column: column,
            end_column: column.saturating_add(1),
            text,
            cell_spans,
            style,
            hyperlink,
        });
    }
}

/// Freeze mutable row builders into the same immutable run representation for rendering and witnesses.
///
/// @author kongweiguang
fn freeze_runs(runs: Vec<RunBuilder>) -> Arc<[TerminalRun]> {
    runs.into_iter()
        .map(|run| TerminalRun {
            start_column: run.start_column,
            end_column: run.end_column,
            text: run.text.into(),
            cell_spans: run.cell_spans.into(),
            style: run.style,
            hyperlink: run.hyperlink,
        })
        .collect::<Vec<_>>()
        .into()
}

/// Exposes keyboard, mouse, and screen state from the Alacritty mode bitset to the UI input layer.
///
/// @author kongweiguang
fn snapshot_modes(mode: TermMode, conpty_mouse_recovery: bool, screen_epoch: u64) -> TerminalModes {
    let mouse_tracking = if mode.contains(TermMode::MOUSE_MOTION) {
        crate::snapshot::MouseTrackingMode::AnyMotion
    } else if mode.contains(TermMode::MOUSE_DRAG) {
        crate::snapshot::MouseTrackingMode::ButtonMotion
    } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
        crate::snapshot::MouseTrackingMode::Click
    } else {
        crate::snapshot::MouseTrackingMode::None
    };
    let mut kitty = 0;
    if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        kitty |= 1;
    }
    if mode.contains(TermMode::REPORT_EVENT_TYPES) {
        kitty |= 2;
    }
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        kitty |= 4;
    }
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        kitty |= 8;
    }
    if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        kitty |= 16;
    }
    TerminalModes {
        screen_epoch,
        alternate_screen: mode.contains(TermMode::ALT_SCREEN),
        application_cursor: mode.contains(TermMode::APP_CURSOR),
        alternate_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
        bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
        mouse_tracking,
        sgr_mouse: mode.contains(TermMode::SGR_MOUSE),
        focus_reporting: mode.contains(TermMode::FOCUS_IN_OUT),
        kitty_keyboard_flags: kitty,
        conpty_mouse_recovery,
    }
}

/// Strips trailing padding spaces on the right; keeps internal spaces for MCP and search.
///
/// @author kongweiguang
fn trim_line(line: &mut String) {
    while line.ends_with(' ') {
        line.pop();
    }
}

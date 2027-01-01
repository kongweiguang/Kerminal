//! Terminal snapshot model consumed separately by the desktop renderer and MCP.
//!
//! @author kongweiguang

use std::ops::Range;
use std::sync::Arc;

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;

/// State version shared by the engine and UI snapshot; gesture starts use it to reject already-invalid grid coordinates.
pub type OutputRevision = u64;

/// Terminal color keeps palette semantics, avoiding the UI solidifying the default foreground into RGB.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TerminalColor {
    DefaultForeground,
    DefaultBackground,
    Cursor,
    Ansi(u8),
    DimAnsi(u8),
    BrightForeground,
    DimForeground,
    Indexed(u8),
    Rgb { red: u8, green: u8, blue: u8 },
}

/// Exact color values shared by the engine and renderer, avoiding ANSI and OSC queries maintaining separate constant sets.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TerminalRgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

/// The single resolution table for semantic colors and xterm 256-color indices; the UI only converts to GPUI color types.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalPalette {
    pub foreground: TerminalRgb,
    pub background: TerminalRgb,
    pub cursor: TerminalRgb,
    pub ansi: [TerminalRgb; 16],
    pub dim_ansi: [TerminalRgb; 8],
    pub bright_foreground: TerminalRgb,
    pub dim_foreground: TerminalRgb,
    /// xterm 256 indices dynamically overridden by OSC; falls back to the ANSI/xterm algorithm base colors when None.
    indexed_overrides: [Option<TerminalRgb>; 256],
}

impl Default for TerminalPalette {
    /// Provides the default foreground, background, and xterm ANSI palette compatible with the existing Kerminal terminal style.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::with_defaults(
            TerminalRgb::new(0xd0, 0xd0, 0xd0),
            TerminalRgb::new(0x1c, 0x1c, 0x1c),
            TerminalRgb::new(0xd0, 0xd0, 0xd0),
        )
    }
}

impl TerminalRgb {
    /// Constructs a cross-platform RGB value without introducing GPUI types into the pure terminal model.
    ///
    /// @author kongweiguang
    pub const fn new(red: u8, green: u8, blue: u8) -> Self {
        Self { red, green, blue }
    }
}

impl TerminalPalette {
    /// Uses the default colors from the window theme to generate the same ANSI/Dim/Indexed resolution table shared by drawing and OSC answers.
    ///
    /// @author kongweiguang
    pub fn with_defaults(
        foreground: TerminalRgb,
        background: TerminalRgb,
        cursor: TerminalRgb,
    ) -> Self {
        let ansi = [
            TerminalRgb::new(0x00, 0x00, 0x00),
            TerminalRgb::new(0xcd, 0x00, 0x00),
            TerminalRgb::new(0x00, 0xcd, 0x00),
            TerminalRgb::new(0xcd, 0xcd, 0x00),
            TerminalRgb::new(0x00, 0x00, 0xee),
            TerminalRgb::new(0xcd, 0x00, 0xcd),
            TerminalRgb::new(0x00, 0xcd, 0xcd),
            TerminalRgb::new(0xe5, 0xe5, 0xe5),
            TerminalRgb::new(0x7f, 0x7f, 0x7f),
            TerminalRgb::new(0xff, 0x00, 0x00),
            TerminalRgb::new(0x00, 0xff, 0x00),
            TerminalRgb::new(0xff, 0xff, 0x00),
            TerminalRgb::new(0x5c, 0x5c, 0xff),
            TerminalRgb::new(0xff, 0x00, 0xff),
            TerminalRgb::new(0x00, 0xff, 0xff),
            TerminalRgb::new(0xff, 0xff, 0xff),
        ];
        Self::from_ansi(foreground, background, cursor, ansi)
    }

    /// The renderer or preferences provide the full ANSI color set, then dim and semantic foreground colors are uniformly derived for OSC/drawing.
    ///
    /// @author kongweiguang
    pub fn from_ansi(
        foreground: TerminalRgb,
        background: TerminalRgb,
        cursor: TerminalRgb,
        ansi: [TerminalRgb; 16],
    ) -> Self {
        let dim_ansi = std::array::from_fn(|index| dim_rgb(ansi[index]));
        let bright_foreground = ansi[15];
        let dim_foreground = blend_rgb(foreground, background, 2, 3);
        Self {
            foreground,
            background,
            cursor,
            ansi,
            dim_ansi,
            bright_foreground,
            dim_foreground,
            indexed_overrides: [None; 256],
        }
    }

    /// Resolves the semantic color of an engine style into real RGB; the UI does not need to know Alacritty enum indices.
    ///
    /// @author kongweiguang
    pub fn resolve(&self, color: TerminalColor) -> TerminalRgb {
        match color {
            TerminalColor::DefaultForeground => self.foreground,
            TerminalColor::DefaultBackground => self.background,
            TerminalColor::Cursor => self.cursor,
            TerminalColor::Ansi(index) => self.ansi[usize::from(index.min(15))],
            TerminalColor::DimAnsi(index) => self.dim_ansi[usize::from(index.min(7))],
            TerminalColor::BrightForeground => self.bright_foreground,
            TerminalColor::DimForeground => self.dim_foreground,
            TerminalColor::Indexed(index) => self.indexed(index),
            TerminalColor::Rgb { red, green, blue } => TerminalRgb::new(red, green, blue),
        }
    }

    /// Overrides OSC indices on a temporary effective palette; the engine recomputes from the user base palette on every snapshot, and reset automatically restores theme colors.
    ///
    /// @author kongweiguang
    pub(crate) fn apply_named_override(&mut self, index: usize, color: TerminalRgb) -> bool {
        match index {
            0..=15 => self.ansi[index] = color,
            16..=255 => self.indexed_overrides[index] = Some(color),
            256 => self.foreground = color,
            257 => self.background = color,
            258 => self.cursor = color,
            259..=266 => self.dim_ansi[index - 259] = color,
            267 => self.bright_foreground = color,
            268 => self.dim_foreground = color,
            _ => return false,
        }
        true
    }

    /// Parses OSC 10/11/12 and other Alacritty NamedColor query indices, reusing the same current semantic color set.
    ///
    /// @author kongweiguang
    pub fn named_index(&self, index: usize) -> Option<TerminalRgb> {
        match index {
            0..=15 => Some(self.ansi[index]),
            16..=255 => Some(self.indexed(index as u8)),
            256 => Some(self.foreground),
            257 => Some(self.background),
            258 => Some(self.cursor),
            259..=266 => Some(self.dim_ansi[index - 259]),
            267 => Some(self.bright_foreground),
            268 => Some(self.dim_foreground),
            _ => None,
        }
    }

    /// Parses ANSI, the 6x6x6 color cube, and the grayscale range per the xterm 256-color standard.
    ///
    /// @author kongweiguang
    fn indexed(&self, index: u8) -> TerminalRgb {
        let value = usize::from(index);
        if let Some(color) = self.indexed_overrides[value] {
            return color;
        }
        match value {
            0..=15 => self.ansi[value],
            16..=231 => {
                let value = value - 16;
                let channel = |component: usize| {
                    if component == 0 {
                        0
                    } else {
                        (component * 40 + 55) as u8
                    }
                };
                TerminalRgb::new(
                    channel(value / 36),
                    channel((value / 6) % 6),
                    channel(value % 6),
                )
            }
            _ => {
                let gray = 8 + ((value - 232) * 10) as u8;
                TerminalRgb::new(gray, gray, gray)
            }
        }
    }
}

/// Lowers RGB intensity per the terminal dim semantics, not relying on the renderer's alpha compositing behavior.
///
/// @author kongweiguang
fn dim_rgb(color: TerminalRgb) -> TerminalRgb {
    TerminalRgb::new(
        ((u16::from(color.red) * 2) / 3) as u8,
        ((u16::from(color.green) * 2) / 3) as u8,
        ((u16::from(color.blue) * 2) / 3) as u8,
    )
}

/// Blends the foreground onto the background proportionally, ensuring DimForeground has a stable actual color.
///
/// @author kongweiguang
fn blend_rgb(
    foreground: TerminalRgb,
    background: TerminalRgb,
    numerator: u16,
    denominator: u16,
) -> TerminalRgb {
    let blend = |front: u8, back: u8| {
        ((u16::from(front) * numerator + u16::from(back) * (denominator - numerator)) / denominator)
            as u8
    };
    TerminalRgb::new(
        blend(foreground.red, background.red),
        blend(foreground.green, background.green),
        blend(foreground.blue, background.blue),
    )
}

/// Terminal character style; uses explicit fields to cross the Alacritty and GPUI boundary.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TerminalAttributes {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub inverse: bool,
    pub hidden: bool,
    pub strikethrough: bool,
}

/// Underline styles the terminal can express.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Merges adjacent cells with identical drawable attributes, for the GPUI to shape multiple glyphs at once.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TerminalStyle {
    pub foreground: TerminalColor,
    pub background: TerminalColor,
    pub underline_color: Option<TerminalColor>,
    pub attributes: TerminalAttributes,
}

/// OSC 8 hyperlink marker; the URI comes from terminal content, and the open action is still decided by UI security policy.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct TerminalHyperlink {
    pub id: Arc<str>,
    pub uri: Arc<str>,
}

/// A contiguous, same-style visible text interval within a row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalRun {
    pub start_column: u16,
    pub end_column: u16,
    pub text: Arc<str>,
    /// Maps each UTF-8 text segment precisely to Alacritty cell columns, for search highlighting and similar features.
    pub cell_spans: Arc<[TerminalTextCellSpan]>,
    pub style: TerminalStyle,
    pub hyperlink: Option<TerminalHyperlink>,
}

/// A UTF-8 range within the run text and its real terminal column range; both ranges are half-open.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalTextCellSpan {
    /// Byte boundary relative to the owning `TerminalRun::text`, guaranteed to fall on a UTF-8 character boundary.
    pub byte_range: Range<usize>,
    /// Cell column boundary within the owning row; wide characters map two columns, combining characters keep the base character column.
    pub column_range: Range<u16>,
}

/// A visible terminal row with merged style runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalRow {
    pub viewport_row: u16,
    pub absolute_line: i64,
    pub wrapped: bool,
    pub runs: Arc<[TerminalRun]>,
}

/// Exact text coordinate evidence of a terminal row; omits style and hyperlinks so purely visual changes do not invalidate old gestures.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalRowWitness {
    pub wrapped: bool,
    pub text: Arc<str>,
    pub cell_spans: Arc<[TerminalTextCellSpan]>,
}

impl TerminalRow {
    /// Generates shared evidence from the current row's cached runs; allocates only for the endpoint being operated on, not copying scrollback.
    ///
    /// @author kongweiguang
    pub fn witness(&self) -> Arc<TerminalRowWitness> {
        Arc::new(TerminalRowWitness::from_runs(self.wrapped, &self.runs))
    }
}

impl TerminalRowWitness {
    /// Normalizes style-segmented row runs into continuous text and absolute cell spans, as the basis for stable coordinate validation.
    ///
    /// Relocates each byte range when concatenating, keeping Alacritty's actual column width and soft-wrap info; excludes style/link,
    /// so theme changes and run merge boundaries do not change the coordinate evidence of the same row.
    ///
    /// @author kongweiguang
    pub fn from_runs(wrapped: bool, runs: &[TerminalRun]) -> Self {
        let text_len = runs.iter().map(|run| run.text.len()).sum();
        let span_len = runs.iter().map(|run| run.cell_spans.len()).sum();
        let mut text = String::with_capacity(text_len);
        let mut cell_spans = Vec::with_capacity(span_len);
        for run in runs {
            let byte_offset = text.len();
            text.push_str(&run.text);
            cell_spans.extend(run.cell_spans.iter().map(|span| TerminalTextCellSpan {
                byte_range: span.byte_range.start + byte_offset..span.byte_range.end + byte_offset,
                column_range: span.column_range.clone(),
            }));
        }
        Self {
            wrapped,
            text: Arc::from(text),
            cell_spans: cell_spans.into(),
        }
    }
}

/// Terminal cursor shape; when visible is false the position is kept but not drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalCursorShape {
    Block,
    Underline,
    Beam,
}

/// Cursor viewport coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalCursor {
    pub row: u16,
    pub column: u16,
    pub shape: TerminalCursorShape,
    /// Whether DECSCUSR was actually observed since the last RIS or DECSTR; when false the UI may use the user default shape.
    pub style_from_terminal: bool,
    /// Whether blink was explicitly specified by DECSCUSR or DEC private mode 12; otherwise use the user default.
    pub blink_from_terminal: bool,
    /// Blink state required by the current terminal protocol; when the user turns off blink the UI stays solid.
    pub blinking: bool,
    pub visible: bool,
}

/// The terminal character at the cursor and its real column width, for the renderer to invert as-is without estimating Unicode width.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalCursorCell {
    /// Grapheme text already including combining characters; a blank cell is explicitly stored as one space.
    pub text: Arc<str>,
    /// Number of columns the character occupies in the terminal grid, decided by Alacritty cell flags.
    pub columns: u8,
    /// A wide-character trailing spacer points this column to the starting column of the real glyph.
    pub start_column: u16,
    pub style: TerminalStyle,
}

/// Input protocol state currently enabled by the emulator; GPUI does not need to reparse control bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TerminalModes {
    /// Identifies only screen switches or terminal resets; avoids output and scrolling needlessly invalidating queued gestures.
    pub screen_epoch: u64,
    pub alternate_screen: bool,
    pub application_cursor: bool,
    pub alternate_scroll: bool,
    pub bracketed_paste: bool,
    pub mouse_tracking: MouseTrackingMode,
    pub sgr_mouse: bool,
    pub focus_reporting: bool,
    /// Kitty protocol progressive-enhancement flags; each bit matches the protocol spec.
    pub kitty_keyboard_flags: u8,
    /// Under ConPTY, the same alternate-screen session has observed the narrow mouse capability negotiation combination, so the vertical wheel can be restored as SGR.
    pub conpty_mouse_recovery: bool,
}

/// DEC mouse tracking mode; only separated modes can reject unsupported move/drag events.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MouseTrackingMode {
    #[default]
    None,
    Click,
    ButtonMotion,
    AnyMotion,
}

/// Stable logical coordinates in the terminal grid; line is the absolute line number including scrollback.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TerminalPoint {
    pub line: i64,
    pub column: u16,
}

/// Selection region type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalSelectionKind {
    Character,
    Line,
    Block,
    Word,
}

/// Horizontal half-cell of the mouse pointer within a single terminal cell, for the Alacritty selection model to distinguish cell left/right boundaries.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TerminalSelectionSide {
    Left,
    Right,
}

/// Logical endpoint of a terminal text selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSelection {
    pub start: TerminalPoint,
    pub end: TerminalPoint,
    pub kind: TerminalSelectionKind,
}

/// Describes the grid and history offset of the snapshot the terminal point coordinates belong to, for async gestures to map into the current viewport under the engine lock.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectionViewport {
    pub size: TerminalSize,
    pub scrollback_offset: usize,
    /// Cumulative full-screen scroll-up rows of the current active grid; still increases when history is full.
    pub scroll_origin: u64,
    /// Coordinate epoch after resize, screen switch, partial scroll, or history reset.
    pub grid_epoch: u64,
    /// Exact text/width/wrap evidence of the snapshot row the endpoint belongs to; when missing the engine refuses to guess coordinates.
    pub endpoint_row_witness: Option<Arc<TerminalRowWitness>>,
    /// Horizontal half-cell of the Canvas pointer hit; None means interpret as an inclusive cell endpoint (legacy call path).
    pub endpoint_side: Option<TerminalSelectionSide>,
}

/// Coordinate range of a search match in the terminal grid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalSearchMatch {
    pub range: Range<TerminalPoint>,
}

/// The snapshot reads the engine current viewport; explicit scroll commands change the viewport, without copying the full scrollback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderSnapshotRequest {
    /// Returns only the dirty rows of this UI view since the last commit; None means first draw of the whole viewport.
    pub since_revision: Option<OutputRevision>,
}

impl Default for RenderSnapshotRequest {
    /// By default draws initially from the current screen; the caller then uses the returned revision for incremental reads.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            since_revision: None,
        }
    }
}

/// Prompt start line mappable to the current active grid; the exit code comes from the completion marker of the same command block.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalPromptMarker {
    pub absolute_line: i64,
    pub exit_code: Option<i32>,
}

/// RenderSnapshot is the typed view model from engine to UI, containing no GPU/GPUI objects.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderSnapshot {
    pub session_id: SessionId,
    pub revision: OutputRevision,
    pub size: TerminalSize,
    pub scrollback_offset: usize,
    /// Total scrollable history rows of the current active grid, also the maximum valid viewport offset.
    pub history_size: usize,
    /// Cumulative full-screen scroll-up rows of the current active grid; independent of history capacity, for mapping old snapshot points.
    pub scroll_origin: u64,
    /// Coordinate topology change watermark; increments after resize, alternate-screen switch, or non-translatable history operations.
    pub grid_epoch: u64,
    pub title: Option<Arc<str>>,
    /// The last valid OSC7 absolute path received by the same engine; None when there is no notification or after reconnect, and cannot be treated as a routing host.
    pub current_working_directory: Option<Arc<str>>,
    pub cursor: TerminalCursor,
    pub cursor_cell: Option<TerminalCursorCell>,
    pub modes: TerminalModes,
    pub palette: TerminalPalette,
    pub rows: Arc<[TerminalRow]>,
    /// Coordinates and `rows` share the current grid and scroll origin; trimmed or invalid markers are not returned.
    pub prompt_markers: Arc<[TerminalPromptMarker]>,
    pub dirty_rows: Arc<[u16]>,
    pub selection: Option<TerminalSelection>,
    pub search_matches: Arc<[TerminalSearchMatch]>,
}

/// The request explicitly specifies the text snapshot window and limit, so MCP need not infer how to decode render rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlainTextSnapshotRequest {
    pub include_scrollback: bool,
    pub max_lines: usize,
    /// Optional UTF-8 output byte limit; bounds memory for large MCP responses without cutting the underlying terminal data stream.
    pub max_bytes: Option<usize>,
}

impl Default for PlainTextSnapshotRequest {
    /// Uses screen text as a safe default; MCP must explicitly choose whether to include scrollback.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            include_scrollback: false,
            max_lines: 2000,
            max_bytes: Some(1_048_576),
        }
    }
}

/// Plain-text result consumed by MCP/automation, explicitly giving the window and whether truncated.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlainTextSnapshot {
    pub session_id: SessionId,
    pub text: String,
    pub first_line: i64,
    pub line_count: usize,
    pub total_scrollback_lines: usize,
    pub truncated: bool,
}

/// Terminal search options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalSearchRequest {
    pub query: String,
    pub case_sensitive: bool,
    pub regex: bool,
    pub backwards: bool,
    pub max_matches: usize,
}

/// Search results and the currently selected match position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalSearchResult {
    pub matches: Arc<[TerminalSearchMatch]>,
    pub selected_match: Option<usize>,
    pub truncated: bool,
    /// Only for the desktop view to project committed matches into later snapshots; the MCP adapter must not expose this internal evidence.
    #[doc(hidden)]
    pub projection: Option<Arc<TerminalSearchProjection>>,
}

/// Grid watermark and bounded logical line evidence frozen at search time; fields stay within the crate to avoid forming an external coordinate contract.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalSearchProjection {
    pub(crate) session_id: SessionId,
    pub(crate) revision: OutputRevision,
    pub(crate) size: TerminalSize,
    pub(crate) grid_epoch: u64,
    pub(crate) scroll_origin: u64,
    pub(crate) history_size: usize,
    pub(crate) logical_lines: Arc<[TerminalSearchLogicalLineWitness]>,
}

/// A matched complete logical line and its original result index; multiple matches share line evidence to limit scrollback memory.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TerminalSearchLogicalLineWitness {
    pub(crate) rows: Arc<[TerminalSearchRowWitness]>,
    pub(crate) matches: Arc<[(usize, TerminalSearchMatch)]>,
}

/// Absolute coordinates and glyph, column width, and soft-wrap evidence of a physical grid row at search time.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TerminalSearchRowWitness {
    pub(crate) absolute_line: i64,
    pub(crate) witness: Arc<TerminalRowWitness>,
}

impl TerminalSearchResult {
    /// Reads the snapshot epoch recorded by the current projection, for tests and same-lock viewport scrolling to verify alignment.
    ///
    /// @author kongweiguang
    pub fn projection_revision(&self) -> Option<OutputRevision> {
        self.projection
            .as_deref()
            .map(|projection| projection.revision)
    }

    /// Same-lock Reveal scrolling only changes the viewport offset without rewriting grid content; only the crate-internal pure-scroll engine entry may advance the projection epoch.
    ///
    /// @author kongweiguang
    pub(crate) fn advance_projection_revision_for_viewport_scroll(
        &mut self,
        expected_session_id: &SessionId,
        expected_revision: OutputRevision,
        new_revision: OutputRevision,
    ) {
        if let Some(projection) = self.projection.as_mut()
            && &projection.session_id == expected_session_id
            && projection.revision == expected_revision
            && new_revision > projection.revision
        {
            Arc::make_mut(projection).revision = new_revision;
        }
    }

    /// Safely projects committed matches into the current viewport and keeps the original index for the UI to keep marking the selected item.
    ///
    /// Same-epoch snapshots use the search coordinates directly; later snapshots translate by scroll origin, and require every physical row of the whole closed logical line
    /// to still be visible and consistent with the search-time text, cell span, and wrap evidence. Matches crossing trim, resize,
    /// grid epoch, or the evidence budget are hidden, waiting for the user to explicitly re-search, avoiding guessing or rescanning history.
    ///
    /// @author kongweiguang
    pub fn project_visible_matches(
        &self,
        snapshot: &RenderSnapshot,
    ) -> Option<Arc<[(usize, TerminalSearchMatch)]>> {
        let projection = self.projection.as_deref()?;
        if snapshot.session_id != projection.session_id
            || snapshot.size != projection.size
            || snapshot.grid_epoch != projection.grid_epoch
        {
            return None;
        }

        if snapshot.revision == projection.revision {
            if snapshot.scroll_origin != projection.scroll_origin
                || snapshot.history_size != projection.history_size
            {
                return None;
            }
            let visible = self
                .matches
                .iter()
                .enumerate()
                .filter(|(_, matched)| search_range_intersects_snapshot(matched, snapshot))
                .map(|(index, matched)| (index, matched.clone()))
                .collect::<Vec<_>>();
            return Some(visible.into());
        }
        if snapshot.revision <= projection.revision {
            return None;
        }

        let mut projected = Vec::new();
        for logical_line in projection.logical_lines.iter() {
            if !search_logical_line_is_closed(logical_line)
                || !search_logical_line_matches_snapshot(logical_line, projection, snapshot)
            {
                continue;
            }
            for (match_index, matched) in logical_line.matches.iter() {
                if self.matches.get(*match_index) != Some(matched) {
                    continue;
                }
                let Some((first, last)) = logical_line.rows.first().zip(logical_line.rows.last())
                else {
                    continue;
                };
                if matched.range.start.line < first.absolute_line
                    || matched.range.end.line > last.absolute_line
                    || matched.range.start.column >= projection.size.columns()
                    || matched.range.end.column > projection.size.columns()
                {
                    continue;
                }
                let Some(range) = map_search_range(matched, projection.scroll_origin, snapshot)
                else {
                    continue;
                };
                projected.push((*match_index, TerminalSearchMatch { range }));
            }
        }
        projected.sort_by_key(|(match_index, _)| *match_index);
        Some(projected.into())
    }
}

/// Accepts only logical lines already closed at search time; a trailing WRAPLINE may still join new context in subsequent output.
///
/// @author kongweiguang
fn search_logical_line_is_closed(line: &TerminalSearchLogicalLineWitness) -> bool {
    let Some((last, preceding)) = line.rows.split_last() else {
        return false;
    };
    !last.witness.wrapped && preceding.iter().all(|row| row.witness.wrapped)
}

/// Determines in the viewport's absolute row coordinates whether at least one physical row of a half-open terminal range is visible.
///
/// @author kongweiguang
fn search_range_intersects_snapshot(
    matched: &TerminalSearchMatch,
    snapshot: &RenderSnapshot,
) -> bool {
    snapshot
        .rows
        .first()
        .zip(snapshot.rows.last())
        .is_some_and(|(first, last)| {
            matched.range.end.line >= first.absolute_line
                && matched.range.start.line <= last.absolute_line
        })
}

/// Maps a complete logical line to the new scroll origin, rejecting missing rows, trimming, reordering, or any cell evidence change.
///
/// @author kongweiguang
fn search_logical_line_matches_snapshot(
    line: &TerminalSearchLogicalLineWitness,
    projection: &TerminalSearchProjection,
    snapshot: &RenderSnapshot,
) -> bool {
    let mut previous_line = None;
    for source in line.rows.iter() {
        let source_history_start = -(projection.history_size as i128);
        if i128::from(source.absolute_line) < source_history_start
            || i128::from(source.absolute_line) >= i128::from(projection.size.rows())
        {
            return false;
        }
        let Some(mapped_line) = map_search_line(
            source.absolute_line,
            projection.scroll_origin,
            snapshot.scroll_origin,
        ) else {
            return false;
        };
        let history_start = -(snapshot.history_size as i128);
        if i128::from(mapped_line) < history_start
            || i128::from(mapped_line) >= i128::from(snapshot.size.rows())
            || previous_line.is_some_and(|previous: i64| mapped_line != previous.saturating_add(1))
        {
            return false;
        }
        let Some(current) = snapshot_row_for_absolute_line(snapshot, mapped_line) else {
            return false;
        };
        if !row_matches_witness(current, source.witness.as_ref()) {
            return false;
        }
        previous_line = Some(mapped_line);
    }
    true
}

/// Zero-allocation check that snapshot row runs exactly match the frozen line evidence (ignoring style and hyperlinks).
///
/// Avoids `project_visible_matches` allocating String, Vec, and Arc for every visible matching row on every output frame.
///
/// @author kongweiguang
fn row_matches_witness(row: &TerminalRow, witness: &TerminalRowWitness) -> bool {
    if row.wrapped != witness.wrapped {
        return false;
    }
    let witness_bytes = witness.text.as_bytes();
    let mut byte_offset = 0usize;
    let mut span_index = 0usize;
    for run in row.runs.iter() {
        let run_bytes = run.text.as_bytes();
        let Some(next_offset) = byte_offset.checked_add(run_bytes.len()) else {
            return false;
        };
        if next_offset > witness_bytes.len()
            || &witness_bytes[byte_offset..next_offset] != run_bytes
        {
            return false;
        }
        for span in run.cell_spans.iter() {
            let Some(expected) = witness.cell_spans.get(span_index) else {
                return false;
            };
            if expected.byte_range.start != span.byte_range.start + byte_offset
                || expected.byte_range.end != span.byte_range.end + byte_offset
                || expected.column_range != span.column_range
            {
                return false;
            }
            span_index += 1;
        }
        byte_offset = next_offset;
    }
    byte_offset == witness_bytes.len() && span_index == witness.cell_spans.len()
}

/// Locates rows directly through the snapshot offset, avoiding a linear scan of the viewport for evidence on every output.
///
/// @author kongweiguang
pub(crate) fn snapshot_row_for_absolute_line(
    snapshot: &RenderSnapshot,
    absolute_line: i64,
) -> Option<&TerminalRow> {
    let viewport_row = i128::from(absolute_line) + snapshot.scrollback_offset as i128;
    let viewport_row = usize::try_from(viewport_row).ok()?;
    snapshot
        .rows
        .get(viewport_row)
        .filter(|row| row.absolute_line == absolute_line)
}

/// Maps search match rows by the selection anchor's cumulative scroll-origin formula, without clamping trimmed coordinates back into the grid.
///
/// @author kongweiguang
fn map_search_range(
    matched: &TerminalSearchMatch,
    source_scroll_origin: u64,
    snapshot: &RenderSnapshot,
) -> Option<std::ops::Range<TerminalPoint>> {
    let map_point = |point: TerminalPoint| {
        let line = i128::from(point.line) + i128::from(source_scroll_origin)
            - i128::from(snapshot.scroll_origin);
        i64::try_from(line).ok().map(|line| TerminalPoint {
            line,
            column: point.column,
        })
    };
    let start = map_point(matched.range.start)?;
    let end = map_point(matched.range.end)?;
    let history_start = -(snapshot.history_size as i128);
    let (first_visible, last_visible) = snapshot.rows.first().zip(snapshot.rows.last())?;
    if i128::from(start.line) < history_start
        || i128::from(start.line) >= i128::from(snapshot.size.rows())
        || i128::from(end.line) < history_start
        || i128::from(end.line) >= i128::from(snapshot.size.rows())
        || end.line < first_visible.absolute_line
        || start.line > last_visible.absolute_line
    {
        return None;
    }
    Some(start..end)
}

/// Maps any row to the target grid coordinates by the selection anchor's verified scroll-origin difference.
///
/// @author kongweiguang
fn map_search_line(line: i64, source_scroll_origin: u64, target_scroll_origin: u64) -> Option<i64> {
    let mapped =
        i128::from(line) + i128::from(source_scroll_origin) - i128::from(target_scroll_origin);
    i64::try_from(mapped).ok()
}
